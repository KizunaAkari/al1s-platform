param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[a-zA-Z0-9][a-zA-Z0-9-]{0,62}\.local$')]
    [string]$TerminalHostname,
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[a-zA-Z0-9][a-zA-Z0-9_.-]+$')]
    [string]$ContainerName,
    [switch]$Remove
)
$ErrorActionPreference = 'Stop'
$address = 'remove'
$discoveryFailed = $false
if (-not $Remove) {
    try {
        $addresses = @(Resolve-DnsName $TerminalHostname -LlmnrOnly -QuickTimeout -ErrorAction Stop |
            Where-Object { $_.IPAddress -match '^\d+\.\d+\.\d+\.\d+$' } |
            Select-Object -ExpandProperty IPAddress -Unique)
        if ($addresses.Count -ne 1) { throw 'Expected one LAN IPv4 address' }
        $address = $addresses[0]
        if ($address -notmatch '^(10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.)') {
            throw 'Refusing non-RFC1918 address'
        }
    } catch {
        $address = 'remove'
        $discoveryFailed = $true
    }
}
$program = Join-Path (Split-Path -Parent $PSScriptRoot) 'tools/container_lan_hosts.awk'
$rewrite = (Get-Content -LiteralPath $program -Raw -Encoding UTF8).TrimEnd()
$before = @'
set -eu
umask 077
hosts=/etc/hosts
# Docker owns the mount. Lock its inode and update it in place.
exec 9<> "$hosts"
flock -x 9
if [ "$(wc -c < "$hosts")" -gt 65536 ]; then
    echo hosts_file_too_large >&2
    exit 1
fi
updated=$(mktemp)
trap 'rm -f "$updated"' 0
awk -v "hostname=$1" -v "address=$2" -f - "$hosts" > "$updated" <<'AL1S_AWK'
'@
$after = @'
AL1S_AWK
if ! cmp -s "$hosts" "$updated"; then
    cat "$updated" > "$hosts"
    sync -d "$hosts"
fi
printf 'lan_mapping_updated\n'
# Windows PowerShell may append CRLF to the final line on stdin.
'@
$command = ($before, $rewrite, $after -join [char]10).Replace([string][char]13, '')
$command | docker exec -i --user 0 $ContainerName sh -s -- $TerminalHostname $address
if ($LASTEXITCODE -ne 0) { throw 'Container LAN mapping update failed' }
if ($discoveryFailed) { throw 'LAN discovery failed; managed mapping removed' }

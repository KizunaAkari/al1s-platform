param(
    [ValidateSet('Status', 'Validate', 'Start', 'Stop', 'Migrate', 'Logs')]
    [string]$Action = 'Status'
)

$ErrorActionPreference = 'Stop'
$deployment = Split-Path $PSScriptRoot -Parent
$manifest = Join-Path $deployment 'compose/compose.runtime.yaml'
$composeArgs = @('compose', '-p', 'al1s-platform', '-f', $manifest)
foreach ($file in @('.env', '.env.tls', 'packages/linux/platform-host-manager.env',
                    'platform.env', 'component-images.env', '.env.consolidation', '.env.component-host')) {
    $path = Join-Path $deployment $file
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Missing registered configuration file: $file"
    }
    $composeArgs += @('--env-file', $path)
}
$services = @('postgres', 'mosquitto', 'storage', 'backend', 'tls-gateway', 'ops')

function Invoke-PlatformDocker {
    param([string[]]$Arguments)
    & docker @Arguments
    if ($LASTEXITCODE -ne 0) { throw "Platform Docker operation failed: $Action" }
}

function Get-RunningPlatformNames {
    @(Invoke-PlatformDocker -Arguments @(
        'ps', '--filter', 'label=com.docker.compose.project=al1s-platform', '--format', '{{.Names}}'
    ))
}

function Assert-RustTopology {
    param([string[]]$Running)
    $registered = @('al1s-platform-app', 'al1s-platform-db', 'al1s-platform-mqtt',
                    'al1s-platform-storage', 'al1s-platform-gateway', 'al1s-platform-ops')
    if ($Running | Where-Object { $_ -notin $registered }) {
        throw 'Other platform containers are running. Use the coordinated cutover or recovery procedure.'
    }
    if ($Running -contains 'al1s-platform-app') {
        $command = Invoke-PlatformDocker -Arguments @(
            'inspect', '--format', '{{json .Config.Cmd}}', 'al1s-platform-app'
        )
        if ($command -cne '["/usr/local/bin/al1s","serve"]') {
            throw 'The pre-cut app is still running. Use the coordinated cutover procedure.'
        }
    }
}

function Assert-NoUnresolvedOperation {
    $operations = Join-Path $deployment 'packages/components/runtime/state/operations'
    if (-not (Test-Path -LiteralPath $operations -PathType Container)) {
        throw 'Cannot verify component operation state.'
    }
    foreach ($record in Get-ChildItem -LiteralPath $operations -File -Filter '*.json') {
        $state = Get-Content -LiteralPath $record.FullName -Raw | ConvertFrom-Json
        if ($state.state -notin @('succeeded', 'failed_safe')) {
            throw 'Reconcile the unresolved component operation before continuing.'
        }
    }
}

switch ($Action) {
    'Status' { Invoke-PlatformDocker -Arguments ($composeArgs + @('ps', '-a')) }
    'Validate' { Invoke-PlatformDocker -Arguments ($composeArgs + @('--profile', 'tools', 'config', '--quiet')) }
    'Logs' { Invoke-PlatformDocker -Arguments ($composeArgs + @('logs', '--tail', '200', '-f')) }
    'Start' {
        Assert-RustTopology (Get-RunningPlatformNames)
        Assert-NoUnresolvedOperation
        Invoke-PlatformDocker -Arguments ($composeArgs + @(
            'up', '-d', '--no-build', '--no-deps', '--pull', 'never', '--wait', '--wait-timeout', '180'
        ) + $services)
    }
    'Stop' {
        Assert-RustTopology (Get-RunningPlatformNames)
        Assert-NoUnresolvedOperation
        Invoke-PlatformDocker -Arguments ($composeArgs + @('stop') + $services)
    }
    'Migrate' {
        $running = Get-RunningPlatformNames
        Assert-RustTopology $running
        Assert-NoUnresolvedOperation
        if ($running -contains 'al1s-platform-app') {
            throw 'Stop the app before the explicit Alembic job.'
        }
        Invoke-PlatformDocker -Arguments ($composeArgs + @(
            '--profile', 'tools', 'run', '--rm', '--no-deps', '--pull', 'never', 'migrate'
        ))
    }
}

function reject(reason) {
    print reason > "/dev/stderr"
    rejected = 1
    exit 1
}

BEGIN {
    hostname = tolower(hostname)
    if (length(hostname) > 69 || hostname !~ /^[a-z0-9]([a-z0-9-]*[a-z0-9])?\.local$/)
        reject("invalid_local_hostname")

    if (address != "remove") {
        if (split(address, octets, /\./) != 4)
            reject("non_private_address")
        for (i = 1; i <= 4; i++)
            if (octets[i] !~ /^(0|[1-9][0-9]*)$/ || octets[i] > 255)
                reject("non_private_address")
        if (!(octets[1] == 10 || (octets[1] == 192 && octets[2] == 168) ||
              (octets[1] == 172 && octets[2] >= 16 && octets[2] <= 31)))
            reject("non_private_address")
    }
    marker = "# al1s-lan-discovery:" hostname
}

{
    line = $0
    sub(/[[:space:]]+$/, "", line)
    if (length(line) >= length(marker) &&
        substr(line, length(line) - length(marker) + 1) == marker)
        next

    sub(/#.*/, "", line)
    sub(/^[[:space:]]+/, "", line)
    count = split(line, names, /[[:space:]]+/)
    for (i = 2; i <= count; i++)
        if (tolower(names[i]) == hostname)
            reject("unmanaged_hostname_conflict")
    print $0
}

END {
    if (!rejected && address != "remove")
        printf "%s\t%s\t%s\n", address, hostname, marker
}

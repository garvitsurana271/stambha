#!/bin/bash
# Synthetic ioreg fixtures, including an ECID with leading zeros.
set -euo pipefail
cd -- "$(dirname -- "$0")"
sw_vers() { echo fixture; }
sysctl() { echo virtualized; }
ioreg() {
    if [[ $1 == -r ]]; then
        if [[ $3 == "$expert" ]]; then
            echo "<class $expert, id 1, registered, matched, active, busy 0>"
        fi
        return 0
    fi
    cat <<EOF
    "unique-chip-id" = <0001020304050607>
    "die-id" = <$die>
    "chip-id" = <12810000>
    "unique-device-id" = <0001020304050607${chip}00000000>
EOF
}
check() {
    local expert=$1 die=$2 chip=$3 output
    output=$(source ./platform.sh)
    [[ $output == *"$expert 1"* && $output == *"localIdentity $4" ]]
    [[ $output != *00010203* && $output != *12810000* ]]
}
check AppleARMPE 0001020304050607 12810000 1
check AppleVirtualPlatformARMPE 0001020304050607 12810000 1
check AppleARMPE 0001020304050608 12810000 0
check AppleARMPE 0001020304050607 12810001 0
echo "Platform tests passed"

#!/bin/bash
# Synthetic ioreg fixtures, including an ECID with leading zeros.
set -euo pipefail
cd -- "$(dirname -- "$0")"
sw_vers() { echo fixture; }
sysctl() { echo virtualized; }
ioreg() {
    if [[ $1 == -r ]]; then
        if [[ $3 == "$expert" || $3 == "${service:-}" ]]; then
            echo "<class $3, id 1, registered, matched, active, busy 0>"
        fi
        return 0
    fi
    if [[ $4 == apcie ]]; then
        echo 'apcie <class AppleARMIODevice, id 2>'
        if [[ ${compatible:-} == yes ]]; then echo '"compatible" = <private>'; fi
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
    [[ $output != *private* ]]
    [[ $output == *"apcieNodes 1 withCompatible ${5:-0}"* ]]
    [[ $output == *"AppleVirtualPlatformIdentityService ${6:-0}"* ]]
    [[ $output == *"AppleVirtualPlatformProvisioningService 0"* ]]
}
check AppleARMPE 0001020304050607 12810000 1
check AppleVirtualPlatformARMPE 0001020304050607 12810000 1
check AppleARMPE 0001020304050608 12810000 0
check AppleARMPE 0001020304050607 12810001 0
compatible=yes service=AppleVirtualPlatformIdentityService \
    check AppleVirtualPlatformARMPE 0001020304050607 12810000 1 1 1
echo "Platform tests passed"

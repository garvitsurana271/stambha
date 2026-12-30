#!/bin/bash
# Read-only guest capability check. Report no identifiers or key material.
set -euo pipefail
sw_vers
sysctl kern.hv_vmm_present
for c in AppleARMPE AppleVirtualPlatformARMPE AppleKeyStore AppleCredentialManager BootPolicy AppleSEPManager; do
    ioreg -r -c "$c" -d 1 | awk -v c="$c" '/class .*registered, matched, active,/{n++} END{print c,n+0}'
done
# Compare the little-endian fields emitted by stela-loader apply_identity.
# ioreg renders data as <hex>. A device ID may have padding after the chip ID.
ioreg -p IODeviceTree -r -n chosen -d 1 -l | awk -F'"' '
$2 ~ /^(unique-chip-id|chip-id|die-id|unique-device-id)$/ && $3 ~ /^ = <[0-9a-fA-F]+>$/ {
    a[$2]=substr($3,5,length($3)-5)
}
END {
    e=a["unique-chip-id"]
    c=a["chip-id"]
    print "localIdentity",(length(e)==16 && e!="0000000000000000" &&
        e==a["die-id"] && length(c)==8 && c!="00000000" &&
        index(a["unique-device-id"],e c)==1)
}'

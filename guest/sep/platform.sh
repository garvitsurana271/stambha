#!/bin/bash
# Read-only guest capability check. Report no identifiers or key material.
set -euo pipefail
sw_vers
sysctl kern.hv_vmm_present
# HostInfo binds to the platform expert. Identity and provisioning have
# separate messengers behind VirtIO. A class count is not proof of binding.
for c in AppleARMPE AppleVirtualPlatformARMPE AppleVirtualPlatformHostInfo \
    AppleKeyStore AppleCredentialManager BootPolicy AppleSEPManager \
    AppleVirtualPlatformPCIE IOPCIDevice AppleVirtIOPCITransport AppleVirtIOTransport \
    AppleVirtualPlatformIdentityVirtioMessenger AppleVirtualPlatformIdentityService \
    AppleVirtualPlatformProvisioningMessenger AppleVirtualPlatformProvisioningService; do
    ioreg -r -c "$c" -d 1 | awk -v c="$c" '/class .*registered, matched, active,/{n++} END{print c,n+0}'
done
# A J473 device tree can retain an apcie node without a matching driver.
ioreg -p IODeviceTree -n apcie -r -d 1 -l | awk '
    /<class / {nodes++}
    /"compatible" = / {matches++}
    END {print "apcieNodes",nodes+0,"withCompatible",matches+0}
'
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

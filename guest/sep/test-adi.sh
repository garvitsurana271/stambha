#!/bin/bash
# Synthetic inputs only. Run with bash guest/sep/test-adi.sh.
set -euo pipefail
cd -- "$(dirname -- "$0")"
route="akd ADIGetIDMSRouting failed! Error: -45061"
http="akd Start provisioning response code:"
start="akd ADIProvisioningStart succeeded"
end="akd ADIProvisioningEnd failed. Error: -43004"

check() {
    local expected="$1" actual
    shift
    actual=$(printf '%s\n' "$@" | awk -v lo="${lo:-}" -v hi="${hi:-}" -f adi.awk)
    if [[ $actual != "$expected" ]]; then
        printf 'Expected\n%s\nGot\n%s\n' "$expected" "$actual" >&2
        exit 1
    fi
}

# A repeated routing query or a nested NSError is not another provisioning.
check 'routing 4 http200 1 http503 1 afterRouting 1 1
twoRoutesBeforeResponse 2 trailingRoutes 0
starts 1 end43004 1 endOK 0 triples 1 gaps 0 other 0
identityErrorsPerTriple zero 1 one 0 two 0 more 0 outsideStartEnd 0
fourIdentityErrorsAfterRoutingPair http200 0 http503 0' \
    "$route" "$route" "$http 200" "$start" "$end" \
    "AKUnderlyingADIErrors Code=-43004" "AKUnderlyingADIErrors Code=-45061" \
    "$route" "$route" "$http 503"

# A complete Start and End can be observed without a routing error.
check 'routing 0 http200 1 http503 0 afterRouting 0 0
twoRoutesBeforeResponse 0 trailingRoutes 0
starts 1 end43004 0 endOK 1 triples 0 gaps 0 other 0
identityErrorsPerTriple zero 0 one 0 two 0 more 0 outsideStartEnd 0
fourIdentityErrorsAfterRoutingPair http200 0 http503 0' \
    "$http 200" "$start" "akd ADIProvisioningEnd succeeded"

# A new HTTP response interrupts an unfinished sequence.
check 'routing 1 http200 2 http503 1 afterRouting 0 1
twoRoutesBeforeResponse 0 trailingRoutes 0
starts 1 end43004 1 endOK 0 triples 0 gaps 3 other 0
identityErrorsPerTriple zero 0 one 0 two 0 more 0 outsideStartEnd 0
fourIdentityErrorsAfterRoutingPair http200 0 http503 0' \
    "$http 200" "$start" "$route" "$http 503" "$end" "$http 200"

# Never print payloads, and never match an error code by a numeric prefix.
check 'routing 0 http200 0 http503 0 afterRouting 0 0
twoRoutesBeforeResponse 0 trailingRoutes 0
starts 0 end43004 0 endOK 0 triples 0 gaps 0 other 1
identityErrorsPerTriple zero 0 one 0 two 0 more 0 outsideStartEnd 0
fourIdentityErrorsAfterRoutingPair http200 0 http503 0' \
    "unrelated test payload" "${route}1" "$http 2000"

# An unpaired routing query at the end must not create another response.
check 'routing 3 http200 1 http503 0 afterRouting 1 0
twoRoutesBeforeResponse 1 trailingRoutes 1
starts 1 end43004 1 endOK 0 triples 1 gaps 0 other 0
identityErrorsPerTriple zero 1 one 0 two 0 more 0 outsideStartEnd 0
fourIdentityErrorsAfterRoutingPair http200 0 http503 0' \
    "$route" "$route" "$http 200" "$start" "$end" "$route"

# Include the first second, exclude the upper bound and late live records.
lo='2026-12-28 00:12:45'
hi='2026-12-28 00:15:45'
check 'routing 2 http200 1 http503 0 afterRouting 1 0
twoRoutesBeforeResponse 1 trailingRoutes 0
starts 1 end43004 1 endOK 0 triples 1 gaps 0 other 0
identityErrorsPerTriple zero 1 one 0 two 0 more 0 outsideStartEnd 0
fourIdentityErrorsAfterRoutingPair http200 0 http503 0' \
    "2026-12-28 00:12:44.999 $route" "$route" "$lo.000 $route" "$lo.002 $route" \
    "$lo.005 $http 200" "$lo.009 $start" "2026-12-28 00:15:44.999 $end" \
    "$hi.000 $route" "2026-12-28 00:19:01.000 $http 503"
# Count errors from the compact log metadata only, never from message text.
avp="$lo.008 E akd[42:abc] [com.apple.AppleVirtualPlatform:Identity] AVPIdentity: private"
check 'routing 0 http200 2 http503 1 afterRouting 0 0
twoRoutesBeforeResponse 0 trailingRoutes 0
starts 2 end43004 2 endOK 0 triples 2 gaps 0 other 0
identityErrorsPerTriple zero 0 one 1 two 1 more 0 outsideStartEnd 1
fourIdentityErrorsAfterRoutingPair http200 0 http503 0' \
    "$lo.000 $http 503" "$avp" "$lo.008 $http 200" "$lo.008 $start" \
    "$avp" "$avp" "${avp/ E / I }" "${avp/akd/adid}" "$lo.008 $end" \
    "$lo.008 $http 200" "$lo.008 $start" "$avp" "$lo.009 $end" "${avp/$lo/$hi}"
lo=''
hi=''
check 'routing 4 http200 1 http503 1 afterRouting 1 1
twoRoutesBeforeResponse 2 trailingRoutes 0
starts 1 end43004 1 endOK 0 triples 1 gaps 0 other 0
identityErrorsPerTriple zero 1 one 0 two 0 more 0 outsideStartEnd 8
fourIdentityErrorsAfterRoutingPair http200 1 http503 1' \
    "$route" "$route" "$avp" "$avp" "$avp" "$avp" "$http 503" \
    "$route" "$route" "$avp" "$avp" "$avp" "$avp" "$http 200" "$start" "$end"
echo "ADI log tests passed"

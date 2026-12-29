# A live log show may include records past --end. Enforce [lo, hi) on
# compact-format timestamps, rejecting headers and continuation lines.
lo != "" || hi != "" {
    stamp=substr($0,1,19)
    if (stamp !~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9] [0-9][0-9]:[0-9][0-9]:[0-9][0-9]$/ || stamp < lo || stamp >= hi) next
}
# Aggregate ordered observations only. Adjacent messages may be from different clients.
# No raw input, account identifiers, URLs or response contents are printed.
# phase 1 is an HTTP 200 response, phase 2 adds a successful Start.
$3=="E" && $4 ~ /^akd\[/ && $5=="[com.apple.AppleVirtualPlatform:Identity]" {
    if (phase==2) identity++
    else {
        outside++
        if (pending==2) afterPair++
    }
    next
}
/ADIGetIDMSRouting failed! Error: -45061([ .,]|$)/ {
    routes++
    pending++
    next
}
/Start provisioning response code: / {
    if (phase) gaps++
    phase=0
    if (pending==2) pairs++
    if (/Start provisioning response code: 200([ .,]|$)/) {
        if (pending==2 && afterPair==4) fourOK++
        ok++
        routed+=(pending!=0)
        phase=1
    } else if (/Start provisioning response code: 503([ .,]|$)/) {
        if (pending==2 && afterPair==4) fourBusy++
        busy++
        blocked+=(pending!=0)
    } else other++
    pending=afterPair=0
    next
}
/ADIProvisioningStart succeeded/ {
    identity=0
    starts++
    if (phase==1) phase=2
    else {
        gaps++
        phase=0
    }
    next
}
/ADIProvisioningEnd (failed|succeeded)/ {
    if (phase!=2) gaps++
    if (/ADIProvisioningEnd failed[.] Error: -43004([ .,]|$)/) {
        failures++
        if (phase==2) {
            triples++
            if (!identity) zero++
            else if (identity==1) one++
            else if (identity==2) two++
            else more++
        }
    } else if (/ADIProvisioningEnd succeeded/) success++
    else other++
    phase=0
}
END {
    if (phase) gaps++
    print "routing",routes+0,"http200",ok+0,"http503",busy+0,"afterRouting",routed+0,blocked+0
    print "twoRoutesBeforeResponse",pairs+0,"trailingRoutes",pending+0
    print "starts",starts+0,"end43004",failures+0,"endOK",success+0,"triples",triples+0,"gaps",gaps+0,"other",other+0
    print "identityErrorsPerTriple", "zero",zero+0,"one",one+0,"two",two+0,"more",more+0,"outsideStartEnd",outside+0
    print "fourIdentityErrorsAfterRoutingPair", "http200",fourOK+0,"http503",fourBusy+0
}

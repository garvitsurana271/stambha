//! The scan translation, with HCI byte sequences as the guest and a
//! controller send them: bluetoothd 26B123's first scan (the 26B123
//! bring-up fixture's commands), the controller's answers, and its legacy
//! and extended advertising reports.
use super::super::{Bridge, Cause, DEADLINE, Step};
use super::*;
use alloc::string::ToString;

const ADDRESS: [u8; 6] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x02];

/// Bytes written as hex pairs.
fn h(text: &str) -> Vec<u8> {
    text.split_whitespace()
        .map(|pair| u8::from_str_radix(pair, 16).expect("hex"))
        .collect()
}

fn events(steps: Vec<Step>) -> Vec<Vec<u8>> {
    steps
        .into_iter()
        .map(|step| match step {
            Step::Guest(event) => event,
            Step::Chip(command) => panic!("{:02x?} went to the chip", command.bytes()),
            Step::ChipAcl(data) => panic!("{data:02x?} went to the chip"),
        })
        .collect()
}

fn chip(steps: Vec<Step>) -> Vec<u8> {
    match &steps[..] {
        [Step::Chip(command)] => command.bytes().to_vec(),
        _ => panic!("one command for the chip: {steps:02x?}"),
    }
}

// bluetoothd's first scan: the main core's and the scan core's parameters,
// the start of the main core with the duplicate filter, the duplicate list
// wipe, the low-power core's statistics, and the stop of both cores.
const MAIN_CORE: &str = "37 fe 0c 00 00 01 02 01 00 e0 01 30 00 1e 00";
const SCAN_CORE: &str = "37 fe 0c 00 00 01 02 02 00 50 00 10 00 1e 00";
const START: &str = "29 fe 09 03 02 00 00 01 00 00 00 00";
const WIPE: &str = "2a fe 01 01";
const STATISTICS: &str = "3b fe 01 01";
const STOP: &str = "29 fe 09 00 02 00 00 03 00 00 00 00";
/// What the controller is sent: the main core's parameters (passive,
/// 300 ms interval, 30 ms window, public address, no accept list), the
/// start with the duplicate filter, and the stop.
const PARAMETERS: &str = "0b 20 07 00 e0 01 30 00 00 00";
const ENABLE: &str = "0c 20 02 01 01";
const DISABLE: &str = "0c 20 02 00 00";
/// The controller's answers, with its own two credits.
const PARAMETERS_SET: &str = "0e 04 02 0b 20 00";
const SCAN_SET: &str = "0e 04 02 0c 20 00";
/// An LE Advertising Report: ADV_IND from a random address, flags and the
/// name "Mice", -60 dBm.
const REPORT: &str = "3e 15 02 01 00 01 c1 c2 c3 c4 c5 c6 09 02 01 06 05 09 4d 69 63 65 c4";

/// A bridge whose guest started bluetoothd's first scan.
fn scanning() -> Bridge {
    let mut bridge = Bridge::new(ADDRESS);
    for core in [MAIN_CORE, SCAN_CORE] {
        assert_eq!(
            events(bridge.command(&h(core), 0)),
            [h("0e 04 01 37 fe 00")]
        );
    }
    assert_eq!(chip(bridge.command(&h(START), 0)), h(PARAMETERS));
    assert_eq!(chip(bridge.chip_event(&h(PARAMETERS_SET), 0)), h(ENABLE));
    assert_eq!(
        events(bridge.chip_event(&h(SCAN_SET), 0)),
        [h("0e 04 01 29 fe 00")]
    );
    bridge
}

/// The round trip of bluetoothd's first scan: the multi-core commands are
/// the shadow's, the controller runs the main core's scan with the standard
/// commands, the guest gets the module's answers, one credit each, and the
/// controller's report while the scan runs, none after the stop.
#[test]
fn bluetoothds_first_scan_runs_on_the_controller_and_its_report_reaches_the_guest() {
    let mut bridge = scanning();
    let counters = bridge.counters();
    assert_eq!(counters.forwarded, 2);
    assert_eq!(counters.le_scans, 1);
    let running = counters.le_scan.expect("the controller scans");
    assert_eq!(
        running,
        Running {
            parameters: Parameters {
                active: false,
                interval: 0x01e0,
                window: 0x0030,
            },
            duplicates_filtered: true,
        }
    );
    assert_eq!(
        (running.interval_us(), running.window_us()),
        (300_000, 30_000)
    );
    // The wipe and the statistics stay the shadow's.
    assert_eq!(
        events(bridge.command(&h(WIPE), 0)),
        [h("0e 04 01 2a fe 00")]
    );
    let statistics = events(bridge.command(&h(STATISTICS), 0));
    assert_eq!(statistics[0][..6], h("0e 2c 01 3b fe 00"));
    // The report reaches the guest as it is.
    assert_eq!(events(bridge.chip_event(&h(REPORT), 0)), [h(REPORT)]);
    // The stop.
    assert_eq!(chip(bridge.command(&h(STOP), 0)), h(DISABLE));
    assert_eq!(
        events(bridge.chip_event(&h(SCAN_SET), 0)),
        [h("0e 04 01 29 fe 00")]
    );
    // A report the controller sent before it took the stop.
    assert!(bridge.chip_event(&h(REPORT), 0).is_empty());
    // A second stop has nothing to stop.
    assert_eq!(
        events(bridge.command(&h(STOP), 0)),
        [h("0e 04 01 29 fe 00")]
    );
    let counters = bridge.counters();
    assert_eq!(counters.forwarded, 3);
    assert_eq!(counters.le_scan, None);
    assert_eq!(
        (counters.le_reports_forwarded, counters.le_reports_dropped),
        (1, 1)
    );
    assert_eq!(bridge.fallen(), None);
}

/// An LE Extended Advertising Report reaches the guest as one legacy LE
/// Advertising Report for each legacy PDU it carries; an extended PDU, an
/// anonymous advertiser and a malformed event have no legacy form and are
/// dropped and counted.
#[test]
fn extended_reports_of_legacy_pdus_reach_the_guest_as_legacy_reports() {
    let mut bridge = scanning();
    // ADV_IND (0x0013) from the same advertiser as REPORT: LE 1M, no SID,
    // no Tx power, -60 dBm, no periodic advertising, no direct address.
    let extended = h(
        "3e 23 0d 01 13 00 01 c1 c2 c3 c4 c5 c6 01 00 ff 7f c4 00 00 \
         00 00 00 00 00 00 00 09 02 01 06 05 09 4d 69 63 65",
    );
    assert_eq!(events(bridge.chip_event(&extended, 0)), [h(REPORT)]);
    // Two reports: the scan response to an ADV_IND (0x001B), a legacy SCAN_RSP
    // (4), and an extended connectable PDU (0x0001), which has no legacy form.
    let two = h("3e 3a 0d 02 \
         1b 00 00 d1 d2 d3 d4 d5 d6 01 00 ff 7f b0 00 00 00 00 00 00 00 00 00 03 02 0a 08 \
         01 00 01 e1 e2 e3 e4 e5 e6 01 02 03 7f a0 00 00 00 00 00 00 00 00 00 05 04 ff 4c 00 01");
    assert_eq!(
        events(bridge.chip_event(&two, 0)),
        [h("3e 0f 02 01 04 00 d1 d2 d3 d4 d5 d6 03 02 0a 08 b0")]
    );
    // An anonymous ADV_NONCONN_IND (address type 0xFF).
    let anonymous = h(
        "3e 1a 0d 01 10 00 ff 00 00 00 00 00 00 01 00 ff 7f a0 00 00 \
         00 00 00 00 00 00 00 00",
    );
    assert!(bridge.chip_event(&anonymous, 0).is_empty());
    // A report cut short.
    assert!(bridge.chip_event(&extended[..20], 0).is_empty());
    let counters = bridge.counters();
    assert_eq!(
        (counters.le_reports_forwarded, counters.le_reports_dropped),
        (2, 3)
    );
}

/// The conversion alone: each legacy PDU's event type, and the legacy
/// report's layout (subevent, one report, type, address type and address,
/// data, RSSI).
#[test]
fn each_legacy_pdu_has_its_legacy_event_type() {
    for (extended, legacy) in [
        (0x13, 0x00),
        (0x15, 0x01),
        (0x12, 0x02),
        (0x10, 0x03),
        (0x1b, 0x04),
        (0x1a, 0x04),
    ] {
        let mut event = h("3e 1a 0d 01");
        event.extend_from_slice(&[extended, 0, 0, 1, 2, 3, 4, 5, 6]);
        event.extend_from_slice(&h("01 00 ff 7f d8 00 00 00 00 00 00 00 00 00 00"));
        let reports = reports(&event).expect("reports");
        assert_eq!(
            reports.events,
            [h(&alloc::format!(
                "3e 0c 02 01 {legacy:02x} 00 01 02 03 04 05 06 00 d8"
            ))]
        );
        assert_eq!((reports.forwarded, reports.dropped), (1, 0));
    }
    // Other LE meta events are not reports.
    assert_eq!(reports(&h("3e 03 0c 00 00")), None);
    assert_eq!(reports(&h("0e 04 01 0c 20 00")), None);
}

/// The standard scan commands, which the module lists, run the same way:
/// an active scan without the duplicate filter, then a new start while it
/// runs, which stops the controller's scan before its parameters change.
#[test]
fn the_standard_scan_commands_run_on_the_controller_too() {
    let mut bridge = Bridge::new(ADDRESS);
    // Active, 60 ms every 100 ms, public address, no accept list.
    let parameters = h("0b 20 07 01 a0 00 60 00 00 00");
    assert_eq!(
        events(bridge.command(&parameters, 0)),
        [h("0e 04 01 0b 20 00")]
    );
    assert_eq!(chip(bridge.command(&h("0c 20 02 01 00"), 0)), parameters);
    assert_eq!(
        chip(bridge.chip_event(&h("0e 04 01 0b 20 00"), 0)),
        h("0c 20 02 01 00")
    );
    assert_eq!(
        events(bridge.chip_event(&h(SCAN_SET), 0)),
        [h("0e 04 01 0c 20 00")]
    );
    // Started again, with the duplicate filter: stop, parameters, start.
    assert_eq!(chip(bridge.command(&h("0c 20 02 01 01"), 0)), h(DISABLE));
    assert_eq!(chip(bridge.chip_event(&h(SCAN_SET), 0)), parameters);
    assert_eq!(chip(bridge.chip_event(&h(PARAMETERS_SET), 0)), h(ENABLE));
    assert_eq!(
        events(bridge.chip_event(&h(SCAN_SET), 0)),
        [h("0e 04 01 0c 20 00")]
    );
    let counters = bridge.counters();
    assert_eq!(counters.le_scans, 2, "each start of the controller's scan");
    assert!(counters.le_scan.is_some_and(|r| r.duplicates_filtered));
    assert_eq!(chip(bridge.command(&h("0c 20 02 00 00"), 0)), h(DISABLE));
    events(bridge.chip_event(&h(SCAN_SET), 0));
    assert_eq!(bridge.counters().le_scan, None);
}

/// A scan step the controller refuses falls back, the guest getting the
/// module's answer; a stop answered Command Disallowed, which a controller
/// that was not scanning gives, does not.
#[test]
fn a_refused_scan_step_falls_back_with_the_modules_answer() {
    let mut bridge = Bridge::new(ADDRESS);
    events(bridge.command(&h(MAIN_CORE), 0));
    chip(bridge.command(&h(START), 0));
    let answer = events(bridge.chip_event(&h("0e 04 01 0b 20 12"), 0));
    assert_eq!(answer, [h("0e 04 01 29 fe 00")]);
    let fallback = bridge.fallen().expect("fell back");
    assert_eq!(fallback.opcode, Some(0xfe29));
    assert_eq!(
        fallback.cause,
        Cause::ScanRefused {
            step: 0x200b,
            status: 0x12
        }
    );
    assert_eq!(
        fallback.to_string(),
        "0xfe29 the host controller answered the LE scan step 0x200b with status 0x12"
    );
    // Nothing reaches the guest from the controller now.
    assert!(bridge.chip_event(&h(REPORT), 0).is_empty());
    // A stop answered Command Disallowed: the controller was not scanning.
    let mut bridge = scanning();
    chip(bridge.command(&h(STOP), 0));
    let answer = events(bridge.chip_event(&h("0e 04 01 0c 20 0c"), 0));
    assert_eq!(answer, [h("0e 04 01 29 fe 00")]);
    assert_eq!((bridge.fallen(), bridge.counters().le_scan), (None, None));
    // A start's enable answered Command Disallowed falls back.
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&h(START), 0));
    chip(bridge.chip_event(&h(PARAMETERS_SET), 0));
    events(bridge.chip_event(&h("0e 04 01 0c 20 0c"), 0));
    assert!(bridge.fallen().is_some());
    // A step answered with a Command Status, or with return parameters.
    for answer in ["0f 04 00 01 0b 20", "0e 05 01 0b 20 00 00"] {
        let mut bridge = Bridge::new(ADDRESS);
        chip(bridge.command(&h(START), 0));
        assert_eq!(
            events(bridge.chip_event(&h(answer), 0)),
            [h("0e 04 01 29 fe 00")]
        );
        assert_eq!(bridge.fallen().map(|f| f.cause), Some(Cause::Malformed));
    }
    // A step left unanswered: at its own deadline the guest gets the
    // module's answer and the controller stays lent; the controller's late
    // answer is dropped, and the next change stops the unknown scan first.
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&h(START), 0));
    chip(bridge.chip_event(&h(PARAMETERS_SET), 10));
    assert!(events(bridge.advance(10 + DEADLINE - 1)).is_empty());
    let answer = events(bridge.advance(10 + DEADLINE));
    assert_eq!(answer, [h("0e 04 01 29 fe 00")]);
    assert_eq!(bridge.fallen(), None);
    assert!(
        bridge
            .chip_event(&h("0e 04 01 0c 20 00"), 20 + DEADLINE)
            .is_empty()
    );
    let stop = chip(bridge.command(&h(STOP), 30 + DEADLINE));
    assert_eq!(stop, h("0c 20 02 00 00"));
    assert_eq!(bridge.fallen(), None);
}

/// A controller that answers no scan step at all is taken for gone: the
/// third unanswered step in a row falls back, the guest getting the
/// module's answer as before.
#[test]
fn the_third_unanswered_scan_step_in_a_row_falls_back() {
    let mut bridge = Bridge::new(ADDRESS);
    let mut now = 0;
    chip(bridge.command(&h(START), now));
    chip(bridge.chip_event(&h(PARAMETERS_SET), now));
    for (n, command) in [START, STOP, START].into_iter().enumerate() {
        if n > 0 {
            chip(bridge.command(&h(command), now));
        }
        now += DEADLINE;
        assert_eq!(events(bridge.advance(now)), [h("0e 04 01 29 fe 00")], "{n}");
        let fell = bridge.fallen().map(|f| f.cause);
        assert_eq!(fell, (n == 2).then_some(Cause::Timeout), "{n}");
    }
}

/// A scan change cut short by the guest's reconfiguration leaves the
/// controller's scan unknown, so the next start stops it first; its reports
/// stay out until the guest's next HCI Reset, after which the controller
/// scans no more and the guest's scan parameters are the defaults again.
#[test]
fn a_scan_change_cut_short_stops_the_controller_first_next_time() {
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&h(START), 0));
    bridge.resync();
    assert!(bridge.chip_event(&h(REPORT), 0).is_empty());
    assert_eq!(bridge.counters().le_reports_dropped, 1);
    assert_eq!(chip(bridge.command(&h(START), 0)), h(DISABLE));
    // After the guest's HCI Reset the controller scans nothing.
    let mut bridge = scanning();
    bridge.resync();
    chip(bridge.command(&h("03 0c 00"), 0));
    events(bridge.chip_event(&h("0e 04 01 03 0c 00"), 0));
    assert_eq!(bridge.counters().le_scan, None);
    assert_eq!(
        chip(bridge.command(&h(START), 0)),
        h("0b 20 07 00 10 00 10 00 00 00")
    );
}

/// An LE connection is the controller's (milestone 3): the command goes to
/// it whatever the shadow makes of it, the controller's answer and its LE
/// Connection Complete reach the guest, and the shadow, which initiated
/// too, initiates no more. On the model alone, the default without a host
/// controller, the same command initiates until cancelled, as it always
/// did.
#[test]
fn an_le_connection_goes_to_the_controller() {
    // Scan 60 ms every 30 ms, any advertiser at a public address, own
    // public address, 30-50 ms connection interval, 5 s timeout.
    let create =
        h("0d 20 19 60 00 30 00 00 00 c1 c2 c3 c4 c5 c6 00 18 00 28 00 00 00 f4 01 00 00 00 00");
    let mut bridge = Bridge::new(ADDRESS);
    assert_eq!(chip(bridge.command(&create, 0)), create);
    assert_eq!(
        events(bridge.chip_event(&h("0f 04 00 02 0d 20"), 0)),
        [h("0f 04 00 01 0d 20")]
    );
    let complete = h("3e 13 01 00 40 00 00 00 c1 c2 c3 c4 c5 c6 18 00 00 00 f4 01 00");
    assert_eq!(
        events(bridge.chip_event(&complete, 0)),
        core::slice::from_ref(&complete)
    );
    assert!(
        !bridge.shadow.air().initiating,
        "the shadow initiates no more"
    );
    assert_eq!(bridge.counters().connections, 1);
    // Parameters the shadow refuses still go: the controller decides.
    let mut bad = create.clone();
    bad[5] = 0x70;
    assert_eq!(chip(bridge.command(&bad, 0)), bad);
    assert_eq!(
        events(bridge.chip_event(&h("0f 04 12 01 0d 20"), 0)),
        [h("0f 04 12 01 0d 20")]
    );
    assert_eq!(bridge.fallen(), None);
    // The model alone.
    let mut model = super::super::super::model::Model::new(ADDRESS);
    assert_eq!(model.command(&create, 0), [h("0f 04 00 01 0d 20")]);
    assert!(model.air().initiating);
}

/// A start runs the parameters of the lowest core it names that has them:
/// the main core when it names both, the scan core when it names that
/// alone, and the defaults when no core has any.
#[test]
fn a_start_runs_the_lowest_named_core_that_has_parameters() {
    for (cores, sent) in [
        (0x03, PARAMETERS),
        (0x02, "0b 20 07 00 50 00 10 00 00 00"),
        (0x0c, PARAMETERS),
    ] {
        let mut bridge = Bridge::new(ADDRESS);
        for core in [MAIN_CORE, SCAN_CORE] {
            events(bridge.command(&h(core), 0));
        }
        let mut start = h(START);
        start[7] = cores;
        assert_eq!(
            chip(bridge.command(&start, 0)),
            h(sent),
            "cores {cores:#04x}"
        );
    }
    let mut bridge = Bridge::new(ADDRESS);
    assert_eq!(
        chip(bridge.command(&h(START), 0)),
        h("0b 20 07 00 10 00 10 00 00 00")
    );
}

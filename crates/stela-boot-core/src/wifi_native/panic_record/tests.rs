use super::*;
use alloc::{string::ToString, vec::Vec};

/// Test 6's boot 40 panic log, as XNU printed it (2026-12-06, ASUS TUF A16):
/// `AppleOLYHAL`'s second start read its NULL PCIe port interface.
const TEST6_PANIC: &str = "\
panic(cpu 7 caller 0xfffffe003acdbef4): Kernel data abort. at pc 0xfffffe00382e124c, lr 0xfffffe00382e123c (saved state: 0xfffffe6fdc12f5d0)
Panicked task 0xfffffe25c3fbb930: 0 pages, 246 threads: pid 0: kernel_task
Panicked thread: 0xfffffe26c629c480, backtrace: 0xfffffe6fdc12eb80, tid: 208
\t\t  lr: 0xfffffe003a3984e0  fp: 0xfffffe6fdc12ec20
      Kernel Extensions in backtrace:
         com.apple.driver.AppleOLYHAL(1.0)[FCC01CEB-BA92-3AE7-B890-160DE0B3F2D4]@0xfffffe00382d2380->0xfffffe00382f1a23
            dependency: com.apple.driver.AppleARMPlatform(1.0.2)[B28ED726-70B4-3BF1-A2A3-D4905555806A]@0xfffffe00373de4c0->0xfffffe00374379c7
            dependency: com.apple.driver.AppleEmbeddedPCIE(1)[A849E969-2E00-3381-9C49-63BB3C5048E0]@0xfffffe0037bba5b0->0xfffffe0037befaeb
            dependency: com.apple.iokit.IOPCIFamily(2.9)[3BF5B944-57BD-3D2E-9DF4-11C77E23EF57]@0xfffffe003965b610->0xfffffe003969fefb
";

fn panicked(driver: Driver) -> Record {
    Record {
        driver,
        kept: false,
    }
}

fn kept(driver: Driver) -> Record {
    Record { driver, kept: true }
}

/// One boot's log: its marker line, then `lines`, each stamped.
fn boot(number: u32, lines: &[&str]) -> String {
    let mut text = format!("=== STAMBHA BOOT {number} === version=0.6.2\n");
    for (at, line) in lines.iter().enumerate() {
        text.push_str(&format!("[{:>8}.000] {}\n", at + 30, line.trim_end()));
    }
    text
}

const OLYHAL_STARTED: &str = "GUEST| AppleOLYHAL::start: entry with provider 0xed254b8f5ecece64";

#[test]
fn test_6s_panic_names_appleolyhal_and_no_dependency_counts() {
    let named: Vec<Driver> = TEST6_PANIC.lines().filter_map(panic_driver).collect();
    assert_eq!(named, [Driver::OlyHal]);
    // The family's kexts, and kexts of other paths.
    for (line, driver) in [
        (
            "  com.apple.driver.AppleBCMWLANCore(1.0)[0000]@0x1->0x2",
            Some(Driver::BcmWlan),
        ),
        (
            "com.apple.driver.AppleBCMWLANBusInterfacePCIe(1)[0000]@0x1->0x2",
            Some(Driver::BcmWlan),
        ),
        (
            "\tcom.apple.driver.AppleMultiFunctionManager(1)[0000]@0x1->0x2",
            Some(Driver::MultiFunctionManager),
        ),
        (
            "com.apple.driver.AppleEmbeddedPCIE(1)[0000]@0x1->0x2",
            Some(Driver::EmbeddedPcie),
        ),
        (
            "com.apple.driver.AppleT8112PCIe(1)[0000]@0x1->0x2",
            Some(Driver::T8112Pcie),
        ),
        // Thunderbolt's PCIe, another driver of the same prefix.
        ("com.apple.driver.AppleT8112PCIeC(1)[0000]@0x1->0x2", None),
        (
            "com.apple.driver.AppleARMPlatform(1.0.2)[0000]@0x1->0x2",
            None,
        ),
        // A line that names the class without the kext's shape.
        ("AppleOLYHAL::probe: score = 1000", None),
        ("com.apple.driver.AppleOLYHAL", None),
    ] {
        assert_eq!(panic_driver(line), driver, "{line}");
    }
}

#[test]
fn a_record_round_trips_through_its_line() {
    for driver in Driver::ALL {
        for record in [panicked(driver), kept(driver)] {
            let line = record.line();
            assert!(line.ends_with('\n'));
            assert_eq!(Record::parse(line.trim_end()), Some(Some(record)), "{line}");
            let stamped = format!("[   62.535] {}", line.trim_end());
            assert_eq!(Record::parse(&stamped), Some(Some(record)));
        }
    }
    assert_eq!(
        panicked(Driver::OlyHal).line(),
        "WIFI NATIVE RECORD panicked driver=AppleOLYHAL build=0.6.5\n"
    );
    assert_eq!(
        kept(Driver::BcmWlan).line(),
        "WIFI NATIVE RECORD kept-off driver=AppleBCMWLAN build=0.6.5\n"
    );
}

#[test]
fn a_quoted_malformed_or_foreign_record_is_no_record_of_this_build() {
    let line = panicked(Driver::OlyHal).line();
    let line = line.trim_end();
    assert_eq!(Record::parse(&format!("PREVIOUS BOOT {line}")), None);
    assert_eq!(Record::parse(&format!("GUEST| {line}")), None);
    for broken in [
        "WIFI NATIVE RECORD crashed driver=AppleOLYHAL build=0.6.5",
        "WIFI NATIVE RECORD panicked driver=AppleSomething build=0.6.5",
        "WIFI NATIVE RECORD panicked driver=AppleOLYHAL",
        "WIFI NATIVE RECORD panicked",
    ] {
        assert_eq!(Record::parse(broken), None, "{broken}");
    }
    assert_eq!(
        Record::parse("WIFI NATIVE RECORD panicked driver=AppleOLYHAL build=test6"),
        Some(None),
        "another build's"
    );
}

/// The safety net's whole course: a panicking native boot turns the next
/// boot's native Wi-Fi off, the boots after it stay off, and a native boot
/// whose drivers start without a panic turns it back on.
#[test]
fn one_panic_turns_native_wifi_off_until_a_native_boot_starts_its_drivers() {
    let record = panicked(Driver::OlyHal).line();
    // Boot 40: native Wi-Fi on, AppleOLYHAL started, then panicked.
    let mut log = boot(
        40,
        &[
            "WIFI NATIVE on by default: the guest network's host adapter is Wi-Fi",
            OLYHAL_STARTED,
            "GUEST| panic(cpu 7 caller 0xfffffe003acdbef4): Kernel data abort.",
            &record,
        ],
    );
    assert_eq!(earlier(log.as_bytes()), Some(panicked(Driver::OlyHal)));
    // Boot 41 keeps it off and says so in its own record.
    let carried = kept(Driver::OlyHal).line();
    log.push_str(&boot(41, &["WIFI NATIVE off: ...", &carried]));
    assert_eq!(earlier(log.as_bytes()), Some(kept(Driver::OlyHal)));
    // Boot 42 stops at the startup menu, and boot 43's guest network is
    // wired: neither tells, and the record stands.
    log.push_str(&boot(42, &["STEP Reading Stambha's settings"]));
    log.push_str(&boot(43, &["HOST NET wired adapter"]));
    assert_eq!(earlier(log.as_bytes()), Some(kept(Driver::OlyHal)));
    // Boot 44, --wifi-native: the drivers start, no panic. It ends it.
    log.push_str(&boot(
        44,
        &["WIFI NATIVE on: --wifi-native", OLYHAL_STARTED],
    ));
    assert_eq!(earlier(log.as_bytes()), None);
    // Boot 45 panics in the BCM WLAN driver much later: a record again.
    log.push_str(&boot(
        45,
        &[OLYHAL_STARTED, &panicked(Driver::BcmWlan).line()],
    ));
    assert_eq!(earlier(log.as_bytes()), Some(panicked(Driver::BcmWlan)));
}

#[test]
fn another_builds_record_is_passed_over_and_an_empty_log_gives_none() {
    assert_eq!(earlier(b""), None);
    assert_eq!(earlier(TEST6_PANIC.as_bytes()), None, "panic lines alone");
    let older = panicked(Driver::OlyHal)
        .line()
        .replace(&format!("build={BUILD}"), "build=test6");
    let mut log = boot(40, &[OLYHAL_STARTED, &older]);
    assert_eq!(earlier(log.as_bytes()), None);
    // A later boot that tells nothing leaves the older record's answer.
    log.push_str(&boot(41, &["STEP Reading Stambha's settings"]));
    assert_eq!(earlier(log.as_bytes()), None);
}

#[test]
fn the_told_cause_names_the_kext() {
    assert_eq!(
        panicked(Driver::OlyHal).told(),
        "macOS panicked in com.apple.driver.AppleOLYHAL with native Wi-Fi on"
    );
    assert_eq!(
        Driver::OlyHal.id().to_string(),
        "com.apple.driver.AppleOLYHAL"
    );
}

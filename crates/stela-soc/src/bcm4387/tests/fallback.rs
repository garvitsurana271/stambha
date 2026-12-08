//! When macOS's Wi-Fi driver cannot use the chip: each failure class falls
//! back to the USB Ethernet bridge once, says why, and leaves the guest's
//! Wi-Fi unjoined; what the model can answer never does.
use super::guest::{started, view};
use super::*;
use crate::bcm4387::host::{
    BRING_UP_MS, DRIVER_START_MS, FIRMWARE_START_MS, MAX_RESETS, Progress, REFUSED_MS, RETURN_MS,
    STALL_MS, STEADY_MS, Watch,
};

fn progress(touched: bool, booted: bool, up: bool, stalled: bool) -> Progress {
    Progress {
        touched,
        booted,
        up,
        stalled,
        resets: 0,
        crashes: 0,
    }
}

/// macOS's kernel panics at its Wi-Fi driver's fourth crash (boot 48), so
/// after the second the chip falls back, lists no networks, and answers a
/// driver that starts again as boot 45's, whose setup failed without a
/// crash; a quiet minute between the crashes changes nothing.
#[test]
fn the_second_crash_of_the_driver_ends_the_crashes() {
    let mut host = started();
    let networks = guest::around();
    let mut now = view(0, &networks, 1);
    now.driver_crashes = 1;
    let _ = host.serve(&now);
    assert_eq!(host.ioctl(262, b"txcapver\0", 64).1.len(), 64);
    assert!(host.chip.active());
    now.now_ms = 10 * STEADY_MS;
    now.driver_crashes = 2;
    let _ = host.serve(&now);
    assert_eq!(
        host.chip.fallback(),
        Some("macOS's Wi-Fi driver crashed 2 times")
    );
    host.escan(9);
    let _ = host.serve(&now);
    let events = host.events();
    assert_eq!(events.len(), 1, "no networks");
    assert_eq!((events[0].kind, events[0].status), (69, 0));
    // The driver starts the chip again.
    host.chip.reset();
    host.chip.boot();
    assert!(host.chip.dongle.as_ref().unwrap().refuse_setup);
}

/// The answer itself: 14 bytes, of which the driver takes 5 for the value
/// and wants 10; every other get is whole.
#[test]
fn a_refused_setup_gets_a_short_txcapver() {
    let mut host = started();
    host.chip.dongle.as_mut().unwrap().refuse_setup = true;
    let (status, answer) = host.ioctl(262, b"txcapver\0", 64);
    assert_eq!((status, answer.len() - b"txcapver\0".len()), (0, 5));
    assert_eq!(host.ioctl(262, b"clmver\0", 128).1.len(), 128);
}

/// The deadlines: no driver once macOS's network runs, a bring-up that
/// never ends, a driver that stopped taking messages, and reset loops;
/// none while macOS has not started its network, or the driver works.
#[test]
fn each_deadline_falls_back_once_it_passes() {
    let mut watch = Watch::default();
    let idle = progress(false, false, false, false);
    assert_eq!(watch.check(0, false, idle), None);
    assert_eq!(watch.check(10 * DRIVER_START_MS, false, idle), None);
    assert_eq!(watch.check(1_000, true, idle), None);
    let reason = watch.check(1_000 + DRIVER_START_MS, true, idle).unwrap();
    assert!(reason.contains("never touched the chip"), "{reason}");

    let mut watch = Watch::default();
    let touched = progress(true, false, false, false);
    assert_eq!(watch.check(5, false, touched), None);
    let reason = watch.check(5 + BRING_UP_MS, false, touched).unwrap();
    assert!(reason.contains("the firmware never started"), "{reason}");
    // Once macOS's network runs, it waits less for a firmware to start.
    let mut watch = Watch::default();
    assert_eq!(watch.check(5, false, touched), None);
    assert_eq!(watch.check(50_000, true, touched), None);
    let late = 50_000 + FIRMWARE_START_MS;
    assert_eq!(watch.check(late - 1, true, touched), None);
    let reason = watch.check(late, true, touched).unwrap();
    assert!(reason.contains("started no firmware"), "{reason}");
    let mut watch = Watch::default();
    assert_eq!(
        watch.check(5, true, progress(true, true, false, false)),
        None
    );
    let reason = watch
        .check(5 + BRING_UP_MS, true, progress(true, true, false, false))
        .unwrap();
    assert!(reason.contains("after the firmware started"), "{reason}");

    let mut watch = Watch::default();
    let up = progress(true, true, true, false);
    let stalled = progress(true, true, true, true);
    assert_eq!(watch.check(0, true, up), None);
    assert_eq!(watch.check(10 * BRING_UP_MS, true, up), None, "up in time");
    assert_eq!(watch.check(1_000_000, true, stalled), None);
    assert_eq!(watch.check(1_000_000 + STALL_MS - 1, true, stalled), None);
    // Taken again before the deadline: the count starts over.
    assert_eq!(watch.check(1_000_000 + STALL_MS - 1, true, up), None);
    assert_eq!(watch.check(1_000_000 + STALL_MS, true, stalled), None);
    let reason = watch
        .check(1_000_000 + 2 * STALL_MS, true, stalled)
        .unwrap();
    assert!(
        reason.contains("taken none of the chip's messages"),
        "{reason}"
    );

    let mut watch = Watch::default();
    let looping = Progress {
        resets: MAX_RESETS + 1,
        ..up
    };
    assert!(
        watch
            .check(0, true, looping)
            .unwrap()
            .contains("reset the chip")
    );
}

/// A message the model cannot answer falls back at once: the log says so,
/// the guest's Wi-Fi is left unjoined, and its joins are refused from then.
#[test]
fn an_unanswerable_message_falls_back_and_unjoins_the_guest() {
    let mut host = started();
    let networks = guest::around();
    let home = networks[0].clone();
    let mut up = view(0, &networks, 1);
    up.carrier = true;
    up.association = Some(&home);
    let _ = host.serve(&up);
    host.join(b"Home");
    let _ = host.serve(&up);
    let joined = stela_drivers::net::Join::Joined {
        ssid: b"Home".to_vec(),
    };
    up.join = Some(&joined);
    let _ = host.serve(&up);
    up.join = None;
    assert!(host.chip.linked());
    let _ = host.events();
    // A message type the model has no answer for.
    let mut odd = vec![0u8; 40];
    odd[0] = 0x30;
    host.control(&odd);
    host.doorbell();
    assert!(!host.chip.active());
    assert!(!host.chip.linked());
    let log = host.chip.take_trace().concat();
    assert!(
        log.contains("WIFI NATIVE fallback: macOS's Wi-Fi driver sent message 0x30"),
        "{log}"
    );
    let kinds: Vec<u32> = host.events().iter().map(|event| event.kind).collect();
    assert_eq!(kinds, [6, 16], "deauthenticated, link down");
    host.join(b"Home");
    assert!(host.serve(&up).is_empty(), "nothing asked of the station");
    let set_ssid = host
        .events()
        .into_iter()
        .find(|event| event.kind == 0)
        .unwrap();
    assert_eq!(set_ssid.status, 1);
    // A second failure keeps the first reason.
    host.chip.fail(String::from("later"));
    assert_eq!(
        host.chip.fallback(),
        Some("macOS's Wi-Fi driver sent message 0x30, which the chip model cannot answer")
    );
}

/// Apple's debug rings: a submission ring and a completion ring created
/// through the control ring are acknowledged, the submission ring's items
/// taken and dropped, the info buffers posted kept; nothing falls back.
#[test]
fn ring_creation_and_info_buffers_are_answered_without_a_fallback() {
    let mut host = started();
    const DEBUG: u64 = HOST + 0x7_0000;
    for (kind, id) in [(0x1b_u8, 40u16), (0x1c, 41)] {
        let mut create = vec![0u8; 40];
        create[0] = kind;
        create[4..8].copy_from_slice(&(0x500 + u32::from(id)).to_le_bytes());
        create[8..10].copy_from_slice(&id.to_le_bytes());
        create[16..24].copy_from_slice(&DEBUG.to_le_bytes());
        create[24..26].copy_from_slice(&8u16.to_le_bytes());
        create[26..28].copy_from_slice(&32u16.to_le_bytes());
        host.control(&create);
    }
    let mut info = vec![0u8; 40];
    info[0] = 0x19;
    host.control(&info);
    host.doorbell();
    let done: Vec<(u8, u16, u16)> = host
        .completions(0)
        .iter()
        .filter(|item| item[0] == 0x1d || item[0] == 0x1e)
        .map(|item| {
            (
                item[0],
                u16::from_le_bytes([item[8], item[9]]),
                u16::from_le_bytes([item[10], item[11]]),
            )
        })
        .collect();
    assert_eq!(done, [(0x1d, 0, 40), (0x1e, 0, 41)]);
    // The debug submission ring's items are taken: its read index moves.
    let mut junk = vec![0u8; 32];
    junk[0] = 0x77;
    host.put(DEBUG, &junk);
    host.put(H2D_W + 4 * 40, &1u32.to_le_bytes());
    host.doorbell();
    assert_eq!(host.host32(H2D_R + 4 * 40), 1);
    assert!(host.chip.active(), "{:?}", host.chip.fallback());
}

/// Each reset counts and starts the bring-up's deadline again; past
/// [`MAX_RESETS`] the chip falls back, and the fallback outlives resets.
#[test]
fn reset_loops_fall_back_and_the_fallback_outlives_a_reset() {
    let mut host = started();
    for _ in 0..=MAX_RESETS {
        host.chip.reset();
    }
    let _ = host.serve(&view(0, &[], 0));
    assert!(!host.chip.active());
    host.chip.reset();
    assert!(!host.chip.active());
    assert!(
        host.chip
            .fallback()
            .unwrap()
            .contains("reset the chip 4 times")
    );
}

/// Resets count until the interface has stayed up: a driver that comes up
/// and resets the chip again soon after falls back, one whose interface
/// stayed up starts the count over, however long macOS runs.
#[test]
fn resets_count_until_the_interface_stays_up() {
    let mut host = started();
    host.chip.up_seen = true;
    host.chip.resets = MAX_RESETS;
    let _ = host.serve(&view(0, &[], 0));
    let _ = host.serve(&view(STEADY_MS - 1, &[], 0));
    assert_eq!(host.chip.resets, MAX_RESETS);
    let _ = host.serve(&view(STEADY_MS, &[], 0));
    assert_eq!(host.chip.resets, 0);
    host.chip.reset();
    assert_eq!(host.chip.resets, 1);
    assert_eq!(host.chip.fallback(), None);

    let mut host = started();
    host.chip.resets = MAX_RESETS;
    let _ = host.serve(&view(0, &[], 0));
    let _ = host.serve(&view(STEADY_MS - 1, &[], 0));
    host.chip.reset();
    let _ = host.serve(&view(STEADY_MS, &[], 0));
    assert!(!host.chip.active());
}

/// Memory the model cannot reach through the DART is its own refusal: one
/// that passes (boot 47's, right after a reset) costs nothing, one that
/// lasts makes the chip fall back, and the machine's service goes on.
#[test]
fn a_refused_dma_falls_back_and_the_service_goes_on() {
    struct Refusing;
    impl HostMemory for Refusing {
        fn read(&mut self, iova: u64, _: &mut [u8]) -> Result<(), Refusal> {
            Err(refuse!("unmapped {iova:#x}", iova))
        }
        fn write(&mut self, iova: u64, _: &[u8]) -> Result<(), Refusal> {
            Err(refuse!("unmapped {iova:#x}", iova))
        }
    }
    let mut host = started();
    host.w0(0x2a20, 0);
    assert!(host.chip.service(&mut Refusing).is_ok());
    assert!(host.chip.active());
    let _ = host.serve(&view(0, &[], 0));
    let _ = host.serve(&view(2 * REFUSED_MS, &[], 0));
    assert!(host.chip.active(), "it passed");
    host.w0(0x2a20, 0);
    for now_ms in [2 * REFUSED_MS, 3 * REFUSED_MS] {
        assert!(host.chip.pending(), "tried again");
        assert!(host.chip.service(&mut Refusing).is_ok());
        let _ = host.chip.serve(&view(now_ms, &[], 0));
    }
    assert!(!host.chip.active());
    assert!(host.chip.fallback().unwrap().contains("refused"));
}

/// The guest's network is its USB Ethernet's until it joined: while it
/// scans, while a join runs, and when one fails.
#[test]
fn the_usb_cable_has_the_network_until_macos_joined() {
    let mut host = started();
    let networks = guest::around();
    let _ = host.serve(&view(0, &networks, 1));
    host.escan(1);
    let _ = host.serve(&view(1_000, &networks, 1));
    assert!(host.chip.active() && !host.chip.carrying());
    let _ = host.events();
    host.key(4, 0x80, Some(b"wrong horse"));
    host.join(b"Home");
    let _ = host.serve(&view(2_000, &networks, 1));
    assert!(!host.chip.carrying(), "joining");
    let failed = stela_drivers::net::Join::WrongPassword {
        ssid: b"Home".to_vec(),
    };
    let mut turn = view(3_000, &networks, 1);
    turn.join = Some(&failed);
    let _ = host.serve(&turn);
    assert!(!host.chip.carrying(), "failed");
}

/// Joined, the network is the chip's. A macOS that leaves and joins again
/// soon, or whose next join still runs, keeps it there, through a chip
/// reset too; one that stays off gets its cable, and so does one whose chip
/// falls back, at once.
#[test]
fn the_usb_cable_has_the_network_again_once_macos_stayed_off() {
    let networks = guest::around();
    let leave = |host: &mut Host, now: u64| {
        assert_eq!(host.ioctl(52, &[0; 12], 12).0, 0);
        let mut turn = view(now, &networks, 1);
        turn.carrier = true;
        turn.association = Some(&networks[0]);
        let _ = host.serve(&turn);
    };
    let mut host = guest::joined_home();
    assert!(host.chip.carrying());
    leave(&mut host, 1_000);
    host.key(4, 0x80, Some(b"correct horse"));
    host.join(b"Cafe");
    let _ = host.serve(&view(2_000, &networks, 1));
    let _ = host.serve(&view(1_000 + RETURN_MS, &networks, 1));
    assert!(host.chip.carrying(), "the next join runs");
    let failed = stela_drivers::net::Join::NotInRange {
        ssid: b"Cafe".to_vec(),
    };
    let mut turn = view(2_000 + RETURN_MS, &networks, 1);
    turn.join = Some(&failed);
    let _ = host.serve(&turn);
    assert!(!host.chip.carrying(), "it failed");

    let mut host = guest::joined_home();
    leave(&mut host, 1_000);
    host.chip.reset();
    let _ = host.serve(&view(999 + RETURN_MS, &networks, 1));
    assert!(host.chip.carrying());
    let _ = host.serve(&view(1_000 + RETURN_MS, &networks, 1));
    assert!(!host.chip.carrying());
    assert_eq!(host.chip.fallback(), None);

    let mut host = guest::joined_home();
    host.chip.fail(String::from("a test"));
    assert!(!host.chip.carrying());
}

/// A chip reset long after macOS's network came up starts the wait for a
/// driver again.
#[test]
fn a_late_reset_gives_the_driver_its_time_again() {
    let mut watch = Watch::default();
    let up = progress(true, true, true, false);
    let idle = progress(false, false, false, false);
    assert_eq!(watch.check(0, true, up), None);
    let late = 3 * DRIVER_START_MS;
    assert_eq!(watch.check(late, true, up), None);
    watch.rearm();
    assert_eq!(watch.check(late + 1, true, idle), None);
    assert!(
        watch
            .check(late + 1 + DRIVER_START_MS, true, idle)
            .is_some()
    );
}

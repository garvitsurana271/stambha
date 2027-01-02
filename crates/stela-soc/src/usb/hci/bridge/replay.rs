//! The replay harness: the guest's function (`Hci::bridged`), the owner's
//! [`Link`] and the scripted controller ([`Chip`]), driven turn by turn as
//! the engine's service turns and the guest's xHCI drive them, with
//! bluetoothd 26B123's recorded start-up and the procedures System Settings
//! runs to list nearby devices.
use super::{
    Cause,
    chip::{self, Advertiser, Chip, Responder},
    link::{Link, Packet},
    policy,
};
use crate::{
    counter::FREQUENCY_HZ,
    usb::{
        BusPeer, Function, Reply, Token,
        control::{
            SET_ADDRESS, SET_CONFIGURATION,
            tests::{setup, transfer},
        },
        hci::{
            EVENTS, Hci,
            capture::{self, Direction, Kind},
            model::Model,
        },
    },
};
use alloc::{string::ToString, vec, vec::Vec};

mod pairing;

const ADDRESS: [u8; 6] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x02];
/// A service turn every millisecond.
const TURN: u64 = FREQUENCY_HZ / 1000;
const BRING_UP: &str = include_str!("fixtures/26B123-bring-up.hci");
/// The general inquiry access code, for 2.56 s.
const INQUIRY: [u8; 8] = [0x01, 0x04, 5, 0x33, 0x8b, 0x9e, 2, 0];
/// bluetoothd's first LE scan, as the start-up fixture has it: the main
/// core's parameters (passive, 300 ms every 30 ms), and the start of the
/// main core with the duplicate filter; then the stop of both cores.
const MAIN_CORE: [u8; 15] = [
    0x37, 0xfe, 12, 0, 0, 1, 2, 1, 0, 0xe0, 0x01, 0x30, 0x00, 0x1e, 0x00,
];
const SCAN_START: [u8; 12] = [0x29, 0xfe, 9, 3, 2, 0, 0, 1, 0, 0, 0, 0];
const SCAN_STOP: [u8; 12] = [0x29, 0xfe, 9, 0, 2, 0, 0, 3, 0, 0, 0, 0];

/// The commands the guest sent in a capture.
fn commands(text: &str) -> Vec<Vec<u8>> {
    capture::read(text)
        .expect("a capture")
        .into_iter()
        .filter(|p| p.direction == Direction::FromGuest && p.kind == Kind::Command)
        .map(|p| p.bytes)
        .collect()
}

fn opcode(packet: &[u8]) -> u16 {
    u16::from_le_bytes([packet[0], packet[1]])
}

fn packet(opcode: u16, parameters: &[u8]) -> Vec<u8> {
    let mut packet = opcode.to_le_bytes().to_vec();
    packet.push(parameters.len() as u8);
    packet.extend_from_slice(parameters);
    packet
}

/// Whether `event` answers `opcode`.
fn answers(event: &[u8], opcode: u16) -> bool {
    match *event {
        [0x0e, _, _, low, high, ..] | [0x0f, _, _, _, low, high, ..] => {
            u16::from_le_bytes([low, high]) == opcode
        }
        _ => false,
    }
}

/// An answer's event, status, return length and command credits.
fn summary(event: &[u8]) -> (u8, u8, usize, u8) {
    match event[0] {
        0x0e => (0x0e, event[5], event.len() - 6, event[2]),
        _ => (event[0], event[2], 0, event[3]),
    }
}

struct Rig {
    hci: Hci,
    link: Link,
    chip: Chip,
    now: u64,
    failed: bool,
}

impl Rig {
    fn new(chip: Chip) -> Self {
        let mut hci = Hci::bridged(ADDRESS);
        transfer(&mut hci, setup(0, SET_ADDRESS, 1, 0, 0), &[]).unwrap();
        transfer(&mut hci, setup(0, SET_CONFIGURATION, 1, 0, 0), &[]).unwrap();
        Self {
            hci,
            link: Link::default(),
            chip,
            now: 0,
            failed: false,
        }
    }

    /// A rig whose guest ran bluetoothd's start-up.
    fn started(chip: Chip) -> Self {
        let mut rig = Self::new(chip);
        for command in commands(BRING_UP) {
            rig.command(&command);
        }
        assert_eq!(rig.hci.fallback(), None);
        rig
    }

    /// One service turn, as the engine's: what the function queued goes to
    /// the controller, and what the controller has comes back as far as the
    /// guest has room. A failure is told to the function once, and the
    /// controller is left alone after it.
    fn turn(&mut self) {
        self.now += TURN;
        self.chip.now = self.now;
        self.hci.set_time(self.now);
        let outbound: Vec<_> = core::iter::from_fn(|| self.hci.take()).collect();
        // As the engine: after a failure or the fallback the controller is
        // left alone.
        if self.failed || self.hci.fallback().is_some() {
            self.link.clear();
            return;
        }
        self.link.queue(outbound);
        let room = self.hci.room_left();
        let received = self
            .link
            .send(&mut self.chip, &mut || true)
            .and_then(|()| self.link.receive(&mut self.chip, room, &mut || true));
        match received {
            Ok(packets) => {
                for packet in packets {
                    match packet {
                        Packet::Event(event) => self.hci.deliver_event(&event),
                        Packet::Acl(data) => self.hci.deliver_acl(&data),
                        Packet::Diagnostic(_) => {}
                    }
                }
            }
            Err(_) => {
                self.failed = true;
                self.link.clear();
                self.hci.host_failed();
            }
        }
    }

    /// The events the guest reads now, each in its USB packets.
    fn read(&mut self) -> Vec<Vec<u8>> {
        let (mut events, mut event) = (Vec::new(), Vec::new());
        loop {
            let mut buffer = [0; 16];
            let Reply::Ack(n) = self.hci.packet(EVENTS, Token::In, &mut buffer).unwrap() else {
                return events;
            };
            event.extend_from_slice(&buffer[..n]);
            if n < buffer.len() {
                events.push(core::mem::take(&mut event));
            }
        }
    }

    /// bluetoothd sends `command` and the turns run until it is answered:
    /// every event the guest read meanwhile.
    fn command(&mut self, command: &[u8]) -> Vec<Vec<u8>> {
        let op = opcode(command);
        let request = setup(0x20, 0, 0, 0, command.len() as u16);
        transfer(&mut self.hci, request, command).expect("the function takes it");
        let mut events = self.read();
        // Past the last deadline, eight seconds of turns.
        for _ in 0..9000 {
            if events.iter().any(|e| answers(e, op)) {
                return events;
            }
            self.turn();
            events.extend(self.read());
        }
        panic!("{op:#06x} was never answered");
    }

    /// The events the guest reads over `turns` turns.
    fn run(&mut self, turns: usize) -> Vec<Vec<u8>> {
        let mut events = Vec::new();
        for _ in 0..turns {
            self.turn();
            events.extend(self.read());
        }
        events
    }
}

/// With `--bluetooth-lend` and a controller that answers: bluetoothd's
/// start-up completes, every answer the model's status and length with one
/// credit, Apple's identity kept. Every opcode of the start-up off the list,
/// each vendor one above all, is answered without reaching the controller;
/// the controller's vendor event and credits after its reset reach nobody.
#[test]
fn macoss_start_up_through_a_lent_controller_completes_as_apples_module() {
    let mut chip = Chip::new();
    chip.noise = true;
    let mut rig = Rig::new(chip);
    rig.hci.capture();
    let mut model = Model::new(ADDRESS);
    let start_up = commands(BRING_UP);
    let mut local = 0;
    for command in &start_up {
        let op = opcode(command);
        let sent = rig.chip.received.len();
        let events = rig.command(command);
        let answer = events.iter().find(|e| answers(e, op)).unwrap();
        let expected = model.command(command, 0);
        let (code, status, returns, _) = summary(&expected[0]);
        assert_eq!(summary(answer), (code, status, returns, 1), "{op:#06x}");
        let forwarded = policy::forward(command).is_some();
        assert!(!forwarded || !policy::vendor(op));
        // The scan's start is the controller's parameters and enable, its
        // stop the controller's disable.
        let scan = match (op, command.get(3)) {
            (0xfe29, Some(flags)) if flags & 1 == 1 => 2,
            (0xfe29, Some(_)) => 1,
            _ => 0,
        };
        assert_eq!(
            rig.chip.received.len(),
            sent + usize::from(forwarded) + scan,
            "{op:#06x}"
        );
        if !forwarded && scan == 0 {
            local += 1;
        }
        if [0x1001, 0xfc79].contains(&op) {
            assert_eq!(answer, &expected[0], "the module's identity");
        }
    }
    assert_eq!((local, rig.chip.received.len()), (23, 24));
    assert!(rig.chip.opcodes().iter().all(|&op| !policy::vendor(op)));
    assert_eq!(rig.hci.fallback(), None);
    let counters = rig.hci.bridge_counters().unwrap();
    assert_eq!((counters.forwarded, counters.dropped), (24, 2));
    assert_eq!((counters.le_scans, counters.le_scan), (1, None));
    // The capture holds both sides, and reads back as it was written.
    let captured = rig.hci.take_captured();
    for direction in [Direction::ToChip, Direction::FromChip] {
        assert!(captured.iter().any(|p| p.direction == direction));
    }
    assert!(
        captured
            .iter()
            .filter(|p| p.direction == Direction::ToChip)
            .all(|p| !policy::vendor(opcode(&p.bytes)))
    );
    let lines: Vec<_> = captured.iter().map(ToString::to_string).collect();
    assert_eq!(capture::read(&lines.join("\n")), Ok(captured));
}

/// System Settings' inquiry reaches the controller, and each device's
/// result reaches macOS in the inquiry mode bluetoothd set, in order, then
/// Inquiry Complete.
#[test]
fn an_inquiry_reaches_the_controller_and_each_kind_of_result_reaches_macos() {
    let air = vec![
        Responder::new(1, "Headphones", true),
        Responder::new(2, "Old phone", false),
        Responder::new(3, "Keyboard", true),
    ];
    let mut chip = Chip::new();
    chip.air = air.clone();
    let mut rig = Rig::started(chip);
    // The start-up set Extended Inquiry Result mode.
    for (mode, kinds) in [(2, [0x2f, 0x22, 0x2f]), (1, [0x22; 3]), (0, [0x02; 3])] {
        if mode != 2 {
            rig.command(&packet(0x0c45, &[mode]));
        }
        let mut events = rig.command(&INQUIRY);
        assert_eq!(events[0], [0x0f, 4, 0, 1, 0x01, 0x04], "status, one credit");
        events.extend(rig.run(3000));
        let mut expected: Vec<_> = air.iter().map(|r| r.report(mode)).collect();
        expected.push(vec![0x01, 1, 0]);
        assert_eq!(events[1..], expected, "mode {mode}");
        let codes: Vec<u8> = events[1..4].iter().map(|e| e[0]).collect();
        assert_eq!(codes, kinds);
        // The device's own name is in its extended result.
        if mode == 2 {
            assert_eq!(&events[1][17..29], b"\x0b\x09Headphones");
        }
    }
    assert_eq!(rig.hci.fallback(), None);
    // A cancelled inquiry ends with no more results.
    rig.command(&INQUIRY);
    let cancelled = rig.command(&packet(0x0402, &[]));
    assert!(answers(cancelled.last().unwrap(), 0x0402));
    assert!(rig.run(3000).is_empty());
}

/// A name request reaches the controller, and the device's name, or Page
/// Timeout for no device, reaches macOS.
#[test]
fn a_remote_name_request_reaches_the_controller_and_the_name_reaches_macos() {
    let headphones = Responder::new(1, "Headphones", true);
    let mut chip = Chip::new();
    chip.air = vec![headphones.clone()];
    let mut rig = Rig::started(chip);
    let mut request = headphones.address.to_vec();
    request.extend_from_slice(&[1, 0, 0, 0]);
    let mut events = rig.command(&packet(0x0419, &request));
    assert_eq!(events[0], [0x0f, 4, 0, 1, 0x19, 0x04]);
    events.extend(rig.run(100));
    assert_eq!(events[1..], [headphones.named()]);
    assert_eq!(&events[1][9..19], b"Headphones");
    // No device has this address: Page Timeout after bluetoothd's page
    // timeout, 5.12 s.
    let nobody = [9, 9, 9, 9, 9, 0x02];
    let mut request = nobody.to_vec();
    request.extend_from_slice(&[1, 0, 0, 0]);
    rig.command(&packet(0x0419, &request));
    assert_eq!(rig.run(6000), [chip::name_complete(0x04, nobody, &[])]);
    assert_eq!(rig.hci.fallback(), None);
}

/// The fallback at each step: whichever forwarded command of the start-up
/// the controller leaves unanswered, refuses or fails at, the guest gets the
/// model's answer to it and to everything after, so bluetoothd's start-up
/// completes as on the model alone, and nothing reaches the controller
/// again.
#[test]
fn the_bridge_falls_back_at_any_start_up_step_and_the_start_up_still_completes() {
    let start_up = commands(BRING_UP);
    let mut steps = Vec::new();
    for (index, command) in start_up.iter().enumerate() {
        if policy::forward(command).is_some() {
            let op = opcode(command);
            let nth = start_up[..=index]
                .iter()
                .filter(|c| opcode(c) == op)
                .count();
            steps.push((op, nth));
        }
    }
    assert_eq!(steps.len(), 21);
    for (sent, &(op, nth)) in steps.iter().enumerate() {
        for cause in [Cause::Timeout, Cause::Refused(0x1f), Cause::HostFailed] {
            let mut chip = Chip::new();
            match cause {
                Cause::Timeout => chip.stall = Some((op, nth)),
                Cause::Refused(status) => chip.refuse = Some((op, nth, status)),
                _ => chip.fail = Some((op, nth)),
            }
            let mut rig = Rig::new(chip);
            let mut model = Model::new(ADDRESS);
            for command in &start_up {
                let answer = rig.command(command);
                let answer = answer.iter().find(|e| answers(e, opcode(command))).unwrap();
                let (code, status, returns, _) = summary(&model.command(command, 0)[0]);
                assert_eq!(
                    summary(answer),
                    (code, status, returns, 1),
                    "{op:#06x} {cause:?}: {:#06x}",
                    opcode(command)
                );
            }
            let fallback = rig.hci.fallback().expect("fell back");
            assert_eq!((fallback.opcode, fallback.cause), (Some(op), cause));
            assert_eq!(rig.chip.received.len(), sent + 1, "{op:#06x} {cause:?}");
        }
    }
}

/// Bounded delivery: a poll that gives more results than the guest's queue
/// holds leaves the rest with the owner, and every one reaches the guest, in
/// order, none overflowed.
#[test]
fn a_burst_beyond_the_guests_room_is_held_and_none_is_lost() {
    let air: Vec<_> = (0..100).map(|n| Responder::new(n, "Phone", true)).collect();
    let mut chip = Chip::new();
    chip.air = air.clone();
    chip.response = 0;
    let mut rig = Rig::started(chip);
    let mut events = rig.command(&INQUIRY);
    events.extend(rig.run(3000));
    assert_eq!(events.len(), 1 + 100 + 1);
    for (event, responder) in events[1..].iter().zip(&air) {
        assert_eq!(event, &responder.report(2));
    }
    assert_eq!(rig.hci.counters().overflowed, 0);
}

/// A guest bus reset mid-inquiry: the old inquiry's results stay out until
/// the guest's next HCI Reset is answered, and the controller is never
/// reset by USB.
#[test]
fn a_bus_reset_mid_inquiry_keeps_the_old_results_out() {
    let mut chip = Chip::new();
    chip.air = vec![Responder::new(1, "Headphones", true)];
    chip.response = FREQUENCY_HZ / 2;
    let mut rig = Rig::started(chip);
    rig.command(&INQUIRY);
    rig.hci.reset().unwrap();
    transfer(&mut rig.hci, setup(0, SET_ADDRESS, 1, 0, 0), &[]).unwrap();
    transfer(&mut rig.hci, setup(0, SET_CONFIGURATION, 1, 0, 0), &[]).unwrap();
    assert!(rig.run(3000).is_empty(), "the old inquiry's events");
    assert!(rig.command(&packet(0x0c03, &[])).len() == 1);
    assert_eq!(rig.hci.fallback(), None);
    assert_eq!(rig.chip.opcodes().last(), Some(&0x0c03));
}

/// bluetoothd that keeps restarting its start-up before it comes up, as it
/// does when it rejects what it was answered, each instance leaving at
/// Write Class Of Device before its LE scan: the first restart still
/// reaches the controller, the second's reset too, and the model answers
/// from the command after it, so the start-up completes on it.
#[test]
fn bluetoothd_restarting_its_start_up_twice_falls_back_to_the_model() {
    let mut rig = Rig::new(Chip::new());
    let mut model = Model::new(ADDRESS);
    let bring_up = commands(BRING_UP);
    let class = bring_up.iter().position(|c| opcode(c) == 0x0c24).unwrap();
    let session = &bring_up[..=class];
    for restart in 0..=2 {
        for command in session {
            let answer = rig.command(command);
            let answer = answer.iter().find(|e| answers(e, opcode(command))).unwrap();
            let (code, status, returns, _) = summary(&model.command(command, 0)[0]);
            assert_eq!(
                summary(answer),
                (code, status, returns, 1),
                "restart {restart}"
            );
        }
    }
    let fallback = rig.hci.fallback().expect("fell back");
    assert_eq!(
        (fallback.opcode, fallback.cause),
        (Some(0xfc79), Cause::Restarted)
    );
    let forwarded = session
        .iter()
        .filter(|c| policy::forward(c).is_some())
        .count();
    assert_eq!(
        rig.chip.received.len(),
        2 * forwarded + 1,
        "the second restart is the model's after its reset"
    );
    assert_eq!(rig.chip.opcodes().last(), Some(&0x0c03));
    let counters = rig.hci.bridge_counters().unwrap();
    assert_eq!((counters.restarts, counters.late_restarts), (2, 0));
}

/// dev64's Intel AX211 boot (Dell Inspiron 16 Plus 7630, 0.6.5-test3,
/// 2026-12-04), in the order its trace gives the guest's commands: the
/// first bluetoothd exits after Write Class Of Device with no reset (its
/// pipes stopped at 78.7 s); the next begins with a reset (97.7 s), runs
/// the whole bring-up to 0xfd47 and powers the controller off with a reset
/// (98.8 s), its pipes stopped at once; nothing follows until the user
/// turns Bluetooth on (266.8 s), a reset and the whole bring-up, LE scan
/// included. bluetoothd's process restarted once all boot. Through a
/// scripted Intel controller and the current policy (pairing's lent
/// commands and feature bits included) each answer has the model's event,
/// status and length, as bluetoothd accepts; one restart and one power
/// cycle are counted, the bridge never falls back, every reset and the
/// scan reach the controller, and the advertisers reach macOS. The boot fell
/// back at the power-off, counted as a second restart.
#[test]
fn an_intel_controller_stays_lent_through_a_restart_and_a_power_cycle() {
    let mut chip = Chip::intel();
    chip.advertisers = advertisers();
    let mut rig = Rig::new(chip);
    let mut model = Model::new(ADDRESS);
    let bring_up = commands(BRING_UP);
    let class = bring_up.iter().position(|c| opcode(c) == 0x0c24).unwrap();
    let last_vendor = bring_up.iter().position(|c| opcode(c) == 0xfd47).unwrap();
    let reset = packet(0x0c03, &[]);
    let sessions: [&[Vec<u8>]; 4] = [
        &bring_up[..=class],
        &bring_up[..=last_vendor],
        core::slice::from_ref(&reset),
        &bring_up,
    ];
    for (session, commands) in sessions.into_iter().enumerate() {
        for command in commands {
            let op = opcode(command);
            let answer = rig.command(command);
            let answer = answer.iter().find(|e| answers(e, op)).unwrap();
            let (code, status, returns, _) = summary(&model.command(command, 0)[0]);
            assert_eq!(
                summary(answer),
                (code, status, returns, 1),
                "session {session}: {op:#06x}"
            );
        }
        assert_eq!(rig.hci.fallback(), None, "session {session}");
    }
    let counters = rig.hci.bridge_counters().unwrap();
    assert_eq!((counters.restarts, counters.power_cycles), (1, 1));
    let resets = rig
        .chip
        .opcodes()
        .iter()
        .filter(|&&op| op == 0x0c03)
        .count();
    assert_eq!(resets, 4, "every reset reached the controller");
    // The power-on's scan ran on the controller; a new one reaches macOS.
    assert_eq!(counters.le_scans, 1);
    rig.command(&MAIN_CORE);
    let mut events = rig.command(&SCAN_START);
    events.extend(rig.run(100));
    let expected: Vec<_> = advertisers().iter().map(|a| a.report(false)).collect();
    assert_eq!(events[1..], expected);
    rig.command(&SCAN_STOP);
    assert_eq!(rig.hci.fallback(), None);
}

/// paulstelian97's MT7925 boot (Framework 13, 2026-12-02), as its log gives
/// it: the first bluetoothd leaves its session after Write Class Of Device
/// with no reset, as on every tester's first boot with a lent controller;
/// the next runs the whole bring-up, its LE scan on, and ends with no reset
/// nine minutes later as a speaker connects; a third runs the bring-up
/// again. The third follows a session that came up, so it is no restart:
/// one restart and one late restart are counted, the bridge never falls
/// back, and the third bring-up reaches the controller, its LE scan too.
/// The boot fell back at it, counted as the second restart.
#[test]
fn a_bring_up_after_a_session_that_came_up_keeps_the_controller_lent() {
    let mut rig = Rig::new(Chip::new());
    let mut model = Model::new(ADDRESS);
    let bring_up = commands(BRING_UP);
    let class = bring_up.iter().position(|c| opcode(c) == 0x0c24).unwrap();
    let sessions: [&[Vec<u8>]; 3] = [&bring_up[..=class], &bring_up, &bring_up];
    for (session, commands) in sessions.into_iter().enumerate() {
        let sent = rig.chip.received.len();
        for command in commands {
            let op = opcode(command);
            let answer = rig.command(command);
            let answer = answer.iter().find(|e| answers(e, op)).unwrap();
            let (code, status, returns, _) = summary(&model.command(command, 0)[0]);
            assert_eq!(
                summary(answer),
                (code, status, returns, 1),
                "session {session}: {op:#06x}"
            );
        }
        assert_eq!(rig.hci.fallback(), None, "session {session}");
        assert!(rig.chip.received.len() > sent, "session {session}");
    }
    let counters = rig.hci.bridge_counters().unwrap();
    assert_eq!(
        (
            counters.restarts,
            counters.late_restarts,
            counters.power_cycles
        ),
        (1, 1, 0)
    );
    assert_eq!(counters.le_scans, 2);
    let notes: Vec<_> = rig
        .hci
        .take_notes()
        .iter()
        .map(|note| alloc::format!("{note}"))
        .collect();
    assert!(
        notes.iter().any(|note| note.starts_with(
            "session: bluetoothd began the controller's bring-up again after a session \
             that came up"
        )),
        "{notes:?}"
    );
}

/// The LE advertisers of the replays' air.
fn advertisers() -> Vec<Advertiser> {
    vec![
        Advertiser::new(1, "Mouse"),
        Advertiser::new(2, "Keyboard"),
        Advertiser::new(3, "Earbuds"),
    ]
}

/// bluetoothd's LE scan, after its start-up: the controller runs the main
/// core's scan with the standard commands, each advertiser in range reaches
/// macOS once, as an LE Advertising Report, and nothing after the stop.
#[test]
fn macoss_le_scan_runs_on_the_controller_and_each_advertiser_reaches_macos() {
    let air = advertisers();
    let mut chip = Chip::new();
    chip.advertisers = air.clone();
    let mut rig = Rig::started(chip);
    let sent = rig.chip.received.len();
    rig.command(&MAIN_CORE);
    let mut events = rig.command(&SCAN_START);
    assert_eq!(
        events[0],
        [0x0e, 4, 1, 0x29, 0xfe, 0],
        "the module's answer"
    );
    assert_eq!(
        rig.chip.received[sent..],
        [
            packet(0x200b, &[0, 0xe0, 0x01, 0x30, 0x00, 0, 0]),
            packet(0x200c, &[1, 1]),
        ]
    );
    events.extend(rig.run(100));
    let expected: Vec<_> = air.iter().map(|a| a.report(false)).collect();
    assert_eq!(events[1..], expected);
    // The name the mouse advertises.
    assert_eq!(&events[1][16..23], b"\x06\x09Mouse");
    rig.command(&SCAN_STOP);
    assert_eq!(rig.chip.received.last(), Some(&packet(0x200c, &[0, 0])));
    assert_eq!(rig.chip.scanning, None);
    assert!(rig.run(100).is_empty());
    let counters = rig.hci.bridge_counters().unwrap();
    assert_eq!(
        (counters.le_reports_forwarded, counters.le_reports_dropped),
        (3, 0)
    );
    assert_eq!((counters.le_scans, counters.le_scan), (2, None));
    assert_eq!(rig.hci.fallback(), None);
}

/// An active scan without the duplicate filter, on a controller that sends
/// LE Extended Advertising Reports: each advertiser and its scan response
/// reach macOS as legacy LE Advertising Reports, twice, as the controller
/// heard them.
#[test]
fn extended_reports_reach_macos_as_legacy_ones_and_duplicates_pass_unfiltered() {
    let air = advertisers();
    let mut chip = Chip::new();
    chip.advertisers = air.clone();
    chip.extended_reports = true;
    let mut rig = Rig::started(chip);
    // The main core, active.
    let mut active = MAIN_CORE;
    active[8] = 1;
    rig.command(&active);
    // Started without the duplicate filter.
    let mut start = SCAN_START;
    start[3] = 1;
    let mut events = rig.command(&start);
    assert_eq!(rig.chip.scanning, Some((true, false)));
    events.extend(rig.run(200));
    let round: Vec<_> = air
        .iter()
        .flat_map(|a| [a.report(false), a.report(true)])
        .collect();
    assert_eq!(events[1..], [round.clone(), round].concat());
    assert!(events[1..].iter().all(|e| e[2] == 0x02), "legacy reports");
    let counters = rig.hci.bridge_counters().unwrap();
    assert_eq!(counters.le_reports_forwarded, 12);
    assert_eq!(rig.hci.counters().overflowed, 0);
}

/// The fallback at each step of a scan change: whichever of the
/// controller's scan commands it refuses or fails at, bluetoothd gets the
/// module's answer to its command, and the controller is sent nothing
/// more.
#[test]
fn the_bridge_falls_back_at_any_scan_step_with_the_modules_answer() {
    // The start's parameters and enable, and the stop's disable.
    for (op, nth) in [(0x200b, 2), (0x200c, 3), (0x200c, 4)] {
        for cause in [
            Cause::ScanRefused {
                step: op,
                status: 0x1f,
            },
            Cause::HostFailed,
        ] {
            let mut chip = Chip::new();
            chip.advertisers = advertisers();
            match cause {
                Cause::Timeout => chip.stall = Some((op, nth)),
                Cause::ScanRefused { status, .. } => chip.refuse = Some((op, nth, status)),
                _ => chip.fail = Some((op, nth)),
            }
            let mut rig = Rig::started(chip);
            rig.command(&MAIN_CORE);
            let start = rig.command(&SCAN_START);
            assert_eq!(start[0], [0x0e, 4, 1, 0x29, 0xfe, 0], "{op:#06x} {cause:?}");
            let stop = rig.command(&SCAN_STOP);
            let answer = stop.iter().find(|e| answers(e, 0xfe29)).unwrap();
            assert_eq!(answer, &[0x0e, 4, 1, 0x29, 0xfe, 0], "{op:#06x} {cause:?}");
            let fallback = rig.hci.fallback().expect("fell back");
            assert_eq!(
                (fallback.opcode, fallback.cause),
                (Some(0xfe29), cause),
                "{op:#06x} {nth}"
            );
            let sent = rig.chip.received.len();
            rig.command(&SCAN_START);
            rig.command(&INQUIRY);
            assert_eq!(rig.chip.received.len(), sent, "nothing more");
        }
    }
}

/// A scan step the controller leaves unanswered, at any step of a scan
/// change: bluetoothd gets the module's answer to its command after the
/// deadline, the controller stays lent and takes the next scan change, its
/// scan stopped first, as an AX210 holding an A2DP link needs.
#[test]
fn a_scan_step_with_no_answer_keeps_the_controller_lent() {
    for (op, nth) in [(0x200b, 2), (0x200c, 3), (0x200c, 4)] {
        let mut chip = Chip::new();
        chip.advertisers = advertisers();
        chip.stall = Some((op, nth));
        let mut rig = Rig::started(chip);
        rig.command(&MAIN_CORE);
        let start = rig.command(&SCAN_START);
        assert_eq!(start[0], [0x0e, 4, 1, 0x29, 0xfe, 0], "{op:#06x} {nth}");
        let stop = rig.command(&SCAN_STOP);
        let answer = stop.iter().find(|e| answers(e, 0xfe29)).unwrap();
        assert_eq!(answer, &[0x0e, 4, 1, 0x29, 0xfe, 0], "{op:#06x} {nth}");
        assert_eq!(rig.hci.fallback(), None, "{op:#06x} {nth}: still lent");
        let sent = rig.chip.received.len();
        rig.command(&SCAN_START);
        assert!(
            rig.chip.received.len() > sent,
            "{op:#06x} {nth}: the next start reaches it"
        );
        assert!(
            rig.chip.scanning.is_some(),
            "{op:#06x} {nth}: it scans again"
        );
        assert_eq!(rig.hci.fallback(), None, "{op:#06x} {nth}: still lent");
    }
}

/// The default boot, without `--bluetooth-lend`: the model alone answers
/// bluetoothd's start-up and its scans, nothing is queued for a host
/// controller, and an LE connection initiates until cancelled, as before
/// milestone 2.
#[test]
fn without_a_lent_controller_the_model_alone_answers_as_before() {
    let mut hci = Hci::modeled(ADDRESS);
    transfer(&mut hci, setup(0, SET_ADDRESS, 1, 0, 0), &[]).unwrap();
    transfer(&mut hci, setup(0, SET_CONFIGURATION, 1, 0, 0), &[]).unwrap();
    let mut chip = Chip::new();
    chip.advertisers = advertisers();
    let mut rig = Rig {
        hci,
        link: Link::default(),
        chip,
        now: 0,
        failed: false,
    };
    let mut model = Model::new(ADDRESS);
    let mut script = commands(BRING_UP);
    script.extend([MAIN_CORE.to_vec(), SCAN_START.to_vec()]);
    for command in &script {
        let events = rig.command(command);
        let answer = events.iter().find(|e| answers(e, opcode(command))).unwrap();
        assert_eq!(answer, &model.command(command, 0)[0]);
    }
    assert!(rig.run(100).is_empty(), "no radio");
    let create = packet(
        0x200d,
        &[
            0x60, 0, 0x30, 0, 0, 0, 1, 2, 3, 4, 5, 6, 0, 0x18, 0, 0x28, 0, 0, 0, 0xf4, 1, 0, 0, 0,
            0,
        ],
    );
    assert_eq!(rig.command(&create), [vec![0x0f, 4, 0, 1, 0x0d, 0x20]]);
    assert!(rig.chip.received.is_empty(), "no host controller");
    assert_eq!(rig.hci.bridge_counters(), None);
}

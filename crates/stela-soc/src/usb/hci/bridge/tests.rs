use super::super::model::{self, Model};
use super::chip::{self, Chip};
use super::*;

const ADDRESS: [u8; 6] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x02];
/// The host controller's own address, as a test gives it.
const CHIP_ADDRESS: [u8; 6] = [0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0x02];

fn packet(opcode: u16, parameters: &[u8]) -> Vec<u8> {
    let mut packet = opcode.to_le_bytes().to_vec();
    packet.push(parameters.len() as u8);
    packet.extend_from_slice(parameters);
    packet
}

/// A Command Complete with `credits`, `status` and `returns`.
fn complete(opcode: u16, credits: u8, status: u8, returns: &[u8]) -> Vec<u8> {
    let [low, high] = opcode.to_le_bytes();
    let mut event = vec![
        COMMAND_COMPLETE,
        4 + returns.len() as u8,
        credits,
        low,
        high,
        status,
    ];
    event.extend_from_slice(returns);
    event
}

fn status(opcode: u16, credits: u8, status: u8) -> Vec<u8> {
    let [low, high] = opcode.to_le_bytes();
    vec![COMMAND_STATUS, 4, status, credits, low, high]
}

/// The events of `steps`, which must send nothing to the host's controller.
fn events(steps: Vec<Step>) -> Vec<Vec<u8>> {
    steps
        .into_iter()
        .map(|step| match step {
            Step::Guest(event) => event,
            Step::Chip(command) => panic!("{:#06x} went to the chip", command.opcode()),
            Step::ChipAcl(data) => panic!("{data:02x?} went to the chip"),
        })
        .collect()
}

/// The command of `steps`, which must be exactly one for the host's
/// controller.
fn chip(steps: Vec<Step>) -> Vec<u8> {
    match &steps[..] {
        [Step::Chip(command)] => command.bytes().to_vec(),
        _ => panic!("one command for the chip: {steps:02x?}"),
    }
}

#[test]
fn a_forwarded_answer_wins_over_the_shadows_and_has_one_credit() {
    let mut bridge = Bridge::new(ADDRESS);
    let read_address = packet(0x1009, &[]);
    assert_eq!(chip(bridge.command(&read_address, 0)), read_address);
    // The host controller's credits are its own.
    let answer = events(bridge.chip_event(&complete(0x1009, 5, 0, &CHIP_ADDRESS), 10));
    assert_eq!(answer, [complete(0x1009, 1, 0, &CHIP_ADDRESS)]);
    // A procedure answers with Command Status, also with one credit.
    let inquiry = packet(0x0401, &[0x33, 0x8b, 0x9e, 8, 0]);
    assert_eq!(chip(bridge.command(&inquiry, 20)), inquiry);
    assert_eq!(
        events(bridge.chip_event(&status(0x0401, 2, 0), 30)),
        [status(0x0401, 1, 0)]
    );
    assert_eq!(bridge.fallen(), None);
    assert_eq!(bridge.counters().forwarded, 2);
}

#[test]
fn vendor_and_unlisted_commands_are_the_shadows() {
    let mut bridge = Bridge::new(ADDRESS);
    // Read Local Version Information is the module's: Broadcom, Core 4.0.
    let version = events(bridge.command(&packet(0x1001, &[]), 0));
    assert_eq!(version[0][5..], [0, 6, 0, 0, 6, 15, 0, 0x0e, 0x41]);
    // Write BD_ADDR is the module's vendor command.
    let written = events(bridge.command(&packet(0xfc01, &[9, 8, 7, 6, 5, 0x42]), 0));
    assert_eq!(written, [complete(0xfc01, 1, 0, &[])]);
    assert_eq!(bridge.address(), [9, 8, 7, 6, 5, 0x42]);
    // Every vendor opcode, of every parameter length the guest might send.
    for ocf in 0..0x400u16 {
        let opcode = 0x3f << 10 | ocf;
        for length in [0, 1, 9] {
            assert!(policy::forward(&packet(opcode, &vec![0; length])).is_none());
            for step in bridge.command(&packet(opcode, &vec![0; length]), 0) {
                assert!(
                    matches!(step, Step::Guest(_)),
                    "{opcode:#06x} reached the chip"
                );
            }
        }
    }
    // A standard command not on the list: host flow control.
    let flow = events(bridge.command(&packet(0x0c31, &[0]), 0));
    assert_eq!(flow, [complete(0x0c31, 1, 0, &[])]);
    assert_eq!(bridge.counters().forwarded, 0);
    assert_eq!(bridge.fallen(), None);
}

/// The list holds standard commands the model implements and lists, each
/// with the bit bluetoothd reads for it, once.
#[test]
fn the_forwarded_commands_are_standard_ones_the_model_lists() {
    let bitmap = super::super::model::supported_commands();
    for (index, &(opcode, octet, bit, _, _)) in policy::FORWARDED.iter().enumerate() {
        assert!(!policy::vendor(opcode));
        assert!(super::super::model::implements(opcode), "{opcode:#06x}");
        assert_ne!(bitmap[usize::from(octet)] & 1 << bit, 0, "{opcode:#06x}");
        for &(other, other_octet, other_bit, _, _) in &policy::FORWARDED[index + 1..] {
            assert_ne!(other, opcode);
            assert_ne!((other_octet, other_bit), (octet, bit), "{opcode:#06x}");
        }
    }
}

/// A listed command goes to the controller only with its specification's
/// parameter length; any other is the shadow's, so the controller never
/// reads past what the guest sent or takes bytes no field names.
#[test]
fn a_listed_command_of_another_parameter_length_is_the_shadows() {
    for &(opcode, _, _, length, _) in policy::FORWARDED {
        let length = usize::from(length);
        // Read Local Extended Features forwards pages 0 and 1.
        let page = u8::from(opcode == 0x1004);
        let mut parameters = vec![0; length];
        if let Some(first) = parameters.first_mut() {
            *first = page;
        }
        assert!(
            policy::forward(&packet(opcode, &parameters)).is_some(),
            "{opcode:#06x}"
        );
        for other in [length.wrapping_sub(1), length + 1] {
            if other > 255 {
                continue;
            }
            let wrong = packet(opcode, &vec![page; other]);
            assert!(policy::forward(&wrong).is_none(), "{opcode:#06x} {other}");
            let mut bridge = Bridge::new(ADDRESS);
            for step in bridge.command(&wrong, 0) {
                assert!(matches!(step, Step::Guest(_)), "{opcode:#06x} {other}");
            }
        }
    }
    // A header that disagrees with the packet's length.
    let mut mask = packet(0x0c01, &[0xff; 8]);
    mask[2] = 7;
    assert!(policy::forward(&mask).is_none());
}

#[test]
fn one_command_is_in_flight_and_the_next_waits_its_turn() {
    let mut bridge = Bridge::new(ADDRESS);
    let reset = packet(0x0c03, &[]);
    assert_eq!(chip(bridge.command(&reset, 0)), reset);
    // A local command and a forwarded one wait behind it.
    assert!(bridge.command(&packet(0x1001, &[]), 1).is_empty());
    let mask = packet(0x0c01, &[0xff; 8]);
    assert!(bridge.command(&mask, 2).is_empty());
    let steps = bridge.chip_event(&complete(0x0c03, 1, 0, &[]), 3);
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0], Step::Guest(complete(0x0c03, 1, 0, &[])));
    assert!(matches!(&steps[1], Step::Guest(e) if e[3..5] == [0x01, 0x10]));
    assert!(matches!(&steps[2], Step::Chip(c) if c.bytes() == mask));
    assert!(bridge.has_room());
}

#[test]
fn a_reconfiguration_with_a_command_in_flight_gives_its_credit_back() {
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0c14, &[]), 0));
    // bluetoothd configures the function again; the command's answer, which
    // would give the credit back, never reaches the bridge.
    bridge.resync();
    let reset = packet(0x0c03, &[]);
    assert_eq!(chip(bridge.command(&reset, 1)), reset);
    assert_eq!(bridge.fallen(), None);
    // A bus reset does the same.
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0c14, &[]), 0));
    bridge.reset();
    assert_eq!(chip(bridge.command(&reset, 1)), reset);
}

#[test]
fn credits_alone_and_stale_answers_are_dropped() {
    let mut bridge = Bridge::new(ADDRESS);
    // Credits alone (opcode 0, no status), before and during a command.
    assert!(
        bridge
            .chip_event(&[COMMAND_COMPLETE, 3, 1, 0, 0], 0)
            .is_empty()
    );
    let local_name = packet(0x0c14, &[]);
    chip(bridge.command(&local_name, 0));
    assert!(
        bridge
            .chip_event(&[COMMAND_COMPLETE, 3, 1, 0, 0], 0)
            .is_empty()
    );
    assert!(bridge.chip_event(&status(0x0000, 1, 0), 0).is_empty());
    // An answer to another command than the one in flight.
    assert!(
        bridge
            .chip_event(&complete(0x0c03, 1, 0, &[]), 0)
            .is_empty()
    );
    let answer = events(bridge.chip_event(&complete(0x0c14, 1, 0, &[0; 248]), 0));
    assert_eq!(answer.len(), 1);
    assert_eq!(bridge.counters().dropped, 4);
    assert_eq!(bridge.fallen(), None);
}

/// A command answered after [`DEADLINE`] but before [`LAST_DEADLINE`], as an
/// AX210 holding a link in sniff mode answers: the guest gets the
/// controller's own answer, and the controller stays lent.
#[test]
fn a_slow_answer_keeps_the_controller_lent() {
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0402, &[]), 100));
    assert!(bridge.advance(100 + DEADLINE).is_empty());
    assert_eq!(bridge.fallen(), None);
    let answer = events(bridge.chip_event(&complete(0x0402, 1, 0, &[]), 100 + 3 * FREQUENCY_HZ));
    assert_eq!(answer, [complete(0x0402, 1, 0, &[])]);
    assert_eq!(bridge.fallen(), None);
    assert_eq!(bridge.deadline(), None);
    // The next command has the first deadline again.
    chip(bridge.command(&packet(0x0c03, &[]), 200 + 3 * FREQUENCY_HZ));
    assert_eq!(bridge.deadline(), Some(200 + 3 * FREQUENCY_HZ + DEADLINE));
}

#[test]
fn a_deadline_gives_the_shadows_answer_and_falls_back_for_good() {
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0c03, &[]), 100));
    assert_eq!(bridge.deadline(), Some(100 + DEADLINE));
    assert!(bridge.advance(100 + DEADLINE - 1).is_empty());
    // Past the first deadline the command is slow and waited for.
    assert!(bridge.advance(100 + DEADLINE).is_empty());
    assert_eq!(bridge.fallen(), None);
    assert_eq!(bridge.deadline(), Some(100 + LAST_DEADLINE));
    assert!(bridge.advance(100 + LAST_DEADLINE - 1).is_empty());
    let answer = events(bridge.advance(100 + LAST_DEADLINE));
    assert_eq!(answer, [complete(0x0c03, 1, 0, &[])]);
    assert_eq!(
        bridge.fallen(),
        Some(Fallback {
            opcode: Some(0x0c03),
            cause: Cause::Timeout,
        })
    );
    assert_eq!(
        bridge.fallen().unwrap().to_string(),
        "0x0c03 no answer in 8000 ms"
    );
    // The late answer, and every event after, is dropped.
    assert!(
        bridge
            .chip_event(&complete(0x0c03, 1, 0, &[]), 0)
            .is_empty()
    );
    assert!(bridge.chip_event(&[0x01, 1, 0], 0).is_empty());
    // Nothing reaches the host's controller again; the shadow answers.
    let address = events(bridge.command(&packet(0x1009, &[]), 0));
    assert_eq!(address, [complete(0x1009, 1, 0, &ADDRESS)]);
    // The shadow's procedures end with their events now.
    let inquiry = events(bridge.command(&packet(0x0401, &[0x33, 0x8b, 0x9e, 1, 0]), 0));
    assert_eq!(inquiry, [status(0x0401, 1, 0)]);
    let end = bridge.deadline().expect("the inquiry ends");
    assert_eq!(events(bridge.advance(end)), [vec![0x01, 1, 0]]);
}

#[test]
fn an_error_the_model_would_not_give_falls_back_and_a_procedures_does_not() {
    let mut bridge = Bridge::new(ADDRESS);
    // Inquiry Cancel with no inquiry: the radio's outcome, passed on.
    chip(bridge.command(&packet(0x0402, &[]), 0));
    let answer = events(bridge.chip_event(&complete(0x0402, 1, 0x0c, &[]), 0));
    assert_eq!(answer, [complete(0x0402, 1, 0x0c, &[])]);
    // An error both give is the controller's.
    let bad_mode = packet(0x0c45, &[7]);
    chip(bridge.command(&bad_mode, 0));
    let answer = events(bridge.chip_event(&complete(0x0c45, 1, 0x12, &[]), 0));
    assert_eq!(answer, [complete(0x0c45, 1, 0x12, &[])]);
    assert_eq!(bridge.fallen(), None);
    // Set Event Mask refused where the model takes it.
    let mask = packet(0x0c01, &[0xff; 8]);
    chip(bridge.command(&mask, 0));
    let answer = events(bridge.chip_event(&complete(0x0c01, 1, 0x1f, &[]), 0));
    assert_eq!(answer, [complete(0x0c01, 1, 0, &[])]);
    assert_eq!(
        bridge.fallen(),
        Some(Fallback {
            opcode: Some(0x0c01),
            cause: Cause::Refused(0x1f),
        })
    );
}

#[test]
fn an_answer_of_another_kind_or_length_falls_back() {
    for wrong in [
        // Read BD_ADDR with five bytes.
        complete(0x1009, 1, 0, &[1, 2, 3, 4, 5]),
        // Command Status for a command that completes.
        status(0x1009, 1, 0),
    ] {
        let mut bridge = Bridge::new(ADDRESS);
        chip(bridge.command(&packet(0x1009, &[]), 0));
        let answer = events(bridge.chip_event(&wrong, 0));
        assert_eq!(answer, [complete(0x1009, 1, 0, &ADDRESS)]);
        assert_eq!(bridge.fallen().unwrap().cause, Cause::Malformed);
    }
}

#[test]
fn a_failed_host_controller_falls_back_with_the_answer_in_flight() {
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0c14, &[]), 0));
    assert!(bridge.command(&packet(0x0c03, &[]), 0).is_empty());
    let answers = events(bridge.chip_failed(0));
    assert_eq!(
        answers.len(),
        2,
        "the command in flight and the one waiting"
    );
    assert_eq!(answers[0][2..6], [1, 0x14, 0x0c, 0]);
    assert_eq!(answers[1], complete(0x0c03, 1, 0, &[]));
    assert_eq!(bridge.fallen().unwrap().cause, Cause::HostFailed);
    assert!(bridge.chip_failed(0).is_empty());
    // Between commands it falls back all the same.
    let mut bridge = Bridge::new(ADDRESS);
    assert!(bridge.chip_failed(0).is_empty());
    assert_eq!(
        bridge.fallen().unwrap().to_string(),
        "between commands: the host controller failed"
    );
    events(bridge.command(&packet(0x0c03, &[]), 0));
}

/// bluetoothd 26B123's start-up, the guest's side.
const BRING_UP: &str = include_str!("fixtures/26B123-bring-up.hci");

/// The commands the guest sent in a capture.
fn commands(capture: &str) -> Vec<Vec<u8>> {
    use super::super::capture::{Direction, Kind, read};
    read(capture)
        .expect("a capture")
        .into_iter()
        .filter(|p| p.direction == Direction::FromGuest && p.kind == Kind::Command)
        .map(|p| p.bytes)
        .collect()
}

/// One guest command through `bridge`, `chip` answering at once what
/// reaches it, until nothing is left to carry: the guest's events.
fn exchange(bridge: &mut Bridge, chip: &mut Chip, command: &[u8]) -> Vec<Vec<u8>> {
    let mut steps: VecDeque<Step> = bridge.command(command, 0).into();
    let mut events = Vec::new();
    while let Some(step) = steps.pop_front() {
        match step {
            Step::Guest(event) => events.push(event),
            Step::Chip(command) => {
                for event in chip.command(command.bytes()) {
                    steps.extend(bridge.chip_event(&event, 0));
                }
            }
            Step::ChipAcl(data) => panic!("{data:02x?} went to the chip"),
        }
    }
    events
}

/// The Supported Commands bits of the commands milestone 3 lends.
fn lent_mask() -> [u8; 64] {
    let mut mask = [0; 64];
    for &(_, octet, bit, _, _) in policy::LENT {
        mask[usize::from(octet)] |= 1 << bit;
    }
    mask
}

/// The return parameters of the one successful Command Complete of `events`.
fn returns(events: &[Vec<u8>]) -> Vec<u8> {
    assert_eq!(events.len(), 1, "{events:02x?}");
    let completion = Completion::of(&events[0]).expect("a completion");
    assert_eq!((completion.code, completion.status), (COMMAND_COMPLETE, 0));
    completion.returns.to_vec()
}

/// The differential replay: bluetoothd's whole start-up through the bridge
/// and a controller that has everything the model lists gets, at every
/// step, the pure model's event, status and return length, and the same
/// returns but for the controller's own address and ACL buffers. Only the
/// listed standard commands reach the controller, in order, and the first
/// LE scan's start and stop as the standard scan commands.
#[test]
fn bluetoothds_start_up_through_the_bridge_answers_as_the_model_does() {
    let mut model = Model::new(ADDRESS);
    let mut bridge = Bridge::new(ADDRESS);
    let mut chip = Chip::new();
    let start_up = commands(BRING_UP);
    assert_eq!(start_up.len(), 46);
    for command in &start_up {
        let op = opcode(command);
        let expected = model.command(command, 0);
        let got = exchange(&mut bridge, &mut chip, command);
        assert_eq!(got.len(), expected.len(), "{op:#06x}");
        for (got, expected) in got.iter().zip(&expected) {
            let (g, e) = (
                Completion::of(got).unwrap(),
                Completion::of(expected).unwrap(),
            );
            assert_eq!(
                (g.code, g.opcode, g.status, g.returns.len()),
                (e.code, e.opcode, e.status, e.returns.len()),
                "{op:#06x}"
            );
            assert_eq!(got[2 + usize::from(g.code == COMMAND_STATUS)], 1);
            let model = e.returns;
            match op {
                0x1009 => assert_eq!(g.returns, chip::ADDRESS),
                0x1005 => assert_eq!(g.returns, [0xfd, 0x03, 0, 6, 0, 0, 0]),
                // Milestone 3's commands and features, which this
                // controller has: the lent commands' bits, encryption and
                // LE encryption.
                0x1002 => {
                    let lent = lent_mask();
                    let expected: Vec<u8> = model.iter().zip(lent).map(|(m, l)| m | l).collect();
                    assert_eq!(g.returns, expected);
                }
                // The model's features and those the bridge shows of the
                // controller's: encryption, and an audio link's packets,
                // sniff and role switch.
                0x1003 => {
                    let shown: Vec<u8> = model
                        .iter()
                        .zip(policy::LMP_FEATURES)
                        .zip(chip::FEATURES)
                        .map(|((m, a), c)| (m | a) & c)
                        .collect();
                    assert_eq!(g.returns, shown);
                }
                0x2003 => assert_eq!(g.returns, [1, 0, 0, 0, 0, 0, 0, 0]),
                // The controller's accept list size.
                0x200f => assert_eq!(g.returns, [8]),
                _ => assert_eq!(got, expected, "{op:#06x}"),
            }
        }
    }
    assert_eq!(bridge.fallen(), None);
    assert_eq!(
        chip.opcodes(),
        [
            0x0c03, 0x1002, 0x1009, 0x1003, 0x2003, 0x0c01, 0x2001, 0x0c56, 0x0c6d, 0x2002, 0x200f,
            0x1005, 0x0c5b, 0x0c24, 0x0c23, 0x0c13, 0x0c14, 0x0c18, 0x0c1a, 0x0c45, 0x0c52, 0x200b,
            0x200c, 0x200c,
        ]
    );
    // The main core's parameters, passive, 300 ms every 30 ms; started with
    // the duplicate filter, then stopped.
    assert_eq!(
        chip.received[21..],
        [
            packet(0x200b, &[0, 0xe0, 0x01, 0x30, 0x00, 0, 0]),
            packet(0x200c, &[1, 1]),
            packet(0x200c, &[0, 0]),
        ]
    );
    // The module's identity stays: Core 4.0 Broadcom, chip id 73, its IDs.
    let version = returns(&exchange(&mut bridge, &mut chip, &packet(0x1001, &[])));
    assert_eq!(version, [6, 0, 0, 6, 15, 0, 0x0e, 0x41]);
    let verbose = returns(&exchange(&mut bridge, &mut chip, &packet(0xfc79, &[])));
    assert_eq!(verbose[0], 73);
    let product = returns(&exchange(&mut bridge, &mut chip, &packet(0xfc5a, &[])));
    assert_eq!(product, [0xac, 0x05, 0x8f, 0x82]);
    assert_eq!(chip.opcodes().len(), 24);
}

/// The capabilities the guest reads are the model's, less what the
/// controller lacks of the commands it is sent, and never more.
#[test]
fn the_merge_keeps_the_modules_capabilities_less_what_the_controller_lacks() {
    let mut chip = Chip::new();
    // No Write Default Erroneous Data Reporting (octet 18 bit 3), Write
    // Inquiry Mode (12, 7) or Write Scan Enable (7, 7), all forwarded; no
    // Host Number Of Completed Packets (10, 7), the shadow's.
    for (octet, bit) in [(18, 3), (12, 7), (7, 7), (10, 7)] {
        chip.commands[octet] &= !(1 << bit);
    }
    // No extended inquiry response (feature bit 48).
    chip.features[6] &= !1;
    // ACL longer than the transport carries.
    chip.buffers[..2].copy_from_slice(&0x2000u16.to_le_bytes());
    let mut bridge = Bridge::new(ADDRESS);
    let model = model::supported_commands();
    let bitmap = returns(&exchange(&mut bridge, &mut chip, &packet(0x1002, &[])));
    for octet in 0..64 {
        let lacking = match octet {
            18 => 1 << 3,
            12 | 7 => 1 << 7,
            _ => 0,
        };
        let shown = model[octet] | lent_mask()[octet];
        assert_eq!(bitmap[octet], shown & !lacking, "octet {octet}");
    }
    // Features: the model's, less what the controller lacks.
    let features = returns(&exchange(&mut bridge, &mut chip, &packet(0x1003, &[])));
    let expected = returns(&Model::new(ADDRESS).command(&packet(0x1003, &[]), 0));
    assert_ne!(expected[6] & 1, 0, "the model has it");
    assert_eq!(features[6], expected[6] & !1);
    let allowed = policy::LMP_FEATURES;
    for (((feature, model), chip), allow) in features
        .iter()
        .zip(&expected)
        .zip(chip.features)
        .zip(allowed)
    {
        assert_eq!(*feature, (model | allow) & chip);
    }
    // Extended features: the model's page numbers, maximum 1; page 1 as
    // both have it; page 2 the module's, empty, whatever the controller has.
    for page in [0, 1] {
        let extended = returns(&exchange(&mut bridge, &mut chip, &packet(0x1004, &[page])));
        assert_eq!(extended[..2], [page, 1]);
    }
    let page_2 = returns(&exchange(&mut bridge, &mut chip, &packet(0x1004, &[2])));
    assert_eq!(page_2, [2, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert!(
        chip.received
            .iter()
            .all(|c| opcode(c) != 0x1004 || c[3] < 2),
        "later pages stay the module's"
    );
    // Buffers: the controller's ACL buffers, as long as the transport
    // carries at most; no synchronous ones.
    let buffers = returns(&exchange(&mut bridge, &mut chip, &packet(0x1005, &[])));
    assert_eq!(buffers, [0x00, 0x10, 0, 6, 0, 0, 0]);
    // LE features: LE encryption alone, whatever else the controller has.
    let le = returns(&exchange(&mut bridge, &mut chip, &packet(0x2003, &[])));
    assert_eq!(le, [1, 0, 0, 0, 0, 0, 0, 0]);
    // A controller without a lent command, or encryption, shows neither.
    let mut bare = Chip::new();
    bare.commands[1] &= !(1 << 7);
    bare.features[0] &= !0x04;
    let mut bridge = Bridge::new(ADDRESS);
    let bitmap = returns(&exchange(&mut bridge, &mut bare, &packet(0x1002, &[])));
    assert_eq!(bitmap[1] & 1 << 7, 0, "no Authentication Requested");
    assert_ne!(bitmap[1] & 1, 0, "Accept Connection Request");
    let features = returns(&exchange(&mut bridge, &mut bare, &packet(0x1003, &[])));
    assert_eq!(features[0] & 0x04, 0);
    assert_eq!(bridge.fallen(), None);
}

/// The event filter: vendor events and credits alone go nowhere; inquiry
/// results of each kind, LE meta events, completed packets and the rest
/// reach the guest as they are.
#[test]
fn vendor_events_are_dropped_and_the_radios_events_pass_as_they_are() {
    let mut bridge = Bridge::new(ADDRESS);
    assert!(bridge.chip_event(&[0xff, 3, 0x2a, 1, 2], 0).is_empty());
    assert!(
        bridge
            .chip_event(&[COMMAND_COMPLETE, 3, 1, 0, 0], 0)
            .is_empty()
    );
    let passed = [
        // Inquiry Result, with RSSI, Extended; Inquiry Complete.
        [&[0x02, 15, 1][..], &[7; 14]].concat(),
        [&[0x22, 15, 1][..], &[7; 14]].concat(),
        [&[0x2f, 255, 1][..], &[7; 254]].concat(),
        vec![0x01, 1, 0],
        // An LE meta event.
        vec![0x3e, 3, 0x0c, 0, 0],
    ];
    for event in &passed {
        assert_eq!(
            events(bridge.chip_event(event, 0)),
            core::slice::from_ref(event)
        );
    }
    // Number Of Completed Packets for no connection of the controller's:
    // the guest's flow control is its own.
    assert!(
        bridge
            .chip_event(&[0x13, 5, 1, 0x40, 0, 1, 0], 0)
            .is_empty()
    );
    assert_eq!(bridge.counters().dropped, 3);
    assert_eq!(bridge.counters().passed, passed.len() as u64);
}

/// A guest bus reset drops the command in flight, and the controller's
/// events stay out until the guest's next HCI Reset is answered: the real
/// controller is never reset by USB, so it may still be busy with the old
/// session.
#[test]
fn a_bus_reset_keeps_the_controllers_events_out_until_the_next_reset() {
    let mut bridge = Bridge::new(ADDRESS);
    events(bridge.command(&packet(0xfc01, &[9, 8, 7, 6, 5, 0x42]), 0));
    chip(bridge.command(&packet(0x0c14, &[]), 0));
    bridge.reset();
    assert_eq!(bridge.address(), ADDRESS, "power-on, as the model");
    let result = [&[0x2f, 255, 1][..], &[7; 254]].concat();
    for stale in [complete(0x0c14, 1, 0, &[0; 248]), result.clone()] {
        assert!(bridge.chip_event(&stale, 0).is_empty());
    }
    // A command before the reset is answered; the reset's answer ends it.
    chip(bridge.command(&packet(0x1009, &[]), 0));
    assert_eq!(
        events(bridge.chip_event(&complete(0x1009, 1, 0, &CHIP_ADDRESS), 0)).len(),
        1
    );
    chip(bridge.command(&packet(0x0c03, &[]), 0));
    assert!(bridge.chip_event(&result, 0).is_empty());
    assert_eq!(
        events(bridge.chip_event(&complete(0x0c03, 1, 0, &[]), 0)).len(),
        1
    );
    assert_eq!(
        events(bridge.chip_event(&result, 0)),
        core::slice::from_ref(&result)
    );
    // A new configuration does the same, keeping the shadow's state.
    events(bridge.command(&packet(0xfc01, &[9, 8, 7, 6, 5, 0x42]), 0));
    bridge.resync();
    assert_eq!(bridge.address(), [9, 8, 7, 6, 5, 0x42]);
    assert!(bridge.chip_event(&result, 0).is_empty());
    assert_eq!(bridge.fallen(), None);
}

/// The shadow follows the controller: a procedure the controller ended or
/// refused ends in the shadow too, so a later fallback gives the guest no
/// second end of it; and the controller's address becomes the shadow's.
#[test]
fn the_shadow_follows_the_controllers_procedures_and_address() {
    let inquiry = packet(0x0401, &[0x33, 0x8b, 0x9e, 8, 0]);
    let mut name = CHIP_ADDRESS.to_vec();
    name.extend_from_slice(&[1, 0, 0, 0]);
    let name = packet(0x0419, &name);
    let mut ended = vec![0x07, 255, 0];
    ended.extend_from_slice(&CHIP_ADDRESS);
    ended.resize(257, b'x');
    for (command, end) in [
        (&inquiry, Some(vec![0x01, 1, 0])),
        (&name, Some(ended)),
        // Refused by the controller: Command Disallowed.
        (&inquiry, None),
        (&name, None),
    ] {
        let mut bridge = Bridge::new(ADDRESS);
        chip(bridge.command(command, 0));
        let op = opcode(command);
        match end {
            Some(end) => {
                events(bridge.chip_event(&status(op, 1, 0), 0));
                assert_eq!(events(bridge.chip_event(&end, 0)), [end]);
            }
            None => {
                let refused = events(bridge.chip_event(&status(op, 1, 0x0c), 0));
                assert_eq!(refused, [status(op, 1, 0x0c)]);
            }
        }
        events(bridge.chip_failed(0));
        assert!(events(bridge.advance(u64::MAX)).is_empty(), "{op:#06x}");
    }
    // The address.
    let mut bridge = Bridge::new(ADDRESS);
    events(bridge.command(&packet(0xfc01, &[9, 8, 7, 6, 5, 0x42]), 0));
    chip(bridge.command(&packet(0x1009, &[]), 0));
    events(bridge.chip_event(&complete(0x1009, 1, 0, &CHIP_ADDRESS), 0));
    assert!(bridge.address_differs(), "the guest wrote another");
    events(bridge.chip_failed(0));
    let address = events(bridge.command(&packet(0x1009, &[]), 0));
    assert_eq!(address, [complete(0x1009, 1, 0, &CHIP_ADDRESS)]);
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x1009, &[]), 0));
    events(bridge.chip_event(&complete(0x1009, 1, 0, &CHIP_ADDRESS), 0));
    assert!(!bridge.address_differs(), "the guest wrote none");
}

/// ACL data from the guest for a handle none of the controller's
/// connections has is the shadow's: it returns the buffer. The controller's
/// for a connection the guest was never told of is dropped, whether the
/// bridge forwards, keeps the controller out or fell back.
#[test]
fn acl_for_no_connection_of_the_controllers_is_the_shadows_or_dropped() {
    let mut bridge = Bridge::new(ADDRESS);
    let (steps, local) = bridge.acl(&[0x40, 0x20, 2, 0, 9, 9]);
    assert!(local);
    assert_eq!(events(steps), [vec![0x13, 5, 1, 0x40, 0, 1, 0]]);
    let data = [0x40, 0x20, 1, 0, 7];
    assert!(!bridge.chip_acl(&data));
    bridge.resync();
    assert!(!bridge.chip_acl(&data));
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0c03, &[]), 0));
    events(bridge.chip_event(&complete(0x0c03, 1, 0, &[]), 0));
    assert!(!bridge.chip_acl(&data), "after the reset is answered too");
    events(bridge.chip_failed(0));
    assert!(!bridge.chip_acl(&data));
    assert_eq!(bridge.counters().dropped, 2);
    assert_eq!(bridge.counters().passed, 1, "the reset's answer alone");
}

/// A Hardware Error says the controller's firmware failed: the bridge falls
/// back, the command in flight gets the shadow's answer and the procedures
/// the controller ran end, and the guest, whose controller the model now
/// is, never sees the error.
#[test]
fn a_hardware_error_falls_back_with_the_answer_in_flight() {
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0401, &[0x33, 0x8b, 0x9e, 8, 0]), 0));
    events(bridge.chip_event(&status(0x0401, 1, 0), 0));
    chip(bridge.command(&packet(0x0c14, &[]), 0));
    let steps = events(bridge.chip_event(&[0x10, 1, 0x2a], 0));
    assert_eq!(steps.len(), 2, "{steps:02x?}");
    assert_eq!(steps[0][..6], [COMMAND_COMPLETE, 252, 1, 0x14, 0x0c, 0]);
    assert_eq!(steps[1], [0x01, 1, 0], "the inquiry ends");
    assert!(steps.iter().all(|e| e[0] != 0x10));
    let fallback = bridge.fallen().expect("fell back");
    assert_eq!(
        (fallback.opcode, fallback.cause),
        (Some(0x0c14), Cause::HardwareError(0x2a))
    );
    assert_eq!(
        fallback.to_string(),
        "0x0c14 the host controller reported Hardware Error 0x2a"
    );
    // Nothing reaches the controller again.
    events(bridge.command(&packet(0x0c03, &[]), 0));
    // Between commands, and while the controller is kept out, alike.
    let mut bridge = Bridge::new(ADDRESS);
    bridge.resync();
    assert!(events(bridge.chip_event(&[0x10, 1, 0], 0)).is_empty());
    assert_eq!(
        bridge.fallen().map(|f| (f.opcode, f.cause)),
        Some((None, Cause::HardwareError(0)))
    );
}

/// The log's words for the deadline and the restarts are the constants'.
#[test]
fn the_causes_name_the_deadline_and_restarts_the_bridge_uses() {
    assert_eq!(DEADLINE_MS * FREQUENCY_HZ, DEADLINE * 1000);
    assert_eq!(
        Cause::Timeout.to_string(),
        alloc::format!("no answer in {LAST_DEADLINE_MS} ms")
    );
    assert!(
        Cause::Restarted
            .to_string()
            .contains(&alloc::format!("bring-up again {RESTARTS} times after"))
    );
}

/// A fallback ends what the controller was running: the guest saw the
/// procedure start, and the shadow's own end may already have passed while
/// the bridge forwarded. Each ends exactly once.
#[test]
fn a_fallback_ends_the_procedures_the_controller_was_running() {
    // An inquiry the controller runs past the shadow's end.
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0401, &[0x33, 0x8b, 0x9e, 1, 0]), 0));
    events(bridge.chip_event(&status(0x0401, 1, 0), 10));
    let shadow_end = bridge.shadow.deadline().expect("the shadow's inquiry");
    assert!(events(bridge.advance(shadow_end)).is_empty(), "discarded");
    let ended = events(bridge.chip_failed(shadow_end + 1));
    assert_eq!(ended, [vec![0x01, 1, 0]]);
    assert!(events(bridge.advance(u64::MAX)).is_empty(), "once");
    // A name request, ended with Page Timeout, and an inquiry the shadow
    // still runs, ended once, now.
    let mut bridge = Bridge::new(ADDRESS);
    let mut name = CHIP_ADDRESS.to_vec();
    name.extend_from_slice(&[1, 0, 0, 0]);
    chip(bridge.command(&packet(0x0419, &name), 0));
    events(bridge.chip_event(&status(0x0419, 1, 0), 0));
    chip(bridge.command(&packet(0x0401, &[0x33, 0x8b, 0x9e, 8, 0]), 0));
    events(bridge.chip_event(&status(0x0401, 1, 0), 0));
    let mut timeout = vec![0x07, 255, 0x04];
    timeout.extend_from_slice(&CHIP_ADDRESS);
    timeout.resize(257, 0);
    let ended = events(bridge.chip_failed(0));
    assert_eq!(ended, [timeout, vec![0x01, 1, 0]]);
    assert!(events(bridge.advance(u64::MAX)).is_empty(), "once");
    // Procedures the controller ended, cancelled or refused end nothing.
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0401, &[0x33, 0x8b, 0x9e, 8, 0]), 0));
    events(bridge.chip_event(&status(0x0401, 1, 0), 0));
    chip(bridge.command(&packet(0x0402, &[]), 0));
    events(bridge.chip_event(&complete(0x0402, 1, 0, &[]), 0));
    chip(bridge.command(&packet(0x0419, &name), 0));
    events(bridge.chip_event(&status(0x0419, 1, 0x0c), 0));
    assert!(events(bridge.chip_failed(0)).is_empty());
    assert!(events(bridge.advance(u64::MAX)).is_empty());
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0401, &[0x33, 0x8b, 0x9e, 8, 0]), 0));
    events(bridge.chip_event(&status(0x0401, 1, 0), 0));
    events(bridge.chip_event(&[0x01, 1, 0], 0));
    chip(bridge.command(&packet(0x0419, &name), 0));
    events(bridge.chip_event(&status(0x0419, 1, 0), 0));
    let mut named = vec![0x07, 255, 0];
    named.extend_from_slice(&CHIP_ADDRESS);
    named.resize(257, b'x');
    events(bridge.chip_event(&named, 0));
    assert!(events(bridge.chip_failed(0)).is_empty());
    assert!(events(bridge.advance(u64::MAX)).is_empty());
}

/// bluetoothd restarts, and its next instance resets its controller, when
/// it rejects even a well-formed answer (reason 108), and Setup's first
/// screen waits for it: the first command of a second restarted bring-up
/// after the start-up falls back, so the model answers it.
#[test]
fn bluetoothd_restarting_twice_after_its_start_up_falls_back() {
    let mut bridge = Bridge::new(ADDRESS);
    let reset = packet(0x0c03, &[]);
    let mask = packet(0x0c01, &[0xff; 8]);
    // The start-up, then one restart: each a reset and the session's first
    // command, all the controller's.
    for _ in 0..2 {
        chip(bridge.command(&reset, 0));
        events(bridge.chip_event(&complete(0x0c03, 1, 0, &[]), 0));
        chip(bridge.command(&mask, 0));
        events(bridge.chip_event(&complete(0x0c01, 1, 0, &[]), 0));
    }
    assert_eq!((bridge.fallen(), bridge.counters().restarts), (None, 1));
    // The second restart's reset still reaches the controller; the command
    // after it is the model's, as is everything after.
    chip(bridge.command(&reset, 0));
    events(bridge.chip_event(&complete(0x0c03, 1, 0, &[]), 0));
    assert_eq!(bridge.fallen(), None);
    assert_eq!(
        events(bridge.command(&mask, 0)),
        [complete(0x0c01, 1, 0, &[])]
    );
    let fallback = bridge.fallen().expect("fell back");
    assert_eq!(
        (fallback.opcode, fallback.cause),
        (Some(0x0c01), Cause::Restarted)
    );
    assert_eq!(
        fallback.to_string(),
        "0x0c01 bluetoothd began its bring-up again 2 times after its start-up, \
         each after a session it left with no reset, as it does when it rejects \
         the bring-up"
    );
    assert_eq!(
        (bridge.counters().restarts, bridge.counters().power_cycles),
        (2, 0)
    );
    events(bridge.command(&packet(0x1009, &[]), 0));
    events(bridge.command(&reset, 0));
    // Resets before the controller answered one are the start-up's own.
    let mut bridge = Bridge::new(ADDRESS);
    for _ in 0..3 {
        chip(bridge.command(&reset, 0));
        bridge.resync();
        // Its late answer, stale now, gives the controller's credit back.
        assert!(
            bridge
                .chip_event(&complete(0x0c03, 1, 0, &[]), 0)
                .is_empty()
        );
    }
    assert_eq!((bridge.fallen(), bridge.counters().restarts), (None, 0));
}

/// bluetoothd powering the controller off is an HCI Reset that ends its
/// session, and powering it on the next session's reset: neither is a
/// restart, however often the user turns Bluetooth off and on, and the
/// controller stays lent. A restart among them still counts.
#[test]
fn bluetoothd_powering_the_controller_off_and_on_is_no_restart() {
    let mut bridge = Bridge::new(ADDRESS);
    let reset = packet(0x0c03, &[]);
    let mask = packet(0x0c01, &[0xff; 8]);
    let send = |bridge: &mut Bridge, command: &[u8]| {
        let sent = chip(bridge.command(command, 0));
        let answer = events(bridge.chip_event(&complete(opcode(&sent), 1, 0, &[]), 0));
        assert_eq!(answer, [complete(opcode(&sent), 1, 0, &[])]);
    };
    // The start-up, then three power cycles: off, then on with a session.
    send(&mut bridge, &reset);
    send(&mut bridge, &mask);
    for _ in 0..3 {
        send(&mut bridge, &reset);
        send(&mut bridge, &reset);
        send(&mut bridge, &mask);
    }
    assert_eq!(bridge.fallen(), None);
    assert_eq!(
        (bridge.counters().restarts, bridge.counters().power_cycles),
        (0, 3)
    );
    // A restart (a session left with no reset), a power cycle, and a
    // second restart: the model answers the command after its reset.
    send(&mut bridge, &reset);
    send(&mut bridge, &mask);
    assert_eq!(bridge.counters().restarts, 1);
    send(&mut bridge, &reset);
    send(&mut bridge, &reset);
    send(&mut bridge, &mask);
    assert_eq!(bridge.fallen(), None);
    send(&mut bridge, &reset);
    assert_eq!(
        events(bridge.command(&mask, 0)),
        [complete(0x0c01, 1, 0, &[])]
    );
    assert_eq!(bridge.fallen().map(|f| f.cause), Some(Cause::Restarted));
    assert_eq!(
        (bridge.counters().restarts, bridge.counters().power_cycles),
        (2, 4)
    );
}

/// bluetoothd leaving a session that came up, a connection having opened
/// on the controller for it, with no reset ended while it ran, as a crash
/// ends it: its next instance's bring-up is a late restart, however often,
/// and the controller stays lent. A session that never came up still
/// counts, and the second such restart is the model's.
#[test]
fn bluetoothd_leaving_a_session_that_came_up_is_no_restart() {
    let mut bridge = Bridge::new(ADDRESS);
    let reset = packet(0x0c03, &[]);
    let mask = packet(0x0c01, &[0xff; 8]);
    let send = |bridge: &mut Bridge, command: &[u8]| {
        let sent = chip(bridge.command(command, 0));
        let answer = events(bridge.chip_event(&complete(opcode(&sent), 1, 0, &[]), 0));
        assert_eq!(answer, [complete(opcode(&sent), 1, 0, &[])]);
    };
    // A connection the controller opened for the session.
    let connected = [0x03, 11, 0, 0x0b, 0, 1, 2, 3, 4, 5, 6, 1, 0];
    // The start-up, left before it came up: one restart.
    send(&mut bridge, &reset);
    send(&mut bridge, &mask);
    send(&mut bridge, &reset);
    send(&mut bridge, &mask);
    assert_eq!(bridge.counters().restarts, 1);
    // Three sessions that came up, each left with no reset.
    for _ in 0..3 {
        assert_eq!(events(bridge.chip_event(&connected, 0)), [connected]);
        send(&mut bridge, &reset);
        send(&mut bridge, &mask);
    }
    assert_eq!(bridge.fallen(), None);
    let counters = bridge.counters();
    assert_eq!(
        (
            counters.restarts,
            counters.late_restarts,
            counters.power_cycles
        ),
        (1, 3, 0)
    );
    let notes: Vec<_> = bridge
        .take_notes()
        .iter()
        .map(|note| alloc::format!("{note}"))
        .collect();
    assert_eq!(
        notes.last().map(|note| note.as_str()),
        Some(
            "session: bluetoothd began the controller's bring-up again after a session \
             that came up (its LE scan or a connection ran) and ended with no reset (3 \
             this boot): it ended while it ran, which is no rejection of the bring-up, \
             so the controller stays lent"
        )
    );
    // A session that never came up: the second restart is the model's.
    send(&mut bridge, &reset);
    assert_eq!(
        events(bridge.command(&mask, 0)),
        [complete(0x0c01, 1, 0, &[])]
    );
    assert_eq!(bridge.fallen().map(|f| f.cause), Some(Cause::Restarted));
    assert_eq!(bridge.counters().restarts, 2);
}

/// The controller's own command credits: a forwarded command waits until
/// the controller has one, and falls back at its deadline if none comes.
#[test]
fn a_command_waits_for_the_controllers_credit() {
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x0c03, &[]), 0));
    // Answered with no credit left; the guest still sees one.
    let answer = events(bridge.chip_event(&complete(0x0c03, 0, 0, &[]), 0));
    assert_eq!(answer, [complete(0x0c03, 1, 0, &[])]);
    let mask = packet(0x0c01, &[0xff; 8]);
    assert!(bridge.command(&mask, 0).is_empty(), "held for a credit");
    assert!(bridge.busy());
    // Credits alone give one back: the command goes.
    assert_eq!(
        chip(bridge.chip_event(&[COMMAND_COMPLETE, 3, 1, 0, 0], 0)),
        mask
    );
    events(bridge.chip_event(&complete(0x0c01, 0, 0, &[]), 0));
    // A Command Status gives credits too.
    let address = packet(0x1009, &[]);
    assert!(bridge.command(&address, 0).is_empty());
    assert_eq!(chip(bridge.chip_event(&status(0x0000, 1, 0), 0)), address);
    events(bridge.chip_event(&complete(0x1009, 0, 0, &CHIP_ADDRESS), 0));
    // None comes: the deadline falls back.
    assert!(bridge.command(&packet(0x0c14, &[]), 10).is_empty());
    assert!(bridge.advance(10 + DEADLINE).is_empty());
    let answer = events(bridge.advance(10 + LAST_DEADLINE));
    assert_eq!(answer[0][3..6], [0x14, 0x0c, 0]);
    assert_eq!(bridge.fallen().unwrap().cause, Cause::Timeout);
}

/// A command the model lacks goes to the controller and never to the
/// shadow, so the log names no unknown command for it; its answer must
/// have the specification's shape, or the bridge falls back with the
/// refusal in that shape.
#[test]
fn a_lent_command_answered_out_of_shape_falls_back_with_its_refusal() {
    let peer = [0x10, 0xa7, 0xb8, 0x30, 0x31, 0x32];
    let confirm = packet(0x042c, &peer);
    let mut bridge = Bridge::new(ADDRESS);
    assert_eq!(chip(bridge.command(&confirm, 0)), confirm);
    let answer = events(bridge.chip_event(&complete(0x042c, 1, 0, &peer), 0));
    assert_eq!(answer, [complete(0x042c, 1, 0, &peer)]);
    // A controller's own error passes, in shape.
    chip(bridge.command(&confirm, 0));
    let answer = events(bridge.chip_event(&complete(0x042c, 1, 0x02, &peer), 0));
    assert_eq!(answer, [complete(0x042c, 1, 0x02, &peer)]);
    assert!(bridge.take_unknown().is_empty(), "the shadow never saw it");
    assert_eq!(bridge.fallen(), None);
    // Out of shape: five address bytes, or a Command Status.
    for wrong in [complete(0x042c, 1, 0, &peer[..5]), status(0x042c, 1, 0)] {
        let mut bridge = Bridge::new(ADDRESS);
        chip(bridge.command(&confirm, 0));
        let answer = events(bridge.chip_event(&wrong, 0));
        assert_eq!(answer, [complete(0x042c, 1, 0x02, &peer)]);
        assert_eq!(bridge.fallen().unwrap().cause, Cause::Malformed);
    }
    // Every lent command's refusal has its shape, and none is the model's.
    for &(opcode, _, _, length, shape) in policy::LENT {
        assert!(!model::implements(opcode), "{opcode:#06x}");
        let command = packet(opcode, &vec![0x42; usize::from(length)]);
        let refusal = policy::refusal(&command, shape);
        let completion = Completion::of(&refusal).expect("a completion");
        assert_eq!((completion.opcode, completion.status), (opcode, 0x02));
        match shape {
            policy::Shape::Status => assert_eq!(completion.code, COMMAND_STATUS),
            policy::Shape::Complete { echo, more } => {
                let echo = usize::from(echo);
                assert_eq!(completion.returns.len(), echo + usize::from(more));
                assert!(completion.returns[..echo].iter().all(|&b| b == 0x42));
            }
        }
    }
}

/// The controller's address, once Read BD_ADDR gave it, is the guest's
/// after a bus reset too, and after a fallback that follows one.
#[test]
fn the_controllers_address_stays_the_guests_over_a_bus_reset() {
    let mut bridge = Bridge::new(ADDRESS);
    chip(bridge.command(&packet(0x1009, &[]), 0));
    events(bridge.chip_event(&complete(0x1009, 1, 0, &CHIP_ADDRESS), 0));
    bridge.reset();
    assert_eq!(bridge.address(), CHIP_ADDRESS);
    events(bridge.chip_failed(0));
    let address = events(bridge.command(&packet(0x1009, &[]), 0));
    assert_eq!(address, [complete(0x1009, 1, 0, &CHIP_ADDRESS)]);
    // Built with the controller's address, the bridge has it from the
    // start, even when it falls back before the guest reads it.
    let mut bridge = Bridge::new(CHIP_ADDRESS);
    events(bridge.chip_failed(0));
    let address = events(bridge.command(&packet(0x1009, &[]), 0));
    assert_eq!(address, [complete(0x1009, 1, 0, &CHIP_ADDRESS)]);
}

/// The guest's random address reaches the controller when the shadow takes
/// it; a scan change cut short stops the controller's scan first; one the
/// shadow refuses (the guest scans) stays the shadow's.
#[test]
fn the_random_address_reaches_the_controller_its_scan_stopped_first() {
    let random = [1, 2, 3, 4, 5, 0xc6];
    let set = packet(0x2005, &random);
    let mut bridge = Bridge::new(ADDRESS);
    assert_eq!(chip(bridge.command(&set, 0)), set);
    let answer = events(bridge.chip_event(&complete(0x2005, 1, 0, &[]), 0));
    assert_eq!(answer, [complete(0x2005, 1, 0, &[])]);
    // The guest's scan runs on the controller.
    let mut bridge = Bridge::new(ADDRESS);
    let parameters = chip(bridge.command(&packet(0x200c, &[1, 0]), 0));
    assert_eq!(opcode(&parameters), 0x200b);
    let enable = chip(bridge.chip_event(&complete(0x200b, 1, 0, &[]), 0));
    assert_eq!(enable, packet(0x200c, &[1, 0]));
    events(bridge.chip_event(&complete(0x200c, 1, 0, &[]), 0));
    // While it scans the shadow refuses the address: the controller is
    // not asked.
    let refused = events(bridge.command(&set, 0));
    assert_eq!(refused, [complete(0x2005, 1, 0x0c, &[])]);
    // A stop cut short leaves the controller's scan unknown: the address
    // stops it first.
    assert_eq!(
        chip(bridge.command(&packet(0x200c, &[0, 0]), 0)),
        packet(0x200c, &[0, 0])
    );
    bridge.resync();
    assert_eq!(chip(bridge.command(&set, 0)), packet(0x200c, &[0, 0]));
    let next = chip(bridge.chip_event(&complete(0x200c, 1, 0, &[]), 0));
    assert_eq!(next, set);
    let answer = events(bridge.chip_event(&complete(0x2005, 1, 0, &[]), 0));
    assert_eq!(answer, [complete(0x2005, 1, 0, &[])]);
    assert_eq!(bridge.fallen(), None);
}

/// No lent command is a vendor one or one the model lists, and its bit is
/// on no other command.
#[test]
fn the_lent_commands_are_standard_ones_the_model_lacks() {
    let bitmap = model::supported_commands();
    for (index, &(opcode, octet, bit, _, _)) in policy::LENT.iter().enumerate() {
        assert!(!policy::vendor(opcode));
        assert!(!model::implements(opcode), "{opcode:#06x}");
        assert_eq!(bitmap[usize::from(octet)] & 1 << bit, 0, "{opcode:#06x}");
        for &(other, other_octet, other_bit, _, _) in &policy::LENT[index + 1..] {
            assert_ne!(other, opcode);
            assert_ne!((other_octet, other_bit), (octet, bit), "{opcode:#06x}");
        }
        for &(other, other_octet, other_bit, _, _) in policy::FORWARDED {
            assert_ne!(
                (other_octet, other_bit),
                (octet, bit),
                "{opcode:#06x} {other:#06x}"
            );
        }
    }
}

/// Whatever the controller sends, cut short, padded or garbled, the bridge
/// never panics: a lent boot is every boot with input.
#[test]
fn malformed_events_and_data_from_the_controller_never_panic() {
    let codes = [
        0x03, 0x04, 0x05, 0x06, 0x08, 0x12, 0x13, 0x14, 0x16, 0x17, 0x18, 0x2c, 0x30, 0x31, 0x32,
        0x33, 0x34, 0x36, 0x3b, 0x3e,
    ];
    for code in codes {
        for length in 0..=24u8 {
            for actual in [0, 1, 3, usize::from(length), usize::from(length) + 2] {
                let mut bridge = Bridge::new(ADDRESS);
                let mut event = vec![code, length];
                event.extend((0..actual).map(|n| n as u8));
                bridge.chip_event(&event, 0);
                // LE subevents too.
                if code == 0x3e && actual > 0 {
                    for subevent in 0..=0x0d {
                        event[2] = subevent;
                        bridge.chip_event(&event, 0);
                    }
                }
                bridge.take_notes();
            }
        }
    }
    let mut bridge = Bridge::new(ADDRESS);
    let complete = [0x03, 11, 0, 0x0b, 0, 1, 2, 3, 4, 5, 6, 1, 0];
    events(bridge.chip_event(&complete, 0));
    for data in [
        &[][..],
        &[0x0b],
        &[0x0b, 0x20],
        &[0x0b, 0x20, 9, 0, 1],
        &[0x0b, 0x20, 5, 0, 1, 0, 6, 0, 1],
    ] {
        bridge.chip_acl(data);
    }
    for data in [
        &[0x0b, 0x20, 0, 0][..],
        &[0x0b, 0x10, 1, 0, 6],
        &[0x0b, 0x20, 5, 0, 1, 0, 6, 0, 5],
    ] {
        bridge.acl(data);
    }
    assert_eq!(bridge.fallen(), None);
}

/// Music to headphones needs the controller's multi-slot and EDR packets: a
/// link of one-slot basic-rate packets carries about 170 kbit/s, below an
/// SBC stream's 328, and bluetoothd asks only for the packet types it reads
/// the controller has. It manages sniff and role switch on every audio
/// link. So the guest is shown each of these the controller has, and still
/// no voice feature (SCO, eSCO, their codecs): the function carries no
/// synchronous data.
#[test]
fn the_guest_is_shown_the_controllers_audio_link_features_and_no_voice() {
    for mut chip in [Chip::new(), Chip::intel()] {
        let mut bridge = Bridge::new(ADDRESS);
        let f = returns(&exchange(&mut bridge, &mut chip, &packet(0x1003, &[])));
        // 3- and 5-slot packets, encryption, role switch, sniff; EDR ACL
        // at 2 and 3 Mb/s: both controllers have them.
        assert_eq!(f[0] & 0xa7, 0xa7, "{f:02x?}");
        assert_eq!(f[3] & 0x06, 0x06, "{f:02x?}");
        // And the 3- and 5-slot EDR packets, sniff subrating and pause
        // encryption, as far as the controller has them.
        for (octet, shown) in [(0, 0xa7), (3, 0x06), (4, 0x80), (5, 0x07)] {
            assert_eq!(f[octet] & shown, chip.features[octet] & shown, "{f:02x?}");
        }
        // No voice: SCO, HV2, HV3, u-law, A-law (11-15), CVSD and
        // transparent SCO (16, 19), EV3-EV5 (31-33), EDR eSCO (45-47).
        assert_eq!(f[1] & 0xf8, 0, "{f:02x?}");
        assert_eq!(f[2] & 0x09, 0, "{f:02x?}");
        assert_eq!(f[3] & 0x80, 0, "{f:02x?}");
        assert_eq!(f[4] & 0x03, 0, "{f:02x?}");
        assert_eq!(f[5] & 0xe0, 0, "{f:02x?}");
        // Page 0 of the extended features says the same.
        let page = returns(&exchange(&mut bridge, &mut chip, &packet(0x1004, &[0])));
        assert_eq!(page[2..], f[..]);
    }
    // A basic-rate controller without them shows none.
    let mut bare = Chip::new();
    bare.features[0] &= !0xa3;
    bare.features[3] &= !0x06;
    bare.features[4] &= !0x80;
    bare.features[5] &= !0x07;
    let mut bridge = Bridge::new(ADDRESS);
    let f = returns(&exchange(&mut bridge, &mut bare, &packet(0x1003, &[])));
    assert_eq!(
        (f[0] & 0xa3, f[3] & 0x06, f[4] & 0x80, f[5] & 0x07),
        (0, 0, 0, 0)
    );
    assert_eq!(bridge.fallen(), None);
}

/// The commands macOS sends on an audio link and on a phone's are lent:
/// sniff and its subrating, role switch, the link's flush timeout, flush,
/// flow specification and QoS, its power, quality, failed contacts and
/// channel map; a link key change, an encryption refresh, a refused OOB
/// request and keypress notifications. Each goes to the controller with
/// its specification's parameter length and comes back in its shape.
#[test]
fn audio_and_phone_link_commands_are_lent_in_their_shapes() {
    use policy::Shape::{Complete, Status};
    let lent = [
        (0x0803, 10, Status),
        (0x0804, 2, Status),
        (0x0807, 20, Status),
        (0x080b, 7, Status),
        (0x0810, 21, Status),
        (0x0811, 8, Complete { echo: 2, more: 0 }),
        (0x0c08, 2, Complete { echo: 2, more: 0 }),
        (0x0c27, 2, Complete { echo: 2, more: 2 }),
        (0x0c28, 4, Complete { echo: 2, more: 0 }),
        (0x0c2d, 3, Complete { echo: 2, more: 1 }),
        (0x1401, 2, Complete { echo: 2, more: 2 }),
        (0x1403, 2, Complete { echo: 2, more: 1 }),
        (0x1406, 2, Complete { echo: 2, more: 11 }),
        (0x0415, 2, Status),
        (0x0c53, 2, Status),
        (0x0433, 6, Complete { echo: 6, more: 0 }),
        (0x0c60, 7, Complete { echo: 6, more: 0 }),
    ];
    for (opcode, length, shape) in lent {
        let command = packet(opcode, &vec![0; length]);
        let (to_chip, kind) = policy::forward(&command).unwrap_or_else(|| panic!("{opcode:#06x}"));
        assert_eq!(to_chip.bytes(), command, "{opcode:#06x}");
        assert_eq!(kind, policy::Forward::Lent(shape), "{opcode:#06x}");
        assert!(policy::forward(&packet(opcode, &vec![0; length + 1])).is_none());
    }
}

/// A peer's voice link, SCO or eSCO (a headset's call audio and
/// microphone): the function carries no synchronous data, so the bridge
/// rejects the request on the controller at once, Connection Rejected due
/// to Limited Resources, and the guest sees neither the request nor the
/// link's end. macOS keeps the device for music, and nothing waits for the
/// Connection Accept Timeout. A request that arrives while a command of the
/// guest's is in flight waits its turn; the guest's next command waits for
/// the reject; an ACL request reaches the guest as before.
#[test]
fn a_peers_voice_link_is_refused_on_the_controller_and_never_reaches_the_guest() {
    let peer = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
    let request = |link: u8| {
        let mut event = vec![0x04, 10];
        event.extend_from_slice(&peer);
        event.extend_from_slice(&[0x04, 0x04, 0x24, link]);
        event
    };
    let mut reason = peer.to_vec();
    reason.push(0x0d);
    let reject = packet(0x042a, &reason);
    let mut bridge = Bridge::new(ADDRESS);
    bridge.take_notes();
    assert_eq!(chip(bridge.chip_event(&request(2), 0)), reject);
    // The guest's command waits behind the bridge's own.
    let read = packet(0x1009, &[]);
    assert!(bridge.command(&read, 1).is_empty());
    assert_eq!(chip(bridge.chip_event(&status(0x042a, 1, 0), 2)), read);
    let mut ended = vec![0x2c, 17, 0x0d, 0, 0];
    ended.extend_from_slice(&peer);
    ended.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 3]);
    assert!(events(bridge.chip_event(&ended, 3)).is_empty());
    assert_eq!(
        events(bridge.chip_event(&complete(0x1009, 1, 0, &CHIP_ADDRESS), 4)),
        [complete(0x1009, 1, 0, &CHIP_ADDRESS)]
    );
    // An SCO request while a command is in flight: rejected after it.
    let read = packet(0x1009, &[]);
    assert_eq!(chip(bridge.command(&read, 5)), read);
    assert!(bridge.chip_event(&request(0), 6).is_empty());
    let steps = bridge.chip_event(&complete(0x1009, 1, 0, &CHIP_ADDRESS), 7);
    assert!(
        matches!(&steps[..], [Step::Guest(answer), Step::Chip(command)]
            if *answer == complete(0x1009, 1, 0, &CHIP_ADDRESS) && command.bytes() == reject),
        "{steps:02x?}"
    );
    assert!(events(bridge.chip_event(&status(0x042a, 1, 0), 8)).is_empty());
    // Its end as a Connection Complete of an SCO link.
    let mut ended = vec![0x03, 11, 0x0d, 0, 0];
    ended.extend_from_slice(&peer);
    ended.extend_from_slice(&[0, 0]);
    assert!(events(bridge.chip_event(&ended, 9)).is_empty());
    // An ACL request is the guest's.
    assert_eq!(events(bridge.chip_event(&request(1), 10)), [request(1)]);
    assert_eq!(bridge.counters().voice_refused, 2);
    assert_eq!(bridge.fallen(), None);
    let notes: Vec<_> = bridge
        .take_notes()
        .iter()
        .map(alloc::string::ToString::to_string)
        .collect();
    let voice: Vec<_> = notes.iter().filter(|n| n.starts_with("voice: ")).collect();
    assert_eq!(voice.len(), 2, "{notes:?}");
    assert!(voice[0].contains("peer=60:50:40:..:..:10"), "{}", voice[0]);
    assert!(
        voice[0].contains("(eSCO)") && voice[1].contains("(SCO)"),
        "{voice:?}"
    );
}

/// A fallback while the bridge's own reject is in flight gives the guest
/// nothing for it: the guest never asked.
#[test]
fn a_fallback_during_a_voice_reject_gives_the_guest_nothing_for_it() {
    let mut bridge = Bridge::new(ADDRESS);
    let mut request = vec![0x04, 10, 1, 2, 3, 4, 5, 6, 0x04, 0x04, 0x24, 2];
    assert_eq!(opcode(&chip(bridge.chip_event(&request, 0))), 0x042a);
    assert!(events(bridge.advance(DEADLINE)).is_empty());
    assert_eq!(bridge.fallen(), None);
    assert!(events(bridge.advance(LAST_DEADLINE)).is_empty());
    assert_eq!(bridge.fallen().map(|f| f.cause), Some(Cause::Timeout));
    // Afterwards nothing goes to the controller.
    request[11] = 0;
    assert!(bridge.chip_event(&request, DEADLINE + 1).is_empty());
}

/// Headphones' profiles show in the log: a classic connection's L2CAP
/// signalling both ways, and once macOS's AVDTP channel is open, its
/// signals; after the disconnection the channel is gone.
#[test]
fn a_connections_l2cap_signalling_and_avdtp_signals_are_logged() {
    let mut bridge = Bridge::new(ADDRESS);
    let mut connected = vec![0x03, 11, 0, 0x33, 0x00];
    connected.extend_from_slice(&[1, 2, 3, 4, 5, 6, ACL_LINK, 0]);
    bridge.chip_event(&connected, 0);
    bridge.take_notes();
    // The guest asks for AVDTP on its channel 0x0040; the peer accepts
    // with its 0x0041 and discovers the guest's endpoints.
    let request = [
        0x33, 0x20, 12, 0, 8, 0, 1, 0, 0x02, 1, 4, 0, 0x19, 0, 0x40, 0,
    ];
    let (steps, local) = bridge.acl(&request);
    assert!(!local);
    assert_eq!(steps, [Step::ChipAcl(request.to_vec())]);
    let response = [
        0x33, 0x20, 16, 0, 12, 0, 1, 0, 0x03, 1, 8, 0, 0x41, 0, 0x40, 0, 0, 0, 0, 0,
    ];
    assert!(bridge.chip_acl(&response));
    assert!(bridge.chip_acl(&[0x33, 0x20, 6, 0, 2, 0, 0x40, 0, 0x10, 0x01]));
    let lines: Vec<alloc::string::String> = bridge
        .take_notes()
        .iter()
        .map(alloc::string::ToString::to_string)
        .collect();
    assert_eq!(
        lines,
        [
            "l2cap: from the guest handle=0x0033 connection request psm=0x0019 (AVDTP) \
             source=0x0040",
            "l2cap: from the peer handle=0x0033 connection response destination=0x0041 \
             source=0x0040 result=0x0000 (success) status=0x0000",
            "avdtp: from the peer handle=0x0033 discover command",
        ]
    );
    bridge.chip_event(&[0x05, 4, 0, 0x33, 0x00, 0x13], 0);
    bridge.take_notes();
    bridge.chip_event(&connected, 0);
    assert!(bridge.chip_acl(&[0x33, 0x20, 6, 0, 2, 0, 0x40, 0, 0x10, 0x01]));
    assert_eq!(bridge.take_notes().len(), 1, "the connection's line alone");
}

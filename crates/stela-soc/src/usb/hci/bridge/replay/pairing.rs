//! Milestone 3 through the whole path: the guest's function, the owner's
//! link and the scripted controller. A classic keyboard pairs with Secure
//! Simple Pairing, a known one reconnects with its stored key, an LE mouse
//! connects, pairs over SMP and encrypts, the data of each crosses both
//! ways under the controller's buffers, and a fallback in the middle of a
//! connection leaves bluetoothd nothing to wait on.
use super::*;
use crate::usb::hci::{ACL_IN, ACL_OUT};

/// The guest's Create Connection to `peer`: DM1-DH5 packets, R1, no clock
/// offset, role switch allowed.
fn create_connection(peer: [u8; 6]) -> Vec<u8> {
    let mut p = peer.to_vec();
    p.extend_from_slice(&[0x18, 0xcc, 0x01, 0x00, 0x00, 0x00, 0x01]);
    packet(0x0405, &p)
}

/// The guest's LE Create Connection to the random-address `peer`, from its
/// own random address.
fn le_create_connection(peer: [u8; 6]) -> Vec<u8> {
    let mut p = vec![0x60, 0, 0x30, 0, 0, 1];
    p.extend_from_slice(&peer);
    p.extend_from_slice(&[1, 0x18, 0, 0x28, 0, 0, 0, 0xf4, 1, 0, 0, 0, 0]);
    packet(0x200d, &p)
}

fn handle_command(opcode: u16, handle: u16, more: &[u8]) -> Vec<u8> {
    let mut p = handle.to_le_bytes().to_vec();
    p.extend_from_slice(more);
    packet(opcode, &p)
}

fn address_command(opcode: u16, peer: [u8; 6], more: &[u8]) -> Vec<u8> {
    let mut p = peer.to_vec();
    p.extend_from_slice(more);
    packet(opcode, &p)
}

/// An L2CAP basic frame on `handle`'s `channel`, a start fragment.
fn l2cap(handle: u16, channel: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = (handle | 0x2000).to_le_bytes().to_vec();
    packet.extend_from_slice(&(4 + payload.len() as u16).to_le_bytes());
    packet.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    packet.extend_from_slice(&channel.to_le_bytes());
    packet.extend_from_slice(payload);
    packet
}

/// The codes of `events`.
fn codes(events: &[Vec<u8>]) -> Vec<u8> {
    events.iter().map(|e| e[0]).collect()
}

/// The event of `events` with `code`, the first.
fn find(events: &[Vec<u8>], code: u8) -> Vec<u8> {
    events
        .iter()
        .find(|e| e[0] == code)
        .unwrap_or_else(|| panic!("no event {code:#04x} in {events:02x?}"))
        .clone()
}

impl Rig {
    /// The guest sends ACL `data` on its bulk OUT pipe.
    fn acl_out(&mut self, data: &[u8]) {
        for chunk in data.chunks(512) {
            let mut chunk = chunk.to_vec();
            let reply = self.hci.packet(ACL_OUT, Token::Out, &mut chunk).unwrap();
            assert!(matches!(reply, Reply::Ack(n) if n == chunk.len()));
        }
    }

    /// The ACL packets the guest reads now, each in its USB packets.
    fn acl_in(&mut self) -> Vec<Vec<u8>> {
        let (mut packets, mut packet) = (Vec::new(), Vec::new());
        loop {
            let mut buffer = [0; 512];
            let Reply::Ack(n) = self.hci.packet(ACL_IN, Token::In, &mut buffer).unwrap() else {
                return packets;
            };
            packet.extend_from_slice(&buffer[..n]);
            if n < buffer.len() {
                packets.push(core::mem::take(&mut packet));
            }
        }
    }

    /// The pairing log's lines so far.
    fn notes(&mut self) -> Vec<alloc::string::String> {
        self.hci
            .take_notes()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    /// A classic connection to `peer`, the controller's: its handle.
    fn connect(&mut self, peer: [u8; 6]) -> u16 {
        let mut events = self.command(&create_connection(peer));
        assert_eq!(events[0], [0x0f, 4, 0, 1, 0x05, 0x04]);
        events.extend(self.run(30));
        let complete = find(&events, 0x03);
        assert_eq!(complete[2], 0, "connected: {complete:02x?}");
        u16::from_le_bytes([complete[3], complete[4]])
    }

    /// An LE connection to `peer`, from the guest's random address: its
    /// handle.
    fn le_connect(&mut self, peer: [u8; 6]) -> u16 {
        let random = [0x31, 0x32, 0x33, 0x34, 0x35, 0xc6];
        let answer = self.command(&packet(0x2005, &random));
        assert_eq!(answer, [vec![0x0e, 4, 1, 0x05, 0x20, 0]]);
        assert_eq!(self.chip.random_address, Some(random));
        let mut events = self.command(&le_create_connection(peer));
        assert_eq!(events[0], [0x0f, 4, 0, 1, 0x0d, 0x20]);
        events.extend(self.run(30));
        let complete = find(&events, 0x3e);
        assert_eq!(complete[2..4], [0x01, 0], "connected: {complete:02x?}");
        u16::from_le_bytes([complete[4], complete[5]])
    }
}

/// A classic keyboard that has never paired: macOS pages it, asks to
/// authenticate, has no key, and runs Secure Simple Pairing as Just Works
/// (IO capabilities both ways, the user's confirmation), then encrypts.
/// Every event of it reaches macOS, every reply reaches the controller,
/// with one command credit each, no vendor command and no fallback; the
/// keyboard's reports reach macOS and macOS's data the keyboard, each
/// packet's buffer coming back; then macOS disconnects. The pairing log
/// names each step and never the key or the value compared.
#[test]
fn a_classic_keyboard_pairs_with_secure_simple_pairing_and_its_data_cross() {
    let keyboard = Responder::new(7, "Keyboard", true);
    let peer = keyboard.address;
    let mut chip = Chip::new();
    chip.air = vec![keyboard];
    let mut rig = Rig::started(chip);
    rig.hci.take_notes();
    let handle = rig.connect(peer);
    let mut events = rig.command(&handle_command(0x0411, handle, &[]));
    assert_eq!(events[0], [0x0f, 4, 0, 1, 0x11, 0x04]);
    events.extend(rig.run(30));
    assert_eq!(codes(&events[1..]), [0x17], "Link Key Request");
    let mut events = rig.command(&address_command(0x040c, peer, &[]));
    events.extend(rig.run(30));
    assert_eq!(events[0][..6], [0x0e, 10, 1, 0x0c, 0x04, 0]);
    assert_eq!(codes(&events[1..]), [0x31], "IO Capability Request");
    // DisplayYesNo, no OOB data, MITM and general bonding.
    let mut events = rig.command(&address_command(0x042b, peer, &[1, 0, 0x05]));
    events.extend(rig.run(30));
    assert_eq!(
        codes(&events[1..]),
        [0x32, 0x33],
        "the device's, then confirm"
    );
    let mut events = rig.command(&address_command(0x042c, peer, &[]));
    events.extend(rig.run(30));
    assert_eq!(codes(&events[1..]), [0x36, 0x18, 0x06]);
    let notification = find(&events, 0x18);
    assert_eq!(notification[8..24], chip::LINK_KEY, "macOS stores the key");
    let mut events = rig.command(&handle_command(0x0413, handle, &[1]));
    events.extend(rig.run(30));
    assert_eq!(find(&events, 0x08)[2..6], [0, handle as u8, 0, 1]);
    // macOS's HID control channel request, and the keyboard's report.
    let request = l2cap(handle, 0x0001, &[0x02, 0x01, 4, 0, 0x11, 0, 0x40, 0]);
    rig.acl_out(&request);
    let completed = rig.run(30);
    assert_eq!(rig.chip.acl, core::slice::from_ref(&request));
    assert_eq!(
        completed,
        [vec![0x13, 5, 1, handle as u8, 0, 1, 0]],
        "the buffer comes back"
    );
    let report = l2cap(handle, 0x0041, &[0xa1, 0x01, 0, 0, 0x04, 0, 0, 0, 0, 0]);
    rig.chip.inject_acl(report.clone());
    rig.run(2);
    assert_eq!(rig.acl_in(), [report]);
    // macOS disconnects.
    let mut events = rig.command(&handle_command(0x0406, handle, &[0x13]));
    events.extend(rig.run(30));
    assert_eq!(find(&events, 0x05)[2..6], [0, handle as u8, 0, 0x16]);
    assert_eq!(rig.hci.fallback(), None);
    assert!(rig.chip.opcodes().iter().all(|&op| !policy::vendor(op)));
    let counters = rig.hci.bridge_counters().unwrap();
    assert_eq!((counters.connections, counters.acl.opened), (0, 1));
    assert_eq!((counters.acl.to_chip, counters.acl.to_guest), (1, 1));
    let notes = rig.notes();
    // The HID control channel request is the L2CAP log's.
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.starts_with("l2cap: "))
            .collect::<Vec<_>>(),
        [&alloc::format!(
            "l2cap: from the guest handle={handle:#06x} connection request psm=0x0011 \
             (HID control) source=0x0040"
        )]
    );
    // Each pairing line's step: its words before the first detail.
    let steps: Vec<&str> = notes
        .iter()
        .filter(|n| !n.starts_with("l2cap: "))
        .map(|n| {
            let step = n.strip_prefix("pair: ").expect("a pairing line");
            let end = [" peer=", " handle=", " status=", " io=", ","]
                .iter()
                .filter_map(|d| step.find(d))
                .min()
                .unwrap_or(step.len());
            &step[..end]
        })
        .collect();
    assert_eq!(
        steps,
        [
            "create connection",
            "connection complete",
            "authentication requested",
            "link key request",
            "link key negative reply",
            "io capability request",
            "io capability reply",
            "io capability response",
            "user confirmation request",
            "user confirmation reply",
            "simple pairing complete",
            "link key notification",
            "authentication complete",
            "set connection encryption",
            "encryption change",
            "disconnect",
            "disconnection complete",
        ]
    );
    assert!(notes[0].contains("peer=02:44:33:..:..:07"), "{}", notes[0]);
    for note in &notes {
        assert!(!note.contains("5a"), "{note} names the key");
        assert!(!note.contains("e240") && !note.contains("123456"), "{note}");
    }
}

/// A keyboard macOS paired before reconnects: its Connection Request
/// reaches macOS, which accepts it and authenticates with the stored key,
/// all on the controller.
#[test]
fn a_paired_keyboard_reconnects_with_its_stored_key() {
    let mut rig = Rig::started(Chip::new());
    let peer = [0x77, 0x11, 0x22, 0x33, 0x44, 0x02];
    rig.chip.incoming(peer, [0x40, 0x05, 0x00]);
    let request = rig.run(2);
    assert_eq!(codes(&request), [0x04]);
    let mut events = rig.command(&address_command(0x0409, peer, &[0x01]));
    assert_eq!(events[0], [0x0f, 4, 0, 1, 0x09, 0x04]);
    events.extend(rig.run(30));
    let handle = u16::from_le_bytes([find(&events, 0x03)[3], find(&events, 0x03)[4]]);
    let mut events = rig.command(&handle_command(0x0411, handle, &[]));
    events.extend(rig.run(30));
    assert_eq!(codes(&events[1..]), [0x17]);
    let mut events = rig.command(&address_command(0x040b, peer, &chip::LINK_KEY));
    events.extend(rig.run(30));
    assert_eq!(events[0][..6], [0x0e, 10, 1, 0x0b, 0x04, 0]);
    assert_eq!(find(&events, 0x06)[2], 0, "authenticated");
    assert_eq!(rig.hci.fallback(), None);
    // The log never names the key.
    for note in rig.notes() {
        assert!(!note.contains("5a"), "{note}");
    }
}

/// An LE mouse: macOS sets its random address, connects, pairs over SMP on
/// L2CAP channel 6 (its own Security Manager, through the data path),
/// starts encryption with the key SMP gave, and answers the controller's
/// long term key request. macOS's packets longer than the controller's LE
/// buffers go in fragments, each guest packet's buffer coming back once.
#[test]
fn an_le_mouse_connects_pairs_over_smp_and_encrypts() {
    let mouse = Advertiser::new(1, "Mouse");
    let mut chip = Chip::new();
    chip.advertisers = vec![mouse.clone()];
    // 27-byte LE buffers, two of them.
    chip.le_buffers = [27, 0, 2];
    let mut rig = Rig::started(chip);
    let handle = rig.le_connect(mouse.address);
    // SMP Pairing Request: NoInputNoOutput, bonding, 16-byte keys.
    let request = l2cap(handle, 0x0006, &[0x01, 0x03, 0x00, 0x01, 16, 0x03, 0x03]);
    rig.acl_out(&request);
    rig.run(30);
    assert_eq!(rig.chip.acl, [request]);
    let response = l2cap(handle, 0x0006, &[0x02, 0x03, 0x00, 0x01, 16, 0x03, 0x03]);
    rig.chip.inject_acl(response.clone());
    rig.run(2);
    assert_eq!(rig.acl_in(), [response]);
    // A long ATT write: 60 bytes in fragments of 27.
    let payload: Vec<u8> = (0..56).collect();
    let long = l2cap(handle, 0x0004, &payload);
    rig.acl_out(&long);
    let completed = rig.run(60);
    let fragments = &rig.chip.acl[1..];
    assert_eq!(fragments.len(), 3);
    assert!(fragments.iter().all(|f| f.len() <= 4 + 27));
    let data: Vec<u8> = fragments.iter().flat_map(|f| f[4..].to_vec()).collect();
    assert_eq!(data, long[4..]);
    assert_eq!(
        completed,
        [vec![0x13, 5, 1, handle as u8, 0, 1, 0]],
        "one guest packet"
    );
    // LE Start Encryption with the key SMP gave.
    let mut start = vec![0; 26];
    start[10..].fill(0x6b);
    let mut events = rig.command(&handle_command(0x2019, handle, &start));
    events.extend(rig.run(30));
    assert_eq!(events[0], [0x0f, 4, 0, 1, 0x19, 0x20]);
    assert_eq!(find(&events, 0x08)[2..6], [0, handle as u8, 0, 1]);
    // The controller asks for a long term key; macOS answers.
    let mut ask = vec![0x3e, 13, 0x05, handle as u8, 0];
    ask.extend_from_slice(&[0; 10]);
    rig.chip.inject(ask.clone());
    assert_eq!(rig.run(2), [ask]);
    let answer = rig.command(&handle_command(0x201a, handle, &[0x6b; 16]));
    assert_eq!(answer, [vec![0x0e, 6, 1, 0x1a, 0x20, 0, handle as u8, 0]]);
    assert_eq!(rig.hci.fallback(), None);
    let notes = rig.notes().join("\n");
    assert!(notes.contains("pair: smp from the guest handle=0x000b pairing request io=3"));
    assert!(notes.contains("pair: smp from the peer handle=0x000b pairing response"));
    assert!(notes.contains("pair: le long term key request handle=0x000b"));
    assert!(!notes.contains("6b"), "the key");
}

/// The fallback in the middle of connections, at each way it comes: the
/// controller leaves a pairing command unanswered, its transport fails,
/// or it reports a Hardware Error. macOS gets an answer to the command in
/// flight in its shape, then each connection disconnected with Connection
/// Timeout, so it waits on nothing; afterwards a pairing command is
/// answered Unknown Connection Identifier, its data on the old handles get
/// their buffers back from the model, and nothing reaches the controller.
#[test]
fn a_fallback_mid_connection_disconnects_and_leaves_nothing_to_wait_on() {
    for way in ["timeout", "failure", "hardware error"] {
        let keyboard = Responder::new(7, "Keyboard", true);
        let mouse = Advertiser::new(1, "Mouse");
        let peer = keyboard.address;
        let mut chip = Chip::new();
        chip.air = vec![keyboard];
        chip.advertisers = vec![mouse.clone()];
        let mut rig = Rig::started(chip);
        let classic = rig.connect(peer);
        let le = rig.le_connect(mouse.address);
        let sent = rig.chip.received.len();
        let auth = handle_command(0x0411, classic, &[]);
        let mut events = match way {
            "timeout" => {
                rig.chip.stall = Some((0x0411, 1));
                rig.command(&auth)
            }
            "failure" => {
                rig.chip.fail = Some((0x0411, 1));
                rig.command(&auth)
            }
            _ => {
                rig.chip.inject(vec![0x10, 1, 0x2a]);
                let mut events = rig.run(2);
                events.extend(rig.command(&auth));
                events
            }
        };
        events.extend(rig.run(5));
        let fallback = rig.hci.fallback().expect("fell back");
        let disconnections: Vec<_> = events.iter().filter(|e| e[0] == 0x05).collect();
        assert_eq!(
            disconnections,
            [
                &vec![0x05, 4, 0, classic as u8, 0, 0x08],
                &vec![0x05, 4, 0, le as u8, 0, 0x08]
            ],
            "{way}"
        );
        // Authentication Requested answered in its shape.
        let answer = events.iter().find(|e| answers(e, 0x0411)).unwrap();
        assert_eq!(answer, &[0x0f, 4, 0x02, 1, 0x11, 0x04], "{way}");
        match way {
            "hardware error" => assert_eq!(fallback.cause, Cause::HardwareError(0x2a)),
            "failure" => assert_eq!(fallback.cause, Cause::HostFailed),
            _ => assert_eq!(fallback.cause, Cause::Timeout),
        }
        // Afterwards: lent commands refused in shape, data the model's.
        let confirm = rig.command(&address_command(0x042c, peer, &[]));
        let mut refused = vec![0x0e, 10, 1, 0x2c, 0x04, 0x02];
        refused.extend_from_slice(&peer);
        assert_eq!(confirm, [refused], "{way}");
        rig.acl_out(&l2cap(le, 0x0004, &[0x0a, 0x03, 0x00]));
        assert_eq!(rig.read(), [vec![0x13, 5, 1, le as u8, 0, 1, 0]], "{way}");
        rig.command(&create_connection(peer));
        rig.command(&INQUIRY);
        assert!(rig.run(100).iter().all(|e| e[0] != 0x03 || e[2] != 0));
        assert!(rig.chip.received.len() <= sent + 1, "{way}: nothing more");
        let counters = rig.hci.bridge_counters().unwrap();
        assert_eq!(counters.connections_ended, 2, "{way}");
        assert!(
            rig.notes()
                .iter()
                .any(|n| n.starts_with("pair: disconnection complete"))
        );
    }
}

/// A fallback while the controller pages: the page ends at once with Page
/// Timeout, once, though the shadow's own page would have ended later.
#[test]
fn a_fallback_while_paging_ends_the_page_once() {
    let mut chip = Chip::new();
    chip.fail = Some((0x0401, 1));
    let mut rig = Rig::started(chip);
    let nobody = [9, 9, 9, 9, 9, 0x02];
    rig.command(&create_connection(nobody));
    let mut events = rig.command(&INQUIRY);
    events.extend(rig.run(7000));
    let pages: Vec<_> = events.iter().filter(|e| e[0] == 0x03).collect();
    assert_eq!(pages.len(), 1, "{events:02x?}");
    assert_eq!(pages[0][2], 0x04, "Page Timeout");
    assert_eq!(pages[0][5..11], nobody);
    assert_eq!(rig.hci.fallback().unwrap().cause, Cause::HostFailed);
}

/// A guest bus reset with a connection open: macOS's next session never
/// hears the old connection's data, and its HCI Reset clears the
/// controller's connections and buffers.
#[test]
fn a_bus_reset_forgets_the_connections_until_the_next_reset() {
    let keyboard = Responder::new(7, "Keyboard", true);
    let peer = keyboard.address;
    let mut chip = Chip::new();
    chip.air = vec![keyboard];
    let mut rig = Rig::started(chip);
    let handle = rig.connect(peer);
    rig.hci.reset().unwrap();
    transfer(&mut rig.hci, setup(0, SET_ADDRESS, 1, 0, 0), &[]).unwrap();
    transfer(&mut rig.hci, setup(0, SET_CONFIGURATION, 1, 0, 0), &[]).unwrap();
    rig.chip.inject_acl(l2cap(
        handle,
        0x0041,
        &[0xa1, 0x01, 0, 0, 0x04, 0, 0, 0, 0, 0],
    ));
    rig.run(2);
    assert!(rig.acl_in().is_empty());
    // Data the new session sends on the old handle are the model's.
    rig.acl_out(&l2cap(handle, 0x0001, &[1]));
    assert_eq!(rig.read(), [vec![0x13, 5, 1, handle as u8, 0, 1, 0]]);
    assert!(rig.chip.acl.is_empty());
    rig.command(&packet(0x0c03, &[]));
    assert!(rig.chip.connections.is_empty());
    assert_eq!(rig.hci.fallback(), None);
}

/// The answer to `opcode` in `events` succeeded: a Command Status of 0, or
/// a Command Complete of status 0.
fn succeeded(events: &[Vec<u8>], opcode: u16) -> bool {
    events.iter().any(|e| {
        answers(e, opcode)
            && match e[0] {
                0x0f => e[2] == 0,
                _ => e[5] == 0,
            }
    })
}

/// A phone, both ways, with numeric comparison as phones pair (both sides
/// DisplayYesNo, MITM protection). macOS makes the Mac discoverable and
/// connectable (its class, extended inquiry response and Write Scan Enable
/// of inquiry and page scan reach the controller), the phone connects in:
/// its Connection Request reaches macOS, which accepts; the link key
/// request, IO capabilities both ways, the value to compare, the
/// confirmation, the link key and the phone's encryption all cross. macOS
/// keeps the link as it keeps a phone's: role discovery, sniff and back.
/// Then macOS finds a second phone by inquiry, pages it and pairs the same
/// way. No vendor command reaches the controller and the bridge never
/// falls back; the log names each step and never the value compared.
#[test]
fn a_phone_finds_the_mac_and_pairs_with_numeric_comparison_both_ways() {
    let other = Responder::new(9, "Phone", true);
    let mut chip = Chip::new();
    chip.air = vec![other.clone()];
    chip.peer_io = [0x01, 0x00, 0x05];
    let mut rig = Rig::started(chip);
    rig.hci.take_notes();
    // Discoverable and connectable: a computer's class, a name in the EIR.
    let mut eir = vec![0u8; 241];
    eir[..6].copy_from_slice(&[5, 0x09, b'M', b'a', b'c', b'!']);
    for command in [
        packet(0x0c24, &[0x0c, 0x01, 0x38]),
        packet(0x0c52, &[[1].as_slice(), &eir[..240]].concat()),
        packet(0x0c1a, &[0x03]),
    ] {
        let answer = rig.command(&command);
        assert!(succeeded(&answer, opcode(&command)), "{answer:02x?}");
        assert_eq!(rig.chip.received.last(), Some(&command));
    }
    // The phone connects in, and pairs.
    let phone = [0x66, 0x55, 0x44, 0x33, 0x22, 0x02];
    rig.chip.incoming(phone, [0x0c, 0x02, 0x5a]);
    assert_eq!(codes(&rig.run(2)), [0x04]);
    let mut events = rig.command(&address_command(0x0409, phone, &[0x01]));
    events.extend(rig.run(30));
    let handle = u16::from_le_bytes([find(&events, 0x03)[3], find(&events, 0x03)[4]]);
    rig.chip.inject([[0x17, 6].as_slice(), &phone].concat());
    assert_eq!(codes(&rig.run(2)), [0x17]);
    let mut events = rig.command(&address_command(0x040c, phone, &[]));
    events.extend(rig.run(30));
    assert_eq!(codes(&events[1..]), [0x31], "IO Capability Request");
    let mut events = rig.command(&address_command(0x042b, phone, &[0x01, 0x00, 0x05]));
    events.extend(rig.run(30));
    assert_eq!(codes(&events[1..]), [0x32, 0x33]);
    assert_eq!(
        find(&events, 0x32)[8..11],
        [0x01, 0x00, 0x05],
        "DisplayYesNo"
    );
    let compare = find(&events, 0x33);
    assert_eq!(
        compare[8..12],
        chip::VALUE.to_le_bytes(),
        "the value to compare"
    );
    let mut events = rig.command(&address_command(0x042c, phone, &[]));
    events.extend(rig.run(30));
    assert_eq!(codes(&events[1..]), [0x36, 0x18, 0x06]);
    rig.chip.inject(vec![0x08, 4, 0, handle as u8, 0, 1]);
    assert_eq!(rig.run(2), [vec![0x08, 4, 0, handle as u8, 0, 1]]);
    // The phone's link: its role, then sniff and back to active.
    let events = rig.command(&handle_command(0x0809, handle, &[]));
    assert!(succeeded(&events, 0x0809));
    let sniff = handle_command(0x0803, handle, &[0x20, 0x03, 0x10, 0x00, 0x04, 0, 0x01, 0]);
    let mut events = rig.command(&sniff);
    events.extend(rig.run(30));
    assert!(succeeded(&events, 0x0803));
    assert_eq!(find(&events, 0x14)[2..6], [0, handle as u8, 0, 2], "sniff");
    let mut events = rig.command(&handle_command(0x0804, handle, &[]));
    events.extend(rig.run(30));
    assert_eq!(find(&events, 0x14)[2..6], [0, handle as u8, 0, 0], "active");
    // macOS finds the other phone and pairs with it.
    let mut events = rig.command(&INQUIRY);
    events.extend(rig.run(30));
    assert!(
        events
            .iter()
            .any(|e| e[0] == 0x2f && e[3..9] == other.address),
        "{events:02x?}"
    );
    let second = rig.connect(other.address);
    let mut events = rig.command(&handle_command(0x0411, second, &[]));
    events.extend(rig.run(30));
    assert_eq!(codes(&events[1..]), [0x17]);
    rig.command(&address_command(0x040c, other.address, &[]));
    rig.run(30);
    let mut events = rig.command(&address_command(0x042b, other.address, &[1, 0, 0x05]));
    events.extend(rig.run(30));
    assert_eq!(codes(&events[1..]), [0x32, 0x33]);
    let mut events = rig.command(&address_command(0x042c, other.address, &[]));
    events.extend(rig.run(30));
    assert_eq!(codes(&events[1..]), [0x36, 0x18, 0x06]);
    assert_eq!(rig.hci.fallback(), None);
    assert!(rig.chip.opcodes().iter().all(|&op| !policy::vendor(op)));
    let notes = rig.notes().join("\n");
    for step in [
        "pair: write scan enable value=3",
        "pair: connection request peer=02:22:33:..:..:66",
        "pair: io capability response peer=02:22:33:..:..:66 io=1",
        "link: sniff mode handle=0x000b",
        "link: mode change status=0x00 handle=0x000b mode=sniff",
        "link: mode change status=0x00 handle=0x000b mode=active",
    ] {
        assert!(notes.contains(step), "{step} in\n{notes}");
    }
    assert!(!notes.contains("e240") && !notes.contains("123456"));
}

/// Headphones play music. macOS pages them and keeps the audio link as it
/// keeps one (out of sniff, its role, its flush timeout, the link's
/// quality, power and channel map), each command reaching the controller
/// and answered in its shape. Then the A2DP media channel streams an SBC
/// stream at 342 kbit/s, 64 packets of 676 bytes a second, for three
/// seconds: as bluetoothd's flow control sends them, under the 6 buffers
/// the guest read, every packet reaches the controller whole and in order,
/// none waits more than a few service turns, and each one's buffer comes
/// back. A voice link the headset asks for is refused on the controller
/// and macOS never sees it, so the headset stays one for music.
#[test]
fn headphones_play_music_through_the_lent_controller() {
    let headset = Responder::new(4, "Headphones", true);
    let peer = headset.address;
    let mut chip = Chip::new();
    chip.air = vec![headset];
    let mut rig = Rig::started(chip);
    rig.hci.take_notes();
    let handle = rig.connect(peer);
    for command in [
        handle_command(0x0804, handle, &[]),
        address_command(0x080b, peer, &[0x00]),
        handle_command(0x0c28, handle, &[0x20, 0x00]),
        handle_command(0x0c27, handle, &[]),
        handle_command(0x0811, handle, &[0, 0, 0, 0, 0, 0]),
        handle_command(0x1403, handle, &[]),
        handle_command(0x0c2d, handle, &[0]),
        handle_command(0x1406, handle, &[]),
        handle_command(0x1401, handle, &[]),
        handle_command(0x0c08, handle, &[]),
    ] {
        let op = opcode(&command);
        let mut events = rig.command(&command);
        events.extend(rig.run(30));
        assert!(succeeded(&events, op), "{op:#06x}: {events:02x?}");
        assert!(rig.chip.received.contains(&command), "{op:#06x}");
    }
    let mut credits = 6usize;
    let (mut produced, mut waiting) = (Vec::new(), alloc::collections::VecDeque::new());
    let mut longest_wait = 0;
    for turn in 0..3000usize {
        if turn * 64 / 1000 >= produced.len() {
            let sequence = produced.len() as u8;
            let media = l2cap(handle, 0x0041, &[sequence; 668]);
            produced.push(media.clone());
            waiting.push_back((turn, media));
        }
        while credits > 0
            && let Some((made, media)) = waiting.pop_front()
        {
            longest_wait = longest_wait.max(turn - made);
            rig.acl_out(&media);
            credits -= 1;
        }
        for event in rig.run(1) {
            if let [0x13, _, count, ref pairs @ ..] = event[..] {
                for pair in pairs.chunks(4).take(usize::from(count)) {
                    assert_eq!(u16::from_le_bytes([pair[0], pair[1]]), handle);
                    credits += usize::from(u16::from_le_bytes([pair[2], pair[3]]));
                }
            }
        }
    }
    rig.run(50);
    assert_eq!(produced.len(), 192);
    assert_eq!(rig.chip.acl, produced, "whole and in order");
    assert!(longest_wait <= 3, "waited {longest_wait} turns");
    let bits: usize = produced.iter().map(|p| (p.len() - 8) * 8).sum();
    assert!(bits / 3 >= 340_000, "{} kbit/s", bits / 3000);
    let counters = rig.hci.bridge_counters().unwrap();
    assert_eq!(
        (counters.acl.dropped_out, counters.acl.packets_out),
        (0, 192)
    );
    // The headset asks for a voice link: refused, unseen.
    rig.chip.incoming_link(peer, [0x04, 0x04, 0x24], 0x02);
    let events = rig.run(30);
    assert!(
        events.iter().all(|e| e[0] != 0x04 && e[0] != 0x2c),
        "{events:02x?}"
    );
    let mut reject = peer.to_vec();
    reject.push(0x0d);
    assert_eq!(rig.chip.received.last(), Some(&packet(0x042a, &reject)));
    assert_eq!(rig.hci.fallback(), None);
    let notes = rig.notes().join("\n");
    assert!(notes.contains("voice: "), "{notes}");
    assert!(
        notes.contains("link: exit sniff mode handle=0x000b"),
        "{notes}"
    );
    assert!(notes.contains("data: "), "{notes}");
}

//! A scripted stand-in for the host's controller: a standard Bluetooth
//! controller with an RTL8852C's identity after its patch, as Linux
//! `drivers/bluetooth/btrtl.c` and the Core specification describe one. The
//! bitmap, feature pages and buffer sizes are typical values, not ones read
//! from Garvit's chip (UNVERIFIED until a host check prints them). It
//! answers every standard command it lists with its specified return
//! lengths, records every command it is sent, and answers a vendor command,
//! which the bridge must never send, Unknown HCI Command.
//!
//! Its air holds the devices in range ([`Responder`]): an inquiry reports
//! each in the inquiry mode the host set, then completes; a remote name
//! request gives a device's name, or Page Timeout for an address no device
//! has. Its LE air holds advertisers ([`Advertiser`]): an LE scan reports
//! each, its scan response too when the scan is active, once with the
//! duplicate filter and twice without, as legacy LE Advertising Reports or,
//! when set, as LE Extended Advertising Reports of legacy PDUs. It can also
//! stall at a command, refuse one, fail as a transport, and send what
//! Realtek firmware may after a reset (a vendor event and credits alone).
//! It implements [`HostController`], with the test's clock.
//!
//! For milestone 3 it connects and pairs as a controller does with a
//! device in range: a page or LE connection to a responder or advertiser
//! completes with a handle, an incoming connection can be scripted
//! ([`Chip::incoming`]), and classic Secure Simple Pairing runs as Just
//! Works (Link Key Request, IO Capability Request and Response, User
//! Confirmation Request, then Simple Pairing Complete, Link Key
//! Notification and Authentication Complete), or with a stored key; it
//! encrypts, disconnects, and returns the buffer of each ACL packet it
//! takes with Number Of Completed Packets unless told to hold them.
use super::link::{HostController, Packet};
use crate::{counter::FREQUENCY_HZ, usb::hci::Outbound};
use alloc::{string::String, vec, vec::Vec};

const COMMAND_COMPLETE: u8 = 0x0e;
const COMMAND_STATUS: u8 = 0x0f;
const INQUIRY_COMPLETE: u8 = 0x01;
const INQUIRY_RESULT: u8 = 0x02;
const REMOTE_NAME_REQUEST_COMPLETE: u8 = 0x07;
const INQUIRY_RESULT_WITH_RSSI: u8 = 0x22;
const EXTENDED_INQUIRY_RESULT: u8 = 0x2f;
const LE_META: u8 = 0x3e;
const SUCCESS: u8 = 0x00;
const UNKNOWN_COMMAND: u8 = 0x01;
const PAGE_TIMEOUT: u8 = 0x04;
const COMMAND_DISALLOWED: u8 = 0x0c;
const INVALID_PARAMETERS: u8 = 0x12;
const UNKNOWN_CONNECTION: u8 = 0x02;
const CONNECTION_COMPLETE: u8 = 0x03;
const CONNECTION_REQUEST: u8 = 0x04;
const DISCONNECTION_COMPLETE: u8 = 0x05;
const AUTHENTICATION_COMPLETE: u8 = 0x06;
const ENCRYPTION_CHANGE: u8 = 0x08;
const NUMBER_OF_COMPLETED_PACKETS: u8 = 0x13;
const LINK_KEY_REQUEST: u8 = 0x17;
const LINK_KEY_NOTIFICATION: u8 = 0x18;
const IO_CAPABILITY_REQUEST: u8 = 0x31;
const IO_CAPABILITY_RESPONSE: u8 = 0x32;
const USER_CONFIRMATION_REQUEST: u8 = 0x33;
const SIMPLE_PAIRING_COMPLETE: u8 = 0x36;
const ROLE_CHANGE: u8 = 0x12;
const MODE_CHANGE: u8 = 0x14;
const SYNCHRONOUS_CONNECTION_COMPLETE: u8 = 0x2c;
/// The link key Just Works gives in the tests, and its type (unauthenticated
/// P-192).
pub const LINK_KEY: [u8; 16] = [0x5a; 16];
/// The numeric comparison value the tests' pairings show.
pub const VALUE: u32 = 123_456;
/// System counts in a baseband slot, 625 us, and an inquiry length unit.
const SLOT: u64 = FREQUENCY_HZ * 625 / 1_000_000;
const INQUIRY_UNIT: u64 = 2048 * SLOT;
/// How long after an inquiry starts each device answers, in turn.
pub const RESPONSE: u64 = FREQUENCY_HZ / 100;

/// The controller's address in the tests.
pub const ADDRESS: [u8; 6] = [0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0x02];
/// Read Local Version Information: Core 5.3 (12), Realtek (93).
pub const VERSION: [u8; 8] = [0x0c, 0x0c, 0x00, 0x0c, 0x5d, 0x00, 0x52, 0x88];
/// LMP features page 0 of a Realtek combo controller: everything the model
/// lists and more (encryption, EDR, eSCO, sniff, role switch).
pub const FEATURES: [u8; 8] = [0xff, 0xff, 0xff, 0xfe, 0xdb, 0xfd, 0x7b, 0x87];
/// Page 2: Secure Connections and more, which the bridge hides.
pub const FEATURES_2: [u8; 8] = [0x0f, 0x03, 0, 0, 0, 0, 0, 0];
/// LE features: encryption, extended advertising and more.
pub const LE_FEATURES: [u8; 8] = [0xff, 0x59, 0x01, 0, 0, 0, 0, 0];
/// Read Buffer Size: ACL 1021 x 6, SCO 255 x 12.
pub const BUFFERS: [u8; 7] = [0xfd, 0x03, 0xff, 0x06, 0x00, 0x0c, 0x00];
/// An Intel AX211's (`intel/ibt-0040-0041`) LMP features page 0: no hold
/// mode, park state or flow control lag, everything else the model lists.
/// Typical values of the part, UNVERIFIED: dev64's boot log gives each
/// answer's status (all success) and length alone.
pub const INTEL_FEATURES: [u8; 8] = [0xbf, 0xfe, 0x0f, 0xfe, 0xdb, 0xff, 0x7b, 0x87];
/// Its Read Buffer Size: ACL 1021 x 4, SCO 96 x 6 (UNVERIFIED, as above).
pub const INTEL_BUFFERS: [u8; 7] = [0xfd, 0x03, 0x60, 0x04, 0x00, 0x06, 0x00];
/// Its LE features: encryption, privacy, data length extension, 2M and
/// coded PHYs, extended advertising and more (UNVERIFIED, as above).
pub const INTEL_LE_FEATURES: [u8; 8] = [0xff, 0x7f, 0x01, 0, 0, 0, 0, 0];
/// What Realtek firmware may send after a reset: a vendor event and a
/// Command Complete that only gives credits.
pub const VENDOR_EVENT: [u8; 4] = [0xff, 2, 0x34, 0x01];
pub const CREDITS_ALONE: [u8; 5] = [COMMAND_COMPLETE, 3, 1, 0, 0];

/// Commands that read what a write stored: (read, write, power-on value).
const SETTINGS: &[(u16, u16, &[u8])] = &[
    (0x080e, 0x080f, &[0, 0]),
    (0x0c15, 0x0c16, &[0x40, 0x1f]),
    (0x0c17, 0x0c18, &[0x00, 0x20]),
    (0x0c19, 0x0c1a, &[0]),
    (0x0c1b, 0x0c1c, &[0x00, 0x08, 0x12, 0x00]),
    (0x0c1d, 0x0c1e, &[0x00, 0x10, 0x12, 0x00]),
    (0x0c1f, 0x0c20, &[0]),
    (0x0c23, 0x0c24, &[0, 0, 0]),
    (0x0c25, 0x0c26, &[0x60, 0x00]),
    (0x0c42, 0x0c43, &[0]),
    (0x0c44, 0x0c45, &[0]),
    (0x0c46, 0x0c47, &[0]),
    (0x0c55, 0x0c56, &[0]),
    (0x0c5a, 0x0c5b, &[0]),
    (0x0c6c, 0x0c6d, &[0, 0]),
];

/// A device in range that answers inquiries and name requests.
#[derive(Debug, Clone)]
pub struct Responder {
    pub address: [u8; 6],
    pub class: [u8; 3],
    pub clock_offset: u16,
    pub rssi: i8,
    /// Its extended inquiry response, 240 bytes; none for a pre-2.1 device.
    pub eir: Option<Vec<u8>>,
    pub name: Vec<u8>,
}

impl Responder {
    /// A device whose EIR names it `name`, or with none.
    pub fn new(last: u8, name: &str, eir: bool) -> Self {
        let mut eir_data = vec![name.len() as u8 + 1, 0x09];
        eir_data.extend_from_slice(name.as_bytes());
        eir_data.resize(240, 0);
        Self {
            address: [last, 0x11, 0x22, 0x33, 0x44, 0x02],
            class: [0x04, 0x04, 0x24],
            clock_offset: 0x1234 + u16::from(last),
            rssi: -40 - (last % 50) as i8,
            eir: eir.then_some(eir_data),
            name: name.as_bytes().to_vec(),
        }
    }

    /// Its report in inquiry mode `mode` (Vol 4 Part E 7.7.2, 7.7.33,
    /// 7.7.38).
    pub fn report(&self, mode: u8) -> Vec<u8> {
        let [clock_low, clock_high] = self.clock_offset.to_le_bytes();
        let mut p = vec![1];
        p.extend_from_slice(&self.address);
        match (mode, &self.eir) {
            (0, _) => {
                p.extend_from_slice(&[1, 0, 0]);
                p.extend_from_slice(&self.class);
                p.extend_from_slice(&[clock_low, clock_high]);
                event(INQUIRY_RESULT, &p)
            }
            (_, eir) => {
                p.extend_from_slice(&[1, 0]);
                p.extend_from_slice(&self.class);
                p.extend_from_slice(&[clock_low, clock_high, self.rssi as u8]);
                match eir {
                    Some(eir) if mode == 2 => {
                        p.extend_from_slice(eir);
                        event(EXTENDED_INQUIRY_RESULT, &p)
                    }
                    _ => event(INQUIRY_RESULT_WITH_RSSI, &p),
                }
            }
        }
    }

    /// Its Remote Name Request Complete (7.7.7).
    pub fn named(&self) -> Vec<u8> {
        name_complete(SUCCESS, self.address, &self.name)
    }
}

fn event(code: u8, parameters: &[u8]) -> Vec<u8> {
    let mut event = vec![code, parameters.len() as u8];
    event.extend_from_slice(parameters);
    event
}

pub fn name_complete(status: u8, address: [u8; 6], name: &[u8]) -> Vec<u8> {
    let mut p = vec![status];
    p.extend_from_slice(&address);
    p.extend_from_slice(name);
    p.resize(1 + 6 + 248, 0);
    event(REMOTE_NAME_REQUEST_COMPLETE, &p)
}

/// An LE advertiser in range: ADV_IND whose data names it, and a scan
/// response.
#[derive(Debug, Clone)]
pub struct Advertiser {
    pub address: [u8; 6],
    /// Random (1) or public (0) address.
    pub address_type: u8,
    pub data: Vec<u8>,
    pub response: Vec<u8>,
    pub rssi: i8,
}

impl Advertiser {
    /// An advertiser whose data are LE General Discoverable flags and
    /// `name`, its scan response a TX power level.
    pub fn new(last: u8, name: &str) -> Self {
        let mut data = vec![2, 0x01, 0x06, name.len() as u8 + 1, 0x09];
        data.extend_from_slice(name.as_bytes());
        Self {
            address: [last, 0x55, 0x66, 0x77, 0x88, 0xc0],
            address_type: 1,
            data,
            response: vec![2, 0x0a, 0x08],
            rssi: -50 - (last % 40) as i8,
        }
    }

    /// Its legacy LE Advertising Report (Vol 4 Part E 7.7.65.2): ADV_IND,
    /// or its scan response.
    pub fn report(&self, response: bool) -> Vec<u8> {
        let (kind, data) = match response {
            false => (0x00, &self.data),
            true => (0x04, &self.response),
        };
        let mut p = vec![0x02, 1, kind, self.address_type];
        p.extend_from_slice(&self.address);
        p.push(data.len() as u8);
        p.extend_from_slice(data);
        p.push(self.rssi as u8);
        event(LE_META, &p)
    }

    /// The same as an LE Extended Advertising Report (7.7.65.13) of a
    /// legacy PDU: ADV_IND (0x13), or the scan response to it (0x1B).
    pub fn extended(&self, response: bool) -> Vec<u8> {
        let (kind, data): (u16, _) = match response {
            false => (0x13, &self.data),
            true => (0x1b, &self.response),
        };
        let mut p = vec![0x0d, 1];
        p.extend_from_slice(&kind.to_le_bytes());
        p.push(self.address_type);
        p.extend_from_slice(&self.address);
        // LE 1M, no secondary PHY, no SID, no Tx power, the RSSI, no
        // periodic advertising, no direct address.
        p.extend_from_slice(&[0x01, 0x00, 0xff, 0x7f, self.rssi as u8, 0, 0, 0]);
        p.extend_from_slice(&[0; 6]);
        p.push(data.len() as u8);
        p.extend_from_slice(data);
        event(LE_META, &p)
    }
}

/// What a scheduled event belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    Answer,
    Inquiry,
    Name,
    Scan,
    Connection,
    /// ACL data for the host.
    Acl,
}

/// One of the controller's connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connection {
    pub handle: u16,
    pub peer: [u8; 6],
    pub le: bool,
}

/// The stand-in controller.
#[derive(Debug, Clone)]
pub struct Chip {
    /// Every command it was sent, in order, and its ACL data.
    pub received: Vec<Vec<u8>>,
    pub acl: Vec<Vec<u8>>,
    /// Supported Commands.
    pub commands: [u8; 64],
    /// The credits each answer gives.
    pub credits: u8,
    /// LMP features page 0, and Read Buffer Size's return parameters.
    pub features: [u8; 8],
    pub buffers: [u8; 7],
    /// The devices in range, and how long after each other they answer an
    /// inquiry or are heard by a scan.
    pub air: Vec<Responder>,
    pub response: u64,
    /// The LE advertisers in range, and whether a scan reports them as LE
    /// Extended Advertising Reports.
    pub advertisers: Vec<Advertiser>,
    pub extended_reports: bool,
    /// The LE scan running: whether active, and whether it filters
    /// duplicates.
    pub scanning: Option<(bool, bool)>,
    /// The system count now, which the test sets.
    pub now: u64,
    /// A command it never answers, from the given time it is sent (1: the
    /// first).
    pub stall: Option<(u16, usize)>,
    /// A command it answers with this error status, its return parameters
    /// kept.
    pub refuse: Option<(u16, usize, u8)>,
    /// A command at which its transport fails.
    pub fail: Option<(u16, usize)>,
    failed: bool,
    /// Whether it sends [`VENDOR_EVENT`] and [`CREDITS_ALONE`] after each
    /// reset.
    pub noise: bool,
    scheduled: Vec<(u64, Tag, Vec<u8>)>,
    /// Its settings since Reset: (write opcode, parameters).
    written: Vec<(u16, Vec<u8>)>,
    local_name: Vec<u8>,
    eir: Vec<u8>,
    /// Its connections, and the next handle it gives.
    pub connections: Vec<Connection>,
    next_handle: u16,
    /// LE Read Buffer Size's return parameters, its LE features and its
    /// filter accept list's size.
    pub le_buffers: [u8; 3],
    pub le_features: [u8; 8],
    pub accept_list: u8,
    /// Whether it holds the buffers of the ACL data it takes, giving no
    /// Number Of Completed Packets.
    pub hold_acl: bool,
    /// The random address the host set.
    pub random_address: Option<[u8; 6]>,
    /// The peer's IO capability, OOB flag and authentication requirements,
    /// which its IO Capability Response gives: a keyboard's NoInputNoOutput
    /// by default, a phone's DisplayYesNo with MITM protection.
    pub peer_io: [u8; 3],
}

impl Chip {
    pub fn new() -> Self {
        // Every command of Core 5.3's first 42 octets.
        let mut commands = [0; 64];
        commands[..42].fill(0xff);
        Self {
            received: Vec::new(),
            acl: Vec::new(),
            commands,
            credits: 2,
            features: FEATURES,
            buffers: BUFFERS,
            air: Vec::new(),
            response: RESPONSE,
            advertisers: Vec::new(),
            extended_reports: false,
            scanning: None,
            now: 0,
            stall: None,
            refuse: None,
            fail: None,
            failed: false,
            noise: false,
            scheduled: Vec::new(),
            written: Vec::new(),
            local_name: vec![0; 248],
            eir: vec![0; 241],
            connections: Vec::new(),
            next_handle: 0x000b,
            le_buffers: [0xfb, 0x00, 0x08],
            le_features: LE_FEATURES,
            accept_list: 8,
            hold_acl: false,
            random_address: None,
            peer_io: [0x03, 0x00, 0x00],
        }
    }

    /// An Intel AX211 after btintel's setup, as dev64's Dell lent one
    /// (UNVERIFIED values, [`INTEL_FEATURES`]): Core 5.3's commands through
    /// octet 46, its own features and buffers, LE data sharing the ACL
    /// buffers (an LE Read Buffer Size of zero, Vol 4 Part E 7.8.2), a
    /// filter accept list of 25, and a vendor event and credits alone after
    /// each reset. Read Local Version, the one answer that names Intel,
    /// never reaches it: the module's identity is the shadow's.
    pub fn intel() -> Self {
        let mut commands = [0; 64];
        commands[..47].fill(0xff);
        Self {
            commands,
            credits: 1,
            features: INTEL_FEATURES,
            buffers: INTEL_BUFFERS,
            le_buffers: [0, 0, 0],
            le_features: INTEL_LE_FEATURES,
            accept_list: 25,
            noise: true,
            ..Self::new()
        }
    }

    /// The connection with `handle`, or to `peer`.
    fn by_handle(&self, handle: u16) -> Option<Connection> {
        self.connections
            .iter()
            .copied()
            .find(|c| c.handle == handle)
    }

    fn by_peer(&self, peer: &[u8]) -> Option<Connection> {
        self.connections.iter().copied().find(|c| c.peer == peer)
    }

    /// A new connection to `peer`.
    fn connect(&mut self, peer: [u8; 6], le: bool) -> Connection {
        let connection = Connection {
            handle: self.next_handle,
            peer,
            le,
        };
        self.next_handle += 1;
        self.connections.push(connection);
        connection
    }

    /// `peer` asks to connect: a Connection Request now.
    pub fn incoming(&mut self, peer: [u8; 6], class: [u8; 3]) {
        self.incoming_link(peer, class, 0x01);
    }

    /// `peer` asks for a link of `link` type (0 SCO, 1 ACL, 2 eSCO): a
    /// Connection Request now.
    pub fn incoming_link(&mut self, peer: [u8; 6], class: [u8; 3], link: u8) {
        let mut p = peer.to_vec();
        p.extend_from_slice(&class);
        p.push(link);
        self.schedule(0, Tag::Connection, event(CONNECTION_REQUEST, &p));
    }

    /// An event of the controller's own, now.
    pub fn inject(&mut self, event: Vec<u8>) {
        self.schedule(0, Tag::Connection, event);
    }

    /// ACL data from a peer, now.
    pub fn inject_acl(&mut self, packet: Vec<u8>) {
        self.schedule(0, Tag::Acl, packet);
    }

    fn connection_complete(&mut self, status: u8, peer: [u8; 6]) {
        let handle = match status {
            SUCCESS => self.connect(peer, false).handle,
            _ => 0,
        };
        let mut p = vec![status];
        p.extend_from_slice(&handle.to_le_bytes());
        p.extend_from_slice(&peer);
        p.extend_from_slice(&[0x01, 0x00]);
        self.schedule(RESPONSE, Tag::Connection, event(CONNECTION_COMPLETE, &p));
    }

    /// Authentication Complete for `connection`.
    fn authenticated(&mut self, connection: Connection) {
        let mut p = vec![SUCCESS];
        p.extend_from_slice(&connection.handle.to_le_bytes());
        self.schedule(
            RESPONSE,
            Tag::Connection,
            event(AUTHENTICATION_COMPLETE, &p),
        );
    }

    fn by_address(&self, p: &[u8], code: u8) -> Vec<u8> {
        event(code, &p[..6])
    }

    /// Opcodes of the commands it was sent.
    pub fn opcodes(&self) -> Vec<u16> {
        self.received
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect()
    }

    /// How many times it was sent `opcode`, this one included.
    fn times(&self, opcode: u16) -> usize {
        self.opcodes().into_iter().filter(|&o| o == opcode).count()
    }

    fn complete(&self, opcode: u16, status: u8, returns: &[u8]) -> Vec<u8> {
        let [low, high] = opcode.to_le_bytes();
        let mut event = vec![
            COMMAND_COMPLETE,
            4 + returns.len() as u8,
            self.credits,
            low,
            high,
        ];
        event.push(status);
        event.extend_from_slice(returns);
        event
    }

    fn status(&self, opcode: u16, status: u8) -> Vec<u8> {
        let [low, high] = opcode.to_le_bytes();
        vec![COMMAND_STATUS, 4, status, self.credits, low, high]
    }

    fn stored(&self, write: u16, default: &[u8]) -> Vec<u8> {
        self.written
            .iter()
            .rev()
            .find(|(opcode, _)| *opcode == write)
            .map_or_else(|| default.to_vec(), |(_, p)| p.clone())
    }

    fn form(&self, advertiser: &Advertiser, response: bool) -> Vec<u8> {
        match self.extended_reports {
            false => advertiser.report(response),
            true => advertiser.extended(response),
        }
    }

    fn ok(&self, opcode: u16, returns: &[u8]) -> Vec<Vec<u8>> {
        vec![self.complete(opcode, SUCCESS, returns)]
    }

    fn schedule(&mut self, after: u64, tag: Tag, event: Vec<u8>) {
        self.scheduled.push((self.now + after, tag, event));
    }

    /// One command; its answer at once, its procedure's events later.
    pub fn command(&mut self, packet: &[u8]) -> Vec<Vec<u8>> {
        self.received.push(packet.to_vec());
        let opcode = u16::from_le_bytes([packet[0], packet[1]]);
        let times = self.times(opcode);
        if self.stall == Some((opcode, times)) {
            return Vec::new();
        }
        let scheduled = self.scheduled.len();
        let mut answer = self.answer(opcode, &packet[3..]);
        if let Some((_, _, status)) = self.refuse.filter(|r| (r.0, r.1) == (opcode, times)) {
            match answer[0][0] {
                COMMAND_STATUS => answer[0][2] = status,
                _ => answer[0][5] = status,
            }
            // A refused procedure does not run.
            self.scheduled.truncate(scheduled);
        }
        answer
    }

    fn answer(&mut self, opcode: u16, p: &[u8]) -> Vec<Vec<u8>> {
        let p = p.to_vec();
        if let Some(&(_, write, default)) = SETTINGS.iter().find(|s| s.0 == opcode) {
            return self.ok(opcode, &self.stored(write, default));
        }
        if SETTINGS.iter().any(|s| s.1 == opcode) {
            self.written.push((opcode, p));
            return self.ok(opcode, &[]);
        }
        match opcode {
            0x0401 => {
                let mode = self.stored(0x0c45, &[0])[0];
                let reports: Vec<_> = self.air.iter().map(|r| r.report(mode)).collect();
                for (at, report) in (1..).zip(reports) {
                    self.schedule(at * self.response, Tag::Inquiry, report);
                }
                let end = u64::from(p[3]) * INQUIRY_UNIT;
                self.schedule(end, Tag::Inquiry, vec![INQUIRY_COMPLETE, 1, SUCCESS]);
                vec![self.status(opcode, SUCCESS)]
            }
            0x0402 => {
                self.scheduled.retain(|s| s.1 != Tag::Inquiry);
                self.ok(opcode, &[])
            }
            0x0419 => {
                let peer: [u8; 6] = p[..6].try_into().expect("an address");
                let named = self
                    .air
                    .iter()
                    .find(|r| r.address == peer)
                    .map(|r| r.named());
                match named {
                    Some(named) => self.schedule(2 * RESPONSE, Tag::Name, named),
                    None => {
                        let timeout = u16::from_le_bytes(
                            self.stored(0x0c18, &[0, 0x20])[..2]
                                .try_into()
                                .expect("two bytes"),
                        );
                        let complete = name_complete(PAGE_TIMEOUT, peer, &[]);
                        self.schedule(u64::from(timeout) * SLOT, Tag::Name, complete);
                    }
                }
                vec![self.status(opcode, SUCCESS)]
            }
            0x041a => {
                self.scheduled.retain(|s| s.1 != Tag::Name);
                self.ok(opcode, &p[..6])
            }
            0x0c01 | 0x0c63 | 0x2001 => self.ok(opcode, &[]),
            0x0c03 => {
                self.written.clear();
                self.scheduled.clear();
                self.scanning = None;
                self.connections.clear();
                self.random_address = None;
                self.local_name = vec![0; 248];
                self.eir = vec![0; 241];
                let mut events = self.ok(opcode, &[]);
                if self.noise {
                    events.extend([VENDOR_EVENT.to_vec(), CREDITS_ALONE.to_vec()]);
                }
                events
            }
            0x0c13 => {
                self.local_name = p;
                self.ok(opcode, &[])
            }
            0x0c14 => self.ok(opcode, &self.local_name),
            0x0c51 => self.ok(opcode, &self.eir),
            0x0c52 => {
                self.eir = p;
                self.ok(opcode, &[])
            }
            0x0c58 => self.ok(opcode, &[0x04]),
            0x1001 => self.ok(opcode, &VERSION),
            0x1002 => self.ok(opcode, &self.commands),
            0x1003 => self.ok(opcode, &self.features),
            0x1004 => {
                let features = match p[0] {
                    0 => self.features,
                    1 => {
                        let ssp = self.stored(0x0c56, &[0])[0];
                        let le = self.stored(0x0c6d, &[0, 0])[0];
                        [ssp | le << 1, 0, 0, 0, 0, 0, 0, 0]
                    }
                    2 => FEATURES_2,
                    _ => [0; 8],
                };
                let mut r = vec![p[0], 2];
                r.extend_from_slice(&features);
                self.ok(opcode, &r)
            }
            0x1005 => self.ok(opcode, &self.buffers),
            0x1009 => self.ok(opcode, &ADDRESS),
            0x2002 => self.ok(opcode, &self.le_buffers),
            0x2005 => {
                self.random_address = Some(p[..6].try_into().expect("an address"));
                self.ok(opcode, &[])
            }
            0x200f => self.ok(opcode, &[self.accept_list]),
            0x2010..=0x2012 => self.ok(opcode, &[]),
            // Create Connection: a device in range answers the page.
            0x0405 => {
                let peer: [u8; 6] = p[..6].try_into().expect("an address");
                let status = match self.air.iter().any(|r| r.address == peer) {
                    true => SUCCESS,
                    false => PAGE_TIMEOUT,
                };
                self.connection_complete(status, peer);
                vec![self.status(opcode, SUCCESS)]
            }
            0x0408 => {
                let peer: [u8; 6] = p[..6].try_into().expect("an address");
                self.ok(opcode, &peer)
            }
            0x0409 => {
                let peer: [u8; 6] = p[..6].try_into().expect("an address");
                self.connection_complete(SUCCESS, peer);
                vec![self.status(opcode, SUCCESS)]
            }
            0x040a => {
                let peer: [u8; 6] = p[..6].try_into().expect("an address");
                self.connection_complete(p[6], peer);
                vec![self.status(opcode, SUCCESS)]
            }
            0x0406 => {
                let handle = u16::from_le_bytes([p[0], p[1]]);
                if self.by_handle(handle).is_none() {
                    return vec![self.status(opcode, UNKNOWN_CONNECTION)];
                }
                self.connections.retain(|c| c.handle != handle);
                let mut q = vec![SUCCESS];
                q.extend_from_slice(&handle.to_le_bytes());
                q.push(0x16);
                self.schedule(RESPONSE, Tag::Connection, event(DISCONNECTION_COMPLETE, &q));
                vec![self.status(opcode, SUCCESS)]
            }
            // Authentication: the host's link key first.
            0x0411 => {
                let handle = u16::from_le_bytes([p[0], p[1]]);
                let Some(connection) = self.by_handle(handle) else {
                    return vec![self.status(opcode, UNKNOWN_CONNECTION)];
                };
                let request = event(LINK_KEY_REQUEST, &connection.peer);
                self.schedule(RESPONSE, Tag::Connection, request);
                vec![self.status(opcode, SUCCESS)]
            }
            // A stored key authenticates at once; none starts Secure
            // Simple Pairing with the host's IO capabilities.
            0x040b | 0x040c => {
                let Some(connection) = self.by_peer(&p[..6]) else {
                    return vec![self.complete(opcode, UNKNOWN_CONNECTION, &p[..6])];
                };
                if opcode == 0x040b {
                    self.authenticated(connection);
                } else {
                    let request = self.by_address(&p, IO_CAPABILITY_REQUEST);
                    self.schedule(RESPONSE, Tag::Connection, request);
                }
                self.ok(opcode, &p[..6])
            }
            // The device has no input or output: Just Works, whose value
            // the host confirms.
            0x042b => {
                let mut response = p[..6].to_vec();
                response.extend_from_slice(&self.peer_io);
                self.schedule(
                    RESPONSE,
                    Tag::Connection,
                    event(IO_CAPABILITY_RESPONSE, &response),
                );
                let mut confirm = p[..6].to_vec();
                confirm.extend_from_slice(&VALUE.to_le_bytes());
                self.schedule(
                    RESPONSE,
                    Tag::Connection,
                    event(USER_CONFIRMATION_REQUEST, &confirm),
                );
                self.ok(opcode, &p[..6])
            }
            0x042c => {
                let Some(connection) = self.by_peer(&p[..6]) else {
                    return vec![self.complete(opcode, UNKNOWN_CONNECTION, &p[..6])];
                };
                let mut complete = vec![SUCCESS];
                complete.extend_from_slice(&connection.peer);
                self.schedule(
                    RESPONSE,
                    Tag::Connection,
                    event(SIMPLE_PAIRING_COMPLETE, &complete),
                );
                let mut key = connection.peer.to_vec();
                key.extend_from_slice(&LINK_KEY);
                key.push(0x04);
                self.schedule(
                    RESPONSE,
                    Tag::Connection,
                    event(LINK_KEY_NOTIFICATION, &key),
                );
                self.authenticated(connection);
                self.ok(opcode, &p[..6])
            }
            0x0413 | 0x2019 => {
                let handle = u16::from_le_bytes([p[0], p[1]]);
                if self.by_handle(handle).is_none() {
                    return vec![self.status(opcode, UNKNOWN_CONNECTION)];
                }
                let mut change = vec![SUCCESS];
                change.extend_from_slice(&handle.to_le_bytes());
                change.push(1);
                self.schedule(RESPONSE, Tag::Connection, event(ENCRYPTION_CHANGE, &change));
                vec![self.status(opcode, SUCCESS)]
            }
            // Reads of a connection: its handle, then zeros.
            0x0809 | 0x1405 | 0x1408 => self.ok(opcode, &[p[0], p[1], 0]),
            0x080c | 0x0c36 => self.ok(opcode, &[p[0], p[1], 0, 0]),
            0x080d | 0x0c37 | 0x201a | 0x201b => self.ok(opcode, &[p[0], p[1]]),
            0x041b | 0x041d | 0x041f | 0x2013 | 0x2016 | 0x040f => {
                vec![self.status(opcode, SUCCESS)]
            }
            // An audio link's settings and reads: its handle, then zeros.
            0x0c28 | 0x0811 | 0x0c08 => self.ok(opcode, &[p[0], p[1]]),
            0x0c27 | 0x1401 => self.ok(opcode, &[p[0], p[1], 0, 0]),
            0x0c2d | 0x1403 => self.ok(opcode, &[p[0], p[1], 0]),
            0x1406 => {
                let mut r = vec![p[0], p[1], 1];
                r.extend_from_slice(&[0xff; 10]);
                self.ok(opcode, &r)
            }
            // Sniff Mode and Exit Sniff Mode: a Mode Change (sniff 2,
            // active 0) with the interval.
            0x0803 | 0x0804 => {
                let handle = u16::from_le_bytes([p[0], p[1]]);
                if self.by_handle(handle).is_none() {
                    return vec![self.status(opcode, UNKNOWN_CONNECTION)];
                }
                let mode = if opcode == 0x0803 { 2 } else { 0 };
                let mut change = vec![SUCCESS, p[0], p[1], mode];
                change.extend_from_slice(if mode == 2 { &p[2..4] } else { &[0, 0] });
                self.schedule(RESPONSE, Tag::Connection, event(MODE_CHANGE, &change));
                vec![self.status(opcode, SUCCESS)]
            }
            // Switch Role: a Role Change to the role asked.
            0x080b => {
                let Some(connection) = self.by_peer(&p[..6]) else {
                    return vec![self.status(opcode, UNKNOWN_CONNECTION)];
                };
                let mut change = vec![SUCCESS];
                change.extend_from_slice(&connection.peer);
                change.push(p[6]);
                self.schedule(RESPONSE, Tag::Connection, event(ROLE_CHANGE, &change));
                vec![self.status(opcode, SUCCESS)]
            }
            0x0807 | 0x0810 | 0x0415 | 0x0c53 => vec![self.status(opcode, SUCCESS)],
            0x0433 | 0x0c60 => self.ok(opcode, &p[..6]),
            // Reject Synchronous Connection Request: the voice link the
            // peer asked for completes with the reason.
            0x042a => {
                let mut complete = vec![p[6], 0, 0];
                complete.extend_from_slice(&p[..6]);
                // eSCO, no intervals or lengths, transparent air mode.
                complete.extend_from_slice(&[0x02, 0, 0, 0, 0, 0, 0, 0x03]);
                self.schedule(
                    RESPONSE,
                    Tag::Connection,
                    event(SYNCHRONOUS_CONNECTION_COMPLETE, &complete),
                );
                vec![self.status(opcode, SUCCESS)]
            }
            // LE Create Connection: an advertiser in range connects.
            0x200d => {
                let peer: [u8; 6] = p[6..12].try_into().expect("an address");
                if self.advertisers.iter().any(|a| a.address == peer) {
                    let connection = self.connect(peer, true);
                    let mut q = vec![0x01, SUCCESS];
                    q.extend_from_slice(&connection.handle.to_le_bytes());
                    q.extend_from_slice(&[0x00, p[5]]);
                    q.extend_from_slice(&peer);
                    q.extend_from_slice(&[0x18, 0, 0, 0, 0xf4, 0x01, 0]);
                    self.schedule(RESPONSE, Tag::Connection, event(LE_META, &q));
                }
                vec![self.status(opcode, SUCCESS)]
            }
            0x200e => vec![self.complete(opcode, COMMAND_DISALLOWED, &[])],
            0x2003 => self.ok(opcode, &self.le_features),
            // LE Set Scan Parameters (7.8.10): not while scanning.
            0x200b => {
                let (interval, window) = (
                    u16::from_le_bytes([p[1], p[2]]),
                    u16::from_le_bytes([p[3], p[4]]),
                );
                if self.scanning.is_some() {
                    return vec![self.complete(opcode, COMMAND_DISALLOWED, &[])];
                }
                if p[0] > 1
                    || !(0x0004..=0x4000).contains(&interval)
                    || !(0x0004..=0x4000).contains(&window)
                    || window > interval
                {
                    return vec![self.complete(opcode, INVALID_PARAMETERS, &[])];
                }
                self.written.push((opcode, p));
                self.ok(opcode, &[])
            }
            // LE Set Scan Enable (7.8.11): a start hears each advertiser
            // in turn; a stop, of a scan or of none, hears nothing more.
            0x200c => match p[0] {
                0 => {
                    self.scanning = None;
                    self.scheduled.retain(|s| s.1 != Tag::Scan);
                    self.ok(opcode, &[])
                }
                1 => {
                    let active = self.stored(0x200b, &[0; 7])[0] == 1;
                    let filtered = p[1] == 1;
                    self.scanning = Some((active, filtered));
                    self.scheduled.retain(|s| s.1 != Tag::Scan);
                    let rounds = if filtered { 1 } else { 2 };
                    let mut heard = Vec::new();
                    for _ in 0..rounds {
                        for advertiser in &self.advertisers {
                            heard.push(self.form(advertiser, false));
                            if active {
                                heard.push(self.form(advertiser, true));
                            }
                        }
                    }
                    for (at, report) in (1..).zip(heard) {
                        self.schedule(at * self.response, Tag::Scan, report);
                    }
                    self.ok(opcode, &[])
                }
                _ => vec![self.complete(opcode, INVALID_PARAMETERS, &[])],
            },
            _ => vec![self.complete(opcode, UNKNOWN_COMMAND, &[])],
        }
    }
}

impl HostController for Chip {
    fn send(&mut self, packet: &Outbound) -> Result<bool, String> {
        if self.failed {
            return Err(String::from("the scripted controller failed"));
        }
        match packet {
            Outbound::Command(bytes) => {
                let opcode = u16::from_le_bytes([bytes[0], bytes[1]]);
                if self.fail == Some((opcode, self.times(opcode) + 1)) {
                    self.received.push(bytes.clone());
                    self.failed = true;
                    return Err(String::from("the scripted controller failed"));
                }
                for event in self.command(bytes) {
                    self.schedule(0, Tag::Answer, event);
                }
            }
            Outbound::Acl(bytes) => {
                self.acl.push(bytes.clone());
                if !self.hold_acl {
                    let mut p = vec![1];
                    p.extend_from_slice(
                        &(u16::from_le_bytes([bytes[0], bytes[1]]) & 0x0fff).to_le_bytes(),
                    );
                    p.extend_from_slice(&[1, 0]);
                    self.schedule(
                        RESPONSE,
                        Tag::Connection,
                        event(NUMBER_OF_COMPLETED_PACKETS, &p),
                    );
                }
            }
        }
        Ok(true)
    }

    fn poll(&mut self) -> Result<Vec<Packet>, String> {
        if self.failed {
            return Err(String::from("the scripted controller failed"));
        }
        // In time order, a command's answer before its procedure's events
        // at the same time, other ties as scheduled.
        self.scheduled.sort_by_key(|s| (s.0, s.1 != Tag::Answer));
        let due = self
            .scheduled
            .iter()
            .take_while(|s| s.0 <= self.now)
            .count();
        Ok(self
            .scheduled
            .drain(..due)
            .map(|(_, tag, packet)| match tag {
                Tag::Acl => Packet::Acl(packet),
                _ => Packet::Event(packet),
            })
            .collect())
    }
}

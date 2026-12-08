//! Which of the guest's commands go to the host's controller: only the
//! standard commands on [`FORWARDED`]. Everything else, every vendor command
//! (OGF 0x3F) above all, is the shadow model's. Vendor opcodes mean other
//! things to other vendors' firmware: on a Realtek controller 0xFC20
//! downloads firmware, 0xFC61 reads a register and 0xFC66 drops the
//! patch (Linux `drivers/bluetooth/btrtl.c`), so an Apple or Broadcom opcode
//! sent there could undo the host driver's setup. [`forward`] is the only
//! maker of a [`ChipCommand`], and it refuses any vendor opcode whatever the
//! list says, which a compile-time check also holds the list to.
//!
//! The list is milestone 1's and 3's. Milestone 1 lists nearby classic
//! devices: the controller resets and takes the guest's configuration
//! (event masks, inquiry mode, page timeout, names, class), runs inquiries
//! and remote name requests, and gives its address, and its buffers and
//! capabilities merged with the model's ([`Merge`]). Milestone 2 adds the LE
//! scan, which is not forwarded but translated ([`super::scan`]): the
//! controller is sent only the standard scan commands of [`SCAN`], made by
//! [`scan_command`]. Milestone 3 pairs and uses a mouse or keyboard: the
//! controller pages, accepts and drops connections, classic and LE, runs
//! classic Secure Simple Pairing (IO capabilities, user confirmation and
//! passkeys, link keys) and authentication and encryption on them, LE
//! encryption with the host's keys, and carries their ACL data
//! (`super::acl`); its scan enable is lent too, so a paired device can
//! reconnect. The commands the model lacks, the pairing and per-connection
//! ones, are on [`LENT`]: the shadow never sees them, and the guest's
//! Supported Commands gain each the controller has. It keeps local:
//!
//! - the identity the module gives (Read Local Version Information and the
//!   Broadcom vendor commands), so bluetoothd stays on its BCM20702B0 path;
//! - host flow control: controller-to-host flow control stays off in the
//!   host's controller, as Linux leaves it, and the USB queues push back;
//! - LE advertising: the guest is the central of its mice and keyboards;
//! - synchronous (SCO, eSCO) links, which the function does not carry: a
//!   peer's request for one is refused on the controller ([`reject_voice`])
//!   and never reaches the guest, and their features stay hidden;
//! - every other command no list names: its Supported Commands bit stays
//!   the model's, clear.
//!
//! Headphones and phones ride on milestone 3: an audio stream (A2DP) and a
//! phone's profiles are ACL data on a connection. What they add is lent
//! too: the link's sniff and role switch, its flush timeout and flush, flow
//! specification and QoS, and the reads macOS makes of an audio link, and
//! for phones a link key change, an encryption refresh, a refused OOB
//! request and keypress notifications; and the guest is shown the
//! controller's multi-slot and EDR packets, sniff and role switch
//! ([`LMP_FEATURES`]).
use super::{Cause, Completion};
use alloc::vec::Vec;
use stela_drivers::usb::bluetooth::MAX_ACL_PAYLOAD;

const VENDOR_GROUP: u16 = 0x3f;
const SUCCESS: u8 = 0x00;
const COMMAND_COMPLETE: u8 = 0x0e;
const COMMAND_STATUS: u8 = 0x0f;
/// Unknown Connection Identifier (Vol 1 Part F 1.3).
pub const UNKNOWN_CONNECTION: u8 = 0x02;

/// How the host controller's answer to a forwarded command becomes the
/// guest's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forward {
    /// Configuration, reset and resources: the controller's answer, unless
    /// it fails where the model succeeds.
    Strict,
    /// A radio procedure, whose error is the radio's outcome: the
    /// controller's answer whatever its status.
    Procedure,
    /// A capability: as [`Self::Strict`], its returns merged with the
    /// model's.
    Merge(Merge),
    /// A command the model lacks ([`LENT`]): the controller's answer
    /// whatever its status, which must have the event and return length
    /// the specification gives it.
    Lent(Shape),
}

/// How a capability the guest reads merges the controller's answer with
/// the model's, so bluetoothd stays on the path it was traced on with the
/// module (Core 4.0, BCM20702B0): it is shown no more than the model claims
/// and the milestones add ([`LENT`], [`LMP_FEATURES`], [`LE_FEATURES`]), and
/// never a forwarded command or a feature the controller lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merge {
    /// Read Local Supported Commands: the model's bitmap and [`LENT`]'s
    /// bits, less each forwarded or lent command the controller lacks. A
    /// command the shadow answers keeps its bit whatever the controller
    /// has.
    Commands,
    /// Read Local Supported Features: the model's features and
    /// [`LMP_FEATURES`], those the controller has too.
    Features,
    /// Read Local Extended Features, pages 0 and 1: likewise, under the
    /// model's page number and maximum page, 1. Later pages are the
    /// model's, empty, never asked of the controller: the module is a Core
    /// 4.0 part, so BR/EDR Secure Connections stays hidden.
    ExtendedFeatures,
    /// Read Buffer Size: the controller's ACL buffers, no longer than the
    /// transport carries, and no synchronous ones, as the function carries
    /// no SCO data.
    Buffers,
    /// LE Read Local Supported Features: the controller's that
    /// [`LE_FEATURES`] admits.
    LeFeatures,
    /// LE Read Buffer Size: the model's, 251 bytes eight times, whatever
    /// the controller's are. The bridge learns the controller's and fits
    /// the guest's LE data to them (`super::acl`), so bluetoothd's own flow
    /// control stays the one it was traced with.
    LeBuffers,
}

/// The LE features the guest is shown, those the controller has: LE
/// Encryption (bit 0), which pairing a mouse or keyboard needs. Any feature
/// bit bluetoothd reads as selecting LE Read Buffer Size v2 (0x2060) or Read
/// Local Supported Features v2 (0x2087) would send it a command the model
/// does not list, so none of those is here.
pub const LE_FEATURES: [u8; 8] = [0x01, 0, 0, 0, 0, 0, 0, 0];

/// The LMP features of page 0 the guest is shown beyond the model's, those
/// the controller has (Vol 2 Part C 3.3): 3- and 5-slot packets (bits 0,
/// 1), Encryption (2), which Secure Simple Pairing's links use, role switch
/// (5) and sniff (7), whose commands are lent; EDR ACL at 2 and 3 Mb/s (25,
/// 26) and its 3- and 5-slot packets (39, 40); sniff subrating (41), whose
/// command is lent, and pause encryption (42). bluetoothd asks a link only
/// for the packet types it reads the controller has, and one-slot
/// basic-rate packets carry about 170 kbit/s, below an A2DP SBC stream's
/// 328. No voice feature (SCO, eSCO, their packets and air codings) is
/// here: the function carries no synchronous data.
pub const LMP_FEATURES: [u8; 8] = [0xa7, 0, 0, 0x06, 0x80, 0x07, 0, 0];

impl Merge {
    /// The merged return parameters, of the model's length, which the
    /// controller's has.
    fn returns(self, shadow: &[u8], chip: &[u8]) -> Vec<u8> {
        let shown = |from: usize, allow: [u8; 8]| -> Vec<u8> {
            shadow[from..]
                .iter()
                .zip(allow)
                .zip(&chip[from..])
                .map(|((s, a), c)| (s | a) & c)
                .collect()
        };
        match self {
            Self::Commands => shadow
                .iter()
                .zip(LENT_MASK)
                .zip(chip)
                .zip(FORWARD_MASK)
                .map(|(((s, lent), c), forwarded)| (s | lent) & (!forwarded | c))
                .collect(),
            Self::Features => shown(0, LMP_FEATURES),
            Self::ExtendedFeatures => {
                let page = if shadow[0] == 0 { LMP_FEATURES } else { [0; 8] };
                shadow[..2].iter().copied().chain(shown(2, page)).collect()
            }
            Self::Buffers => {
                let acl = u16::from_le_bytes([chip[0], chip[1]]).min(MAX_ACL_PAYLOAD as u16);
                let [low, high] = acl.to_le_bytes();
                alloc::vec![low, high, 0, chip[3], chip[4], 0, 0]
            }
            Self::LeFeatures => chip.iter().zip(LE_FEATURES).map(|(c, a)| c & a).collect(),
            Self::LeBuffers => shadow.to_vec(),
        }
    }
}

/// The standard commands forwarded (opcode, Supported Commands octet and
/// bit of Bluetooth Core v5.4 Vol 4 Part E 6.27, parameter length of
/// 7.1-7.8, kind). Each is one the model implements and lists. A command of
/// another parameter length is the shadow's: the controller is never sent
/// what its specification does not describe.
pub const FORWARDED: &[(u16, u8, u8, u8, Forward)] = &[
    // Link control: inquiry and remote names.
    (0x0401, 0, 0, 5, Forward::Procedure),  // Inquiry
    (0x0402, 0, 1, 0, Forward::Procedure),  // Inquiry Cancel
    (0x0419, 2, 3, 10, Forward::Procedure), // Remote Name Request
    (0x041a, 2, 4, 6, Forward::Procedure),  // Remote Name Request Cancel
    // Link control: connections (milestone 3).
    (0x0405, 0, 4, 13, Forward::Procedure), // Create Connection
    (0x0406, 0, 5, 3, Forward::Procedure),  // Disconnect
    (0x0408, 0, 7, 6, Forward::Procedure),  // Create Connection Cancel
    // Link policy.
    (0x080e, 5, 3, 0, Forward::Strict), // Read Default Link Policy Settings
    (0x080f, 5, 4, 2, Forward::Strict), // Write Default Link Policy Settings
    // Controller and baseband.
    (0x0c01, 5, 6, 8, Forward::Strict),    // Set Event Mask
    (0x0c03, 5, 7, 0, Forward::Strict),    // Reset
    (0x0c13, 7, 0, 248, Forward::Strict),  // Write Local Name
    (0x0c14, 7, 1, 0, Forward::Strict),    // Read Local Name
    (0x0c15, 7, 2, 0, Forward::Strict),    // Read Connection Accept Timeout
    (0x0c16, 7, 3, 2, Forward::Strict),    // Write Connection Accept Timeout
    (0x0c17, 7, 4, 0, Forward::Strict),    // Read Page Timeout
    (0x0c18, 7, 5, 2, Forward::Strict),    // Write Page Timeout
    (0x0c19, 7, 6, 0, Forward::Strict),    // Read Scan Enable
    (0x0c1a, 7, 7, 1, Forward::Strict),    // Write Scan Enable
    (0x0c1b, 8, 0, 0, Forward::Strict),    // Read Page Scan Activity
    (0x0c1c, 8, 1, 4, Forward::Strict),    // Write Page Scan Activity
    (0x0c1d, 8, 2, 0, Forward::Strict),    // Read Inquiry Scan Activity
    (0x0c1e, 8, 3, 4, Forward::Strict),    // Write Inquiry Scan Activity
    (0x0c1f, 8, 4, 0, Forward::Strict),    // Read Authentication Enable
    (0x0c20, 8, 5, 1, Forward::Strict),    // Write Authentication Enable
    (0x0c23, 9, 0, 0, Forward::Strict),    // Read Class Of Device
    (0x0c24, 9, 1, 3, Forward::Strict),    // Write Class Of Device
    (0x0c25, 9, 2, 0, Forward::Strict),    // Read Voice Setting
    (0x0c26, 9, 3, 2, Forward::Strict),    // Write Voice Setting
    (0x0c42, 12, 4, 0, Forward::Strict),   // Read Inquiry Scan Type
    (0x0c43, 12, 5, 1, Forward::Strict),   // Write Inquiry Scan Type
    (0x0c44, 12, 6, 0, Forward::Strict),   // Read Inquiry Mode
    (0x0c45, 12, 7, 1, Forward::Strict),   // Write Inquiry Mode
    (0x0c46, 13, 0, 0, Forward::Strict),   // Read Page Scan Type
    (0x0c47, 13, 1, 1, Forward::Strict),   // Write Page Scan Type
    (0x0c51, 17, 0, 0, Forward::Strict),   // Read Extended Inquiry Response
    (0x0c52, 17, 1, 241, Forward::Strict), // Write Extended Inquiry Response
    (0x0c55, 17, 5, 0, Forward::Strict),   // Read Simple Pairing Mode
    (0x0c56, 17, 6, 1, Forward::Strict),   // Write Simple Pairing Mode
    (0x0c58, 18, 0, 0, Forward::Strict),   // Read Inquiry Response Transmit Power Level
    (0x0c5a, 18, 2, 0, Forward::Strict),   // Read Default Erroneous Data Reporting
    (0x0c5b, 18, 3, 1, Forward::Strict),   // Write Default Erroneous Data Reporting
    (0x0c63, 22, 2, 8, Forward::Strict),   // Set Event Mask Page 2
    (0x0c6c, 24, 5, 0, Forward::Strict),   // Read LE Host Support
    (0x0c6d, 24, 6, 2, Forward::Strict),   // Write LE Host Support
    // Informational: the capabilities, merged, and the controller's own
    // address.
    (0x1002, 14, 4, 0, Forward::Merge(Merge::Commands)), // Read Local Supported Commands
    (0x1003, 14, 5, 0, Forward::Merge(Merge::Features)), // Read Local Supported Features
    (0x1004, 14, 6, 1, Forward::Merge(Merge::ExtendedFeatures)), // Read Local Extended Features
    (0x1005, 14, 7, 0, Forward::Merge(Merge::Buffers)),  // Read Buffer Size
    (0x1009, 15, 1, 0, Forward::Strict),                 // Read BD_ADDR
    // LE: the event mask and the features, merged, the buffers learned.
    (0x2001, 25, 0, 8, Forward::Strict), // LE Set Event Mask
    (0x2002, 25, 1, 0, Forward::Merge(Merge::LeBuffers)), // LE Read Buffer Size
    (0x2003, 25, 2, 0, Forward::Merge(Merge::LeFeatures)), // LE Read Local Supported Features
    // LE connections (milestone 3): the central's side, and the filter
    // accept list it may connect from.
    (0x200d, 26, 4, 25, Forward::Procedure), // LE Create Connection
    (0x200e, 26, 5, 0, Forward::Procedure),  // LE Create Connection Cancel
    (0x200f, 26, 6, 0, Forward::Strict),     // LE Read Filter Accept List Size
    (0x2010, 26, 7, 0, Forward::Procedure),  // LE Clear Filter Accept List
    (0x2011, 27, 0, 7, Forward::Procedure),  // LE Add Device To Filter Accept List
    (0x2012, 27, 1, 7, Forward::Procedure),  // LE Remove Device From Filter Accept List
];

/// What the guest is answered for a command of [`LENT`]: its event and the
/// return parameters' length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// Command Status.
    Status,
    /// Command Complete whose return parameters after the status are the
    /// command's first `echo` parameter bytes (a connection handle or an
    /// address), as the specification has them, then `more` bytes.
    Complete { echo: u8, more: u8 },
}

const ADDRESS: Shape = Shape::Complete { echo: 6, more: 0 };
const HANDLE: Shape = Shape::Complete { echo: 2, more: 0 };

/// The standard commands milestones 3 and 4 lend that the model lacks (opcode,
/// Supported Commands octet and bit of Vol 4 Part E 6.27, parameter length
/// of 7.1-7.8, answer): a connection's setup, pairing and encryption,
/// classic and LE, and the reads and settings bluetoothd makes of a
/// connection. The shadow never sees one; once the bridge has fallen back,
/// each is answered Unknown Connection Identifier in its shape
/// ([`refusal`]), as the connections it names are gone.
pub const LENT: &[(u16, u8, u8, u8, Shape)] = &[
    (0x0409, 1, 0, 7, Shape::Status), // Accept Connection Request
    (0x040a, 1, 1, 7, Shape::Status), // Reject Connection Request
    (0x040b, 1, 2, 22, ADDRESS),      // Link Key Request Reply
    (0x040c, 1, 3, 6, ADDRESS),       // Link Key Request Negative Reply
    (0x040d, 1, 4, 23, ADDRESS),      // PIN Code Request Reply
    (0x040e, 1, 5, 6, ADDRESS),       // PIN Code Request Negative Reply
    (0x040f, 1, 6, 4, Shape::Status), // Change Connection Packet Type
    (0x0411, 1, 7, 2, Shape::Status), // Authentication Requested
    (0x0413, 2, 0, 3, Shape::Status), // Set Connection Encryption
    (0x041b, 2, 5, 2, Shape::Status), // Read Remote Supported Features
    (0x041c, 2, 6, 3, Shape::Status), // Read Remote Extended Features
    (0x041d, 2, 7, 2, Shape::Status), // Read Remote Version Information
    (0x041f, 3, 0, 2, Shape::Status), // Read Clock Offset
    (0x042b, 18, 7, 9, ADDRESS),      // IO Capability Request Reply
    (0x042c, 19, 0, 6, ADDRESS),      // User Confirmation Request Reply
    (0x042d, 19, 1, 6, ADDRESS),      // User Confirmation Request Negative Reply
    (0x042e, 19, 2, 10, ADDRESS),     // User Passkey Request Reply
    (0x042f, 19, 3, 6, ADDRESS),      // User Passkey Request Negative Reply
    (0x0434, 20, 3, 7, ADDRESS),      // IO Capability Request Negative Reply
    // Phones: a link key change, a refused OOB request, keypresses.
    (0x0415, 2, 1, 2, Shape::Status),  // Change Connection Link Key
    (0x0433, 19, 7, 6, ADDRESS),       // Remote OOB Data Request Negative Reply
    (0x0c53, 17, 2, 2, Shape::Status), // Refresh Encryption Key
    (0x0c60, 20, 2, 7, ADDRESS),       // Send Keypress Notification
    // Audio links: sniff, role, flow and flushing.
    (0x0803, 4, 2, 10, Shape::Status), // Sniff Mode
    (0x0804, 4, 3, 2, Shape::Status),  // Exit Sniff Mode
    (0x0807, 4, 6, 20, Shape::Status), // QoS Setup
    (0x080b, 5, 0, 7, Shape::Status),  // Switch Role
    (0x0810, 5, 5, 21, Shape::Status), // Flow Specification
    (0x0811, 17, 4, 8, HANDLE),        // Sniff Subrating
    (0x0c08, 6, 1, 2, HANDLE),         // Flush
    (0x0c27, 9, 4, 2, Shape::Complete { echo: 2, more: 2 }), // Read Automatic Flush Timeout
    (0x0c28, 9, 5, 4, HANDLE),         // Write Automatic Flush Timeout
    (0x0c2d, 10, 2, 3, Shape::Complete { echo: 2, more: 1 }), // Read Transmit Power Level
    (0x1401, 15, 2, 2, Shape::Complete { echo: 2, more: 2 }), // Read Failed Contact Counter
    (0x1403, 15, 4, 2, Shape::Complete { echo: 2, more: 1 }), // Read Link Quality
    (0x1406, 15, 6, 2, Shape::Complete { echo: 2, more: 11 }), // Read AFH Channel Map
    (0x0809, 4, 7, 2, Shape::Complete { echo: 2, more: 1 }), // Role Discovery
    (0x080c, 5, 1, 2, Shape::Complete { echo: 2, more: 2 }), // Read Link Policy Settings
    (0x080d, 5, 2, 4, HANDLE),         // Write Link Policy Settings
    (0x0c36, 11, 0, 2, Shape::Complete { echo: 2, more: 2 }), // Read Link Supervision Timeout
    (0x0c37, 11, 1, 4, HANDLE),        // Write Link Supervision Timeout
    (0x1405, 15, 5, 2, Shape::Complete { echo: 2, more: 1 }), // Read RSSI
    (0x1408, 20, 4, 2, Shape::Complete { echo: 2, more: 1 }), // Read Encryption Key Size
    (0x2013, 27, 2, 14, Shape::Status), // LE Connection Update
    (0x2016, 27, 5, 2, Shape::Status), // LE Read Remote Features
    (0x2019, 28, 0, 28, Shape::Status), // LE Enable Encryption
    (0x201a, 28, 1, 18, HANDLE),       // LE Long Term Key Request Reply
    (0x201b, 28, 2, 2, HANDLE),        // LE Long Term Key Request Negative Reply
];

/// The Supported Commands bits of [`FORWARDED`] and [`LENT`].
const FORWARD_MASK: [u8; 64] = {
    let mut mask = [0; 64];
    let mut i = 0;
    while i < FORWARDED.len() {
        let (_, octet, bit, _, _) = FORWARDED[i];
        mask[octet as usize] |= 1 << bit;
        i += 1;
    }
    let mut i = 0;
    while i < LENT.len() {
        let (_, octet, bit, _, _) = LENT[i];
        mask[octet as usize] |= 1 << bit;
        i += 1;
    }
    mask
};

/// The Supported Commands bits of [`LENT`] alone.
const LENT_MASK: [u8; 64] = {
    let mut mask = [0; 64];
    let mut i = 0;
    while i < LENT.len() {
        let (_, octet, bit, _, _) = LENT[i];
        mask[octet as usize] |= 1 << bit;
        i += 1;
    }
    mask
};

/// Read Local Extended Features, whose pages past 1 are the model's.
const READ_EXTENDED_FEATURES: u16 = 0x1004;

/// The standard LE commands the scan translation sends (opcode, parameter
/// length): LE Set Scan Parameters and LE Set Scan Enable (Vol 4 Part E
/// 7.8.10-7.8.11), and LE Set Random Address (7.8.4), which a scan stopped
/// first lets the controller take.
pub const SCAN: &[(u16, u8)] = &[(0x200b, 7), (0x200c, 2), (0x2005, 6)];

/// Reject Synchronous Connection Request (Vol 4 Part E 7.1.28): the
/// bridge's own command, refusing a peer's voice link.
pub const REJECT_VOICE: u16 = 0x042a;
/// Connection Rejected due to Limited Resources (Vol 1 Part F 1.3), one of
/// the three reasons 7.1.28 allows: the function has no synchronous pipe to
/// carry the voice.
pub const LIMITED_RESOURCES: u8 = 0x0d;

// No vendor opcode is ever on any list, and none is on two.
const _: () = {
    let mut i = 0;
    while i < FORWARDED.len() {
        assert!(FORWARDED[i].0 >> 10 != VENDOR_GROUP);
        i += 1;
    }
    let mut i = 0;
    while i < SCAN.len() {
        assert!(SCAN[i].0 >> 10 != VENDOR_GROUP);
        i += 1;
    }
    assert!(REJECT_VOICE >> 10 != VENDOR_GROUP);
    let mut i = 0;
    while i < LENT.len() {
        assert!(LENT[i].0 >> 10 != VENDOR_GROUP);
        let mut j = 0;
        while j < FORWARDED.len() {
            assert!(FORWARDED[j].0 != LENT[i].0);
            j += 1;
        }
        i += 1;
    }
};

/// A command the host's controller may be sent: a standard command on
/// [`FORWARDED`], [`LENT`] or [`SCAN`], or the bridge's refusal of a voice
/// link, never a vendor one. [`forward`], [`scan_command`] and
/// [`reject_voice`] are its only makers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChipCommand(Vec<u8>);

impl ChipCommand {
    pub fn opcode(&self) -> u16 {
        u16::from_le_bytes([self.0[0], self.0[1]])
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

/// Whether `opcode` is a vendor command's.
pub fn vendor(opcode: u16) -> bool {
    opcode >> 10 == VENDOR_GROUP
}

/// `packet`, a whole command, as one for the host's controller, and how its
/// answer becomes the guest's; `None` for a command the shadow answers,
/// which a listed command of another parameter length is.
pub fn forward(packet: &[u8]) -> Option<(ChipCommand, Forward)> {
    let opcode = u16::from_le_bytes([*packet.first()?, *packet.get(1)?]);
    if vendor(opcode) {
        return None;
    }
    let (length, kind) = FORWARDED
        .iter()
        .find(|entry| entry.0 == opcode)
        .map(|&(_, _, _, length, kind)| (length, kind))
        .or_else(|| {
            let &(_, _, _, length, shape) = LENT.iter().find(|entry| entry.0 == opcode)?;
            Some((length, Forward::Lent(shape)))
        })?;
    if packet.len() != 3 + usize::from(length) || packet[2] != length {
        return None;
    }
    if opcode == READ_EXTENDED_FEATURES && packet.get(3).is_none_or(|&page| page > 1) {
        return None;
    }
    Some((ChipCommand(packet.to_vec()), kind))
}

/// The guest's answer to `packet`, a whole command of [`LENT`] in `shape`,
/// when the controller cannot give it: Unknown Connection Identifier, with
/// the handle or address it names and the rest zero. After a fallback the
/// connections it could name are gone, as the guest was told.
pub fn refusal(packet: &[u8], shape: Shape) -> Vec<u8> {
    let [low, high] = [packet[0], packet[1]];
    match shape {
        Shape::Status => alloc::vec![COMMAND_STATUS, 4, UNKNOWN_CONNECTION, 1, low, high],
        Shape::Complete { echo, more } => {
            let (echo, more) = (usize::from(echo), usize::from(more));
            let mut event = alloc::vec![
                COMMAND_COMPLETE,
                (4 + echo + more) as u8,
                1,
                low,
                high,
                UNKNOWN_CONNECTION
            ];
            event.extend_from_slice(&packet[3..3 + echo]);
            event.resize(6 + echo + more, 0);
            event
        }
    }
}

/// The scan command `opcode` with `parameters`, for the scan translation.
///
/// # Panics
///
/// When `opcode` is not on [`SCAN`] or `parameters` is not its length: the
/// translation makes only these.
pub fn scan_command(opcode: u16, parameters: &[u8]) -> ChipCommand {
    let &(_, length) = SCAN
        .iter()
        .find(|entry| entry.0 == opcode)
        .expect("a scan command");
    assert_eq!(parameters.len(), usize::from(length), "{opcode:#06x}");
    let mut packet = opcode.to_le_bytes().to_vec();
    packet.push(length);
    packet.extend_from_slice(parameters);
    ChipCommand(packet)
}

/// The bridge's refusal of the voice link `peer` asked for: Reject
/// Synchronous Connection Request, [`LIMITED_RESOURCES`].
pub fn reject_voice(peer: [u8; 6]) -> ChipCommand {
    let mut packet = REJECT_VOICE.to_le_bytes().to_vec();
    packet.push(7);
    packet.extend_from_slice(&peer);
    packet.push(LIMITED_RESOURCES);
    ChipCommand(packet)
}

/// The return parameters of the guest's answer to a forwarded command,
/// from the host controller's answer `chip` and the shadow's, or why the
/// bridge falls back instead.
pub(super) fn answer(
    kind: Forward,
    shadow: Option<&Completion<'_>>,
    chip: &Completion<'_>,
) -> Result<Vec<u8>, Cause> {
    if let Forward::Lent(shape) = kind {
        let fits = match shape {
            Shape::Status => chip.code == COMMAND_STATUS,
            Shape::Complete { echo, more } => {
                chip.code == COMMAND_COMPLETE
                    && chip.returns.len() == usize::from(echo) + usize::from(more)
            }
        };
        return fits.then(|| chip.returns.to_vec()).ok_or(Cause::Malformed);
    }
    let Some(shadow) = shadow else {
        return Ok(chip.returns.to_vec());
    };
    if chip.code != shadow.code || chip.returns.len() != shadow.returns.len() {
        return Err(Cause::Malformed);
    }
    let refused = chip.status != SUCCESS && shadow.status == SUCCESS;
    if refused && kind != Forward::Procedure {
        return Err(Cause::Refused(chip.status));
    }
    Ok(match kind {
        Forward::Merge(merge) if chip.status == SUCCESS => {
            merge.returns(shadow.returns, chip.returns)
        }
        _ => chip.returns.to_vec(),
    })
}

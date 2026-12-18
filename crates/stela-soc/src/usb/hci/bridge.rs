//! A host controller lent to the guest behind Apple's module
//! (`--bluetooth-lend`): the function keeps the module's identity, a shadow
//! of the controller model ([`Model`]) answers every vendor command and
//! every command the milestones keep local, and only the standard commands
//! on [`policy`]'s lists go to the host's controller, whose answers the
//! guest gets.
//!
//! The bridge decides, packet by packet, and does no I/O: [`Bridge::command`],
//! [`Bridge::acl`] and [`Bridge::chip_event`] return [`Step`]s, an event for
//! the guest or a command or ACL data for the host's controller, which the
//! function queues for its owner to carry.
//!
//! - The shadow executes every command the model implements, so it always
//!   holds the state the guest set. Its own later events (an inquiry or
//!   page that ends) are discarded while the bridge forwards. A command the
//!   model lacks (`policy::LENT`) never reaches it.
//! - One forwarded command is in flight. The guest always sees one command
//!   credit, as from the model; later commands wait their turn.
//! - Every forwarded command is answered by [`DEADLINE`]. If the host's
//!   controller has not answered by then, fails, or answers with an error the
//!   model would not give or of another kind or length than the model's, the
//!   bridge falls back: the guest gets the shadow's answer to that command
//!   and the shadow answers everything after it, for the rest of the boot.
//!   Nothing goes to the host's controller again. So bluetoothd's bring-up,
//!   and Setup's first screen, which waits for it, never wait on a stalled
//!   controller. A fallback ends what the controller ran for the guest: an
//!   inquiry completes, a name request or page times out, and each open
//!   connection is disconnected (Connection Timeout), so bluetoothd waits on
//!   none of them, and their data are the shadow's from then on, each packet
//!   given back with Number Of Completed Packets.
//! - The controller's events reach the guest as they are, but for its
//!   vendor events, credits alone and answers to commands no longer in
//!   flight, which are dropped, its Number Of Completed Packets, which
//!   becomes the guest's own ([`acl`]), and a Hardware Error, which falls
//!   back. After a guest bus reset or a new configuration, which reach the
//!   shadow but never the controller (a USB reset would lose its patched
//!   firmware), its events stay out until the guest's next HCI Reset is
//!   answered.
//! - Milestone 2 runs the guest's LE scan on the controller ([`scan`]):
//!   Apple's multi-core scan commands, and the standard ones, become the
//!   controller's LE Set Scan Parameters and Enable, one guest command
//!   being one to three of the controller's, and its advertising reports
//!   reach the guest as LE Advertising Reports while the guest's scan
//!   runs.
//! - Milestone 3 pairs and uses mice and keyboards: connections, classic
//!   and LE, are the controller's, as are their pairing, authentication and
//!   encryption; the data of each connection the controller reported cross
//!   both ways under the controller's own buffer credits ([`acl`]). The
//!   guest's address is the controller's: Read BD_ADDR is forwarded, and
//!   the shadow takes what the controller said, and keeps it over a bus
//!   reset, so a fallback later in the boot leaves the guest the address
//!   its pairings are bound to. A Write BD_ADDR of the guest is the
//!   module's alone (no vendor command reaches the controller); bluetoothd
//!   26B123 was never seen to send one.
//! - Headphones and phones ride on milestone 3's connections: music
//!   (A2DP) and a phone's profiles are their ACL data. Their links' sniff,
//!   role switch, flushing and reads are lent (`policy::LENT`). A voice
//!   link (SCO, eSCO) a peer asks for is not carried: the function has no
//!   synchronous pipe, so the bridge rejects the request on the controller
//!   itself, at once, with Limited Resources, and the guest never sees the
//!   request or the link's end. macOS keeps a headset for music, without
//!   its microphone, and nothing waits for the Connection Accept Timeout.
//!   The guest itself asks for none: no voice command or feature is shown.
//! - Each pairing step that crosses the bridge is a line of its log
//!   ([`notes`]), its peer's address masked and no secret named, as are a
//!   link's sniff and role changes, each voice link refused, and the
//!   connections' data at each fourfold; so are the L2CAP signalling of
//!   each classic connection and its AVDTP signals ([`l2cap`]), which show
//!   how far headphones' profiles got.
//! - The owner carries packets to and from the controller through a
//!   [`Link`] and the [`HostController`] trait.
use super::model::Model;
use crate::counter::FREQUENCY_HZ;
use alloc::{collections::VecDeque, vec, vec::Vec};
use core::fmt;

pub mod acl;
pub mod l2cap;
pub mod link;
pub mod notes;
pub mod policy;
pub mod scan;

pub use link::{HostController, Link};
pub use notes::Note;
pub use policy::ChipCommand;

/// System counts the host's controller has to answer a forwarded command:
/// two seconds, Linux's `HCI_CMD_TIMEOUT`. An AX210 holding a link in
/// sniff mode (2048 slots, 1.28 s) left LE Set Scan Enable and Inquiry
/// Cancel unanswered for a second, and the lend fell back on the second.
pub const DEADLINE: u64 = 2 * FREQUENCY_HZ;

/// Commands that wait behind the one in flight; more stall the guest's
/// control transfer until one is answered.
pub const BACKLOG: usize = 64;

// Events (Bluetooth Core v5.4 Vol 4 Part E 7.7).
const COMMAND_COMPLETE: u8 = 0x0e;
const COMMAND_STATUS: u8 = 0x0f;

/// What the bridge does with a packet: an event for the guest, or a command
/// or ACL data for the host's controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Guest(Vec<u8>),
    Chip(ChipCommand),
    /// ACL data for one of the controller's connections ([`acl`]).
    ChipAcl(Vec<u8>),
}

/// Why the bridge fell back to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// No answer by [`DEADLINE`].
    Timeout,
    /// This error status where the model answers success.
    Refused(u8),
    /// An answer of another kind or length than the model's.
    Malformed,
    /// The host's controller failed.
    HostFailed,
    /// The host's controller reported a Hardware Error with this code
    /// (Vol 4 Part E 7.7.16): its firmware has failed, and whatever it was
    /// running is lost.
    HardwareError(u8),
    /// bluetoothd began its bring-up again [`RESTARTS`] times after its
    /// start-up, each time after a session it left with no HCI Reset before
    /// the session came up: it restarts so when it rejects the bring-up's
    /// answers, and Setup's first screen waits for it. An HCI Reset that
    /// powers the controller off, which the next session's own reset
    /// follows, is none of these, nor is a session's end after it came up.
    Restarted,
    /// The controller answered a step of the guest's LE scan change, its
    /// own command `step`, with this error status.
    ScanRefused { step: u16, status: u8 },
}

/// Restarts of bluetoothd's bring-up after the start-up's first answered
/// HCI Reset at which the bridge falls back: one restart passes, the second
/// is the model's.
///
/// A restart is an HCI Reset that a session's commands follow, after one
/// that ended with no reset: bluetoothd exited mid-session (it exits so on
/// "HCI initialization failed", reason 108) and its next instance begins
/// with a reset. bluetoothd powering the controller off is an HCI Reset that
/// ends its session: the guest closes its pipes, and the next command, when
/// the controller is turned on again, is the next session's reset. Neither
/// that reset nor the one powering it on is a restart (dev64's Intel AX211
/// boot of 2026-12-04: a restart at 97.7 s, the power-off at 98.8 s, the
/// guest's pipes stopped at once, and the power-on at 266.8 s with no
/// command between, bluetoothd's process restarting once all boot).
///
/// Nor is the bring-up after a session that came up, the controller having
/// run its LE scan or a connection for it ([`Counters::late_restarts`]):
/// bluetoothd accepted that bring-up, and ended while it ran, as a crash
/// ends it. The model, which has no radio, answers no better then; Setup's
/// first screen waited for that session already. On paulstelian97's
/// MT7925 (Framework 13, 2026-12-02) bluetoothd left its first session
/// after Write Class Of Device, as it did on every tester's first boot with
/// a lent controller, and its next ran nine minutes, its LE scan on, until
/// it ended as a speaker connected; its next instance's bring-up was
/// counted as the second restart and the controller was the model's for
/// the rest of the boot.
pub const RESTARTS: u64 = 2;

/// Refused voice links whose end the bridge waits for, to keep from the
/// guest; an older one's end, should it come later, reaches the guest,
/// which ignores a link it never knew.
const REFUSED_VOICE: usize = 8;

/// The guest's ACL packets sent at which the first data line is logged.
pub const DATA_NOTED: u64 = 64;

/// Scan steps in a row the controller may leave unanswered before the
/// bridge falls back. The scan is the guest's background search, which
/// the shadow answers anyway; a step with no answer (an AX210 with an
/// A2DP link open gave none to an LE Set Scan Enable) leaves the controller's
/// scan unknown and its credit back, as Linux's `hci_cmd_timeout` sets
/// `cmd_cnt` to one, so its connections are kept. Only a controller that
/// answers no scan step at all is taken for gone.
pub const SCAN_TIMEOUTS: u8 = 3;

/// System counts the host's controller has to answer a command other than a
/// scan step before the bridge falls back: eight seconds. Past
/// [`DEADLINE`] the command is logged as slow and waited for, since an
/// AX210 holding a link in sniff mode answered LE Set Scan Enable 2038 and
/// 3139 ms after it was sent (T480 boot 31): a slow answer delays its one
/// command instead of ending every connection. A scan step is answered by
/// the shadow at [`DEADLINE`] instead ([`SCAN_TIMEOUTS`]).
pub const LAST_DEADLINE: u64 = 8 * FREQUENCY_HZ;

/// [`LAST_DEADLINE`] in milliseconds, as the log says it.
pub const LAST_DEADLINE_MS: u64 = LAST_DEADLINE * 1000 / FREQUENCY_HZ;

/// [`DEADLINE`] in milliseconds, as the log says it.
pub const DEADLINE_MS: u64 = DEADLINE * 1000 / FREQUENCY_HZ;

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(f, "no answer in {LAST_DEADLINE_MS} ms"),
            Self::Refused(status) => write!(f, "status {status:#04x} where the model succeeds"),
            Self::Malformed => f.write_str("an answer of another kind or length than the model's"),
            Self::HostFailed => f.write_str("the host controller failed"),
            Self::HardwareError(code) => {
                write!(f, "the host controller reported Hardware Error {code:#04x}")
            }
            Self::Restarted => write!(
                f,
                "bluetoothd began its bring-up again {RESTARTS} times after its start-up, \
                 each after a session it left with no reset, as it does when it rejects \
                 the bring-up"
            ),
            Self::ScanRefused { step, status } => write!(
                f,
                "the host controller answered the LE scan step {step:#06x} with status \
                 {status:#04x}"
            ),
        }
    }
}

/// The command the bridge fell back at, if one was in flight, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fallback {
    pub opcode: Option<u16>,
    pub cause: Cause,
}

impl fmt::Display for Fallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.opcode {
            Some(opcode) => write!(f, "{opcode:#06x} {}", self.cause),
            None => write!(f, "between commands: {}", self.cause),
        }
    }
}

/// Counters for the owner's log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// Commands sent to the host's controller.
    pub forwarded: u64,
    /// Commands the shadow answered while the bridge forwarded.
    pub local: u64,
    /// Events of the host's controller the guest got.
    pub passed: u64,
    /// Packets of the host's controller dropped: vendor events, credits
    /// alone, stale answers, ACL data for no connection the guest knows,
    /// what comes while it is kept out after a guest reset, and everything
    /// after the fallback.
    pub dropped: u64,
    /// Restarts of the guest's bring-up after the first HCI Reset the
    /// controller answered ([`RESTARTS`]).
    pub restarts: u64,
    /// HCI Resets of the guest that ended a session, the next command being
    /// a reset too: bluetoothd powering the controller off, then on.
    pub power_cycles: u64,
    /// Bring-ups after a session that came up, the controller having run
    /// its LE scan or a connection, and that bluetoothd left with no reset:
    /// it ended while it ran, which is no restart ([`RESTARTS`]).
    pub late_restarts: u64,
    /// LE scans the controller started for the guest, the one it runs,
    /// and the last it started.
    pub le_scans: u64,
    pub le_scan: Option<scan::Running>,
    pub le_last_scan: Option<scan::Running>,
    /// The controller's advertising reports the guest got, and those
    /// dropped: while the guest's scan was off, without a legacy form, or
    /// malformed.
    pub le_reports_forwarded: u64,
    pub le_reports_dropped: u64,
    /// The connections' data ([`acl`]), and how many are open now.
    pub acl: acl::Counters,
    pub connections: usize,
    /// Connections the fallback ended for the guest.
    pub connections_ended: u64,
    /// Voice links (SCO, eSCO) peers asked for, which the bridge refused
    /// on the controller: the function carries no synchronous data.
    pub voice_refused: u64,
}

/// What the controller does for the command in flight.
#[derive(Debug, Clone)]
enum Kind {
    /// It is the guest's command, forwarded.
    Forward(policy::Forward),
    /// The guest's LE scan change, in the controller's steps.
    Scan(scan::Steps),
    /// The bridge's own command (a voice link's refusal): the guest never
    /// asked, so its answer, or a fallback, gives the guest nothing.
    Own,
}

/// The forwarded command in flight.
#[derive(Debug, Clone)]
struct Pending {
    opcode: u16,
    /// The opcode of the controller's command in flight: the guest's, or a
    /// scan step's.
    chip_opcode: u16,
    parameters: Vec<u8>,
    kind: Kind,
    /// The shadow's answer, the first of its events, given on a fallback;
    /// for a command the model lacks, its refusal (`policy::refusal`).
    shadow: Vec<Vec<u8>>,
    deadline: u64,
    /// The command, while it waits for one of the controller's credits.
    unsent: Option<ChipCommand>,
    /// Whether it passed [`DEADLINE`] and is waited for until
    /// [`LAST_DEADLINE`].
    slow: bool,
}

impl Pending {
    /// The guest's command, whole.
    fn packet(&self) -> Vec<u8> {
        let mut packet = self.opcode.to_le_bytes().to_vec();
        packet.push(self.parameters.len() as u8);
        packet.extend_from_slice(&self.parameters);
        packet
    }
}

/// The bridge.
#[derive(Debug, Clone)]
pub struct Bridge {
    shadow: Model,
    fallen: Option<Fallback>,
    pending: Option<Pending>,
    backlog: VecDeque<Vec<u8>>,
    /// Whether the controller is kept out until the guest's next HCI Reset
    /// is answered: the guest reset or configured the function again, and
    /// the controller, which no USB reset reaches, may still send what the
    /// old session asked for.
    resync: bool,
    /// The BD_ADDR the guest wrote with the module's vendor command.
    written: Option<[u8; 6]>,
    /// Whether the controller reported another address than that.
    address_differs: bool,
    /// The controller's own address, once Read BD_ADDR gave it: the
    /// shadow's after a bus reset too.
    chip_address: Option<[u8; 6]>,
    /// The controller's procedures the guest saw start and not yet end.
    running: Vec<Running>,
    /// Whether the controller answered an HCI Reset: the start-up ran.
    started: bool,
    /// Whether the guest's last command was an HCI Reset.
    last_reset: bool,
    /// The guest's last HCI Reset after the start-up, until its next
    /// command says whether it began a session or ended one ([`RESTARTS`]).
    unsorted_reset: Option<Unsorted>,
    /// Whether the session now running came up: the controller ran its LE
    /// scan or opened a connection for it.
    came_up: bool,
    /// The commands the controller takes now, as its last Command Complete
    /// or Command Status said (Num_HCI_Command_Packets, Vol 4 Part E 4.4).
    credits: u8,
    /// Scan steps in a row the controller left unanswered
    /// ([`SCAN_TIMEOUTS`]).
    scan_timeouts: u8,
    /// The scan step last left unanswered, and the system count it was
    /// sent at, so a late answer is logged with its delay.
    late: Option<(u16, u64)>,
    /// The guest's scan parameters and the controller's scan.
    scan: scan::Scan,
    /// The controller's connections and their data.
    acl: acl::Acl,
    /// The connections' AVDTP signalling channels, for the log.
    signals: l2cap::Signals,
    /// The pairing log until taken, and the lines it had this boot.
    notes: Vec<Note>,
    noted: usize,
    /// The bridge's own commands waiting for their turn, which come before
    /// the guest's: a refused peer waits on the Connection Accept Timeout.
    own: VecDeque<ChipCommand>,
    /// Peers whose voice link the bridge refused, until the link's end,
    /// which the guest never sees, came.
    refused_voice: VecDeque<[u8; 6]>,
    /// The guest's packets sent at which the next data line is logged.
    data_noted: u64,
    counters: Counters,
}

// Commands and events the shadow follows (Bluetooth Core v5.4 Vol 4 Part E
// 7.1.1-7.1.2, 7.1.5, 7.1.7, 7.1.19-7.1.20, 7.3.2, 7.4.6, 7.7.1, 7.7.3,
// 7.7.5, 7.7.7, 7.7.65.1, 7.7.65.10, 7.8.12-7.8.13).
const INQUIRY: u16 = 0x0401;
const INQUIRY_CANCEL: u16 = 0x0402;
const CREATE_CONNECTION: u16 = 0x0405;
const CREATE_CONNECTION_CANCEL: u16 = 0x0408;
const REMOTE_NAME_REQUEST: u16 = 0x0419;
const REMOTE_NAME_REQUEST_CANCEL: u16 = 0x041a;
const RESET: u16 = 0x0c03;
const READ_BUFFER_SIZE: u16 = 0x1005;
const READ_BD_ADDR: u16 = 0x1009;
const LE_READ_BUFFER_SIZE: u16 = 0x2002;
const LE_CREATE_CONNECTION: u16 = 0x200d;
const LE_CREATE_CONNECTION_CANCEL: u16 = 0x200e;
/// The module's Write BD_ADDR (Linux `btbcm_set_bdaddr`).
const WRITE_BD_ADDR: u16 = 0xfc01;
const INQUIRY_COMPLETE: u8 = 0x01;
const CONNECTION_COMPLETE: u8 = 0x03;
const DISCONNECTION_COMPLETE: u8 = 0x05;
const REMOTE_NAME_REQUEST_COMPLETE: u8 = 0x07;
const CONNECTION_REQUEST: u8 = 0x04;
const SYNCHRONOUS_CONNECTION_COMPLETE: u8 = 0x2c;
const LE_META: u8 = 0x3e;
const LE_CONNECTION_COMPLETE: u8 = 0x01;
const LE_ENHANCED_CONNECTION_COMPLETE: u8 = 0x0a;
/// An ACL link (Connection Complete's link type).
const ACL_LINK: u8 = 0x01;
/// Page Timeout and Connection Timeout (Vol 1 Part F 1.3).
const PAGE_TIMEOUT: u8 = 0x04;
const CONNECTION_TIMEOUT: u8 = 0x08;

/// An HCI Reset of the guest after the start-up, which its next command
/// sorts ([`Bridge::sort_reset`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Unsorted {
    /// Whether the command before it was a reset too.
    after_reset: bool,
    /// Whether the session it ended came up.
    came_up: bool,
}

/// A procedure of the controller the guest saw start and not yet end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Running {
    Inquiry,
    /// A remote name request to this address.
    Name([u8; 6]),
    /// A page to this address (Create Connection).
    Page([u8; 6]),
}
/// A vendor's own event (7.7.65 leaves code 0xFF to vendors).
const VENDOR_EVENT: u8 = 0xff;
/// Hardware Error (7.7.16): the controller's firmware failed.
const HARDWARE_ERROR: u8 = 0x10;

/// The parts of a Command Complete or Command Status event that answers a
/// command, with its status.
pub(super) struct Completion<'a> {
    pub code: u8,
    pub opcode: u16,
    pub status: u8,
    pub returns: &'a [u8],
}

/// Whether `event` is a Command Complete or Command Status, which answers a
/// command or only gives credits.
fn completes(event: &[u8]) -> bool {
    matches!(event.first(), Some(&(COMMAND_COMPLETE | COMMAND_STATUS)))
}

impl<'a> Completion<'a> {
    pub(super) fn of(event: &'a [u8]) -> Option<Self> {
        if event.len() < 2 || usize::from(event[1]) + 2 != event.len() {
            return None;
        }
        match *event {
            [COMMAND_COMPLETE, _, _, low, high, status, ref returns @ ..] => Some(Self {
                code: COMMAND_COMPLETE,
                opcode: u16::from_le_bytes([low, high]),
                status,
                returns,
            }),
            [COMMAND_STATUS, 4, status, _, low, high] => Some(Self {
                code: COMMAND_STATUS,
                opcode: u16::from_le_bytes([low, high]),
                status,
                returns: &[],
            }),
            _ => None,
        }
    }

    /// The event, with the one command credit the guest always sees.
    fn event(&self, returns: &[u8]) -> Vec<u8> {
        let [low, high] = self.opcode.to_le_bytes();
        if self.code == COMMAND_STATUS {
            return vec![COMMAND_STATUS, 4, self.status, 1, low, high];
        }
        let mut event = vec![COMMAND_COMPLETE, (4 + returns.len()) as u8, 1, low, high];
        event.push(self.status);
        event.extend_from_slice(returns);
        event
    }
}

/// The opcode of a command or of the completion event that answers one.
fn opcode(packet: &[u8]) -> u16 {
    u16::from_le_bytes([packet[0], packet[1]])
}

fn guest(events: Vec<Vec<u8>>) -> Vec<Step> {
    events.into_iter().map(Step::Guest).collect()
}

fn chip_acl(fragments: Vec<Vec<u8>>) -> impl Iterator<Item = Step> {
    fragments.into_iter().map(Step::ChipAcl)
}

/// The six bytes at `at` of `p`, when it has them.
fn address_at(p: &[u8], at: usize) -> Option<[u8; 6]> {
    p.get(at..at + 6)?.try_into().ok()
}

/// A connection handle in an event's or command's two bytes.
fn handle(low: u8, high: u8) -> u16 {
    u16::from_le_bytes([low, high]) & 0x0fff
}

impl Bridge {
    /// A bridge whose shadow's power-on BD_ADDR is `address`: the host
    /// controller's own, when its driver read it, so even a fallback before
    /// the guest reads the address gives the guest the controller's.
    pub fn new(address: [u8; 6]) -> Self {
        Self {
            shadow: Model::new(address),
            fallen: None,
            pending: None,
            backlog: VecDeque::new(),
            resync: false,
            written: None,
            address_differs: false,
            chip_address: None,
            running: Vec::new(),
            started: false,
            last_reset: false,
            unsorted_reset: None,
            came_up: false,
            credits: 1,
            scan_timeouts: 0,
            late: None,
            scan: scan::Scan::default(),
            acl: acl::Acl::default(),
            signals: l2cap::Signals::default(),
            notes: Vec::new(),
            noted: 0,
            own: VecDeque::new(),
            refused_voice: VecDeque::new(),
            data_noted: DATA_NOTED,
            counters: Counters::default(),
        }
    }

    /// Whether a forwarded command is in flight, so another waits.
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether the guest wrote a BD_ADDR the controller does not have: the
    /// controller keeps its own, which Read BD_ADDR gives.
    pub fn address_differs(&self) -> bool {
        self.address_differs
    }

    /// A guest USB bus reset: the shadow powers on again, as the model
    /// does, with the controller's address once it gave it, and the
    /// controller is kept out until the next HCI Reset.
    pub fn reset(&mut self) {
        self.shadow.power_on();
        if let Some(address) = self.chip_address {
            self.shadow_only(WRITE_BD_ADDR, &address, 0);
        }
        self.written = None;
        self.resync();
    }

    /// The guest configured the function again, which drops its queues: the
    /// command in flight and those waiting are gone, and the controller is
    /// kept out until the next HCI Reset. The controller's credit comes back
    /// with them, as Linux's `hci_dev_do_reset` sets `cmd_cnt` to one: the
    /// answer that would give it back is dropped while the function is not
    /// configured, and the next HCI Reset would wait for it for good. The
    /// connections the guest knew are gone for it.
    pub fn resync(&mut self) {
        // A scan change cut short leaves the controller's scan unknown.
        if self
            .pending
            .take()
            .is_some_and(|p| matches!(p.kind, Kind::Scan(_)))
        {
            self.scan.uncertain();
        }
        self.backlog.clear();
        self.own.clear();
        self.running.clear();
        self.acl.forget();
        self.signals.forget();
        self.credits = 1;
        self.resync = true;
    }

    /// ACL data from the guest: for one of the controller's connections,
    /// queued for its buffers ([`acl`]); for any other handle, the
    /// shadow's, which returns the buffer, as the model does. Whether the
    /// shadow took it.
    pub fn acl(&mut self, packet: &[u8]) -> (Vec<Step>, bool) {
        if self.fallen.is_none() {
            match self.acl.send(packet) {
                acl::Taken::Queued(sent) => {
                    self.note(notes::smp(true, packet));
                    self.note_signals(true, packet);
                    self.note_data();
                    return (chip_acl(sent).collect(), false);
                }
                acl::Taken::Dropped => {
                    let handle = handle(packet[0], packet[1]);
                    let event = acl::completed_event(&[(handle, 1)]);
                    return (vec![Step::Guest(event)], false);
                }
                acl::Taken::NotLent => {}
            }
        }
        (guest(self.shadow.acl(packet)), true)
    }

    /// Whether ACL data from the controller reaches the guest: only for a
    /// connection the guest was told of, while the controller is not kept
    /// out and the bridge has not fallen back.
    pub fn chip_acl(&mut self, packet: &[u8]) -> bool {
        if self.fallen.is_some() || self.resync || !self.acl.from_chip(packet) {
            self.counters.dropped += 1;
            return false;
        }
        self.note(notes::smp(false, packet));
        self.note_signals(false, packet);
        true
    }

    /// Logs the L2CAP signalling and AVDTP signals of a connection's ACL
    /// `packet` ([`l2cap`]).
    fn note_signals(&mut self, from_guest: bool, packet: &[u8]) {
        for note in self.signals.packet(from_guest, packet) {
            self.note(Some(note));
        }
    }

    /// Why the bridge fell back to the model, once it has.
    pub fn fallen(&self) -> Option<Fallback> {
        self.fallen
    }

    pub fn counters(&self) -> Counters {
        Counters {
            le_scan: self.scan.chip,
            acl: self.acl.counters(),
            connections: self.acl.handles().len(),
            ..self.counters
        }
    }

    /// The shadow's BD_ADDR now.
    pub fn address(&self) -> [u8; 6] {
        self.shadow.address()
    }

    /// Opcodes the shadow answered Unknown HCI Command that were not taken
    /// before, each once.
    pub fn take_unknown(&mut self) -> Vec<super::model::Unknown> {
        self.shadow.take_unknown()
    }

    /// The pairing log since it was last taken.
    pub fn take_notes(&mut self) -> Vec<Note> {
        core::mem::take(&mut self.notes)
    }

    /// Logs `note`, up to [`notes::NOTES`] lines a boot.
    fn note(&mut self, note: Option<Note>) {
        let Some(note) = note else {
            return;
        };
        if self.noted < notes::NOTES {
            self.notes.push(note);
        }
        self.noted += 1;
        if self.noted == notes::NOTES {
            self.notes.push(Note::ended());
        }
    }

    /// The connections' data line, once the guest's packets sent reach
    /// [`DATA_NOTED`], then at each fourfold: music streaming to
    /// headphones shows as these lines.
    fn note_data(&mut self) {
        let acl = self.acl.counters();
        if acl.packets_out < self.data_noted {
            return;
        }
        self.data_noted = acl.packets_out.saturating_mul(4);
        self.note(Some(notes::data(&acl)));
    }

    /// Whether another command can wait for its turn.
    pub fn has_room(&self) -> bool {
        self.backlog.len() < BACKLOG
    }

    /// One command of the guest, header included, whose length its header
    /// already matches.
    pub fn command(&mut self, packet: &[u8], now: u64) -> Vec<Step> {
        if self.pending.is_some() {
            self.backlog.push_back(packet.to_vec());
            return Vec::new();
        }
        self.start(packet, now)
    }

    fn start(&mut self, packet: &[u8], now: u64) -> Vec<Step> {
        if opcode(packet) == WRITE_BD_ADDR && packet.len() == 3 + 6 {
            self.written = packet[3..].try_into().ok();
        }
        let route = policy::forward(packet);
        // A command the model lacks never reaches the shadow: its answer,
        // should the controller give none, is the refusal.
        let lent = match route {
            Some((_, policy::Forward::Lent(shape))) => Some(shape),
            _ => None,
        };
        let shadow = match lent {
            Some(shape) => vec![policy::refusal(packet, shape)],
            None => self.shadow.command(packet, now),
        };
        if self.fallen.is_some() {
            return guest(shadow);
        }
        // The second restart of the bring-up: the model answers its first
        // command after the reset, and everything after it.
        if self.sort_reset(opcode(packet)) {
            return self.fall_at(Some(opcode(packet)), shadow, Cause::Restarted, now);
        }
        let accepted = lent.is_none()
            && shadow
                .first()
                .and_then(|e| Completion::of(e))
                .is_some_and(|c| c.status == 0);
        let request = accepted.then(|| self.scan.note(packet)).flatten();
        let (command, kind) = match (request, route) {
            (Some(request), _) => {
                let mut steps = self.scan.steps(request);
                let Some(first) = steps.rest.pop_front() else {
                    // A stop of a controller that does not scan.
                    self.counters.local += 1;
                    return guest(shadow);
                };
                steps.current = Some(first.clone());
                (first, Kind::Scan(steps))
            }
            (None, Some((command, kind))) => (command, Kind::Forward(kind)),
            (None, None) => {
                self.counters.local += 1;
                return guest(shadow);
            }
        };
        let mut pending = Pending {
            opcode: opcode(packet),
            chip_opcode: command.opcode(),
            parameters: packet[3..].to_vec(),
            kind,
            shadow,
            deadline: now.saturating_add(DEADLINE),
            unsent: None,
            slow: false,
        };
        self.counters.forwarded += 1;
        // With no credit the command waits for the controller to give one
        // back; its deadline runs from now all the same.
        let steps = if self.credits == 0 {
            pending.unsent = Some(command);
            Vec::new()
        } else {
            self.credits -= 1;
            vec![Step::Chip(command)]
        };
        self.pending = Some(pending);
        steps
    }

    /// The command waiting for a credit, once the controller has one.
    fn send_held(&mut self) -> Vec<Step> {
        if self.credits == 0 {
            return Vec::new();
        }
        let Some(command) = self.pending.as_mut().and_then(|p| p.unsent.take()) else {
            return Vec::new();
        };
        self.credits -= 1;
        vec![Step::Chip(command)]
    }

    /// Follows bluetoothd's sessions with the guest's command `opcode`, in
    /// the order sent: an HCI Reset after the start-up is sorted by the
    /// command after it ([`RESTARTS`]). A reset is a restart when a
    /// session's command follows it, the command before it was no reset and
    /// the session it ended never came up; after one that came up it is a
    /// late restart, which never falls back. One a reset follows ended a
    /// session (a power cycle); one a reset came before and a session's
    /// command follows began a session after that, powering the controller
    /// on. The module's Write BD_ADDR, which bluetoothd sends before a
    /// session's reset when the platform stored an address, sorts nothing.
    /// Whether the restarts reach [`RESTARTS`] now.
    fn sort_reset(&mut self, opcode: u16) -> bool {
        if opcode == WRITE_BD_ADDR {
            return false;
        }
        let reset = opcode == RESET;
        let mut restarted = false;
        match (self.unsorted_reset.take(), reset) {
            (Some(_), true) => self.counters.power_cycles += 1,
            (
                Some(Unsorted {
                    after_reset: false,
                    came_up: true,
                }),
                false,
            ) => {
                self.counters.late_restarts += 1;
                self.note(Some(notes::late_restart(self.counters.late_restarts)));
            }
            (
                Some(Unsorted {
                    after_reset: false,
                    came_up: false,
                }),
                false,
            ) => {
                self.counters.restarts += 1;
                restarted = self.counters.restarts >= RESTARTS;
            }
            _ => {}
        }
        if reset && self.started {
            self.unsorted_reset = Some(Unsorted {
                after_reset: self.last_reset,
                came_up: self.came_up,
            });
            self.came_up = false;
        }
        self.last_reset = reset;
        restarted
    }

    /// The commands that waited, the bridge's own first, until one is in
    /// flight again.
    fn next(&mut self, now: u64) -> Vec<Step> {
        let mut steps = Vec::new();
        while self.pending.is_none() {
            if let Some(command) = self.own.pop_front() {
                steps.extend(self.start_own(command, now));
            } else if let Some(packet) = self.backlog.pop_front() {
                steps.extend(self.start(&packet, now));
            } else {
                break;
            }
        }
        steps
    }

    /// The bridge's own `command` goes in flight, under the controller's
    /// credits and the deadline as the guest's do.
    fn start_own(&mut self, command: ChipCommand, now: u64) -> Vec<Step> {
        let opcode = command.opcode();
        let mut pending = Pending {
            opcode,
            chip_opcode: opcode,
            parameters: command.bytes()[3..].to_vec(),
            kind: Kind::Own,
            shadow: Vec::new(),
            deadline: now.saturating_add(DEADLINE),
            unsent: None,
            slow: false,
        };
        self.counters.forwarded += 1;
        let steps = if self.credits == 0 {
            pending.unsent = Some(command);
            Vec::new()
        } else {
            self.credits -= 1;
            vec![Step::Chip(command)]
        };
        self.pending = Some(pending);
        steps
    }

    /// A peer asked for a voice link (`event`, a Connection Request of an
    /// SCO or eSCO link): the bridge refuses it on the controller, in its
    /// turn, and the guest never sees it. `None` for any other event.
    fn refuse_voice(&mut self, event: &[u8], now: u64) -> Option<Vec<Step>> {
        let [CONNECTION_REQUEST, 10, ref p @ ..] = *event else {
            return None;
        };
        let link = *p.get(9)?;
        if link == ACL_LINK {
            return None;
        }
        let peer = address_at(p, 0)?;
        self.counters.voice_refused += 1;
        self.note(Some(notes::voice_refused(&peer, link)));
        if self.refused_voice.len() >= REFUSED_VOICE {
            self.refused_voice.pop_front();
        }
        self.refused_voice.push_back(peer);
        self.own.push_back(policy::reject_voice(peer));
        Some(self.next(now))
    }

    /// Whether `event` ends a voice link the bridge refused (its Connection
    /// Complete of an SCO link, or Synchronous Connection Complete), which
    /// the guest, never told of the request, does not get.
    fn ends_refused_voice(&mut self, event: &[u8]) -> bool {
        let peer = match *event {
            [CONNECTION_COMPLETE, 11, _, _, _, ref rest @ ..] if rest.get(6) != Some(&ACL_LINK) => {
                address_at(rest, 0)
            }
            [SYNCHRONOUS_CONNECTION_COMPLETE, 17, _, _, _, ref rest @ ..] => address_at(rest, 0),
            _ => None,
        };
        let Some(index) = peer.and_then(|peer| self.refused_voice.iter().position(|r| *r == peer))
        else {
            return false;
        };
        self.refused_voice.remove(index);
        true
    }

    /// Falls back for good; the guest gets the shadow's answer to the
    /// command in flight, then the end of each procedure the controller was
    /// running (an inquiry completes, a name request or page times out),
    /// which the shadow then no longer runs, and of each connection the
    /// guest was told of (Connection Timeout), and the commands that waited
    /// are the shadow's.
    fn fall(&mut self, cause: Cause, now: u64) -> Vec<Step> {
        let (opcode, shadow) = self
            .pending
            .take()
            .map(|p| (Some(p.opcode), p.shadow))
            .unwrap_or_default();
        self.fall_at(opcode, shadow, cause, now)
    }

    /// [`Self::fall`] at the command `opcode`, with nothing in flight, the
    /// guest getting `shadow`, the shadow's answer to it, first.
    fn fall_at(
        &mut self,
        opcode: Option<u16>,
        shadow: Vec<Vec<u8>>,
        cause: Cause,
        now: u64,
    ) -> Vec<Step> {
        self.fallen.get_or_insert(Fallback { opcode, cause });
        self.own.clear();
        let mut steps = guest(shadow);
        for running in core::mem::take(&mut self.running) {
            let end = match running {
                Running::Inquiry => {
                    self.shadow_only(INQUIRY_CANCEL, &[], now);
                    vec![INQUIRY_COMPLETE, 1, 0]
                }
                Running::Name(peer) => {
                    self.shadow_only(REMOTE_NAME_REQUEST_CANCEL, &peer, now);
                    let mut end = vec![REMOTE_NAME_REQUEST_COMPLETE, 255, PAGE_TIMEOUT];
                    end.extend_from_slice(&peer);
                    end.resize(2 + 255, 0);
                    end
                }
                Running::Page(peer) => {
                    self.shadow_only(CREATE_CONNECTION_CANCEL, &peer, now);
                    let mut end = vec![CONNECTION_COMPLETE, 11, PAGE_TIMEOUT, 0, 0];
                    end.extend_from_slice(&peer);
                    end.extend_from_slice(&[ACL_LINK, 0]);
                    end
                }
            };
            steps.push(Step::Guest(end));
        }
        for open in self.acl.handles() {
            let [low, high] = open.to_le_bytes();
            let end = vec![DISCONNECTION_COMPLETE, 4, 0, low, high, CONNECTION_TIMEOUT];
            self.note(notes::event(&end));
            self.counters.connections_ended += 1;
            steps.push(Step::Guest(end));
        }
        self.acl.forget();
        self.signals.forget();
        steps.extend(self.next(now));
        steps
    }

    /// One event from the host's controller. The answer to the command in
    /// flight becomes the guest's; a vendor event, credits alone or a stale
    /// answer is dropped, as is everything while the controller is kept out
    /// or after the fallback; Number Of Completed Packets becomes the
    /// guest's ([`acl`]); a Hardware Error falls back, and the guest, whose
    /// controller the model now is, never sees it; every other event
    /// reaches the guest as it is.
    pub fn chip_event(&mut self, event: &[u8], now: u64) -> Vec<Step> {
        if self.fallen.is_some() || event.first() == Some(&VENDOR_EVENT) {
            self.counters.dropped += 1;
            return Vec::new();
        }
        if event.first() == Some(&HARDWARE_ERROR) {
            self.counters.dropped += 1;
            let code = event.get(2).copied().unwrap_or(0);
            return self.fall(Cause::HardwareError(code), now);
        }
        if completes(event) {
            // Every completion gives the controller's credits, a stale one
            // and credits alone too.
            match *event {
                [COMMAND_COMPLETE, _, credits, ..] | [COMMAND_STATUS, _, _, credits, ..] => {
                    self.credits = credits;
                }
                _ => {}
            }
            let completion = Completion::of(event);
            if let Some((opcode, sent)) = completion
                .as_ref()
                .and_then(|c| self.late.take_if(|l| l.0 == c.opcode))
            {
                let ms = now.saturating_sub(sent) * 1000 / FREQUENCY_HZ;
                let status = completion.as_ref().map_or(0, |c| c.status);
                self.note(Some(Note(alloc::format!(
                    "scan: the controller answered step {opcode:#06x} {ms} ms after it was sent, status {status:#04x}"
                ))));
            }
            let pending = completion.as_ref().and_then(|completion| {
                self.pending
                    .take_if(|p| p.unsent.is_none() && p.chip_opcode == completion.opcode)
            });
            let (Some(completion), Some(pending)) = (completion, pending) else {
                // Credits alone (opcode 0, no status), or the answer to a
                // command no longer in flight.
                self.counters.dropped += 1;
                return self.send_held();
            };
            if pending.slow {
                let sent = pending.deadline.saturating_sub(LAST_DEADLINE);
                let ms = now.saturating_sub(sent) * 1000 / FREQUENCY_HZ;
                self.note(Some(Note(alloc::format!(
                    "slow: the controller answered {:#06x} {ms} ms after it was sent, status {:#04x}; the controller stays lent",
                    pending.chip_opcode, completion.status
                ))));
            }
            return self.answer(pending, &completion, now);
        }
        if self.resync {
            self.counters.dropped += 1;
            if let Some(reports) = scan::reports(event) {
                self.counters.le_reports_dropped += reports.forwarded + reports.dropped;
            }
            return Vec::new();
        }
        if event.first() == Some(&acl::NUMBER_OF_COMPLETED_PACKETS) {
            let (completed, sent) = self.acl.completed(event);
            match completed {
                Some(_) => self.counters.passed += 1,
                None => self.counters.dropped += 1,
            }
            self.note_data();
            return guest(completed.into_iter().collect())
                .into_iter()
                .chain(chip_acl(sent))
                .collect();
        }
        if let Some(reports) = scan::reports(event) {
            return self.reports(reports);
        }
        if let Some(steps) = self.refuse_voice(event, now) {
            self.counters.dropped += 1;
            return steps;
        }
        if self.ends_refused_voice(event) {
            self.counters.dropped += 1;
            return Vec::new();
        }
        let sent = self.follow(event, now);
        self.note(notes::event(event));
        self.counters.passed += 1;
        let mut steps = vec![Step::Guest(event.to_vec())];
        steps.extend(chip_acl(sent));
        steps
    }

    /// The controller's advertising reports: the guest's while its scan
    /// runs, as the shadow says, and dropped while it does not, such as
    /// those the controller sent before it took a stop.
    fn reports(&mut self, reports: scan::Reports) -> Vec<Step> {
        let c = &mut self.counters;
        if self.shadow.air().scanning.is_none() || reports.events.is_empty() {
            c.dropped += 1;
            c.le_reports_dropped += reports.forwarded + reports.dropped;
            return Vec::new();
        }
        c.passed += reports.events.len() as u64;
        c.le_reports_forwarded += reports.forwarded;
        c.le_reports_dropped += reports.dropped;
        guest(reports.events)
    }

    /// The shadow ends what the controller's event ends, so that after a
    /// fallback it gives the guest no second end of it; and the bridge
    /// follows the controller's connections, whose data it carries. The ACL
    /// fragments a closed connection lets go now.
    fn follow(&mut self, event: &[u8], now: u64) -> Vec<Vec<u8>> {
        match *event {
            [INQUIRY_COMPLETE, ..] => {
                self.running.retain(|r| *r != Running::Inquiry);
                self.shadow_only(INQUIRY_CANCEL, &[], now);
            }
            [REMOTE_NAME_REQUEST_COMPLETE, _, _, ref peer @ ..] if peer.len() >= 6 => {
                let peer: [u8; 6] = peer[..6].try_into().expect("six bytes");
                self.running.retain(|r| *r != Running::Name(peer));
                self.shadow_only(REMOTE_NAME_REQUEST_CANCEL, &peer, now);
            }
            // Status, handle, address, link type, encryption.
            [CONNECTION_COMPLETE, 11, status, low, high, ref rest @ ..] if rest.len() >= 7 => {
                let peer = address_at(rest, 0).expect("six bytes");
                if self.running.contains(&Running::Page(peer)) {
                    self.running.retain(|r| *r != Running::Page(peer));
                    self.shadow_only(CREATE_CONNECTION_CANCEL, &peer, now);
                }
                if status == 0 && rest[6] == ACL_LINK {
                    self.acl.open(handle(low, high), acl::Transport::Classic);
                    self.came_up = true;
                }
            }
            [DISCONNECTION_COMPLETE, 4, 0, low, high, _] => {
                self.signals.closed(handle(low, high));
                return self.acl.close(handle(low, high));
            }
            // LE (Enhanced) Connection Complete: the guest initiated it, so
            // the shadow initiates no more.
            [
                LE_META,
                _,
                LE_CONNECTION_COMPLETE | LE_ENHANCED_CONNECTION_COMPLETE,
                status,
                low,
                high,
                ..,
            ] => {
                self.shadow_only(LE_CREATE_CONNECTION_CANCEL, &[], now);
                if status == 0 {
                    self.acl.open(handle(low, high), acl::Transport::Le);
                    self.came_up = true;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Runs a command in the shadow alone, its events discarded.
    fn shadow_only(&mut self, opcode: u16, parameters: &[u8], now: u64) {
        let mut packet = opcode.to_le_bytes().to_vec();
        packet.push(parameters.len() as u8);
        packet.extend_from_slice(parameters);
        self.shadow.command(&packet, now);
    }

    /// The shadow follows what the controller's answer to `pending` says:
    /// the address it has, and a procedure it refused; and the bridge, the
    /// procedures it runs and the buffers it has.
    fn follow_answer(&mut self, pending: &Pending, chip: &Completion<'_>, now: u64) {
        let shadow = pending.shadow.first().and_then(|e| Completion::of(e));
        let shadow_succeeded = shadow.is_some_and(|s| s.status == 0);
        let peer = address_at(&pending.parameters, 0);
        match (pending.opcode, peer) {
            (INQUIRY, _) if chip.status == 0 && !self.running.contains(&Running::Inquiry) => {
                self.running.push(Running::Inquiry);
            }
            (REMOTE_NAME_REQUEST, Some(peer)) if chip.status == 0 => {
                self.running.push(Running::Name(peer));
            }
            (CREATE_CONNECTION, Some(peer)) if chip.status == 0 => {
                self.running.push(Running::Page(peer));
            }
            (INQUIRY_CANCEL, _) if chip.status == 0 => {
                self.running.retain(|r| *r != Running::Inquiry);
            }
            (RESET, _) if chip.status == 0 => {
                self.running.clear();
                self.scan.reset();
                self.acl.reset();
                self.signals.forget();
                self.started = true;
            }
            _ => {}
        }
        match pending.opcode {
            RESET if chip.status == 0 => self.resync = false,
            READ_BD_ADDR if chip.status == 0 && chip.returns.len() == 6 => {
                let address: [u8; 6] = chip.returns.try_into().expect("six bytes");
                if self.written.is_some_and(|written| written != address) {
                    self.address_differs = true;
                }
                self.chip_address = Some(address);
                self.shadow_only(WRITE_BD_ADDR, &address, now);
            }
            READ_BUFFER_SIZE if chip.status == 0 => self.acl.classic_buffers(chip.returns),
            LE_READ_BUFFER_SIZE if chip.status == 0 => self.acl.le_buffers(chip.returns),
            INQUIRY if chip.status != 0 && shadow_succeeded => {
                self.shadow_only(INQUIRY_CANCEL, &[], now);
            }
            REMOTE_NAME_REQUEST | CREATE_CONNECTION
                if chip.status != 0 && shadow_succeeded && peer.is_some() =>
            {
                let cancel = match pending.opcode {
                    REMOTE_NAME_REQUEST => REMOTE_NAME_REQUEST_CANCEL,
                    _ => CREATE_CONNECTION_CANCEL,
                };
                self.shadow_only(cancel, &pending.parameters[..6], now);
            }
            LE_CREATE_CONNECTION if chip.status != 0 && shadow_succeeded => {
                self.shadow_only(LE_CREATE_CONNECTION_CANCEL, &[], now);
            }
            _ => {}
        }
    }

    fn answer(&mut self, pending: Pending, chip: &Completion<'_>, now: u64) -> Vec<Step> {
        let kind = match pending.kind {
            Kind::Forward(kind) => kind,
            Kind::Scan(_) => return self.scan_step(pending, chip, now),
            // The guest never asked: whatever the controller answered (a
            // peer that gave up already is refused too), nothing for it.
            Kind::Own => return self.next(now),
        };
        let shadow = pending.shadow.first().and_then(|e| Completion::of(e));
        match policy::answer(kind, shadow.as_ref(), chip) {
            Ok(returns) => {
                self.follow_answer(&pending, chip, now);
                self.note(notes::command(&pending.packet(), chip.status));
                self.counters.passed += 1;
                let mut steps = vec![Step::Guest(chip.event(&returns))];
                steps.extend(self.next(now));
                steps
            }
            Err(cause) => {
                self.pending = Some(pending);
                self.fall(cause, now)
            }
        }
    }

    /// The controller answered a step of the guest's scan change: the next
    /// step goes to it, or, after the last, the guest gets the shadow's
    /// answer to its command. A step that fails falls back, the guest
    /// getting the shadow's answer.
    fn scan_step(&mut self, mut pending: Pending, chip: &Completion<'_>, now: u64) -> Vec<Step> {
        let Kind::Scan(steps) = &mut pending.kind else {
            unreachable!("a scan change");
        };
        let step = steps.current.take().expect("a step in flight");
        let cause = if chip.code != COMMAND_COMPLETE || !chip.returns.is_empty() {
            Some(Cause::Malformed)
        } else if !scan::step_succeeded(&step, chip.status) {
            Some(Cause::ScanRefused {
                step: step.opcode(),
                status: chip.status,
            })
        } else {
            None
        };
        if let Some(cause) = cause {
            self.scan.uncertain();
            self.pending = Some(pending);
            return self.fall(cause, now);
        }
        self.scan_timeouts = 0;
        let started = self.scan.chip.is_none();
        self.scan.answered(&step, steps.request);
        if started && self.scan.chip.is_some() {
            self.counters.le_scans += 1;
            self.counters.le_last_scan = self.scan.chip;
            self.came_up = true;
        }
        if let Some(next) = steps.rest.pop_front() {
            steps.current = Some(next.clone());
            pending.chip_opcode = next.opcode();
            pending.deadline = now.saturating_add(DEADLINE);
            self.counters.forwarded += 1;
            let sent = if self.credits == 0 {
                pending.unsent = Some(next);
                Vec::new()
            } else {
                self.credits -= 1;
                vec![Step::Chip(next)]
            };
            self.pending = Some(pending);
            return sent;
        }
        self.counters.passed += 1;
        let mut steps = guest(pending.shadow);
        steps.extend(self.next(now));
        steps
    }

    /// The system count is `now`: a forwarded command past its deadline
    /// falls back, and the shadow's procedures that ended give their events
    /// once it has.
    pub fn advance(&mut self, now: u64) -> Vec<Step> {
        let mut steps = Vec::new();
        if let Some(pending) = self.pending.as_ref().filter(|p| p.deadline <= now) {
            let scan = matches!(pending.kind, Kind::Scan(_));
            if scan && self.scan_timeouts + 1 < SCAN_TIMEOUTS {
                steps = self.scan_unanswered(now);
            } else if !scan && !pending.slow {
                self.wait_longer();
            } else {
                steps = self.fall(Cause::Timeout, now);
            }
        }
        let later = self.shadow.advance(now);
        if self.fallen.is_some() {
            steps.extend(guest(later));
        }
        steps
    }

    /// The command in flight, not a scan step, had no answer in [`DEADLINE`]:
    /// it is logged as slow and waited for until [`LAST_DEADLINE`].
    fn wait_longer(&mut self) {
        let Some(pending) = self.pending.as_mut() else {
            return;
        };
        pending.slow = true;
        pending.deadline = pending.deadline.saturating_add(LAST_DEADLINE - DEADLINE);
        let (opcode, chip_opcode, sent) = (
            pending.opcode,
            pending.chip_opcode,
            if pending.unsent.is_some() {
                "never sent: no credit"
            } else {
                "sent"
            },
        );
        self.note(Some(Note(alloc::format!(
            "slow: {chip_opcode:#06x} for the guest's {opcode:#06x} had no answer in {DEADLINE_MS} ms ({sent}); waiting up to {LAST_DEADLINE_MS} ms before falling back"
        ))));
    }

    /// The scan step in flight had no answer by its deadline: the guest
    /// gets the shadow's answer to its command, the controller's scan is
    /// unknown, so the next start stops it first, and its credit comes
    /// back. A late answer is dropped as one to a command no longer in
    /// flight, or taken for the next step of the same command.
    fn scan_unanswered(&mut self, now: u64) -> Vec<Step> {
        let Some(pending) = self.pending.take() else {
            return Vec::new();
        };
        self.scan_timeouts += 1;
        self.late = Some((
            pending.chip_opcode,
            pending.deadline.saturating_sub(DEADLINE),
        ));
        self.scan.uncertain();
        self.credits = 1;
        let sent = if pending.unsent.is_some() {
            "never sent: no credit"
        } else {
            "sent"
        };
        self.note(Some(Note(alloc::format!(
            "scan: step {:#06x} of the guest's {:#06x} had no answer in {DEADLINE_MS} ms ({sent}); the scan is unknown and the controller stays lent ({} of {SCAN_TIMEOUTS})",
            pending.chip_opcode, pending.opcode, self.scan_timeouts
        ))));
        self.counters.passed += 1;
        let mut steps = guest(pending.shadow);
        steps.extend(self.next(now));
        steps
    }

    /// The earliest system count at which [`Self::advance`] has something
    /// to do.
    pub fn deadline(&self) -> Option<u64> {
        let pending = self.pending.as_ref().map(|p| p.deadline);
        let shadow = self.fallen.and(self.shadow.deadline());
        pending.into_iter().chain(shadow).min()
    }

    /// The host's controller failed: the bridge falls back.
    pub fn chip_failed(&mut self, now: u64) -> Vec<Step> {
        if self.fallen.is_some() {
            return Vec::new();
        }
        self.fall(Cause::HostFailed, now)
    }
}

#[cfg(test)]
mod chip;
#[cfg(test)]
mod replay;
#[cfg(test)]
mod tests;

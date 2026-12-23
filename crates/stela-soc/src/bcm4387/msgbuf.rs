//! The firmware side of Broadcom's PCIe message-buffer protocol, played by
//! the model: the shared structure in chip RAM, the common rings, the
//! control path (ioctls and iovars), events, and the data path as 802.3
//! frames.
//!
//! Layouts are Broadcom's `pciedev_shared_t`, `ring_info`, `ring_mem` and
//! `msgbuf` messages as Linux brcmfmac uses them (`pcie.c`
//! `BRCMF_SHARED_*_OFFSET`, `BRCMF_RING_*_OFFSET`; `msgbuf.c` message
//! structures; `fwil_types.h`; `fweh.h`). Apple's host fills the four
//! index-array host addresses of `ring_info` at offsets 0x14..0x30
//! (`AppleBCMWLANBusInterfacePCIe::initRingInfo`, 26B123
//! 0xfffffe0008f5bb5c), so the shared structure claims DMA'd indices
//! (`BRCMF_PCIE_SHARED_DMA_INDEX`) and the model reads and writes them in
//! host memory, falling back to the arrays in chip RAM while those
//! addresses are zero. The shared version is 7, the highest Linux takes;
//! `AppleBCMWLANBusInterfacePCIe::createFirmwarePCIeIPC` takes 6 or 7
//! (`version & 0xfe == 6`, 0xfffffe0008f51bb4) and requires the shared
//! structure's 0x78 bytes inside the firmware's RAM (0x...8f51af4..
//! 0x...8f51b20).
use super::host::Credential;
use super::{Band, Bss, RamView, Request};
use crate::apcie::function::HostMemory;
use alloc::{collections::BTreeMap, collections::VecDeque, format, string::String, vec, vec::Vec};
use stela_contracts::Refusal;

/// The model's structures, by offset from the shared structure, which the
/// chip places in RAM the host left free ([`Dongle::publish`]); they take
/// [`SHARED_BYTES`].
const RING_INFO: u32 = 0x100;
const RING_MEM: u32 = 0x200;
const H2D_MAILBOX_DATA: u32 = 0x400;
const D2H_MAILBOX_DATA: u32 = 0x404;
const CONSOLE: u32 = 0x500;
const CONSOLE_BUFFER: u32 = 0x600;
const CONSOLE_BYTES: u32 = 0x400;
const H2D_W: u32 = 0x1000;
const H2D_R: u32 = 0x1400;
const D2H_W: u32 = 0x1800;
const D2H_R: u32 = 0x1c00;
/// RAM bytes the structures take: the index arrays end at 0x1d00.
pub const SHARED_BYTES: u32 = 0x2000;

pub const SHARED_VERSION: u32 = 7;
const SHARED_DMA_INDEX: u32 = 0x1_0000;
/// Device wake in band, with no GPIO for it (DHD's
/// `PCIE_SHARED_INBAND_DS` and `PCIE_SHARED_NO_OOB_DW`): without the first,
/// `createFirmwarePCIeIPC` wants a `function-device_wake` on the root port
/// (0xfffffe0008f521d4..0x...8f52208), which no M2 Mac has, and fails
/// ("device wake GPIO not available, and inband device wake not supported
/// by endpoint, bailing").
const SHARED_INBAND_WAKE: u32 = 0x4000_0000 | 0x2000_0000;
const MAX_FLOWRINGS: u16 = 40;
/// The host's own submission ring past the common ones, its debug ring,
/// which it creates as ring 2. Flow rings start at the submission rings less
/// the flow rings (`initTransmitFlows`, DriverKit driver 0x10019b698), so
/// without it the first flow ring would be ring 2 too.
const H2D_DEBUG: u16 = 1;
/// Common submission rings: control and receive-buffer post.
const H2D_COMMON: u16 = 2;
/// The ring of the host's receive buffers.
const H2D_RXPOST: u16 = 1;
/// Common completion rings: control, transmit and receive completion, and
/// room for the debug rings Apple's host creates.
const D2H_COMMON: u16 = 3;
const D2H_EXTRA: u16 = 4;

/// The common rings' (items, item bytes) as the firmware first has them,
/// version 7 sizes (`msgbuf.h`; v7 completions are 24 and 40 bytes). The
/// host's own replace them: Apple's writes each ring's items, item bytes
/// and address into its `ring_mem` (`fillRingEndpointMemory`,
/// 0xfffffe0008f5471c), 128 items for the control rings and 256 for the
/// others by default (`createStaticRings`, 0x...8f53538).
const CONTROL_SUBMIT: (u16, u16) = (64, 40);
const RXPOST: (u16, u16) = (512, 32);
const CONTROL_COMPLETE: (u16, u16) = (64, 24);
const TX_COMPLETE: (u16, u16) = (512, 24);
const RX_COMPLETE: (u16, u16) = (512, 40);

/// Message types (`msgbuf.c` `MSGBUF_TYPE_*`).
mod kind {
    pub const GEN_STATUS: u8 = 0x01;
    pub const FLOW_RING_CREATE: u8 = 0x03;
    pub const FLOW_RING_CREATE_CMPLT: u8 = 0x04;
    pub const FLOW_RING_DELETE: u8 = 0x05;
    pub const FLOW_RING_DELETE_CMPLT: u8 = 0x06;
    pub const FLOW_RING_FLUSH: u8 = 0x07;
    pub const FLOW_RING_FLUSH_CMPLT: u8 = 0x08;
    pub const IOCTLPTR_REQ: u8 = 0x09;
    pub const IOCTLPTR_REQ_ACK: u8 = 0x0a;
    pub const IOCTLRESP_BUF_POST: u8 = 0x0b;
    pub const IOCTL_CMPLT: u8 = 0x0c;
    pub const EVENT_BUF_POST: u8 = 0x0d;
    pub const WL_EVENT: u8 = 0x0e;
    pub const TX_POST: u8 = 0x0f;
    pub const TX_STATUS: u8 = 0x10;
    pub const RXBUF_POST: u8 = 0x11;
    pub const RX_CMPLT: u8 = 0x12;
    /// Broadcom's later message types (DHD `bcmmsgbuf.h`): the info buffer
    /// post, and the dynamic ring creation Apple's host uses for its
    /// debug rings. [Inference: their numbers and layouts as DHD has them;
    /// the first hardware boot's `WLAN ring created` lines confirm them.]
    pub const INFO_BUF_POST: u8 = 0x19;
    pub const H2D_RING_CREATE: u8 = 0x1b;
    pub const D2H_RING_CREATE: u8 = 0x1c;
    pub const H2D_RING_CREATE_CMPLT: u8 = 0x1d;
    pub const D2H_RING_CREATE_CMPLT: u8 = 0x1e;
    /// Mailbox data as version 7 sends it, on the control rings
    /// (`fillControlSubmitRing`, 0xfffffe0008f53e00, the data at 8;
    /// `drainControlCompleteRing`, 0x...8f551ec, at 12).
    pub const H2D_MAILBOX: u8 = 0x23;
    pub const D2H_MAILBOX: u8 = 0x24;
    /// The host's time synchronization: a buffer for the firmware's
    /// timestamps, and a timestamp of its own (0x...8f541f0, 0x...8f53f14)
    /// with its completion (0x...8f55968).
    pub const TIMESTAMP_BUF_POST: u8 = 0x25;
    pub const HOST_TIMESTAMP: u8 = 0x26;
    pub const HOST_TIMESTAMP_CMPLT: u8 = 0x27;
    /// The deletion of a dynamic ring (0x...8f5f364, 0x...8f5f9c4).
    pub const H2D_RING_DELETE: u8 = 0x2b;
    pub const D2H_RING_DELETE: u8 = 0x2c;
    pub const H2D_RING_DELETE_CMPLT: u8 = 0x2d;
    pub const D2H_RING_DELETE_CMPLT: u8 = 0x2e;
}

/// The phase bit of a completion's flags (byte 2): set on a ring's first
/// lap and changed on each next one. Apple's host files a fault for a
/// control completion whose phase is not its ring's
/// (`drainControlCompleteRing`, 0xfffffe0008f54940) and drops a receive
/// completion's packet (`rxCompRingDrain`, 0x...8f20be8); its rings start
/// at 1 (0x...8f72564) and change on their wrap (0x...8f728ac).
const PHASE: u8 = 0x80;
/// The longest message the model reads fields of: a transmit post.
const MESSAGE_BYTES: usize = 48;

/// Completion rings, by D2H index.
const D2H_CONTROL: usize = 0;
const D2H_TX: usize = 1;
const D2H_RX: usize = 2;

/// `BCME_UNSUPPORTED`, `BCME_NOTASSOCIATED` and `BCME_BADADDR`
/// (`brcmu_utils.h`). Apple's driver takes the first for any command; any
/// other error it dumps the chip for and resets it, but for the pairs of
/// command and error `processCompletedCommand` (DriverKit driver
/// 0x1001c0ca4) lists: not associated for `WLC_GET_BSSID`, a bad address
/// for `sta_info` (boot 53 failed its setup for another).
const BCME_UNSUPPORTED: i16 = -23;
const BCME_NOTASSOCIATED: i16 = -17;
const BCME_BADADDR: i16 = -21;

/// Ioctls (`fwil.h` `BRCMF_C_*`).
mod ioctl {
    pub const GET_VERSION: u32 = 1;
    pub const UP: u32 = 2;
    pub const DOWN: u32 = 3;
    pub const GET_RATE: u32 = 12;
    pub const GET_BSSID: u32 = 23;
    pub const GET_SSID: u32 = 25;
    pub const SET_SSID: u32 = 26;
    pub const DISASSOC: u32 = 52;
    pub const GET_PHYTYPE: u32 = 39;
    pub const GET_BCNPRD: u32 = 75;
    pub const GET_DTIMPRD: u32 = 77;
    pub const GET_COUNTRY: u32 = 83;
    pub const GET_REVINFO: u32 = 98;
    pub const SET_COUNTRY: u32 = 84;
    pub const GET_CURR_RATESET: u32 = 114;
    pub const GET_RSSI: u32 = 127;
    pub const GET_WSEC: u32 = 133;
    pub const SET_WSEC: u32 = 134;
    pub const GET_BSS_INFO: u32 = 136;
    pub const GET_UP: u32 = 162;
    pub const GET_WPA_AUTH: u32 = 164;
    pub const SET_WPA_AUTH: u32 = 165;
    pub const GET_COUNTRY_LIST: u32 = 261;
    pub const GET_VAR: u32 = 262;
    pub const SET_VAR: u32 = 263;
    pub const SET_WSEC_PMK: u32 = 268;
    /// Setters that take their value and need no answer from the radio:
    /// infra, auth, key, PM, roam trigger, beacon period, band, scan
    /// times; and those Apple's driver adds (its `runIOCtlSet` calls):
    /// channel, radio, regulatory, 108 and scan suppression. A refused
    /// radio (38) ends its bring-up (`bringupBCM`, 0xfffffe000900fe80).
    pub const ACCEPTED: [u32; 17] = [
        20, 22, 45, 55, 76, 86, 142, 185, 187, 32, 34, 30, 38, 47, 106, 108, 116,
    ];
}

/// The countries the firmware knows, which Apple's driver reads at its
/// start (`populateCountryList`, 0xfffffe000901a2ec). The host's own radio
/// follows its own rules, whichever macOS chooses.
const COUNTRIES: &str = "AE AR AT AU BE BG BH BR CA CH CL CN CO CR CY CZ DE DK EC EE EG ES FI FR \
                         GB GR HK HR HU ID IE IL IN IS IT JO JP KE KR KW LI LK LT LU LV MA MO MT \
                         MX MY NG NL NO NP NZ OM PA PE PH PK PL PR PT QA RO RS RU SA SE SG SI SK \
                         TH TR TW UA US UY VN XZ ZA";
/// The country before the host sets one, as a module's NVRAM has it.
const COUNTRY: [u8; 4] = *b"US\0\0";

/// Events (`fweh.h` `BRCMF_E_*`).
mod event {
    pub const SET_SSID: u32 = 0;
    pub const AUTH: u32 = 3;
    pub const DEAUTH_IND: u32 = 6;
    pub const ASSOC: u32 = 7;
    pub const LINK: u32 = 16;
    pub const ROAM: u32 = 19;
    pub const PSK_SUP: u32 = 46;
    pub const ESCAN_RESULT: u32 = 69;
    pub const STATUS_SUCCESS: u32 = 0;
    pub const STATUS_FAIL: u32 = 1;
    pub const STATUS_TIMEOUT: u32 = 2;
    pub const STATUS_NO_NETWORKS: u32 = 3;
    pub const STATUS_ABORT: u32 = 4;
    pub const STATUS_PARTIAL: u32 = 8;
    /// `WLC_SUP_KEYED`, the supplicant's keyed state, and `WLC_SUP_TIMEOUT`.
    pub const SUP_KEYED: u32 = 6;
    pub const SUP_TIMEOUT: u32 = 7;
    /// `WLC_E_SUP_WPA_PSK_TMO` (`bcmevent.h`): the 4-way handshake timed
    /// out, which a wrong passphrase gives; 802.11 reason 15 is the same.
    pub const REASON_PSK_TIMEOUT: u32 = 15;
}

/// `escan`'s abort action (`WL_SCAN_ACTION_ABORT`).
const ESCAN_ABORT: u16 = 3;

/// `wl_bss_info` version 109, 128 bytes before its IEs.
const BSS_INFO_VERSION: u32 = 109;
const BSS_INFO_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, Default)]
struct Ring {
    /// Host address of the ring; for a common ring read from its `ring_mem`
    /// once the host wrote it.
    base: u64,
    items: u16,
    item_bytes: u16,
    /// The dongle's index: read for a submission ring, write for a
    /// completion ring.
    index: u16,
    active: bool,
    /// A completion ring on an even lap: its items' phase bit is clear.
    even_lap: bool,
    /// The host's deletion of a flow ring, answered once its last frames
    /// are.
    closing: Option<u32>,
    /// A ring of Apple's own (a debug submission ring) whose items the
    /// model takes and drops.
    sink: bool,
}

/// A buffer the host posted: its ID, address and length.
#[derive(Debug, Clone, Copy)]
struct Posted {
    id: u32,
    address: u64,
    bytes: u16,
}

/// Frames and bytes of the guest's traffic.
#[derive(Debug, Clone, Copy, Default)]
struct Traffic {
    sent: u32,
    sent_bytes: u64,
    received: u32,
    received_bytes: u64,
    /// How often the host read the counters while joined.
    polls: u32,
}

/// The dongle.
pub struct Dongle {
    mac: [u8; 6],
    /// The shared structure's RAM address, where the other structures sit
    /// at their offsets.
    base: u32,
    h2d: BTreeMap<u16, Ring>,
    d2h: Vec<Ring>,
    ioctl_buffers: VecDeque<Posted>,
    event_buffers: VecDeque<Posted>,
    rx_buffers: VecDeque<Posted>,
    /// Completions waiting for ring room, by D2H ring.
    outbox: VecDeque<(usize, Vec<u8>)>,
    /// Ioctl answers waiting for a response buffer: (transaction, command,
    /// status, data).
    answers: VecDeque<(u16, u32, i16, Vec<u8>)>,
    /// Event packets waiting for an event buffer.
    events: VecDeque<Vec<u8>>,
    /// Frames for the guest waiting for a receive buffer.
    received: VecDeque<Vec<u8>>,
    vars: BTreeMap<String, Vec<u8>>,
    /// The key the guest gave for its next join, and its `wsec` and
    /// `wpa_auth`: both 0 is an open network.
    credential: Option<Credential>,
    wsec: u32,
    wpa_auth: u32,
    country: [u8; 4],
    ssid: Vec<u8>,
    bssid: [u8; 6],
    /// The BSSs the guest's join named, and the one the host station is on:
    /// the station chooses its own, and macOS's `WCLJoinRequest` follows
    /// the one it named, so that is the one the guest is shown until the
    /// station moves.
    candidates: Vec<[u8; 6]>,
    station_bssid: [u8; 6],
    /// What the guest's commands and the events to it have been since the
    /// interface came up, for the boot log ([`Self::take_activity`]).
    activity: Vec<(String, u32)>,
    activity_lines: u32,
    /// The BSS joined, as the host station's scan heard it.
    joined_bss: Option<Bss>,
    pub(super) up: bool,
    /// A message the model cannot answer, which the chip falls back on.
    pub(super) unanswered: Option<String>,
    /// The chip fell back ([`super::Bcm4387::fail`]) before this start: the
    /// driver's setup is to fail ([`Self::setup_refused`]).
    pub(super) refuse_setup: bool,
    /// Logged unknown names and message types.
    unknown: Vec<String>,
    /// The commands logged so far ([`Self::log_command`]).
    commands: Vec<String>,
    /// The set iovars' names logged so far ([`SET_NAMES`] at most).
    set_names: Vec<String>,
    pub(super) requests: VecDeque<Request>,
    pub(super) transmitted: VecDeque<Vec<u8>>,
    /// Flow rings wait for room in `transmitted`.
    held: bool,
    /// Completions were written since the last [`Self::stalled`].
    flushed: bool,
    /// What `sta_info` counts since the chip started.
    traffic: Traffic,
    pub(super) linked: bool,
    pub(super) raise: bool,
    pub(super) host_mailbox: bool,
    pub(super) log: Vec<String>,
}

/// Why a join the guest asked for failed ([`Dongle::join_failed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinFailure {
    /// The network refused the key: a wrong password.
    Key,
    /// No scan found the network.
    NotFound,
    /// Authentication or association failed, or the guest gave no usable
    /// key.
    Refused,
    /// The station gave no outcome in time.
    Timeout,
}

/// How many set iovars' names the log names, and how many commands.
const SET_NAMES: usize = 256;
const COMMANDS: usize = 768;
/// The entries of one activity line, and the lines of one firmware start.
const ACTIVITY: usize = 48;
const ACTIVITY_LINES: u32 = 400;

/// The rate reported for a frame: a legacy ratespec, 54 Mb/s in 500 kb/s.
const RATE_500K: u32 = 108;
/// The noise floor each BSS is reported with.
const NOISE_DBM: i16 = -95;
/// Zero bytes each event's buffer has after its data, counted in the
/// message's length and not in the event's. Apple's driver copies an event
/// to the end of a page with a guard page after it (`IO80211CagedBuffer::
/// copyIn`, IO80211DriverKit 0x1807d24c8), and `processScanResults`
/// (DriverKit driver 0x1001cce94) copies a result's whole length, its
/// 12-byte header included, from after that header: with nothing after the
/// data it read past the page and the driver died of SIGBUS (boot 48).
const EVENT_TAIL: usize = 256;
/// What an event's length stays under the buffer the driver posted:
/// `completeRxEventMsg` (0x1001a0944) drops one whose length and 12 pass
/// the 2048 bytes it posted 2044 of.
const EVENT_SPARE: usize = 8;

/// Frames the model holds for the guest or the host before it drops more.
const FRAME_BACKLOG: usize = 256;

impl Dongle {
    pub fn new(mac: [u8; 6]) -> Self {
        let ring = |(items, item_bytes): (u16, u16)| Ring {
            items,
            item_bytes,
            active: true,
            ..Ring::default()
        };
        let mut h2d = BTreeMap::new();
        h2d.insert(0, ring(CONTROL_SUBMIT));
        h2d.insert(1, ring(RXPOST));
        Self {
            mac,
            base: 0,
            h2d,
            d2h: vec![ring(CONTROL_COMPLETE), ring(TX_COMPLETE), ring(RX_COMPLETE)],
            ioctl_buffers: VecDeque::new(),
            event_buffers: VecDeque::new(),
            rx_buffers: VecDeque::new(),
            outbox: VecDeque::new(),
            answers: VecDeque::new(),
            events: VecDeque::new(),
            received: VecDeque::new(),
            vars: BTreeMap::new(),
            credential: None,
            wsec: 0,
            wpa_auth: 0,
            country: COUNTRY,
            ssid: Vec::new(),
            bssid: [0; 6],
            candidates: Vec::new(),
            station_bssid: [0; 6],
            activity: Vec::new(),
            activity_lines: 0,
            joined_bss: None,
            up: false,
            unanswered: None,
            refuse_setup: false,
            unknown: Vec::new(),
            commands: Vec::new(),
            set_names: Vec::new(),
            requests: VecDeque::new(),
            transmitted: VecDeque::new(),
            held: false,
            flushed: false,
            traffic: Traffic::default(),
            linked: false,
            raise: false,
            host_mailbox: false,
            log: Vec::new(),
        }
    }

    /// The station address the guest gave the interface (`cur_etheraddr`).
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// The network the guest joined and the BSS the host station has in it,
    /// while it is joined.
    pub fn joined_network(&self) -> Option<(&[u8], [u8; 6])> {
        self.linked.then_some((&self.ssid[..], self.station_bssid))
    }

    /// The structures the firmware leaves in RAM at its start, from `base`
    /// on, as (address, bytes), and the shared structure's address (`base`).
    pub fn publish(&mut self, base: u32, image: &mut Vec<(u32, Vec<u8>)>) -> u32 {
        self.base = base;
        let at = |offset: u32| base + offset;
        let mut shared = vec![0u8; 0x100];
        put32(
            &mut shared,
            0x00,
            SHARED_VERSION | SHARED_DMA_INDEX | SHARED_INBAND_WAKE,
        );
        put32(&mut shared, 0x14, at(CONSOLE));
        // `max_host_rxbufs` and `dma_rxoffset`.
        put16(&mut shared, 0x22, RXPOST.0);
        put32(&mut shared, 0x24, 0);
        put32(&mut shared, 0x28, at(H2D_MAILBOX_DATA));
        put32(&mut shared, 0x2c, at(D2H_MAILBOX_DATA));
        put32(&mut shared, 0x30, at(RING_INFO));
        image.push((base, shared));
        let mut info = vec![0u8; 0x40];
        put32(&mut info, 0x00, at(RING_MEM));
        put32(&mut info, 0x04, at(H2D_W));
        put32(&mut info, 0x08, at(H2D_R));
        put32(&mut info, 0x0c, at(D2H_W));
        put32(&mut info, 0x10, at(D2H_R));
        put16(&mut info, 0x34, MAX_FLOWRINGS);
        put16(&mut info, 0x36, H2D_COMMON + H2D_DEBUG + MAX_FLOWRINGS);
        put16(&mut info, 0x38, D2H_COMMON + D2H_EXTRA);
        image.push((at(RING_INFO), info));
        // `ring_mem` of the five common rings, submission then completion.
        let mut memory = vec![0u8; 5 * 16];
        let rings = [
            CONTROL_SUBMIT,
            RXPOST,
            CONTROL_COMPLETE,
            TX_COMPLETE,
            RX_COMPLETE,
        ];
        for (index, (items, bytes)) in rings.into_iter().enumerate() {
            let row = index * 16;
            put16(&mut memory, row, index as u16);
            put16(&mut memory, row + 4, items);
            put16(&mut memory, row + 6, bytes);
        }
        image.push((at(RING_MEM), memory));
        let mut console = vec![0u8; 0x20];
        put32(&mut console, 0x08, at(CONSOLE_BUFFER));
        put32(&mut console, 0x0c, CONSOLE_BYTES);
        image.push((at(CONSOLE), console));
        image.push((at(CONSOLE_BUFFER), vec![0; CONSOLE_BYTES as usize]));
        for array in [
            at(H2D_W),
            at(H2D_R),
            at(D2H_W),
            at(D2H_R),
            at(H2D_MAILBOX_DATA),
        ] {
            image.push((array, vec![0; 0x100]));
        }
        base
    }

    /// Whether the host stopped taking the chip's messages: completions
    /// waiting for room on their ring with none written since the last
    /// call (a long download keeps some waiting all along), or ioctl
    /// answers with no response buffer posted. (Events wait for buffers by
    /// design while the guest's interface is down, so they are not counted.)
    pub fn stalled(&mut self) -> bool {
        let flushed = core::mem::take(&mut self.flushed);
        !self.outbox.is_empty() && !flushed
            || !self.answers.is_empty() && self.ioctl_buffers.is_empty()
    }

    /// Whether there is work a service would do without a doorbell.
    pub fn has_work(&self) -> bool {
        !self.outbox.is_empty()
            || self.host_mailbox
            || !self.answers.is_empty() && !self.ioctl_buffers.is_empty()
            || !self.events.is_empty() && !self.event_buffers.is_empty()
            || !self.received.is_empty() && !self.rx_buffers.is_empty()
            || self.held && self.transmitted.len() < FRAME_BACKLOG
    }

    /// Take the host's submissions and post the completions that fit.
    pub fn service(
        &mut self,
        ram: &mut RamView<'_>,
        host: &mut dyn HostMemory,
    ) -> Result<(), Refusal> {
        if core::mem::take(&mut self.host_mailbox) {
            self.mailbox(ram);
        }
        self.held = false;
        let ids: Vec<u16> = self.h2d.keys().copied().collect();
        for id in ids {
            self.drain(id, ram, host)?;
        }
        self.close_rings(ram, host)?;
        let full = self.rx_full();
        self.fill_buffers(host)?;
        // Frames took receive buffers of a full store: the ones the host
        // left on its ring are next, as it rings no doorbell for them.
        if full && !self.rx_full() {
            self.drain(H2D_RXPOST, ram, host)?;
            self.fill_buffers(host)?;
        }
        self.flush(ram, host)
    }

    /// Take what is left on the flow rings the host deleted, each frame
    /// with its status, and answer the deletions.
    fn close_rings(
        &mut self,
        ram: &mut RamView<'_>,
        host: &mut dyn HostMemory,
    ) -> Result<(), Refusal> {
        let closing: Vec<(u16, u32)> = self
            .h2d
            .iter()
            .filter_map(|(&id, ring)| Some((id, ring.closing?)))
            .collect();
        for (id, request) in closing {
            self.drain(id, ram, host)?;
            self.h2d.remove(&id);
            let mut done = header(kind::FLOW_RING_DELETE_CMPLT, request);
            put16(&mut done, 10, id);
            self.outbox.push_back((D2H_CONTROL, done));
        }
        Ok(())
    }

    /// Whether a frame for the guest has room.
    pub fn has_room(&self) -> bool {
        self.linked && self.received.len() < FRAME_BACKLOG
    }

    /// Whether the chip holds as many receive buffers as it said it takes.
    /// Apple's driver posts one whenever the ring has room
    /// (`fwRingPending`, DriverKit driver 0x100095e4c) from the packets it
    /// also sends with, so a chip that took them all would leave it none.
    fn rx_full(&self) -> bool {
        self.rx_buffers.len() >= usize::from(RXPOST.0)
    }

    /// Host-to-dongle mailbox data (brcmfmac `BRCMF_H2D_HOST_*`): D3 inform
    /// is acknowledged (`BRCMF_D2H_DEV_D3_ACK`); the rest is logged.
    fn mailbox(&mut self, ram: &mut RamView<'_>) {
        let data = ram.read32(self.base + H2D_MAILBOX_DATA);
        if data == 0 {
            return;
        }
        ram.write32(self.base + H2D_MAILBOX_DATA, 0);
        self.log.push(format!("WLAN host mailbox data {data:#x}\n"));
        if data & 1 != 0 {
            ram.write32(self.base + D2H_MAILBOX_DATA, 1);
            self.raise = true;
        }
    }

    fn index_address(&self, ram: &RamView<'_>, info_offset: u32, tcm: u32, ring: usize) -> IndexAt {
        let host = ram.read64(self.base + RING_INFO + info_offset);
        if host != 0 {
            IndexAt::Host(host + 4 * ring as u64)
        } else {
            IndexAt::Ram(self.base + tcm + 4 * ring as u32)
        }
    }

    fn read_index(
        &self,
        ram: &RamView<'_>,
        at: IndexAt,
        host: &mut dyn HostMemory,
    ) -> Result<u16, Refusal> {
        Ok(match at {
            IndexAt::Host(address) => {
                let mut word = [0; 4];
                host.read(address, &mut word)?;
                u32::from_le_bytes(word) as u16
            }
            IndexAt::Ram(address) => ram.read32(address) as u16,
        })
    }

    fn write_index(
        ram: &mut RamView<'_>,
        at: IndexAt,
        value: u16,
        host: &mut dyn HostMemory,
    ) -> Result<(), Refusal> {
        match at {
            IndexAt::Host(address) => host.write(address, &u32::from(value).to_le_bytes()),
            IndexAt::Ram(address) => {
                ram.write32(address, u32::from(value));
                Ok(())
            }
        }
    }

    /// A common ring as the host set it up in its `ring_mem`: items at 4,
    /// item bytes at 6, the host address at 8. One with no items or no item
    /// bytes is not set up, as one with no address.
    fn common_ring(&self, ram: &RamView<'_>, common: usize, ring: &mut Ring) {
        let at = self.base + RING_MEM + common as u32 * 16;
        let size = ram.read32(at + 4);
        (ring.items, ring.item_bytes) = (size as u16, (size >> 16) as u16);
        ring.base = match ring.items == 0 || ring.item_bytes == 0 {
            true => 0,
            false => ram.read64(at + 8),
        };
    }

    fn drain(
        &mut self,
        id: u16,
        ram: &mut RamView<'_>,
        host: &mut dyn HostMemory,
    ) -> Result<(), Refusal> {
        // A message on the control ring may have deleted this one.
        let Some(&(mut ring)) = self.h2d.get(&id) else {
            return Ok(());
        };
        if id < H2D_COMMON {
            self.common_ring(ram, usize::from(id), &mut ring);
        }
        if !ring.active || ring.base == 0 {
            return Ok(());
        }
        let write_at = self.index_address(ram, 0x14, H2D_W, usize::from(id));
        let write = self.read_index(ram, write_at, host)?;
        if write >= ring.items {
            return Err(stela_contracts::refuse!(
                "WLAN H2D ring {id} write index {write} past its {items} items",
                id,
                write,
                items = ring.items
            ));
        }
        // Room for every field the model reads, however short the host's
        // items are.
        let bytes = usize::from(ring.item_bytes);
        let mut item = vec![0u8; bytes.max(MESSAGE_BYTES)];
        let mut taken = 0;
        while ring.index != write && taken < ring.items {
            if id == H2D_RXPOST && self.rx_full() {
                break;
            }
            // Frames the host's network has not taken yet hold the flow
            // rings, as a busy radio does, instead of being lost; a ring
            // the host deletes is emptied.
            if id >= H2D_COMMON
                && !ring.sink
                && ring.closing.is_none()
                && self.transmitted.len() >= FRAME_BACKLOG
            {
                self.held = true;
                break;
            }
            host.read(
                ring.base + u64::from(ring.index) * u64::from(ring.item_bytes),
                &mut item[..bytes],
            )?;
            ring.index = (ring.index + 1) % ring.items;
            taken += 1;
            self.h2d.insert(id, ring);
            if ring.sink {
                continue;
            }
            self.message(id, &item, host)?;
            // A message may delete this ring.
            match self.h2d.get(&id) {
                Some(current) => ring.active = current.active,
                None => return Ok(()),
            }
        }
        if taken > 0 {
            let read_at = self.index_address(ram, 0x1c, H2D_R, usize::from(id));
            Self::write_index(ram, read_at, ring.index, host)?;
            if let Some(current) = self.h2d.get_mut(&id) {
                current.index = ring.index;
            }
        }
        Ok(())
    }

    fn message(
        &mut self,
        ring: u16,
        item: &[u8],
        host: &mut dyn HostMemory,
    ) -> Result<(), Refusal> {
        let request = get32(item, 4);
        match item[0] {
            kind::IOCTLPTR_REQ => {
                let command = get32(item, 8);
                let transaction = get16(item, 12);
                let input = usize::from(get16(item, 14));
                let output = usize::from(get16(item, 16));
                let mut data = vec![0u8; input];
                host.read(get64(item, 24), &mut data)?;
                let mut ack = header(kind::IOCTLPTR_REQ_ACK, request);
                put32(&mut ack, 12, command);
                self.outbox.push_back((D2H_CONTROL, ack));
                let (status, mut answer) = self.ioctl(command, &data, output);
                answer.truncate(output);
                // The firmware returns the whole buffer the host asked for.
                // Apple's host takes the iovar's name from a get's length
                // (`AppleBCMWLANCommand::complete`, DriverKit driver
                // 0x1001ca1f4) and fails what is left under its minimum:
                // `txcapver`'s is 10 bytes (boot 45, line 5777).
                // A set's buffer comes back as it went: the host wants its
                // `WLC_DISASSOC`'s 12 bytes (`leaveNetworkSync` 0x100015f34)
                // and reset the chip without them (boot 51).
                if status == 0 && answer.is_empty() {
                    answer.clone_from(&data);
                }
                if status == 0 && !self.setup_refused(command, &data) {
                    answer.resize(output, 0);
                }
                self.log_command(command, &data, output, status, answer.len());
                self.answers
                    .push_back((transaction, command, status, answer));
            }
            kind::IOCTLRESP_BUF_POST => self.ioctl_buffers.push_back(posted(item)),
            kind::EVENT_BUF_POST => self.event_buffers.push_back(posted(item)),
            kind::RXBUF_POST => self.rx_buffers.push_back(Posted {
                id: request,
                address: get64(item, 24),
                bytes: get16(item, 10),
            }),
            kind::FLOW_RING_CREATE => {
                let flow = get16(item, 22);
                // Two rings would share one slot of the index arrays.
                if flow < H2D_COMMON || self.h2d.get(&flow).is_some_and(|ring| ring.sink) {
                    self.log.push(format!(
                        "WLAN flow ring {flow} refused: another ring has its ID\n"
                    ));
                    let mut done = header(kind::FLOW_RING_CREATE_CMPLT, request);
                    put16(&mut done, 8, 1);
                    put16(&mut done, 10, flow);
                    self.outbox.push_back((D2H_CONTROL, done));
                    return Ok(());
                }
                self.h2d.insert(
                    flow,
                    Ring {
                        base: get64(item, 32),
                        items: get16(item, 28),
                        item_bytes: get16(item, 30),
                        active: true,
                        ..Ring::default()
                    },
                );
                self.log.push(format!(
                    "WLAN flow ring {flow} created: {} x {} bytes, tid {}\n",
                    get16(item, 28),
                    get16(item, 30),
                    item[20]
                ));
                let mut done = header(kind::FLOW_RING_CREATE_CMPLT, request);
                put16(&mut done, 10, flow);
                self.outbox.push_back((D2H_CONTROL, done));
            }
            kind::FLOW_RING_DELETE | kind::FLOW_RING_FLUSH => {
                let flow = get16(item, 8);
                let deleted = item[0] == kind::FLOW_RING_DELETE;
                if deleted && let Some(ring) = self.h2d.get_mut(&flow) {
                    ring.closing = Some(request);
                    return Ok(());
                }
                let reply = if deleted {
                    kind::FLOW_RING_DELETE_CMPLT
                } else {
                    kind::FLOW_RING_FLUSH_CMPLT
                };
                let mut done = header(reply, request);
                put16(&mut done, 10, flow);
                self.outbox.push_back((D2H_CONTROL, done));
            }
            kind::TX_POST => {
                let length = usize::from(get16(item, 42));
                let mut frame = Vec::with_capacity(14 + length);
                frame.extend_from_slice(&item[8..22]);
                let mut data = vec![0u8; length];
                host.read(get64(item, 32), &mut data)?;
                frame.extend_from_slice(&data);
                let frame = ethernet(frame);
                self.traffic.sent = self.traffic.sent.wrapping_add(1);
                self.traffic.sent_bytes += frame.len() as u64;
                if self.transmitted.len() < FRAME_BACKLOG {
                    self.transmitted.push_back(frame);
                }
                let mut status = header(kind::TX_STATUS, request);
                put16(&mut status, 10, ring);
                status[1] = item[1];
                self.outbox.push_back((D2H_TX, status));
            }
            // Buffers for firmware information the model never has.
            kind::INFO_BUF_POST => {}
            // `h2d_ring_create_req` / `d2h_ring_create_req`: the ring's ID
            // at 8, its host address at 16, items and item bytes at 24 and
            // 26. A created submission ring is drained and its items
            // dropped; a completion ring is never written. Either is
            // acknowledged with status 0.
            kind::H2D_RING_CREATE | kind::D2H_RING_CREATE => {
                let id = get16(item, 8);
                let (items, bytes) = (get16(item, 24), get16(item, 26));
                let reply = if item[0] == kind::H2D_RING_CREATE {
                    if items > 0 && bytes > 0 {
                        self.h2d.insert(
                            id,
                            Ring {
                                base: get64(item, 16),
                                items,
                                item_bytes: bytes,
                                active: true,
                                sink: true,
                                ..Ring::default()
                            },
                        );
                    }
                    kind::H2D_RING_CREATE_CMPLT
                } else {
                    kind::D2H_RING_CREATE_CMPLT
                };
                self.log.push(format!(
                    "WLAN ring created: {} ring {id}, {items} x {bytes} bytes\n",
                    if item[0] == kind::H2D_RING_CREATE {
                        "submission"
                    } else {
                        "completion"
                    }
                ));
                let mut done = header(reply, request);
                put16(&mut done, 10, id);
                self.outbox.push_back((D2H_CONTROL, done));
            }
            kind::H2D_RING_DELETE | kind::D2H_RING_DELETE => {
                let id = get16(item, 8);
                let reply = if item[0] == kind::H2D_RING_DELETE {
                    if id >= H2D_COMMON {
                        self.h2d.remove(&id);
                    }
                    kind::H2D_RING_DELETE_CMPLT
                } else {
                    kind::D2H_RING_DELETE_CMPLT
                };
                let mut done = header(reply, request);
                put16(&mut done, 10, id);
                self.outbox.push_back((D2H_CONTROL, done));
            }
            kind::H2D_MAILBOX => {
                let data = get32(item, 8);
                self.log.push(format!("WLAN host mailbox data {data:#x}\n"));
                // D3 inform wants its acknowledgement; the chip never
                // sleeps, so the rest asks nothing of it.
                if data & 1 != 0 {
                    let mut ack = header(kind::D2H_MAILBOX, 0);
                    put32(&mut ack, 12, 1);
                    self.outbox.push_back((D2H_CONTROL, ack));
                }
            }
            // The firmware's own timestamps are never sent.
            kind::TIMESTAMP_BUF_POST => {}
            kind::HOST_TIMESTAMP => self
                .outbox
                .push_back((D2H_CONTROL, header(kind::HOST_TIMESTAMP_CMPLT, request))),
            other => {
                let name = format!("message {other:#04x}");
                if !self.unknown.contains(&name) {
                    self.log.push(format!(
                        "WLAN unanswered {name} on H2D ring {ring}: {:02x?}\n",
                        &item[..item.len().min(40)]
                    ));
                    self.unknown.push(name.clone());
                }
                // A general status needs no answer; anything else leaves the
                // driver waiting on the model.
                if other != kind::GEN_STATUS && self.unanswered.is_none() {
                    self.unanswered = Some(name);
                }
            }
        }
        Ok(())
    }

    fn act(&mut self, what: String) {
        if !self.up || self.activity_lines >= ACTIVITY_LINES {
            return;
        }
        if let Some((last, count)) = self.activity.last_mut()
            && *last == what
        {
            *count += 1;
        } else if self.activity.len() < ACTIVITY {
            self.activity.push((what, 1));
        }
    }

    /// One line of the guest's commands and the events to it since the last
    /// call, in order: names and statuses, never a value.
    pub fn take_activity(&mut self) -> Option<String> {
        if self.activity.is_empty() {
            return None;
        }
        self.activity_lines += 1;
        let mut line = String::from("WLAN activity:");
        for (what, count) in self.activity.drain(..) {
            line.push(' ');
            line.push_str(&what);
            if count > 1 {
                line.push_str(&format!(" x{count}"));
            }
            line.push(';');
        }
        line.push_str(&format!(
            " {} frames sent, {} received, {} receive buffers\n",
            self.traffic.sent,
            self.traffic.received,
            self.rx_buffers.len()
        ));
        Some(line)
    }

    /// Each kind of command once: its iovar or ioctl, its lengths and its
    /// status, never its value.
    fn log_command(
        &mut self,
        command: u32,
        data: &[u8],
        output: usize,
        status: i16,
        answered: usize,
    ) {
        let name = match command {
            ioctl::GET_VAR | ioctl::SET_VAR => {
                let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
                let verb = if command == ioctl::GET_VAR {
                    "get"
                } else {
                    "set"
                };
                format!("{verb} {}", String::from_utf8_lossy(&data[..end]))
            }
            _ => format!("ioctl {command}"),
        };
        let line = format!("{name} status {status}");
        self.act(match status {
            0 => name,
            _ => format!("{name}={status}"),
        });
        if self.commands.len() < COMMANDS && !self.commands.contains(&line) {
            self.log.push(format!(
                "WLAN {line}: {} bytes in, {answered} of {output} out\n",
                data.len()
            ));
            self.commands.push(line);
        }
    }

    /// Whether this is the `txcapver` a driver started after the fallback
    /// gets too short an answer for. Its setup then fails, which the driver
    /// tries three times before it leaves Wi-Fi down, with no crash for the
    /// kernel to count (boot 45 ran on for 10 minutes after it).
    fn setup_refused(&self, command: u32, data: &[u8]) -> bool {
        self.refuse_setup && command == ioctl::GET_VAR && data.starts_with(b"txcapver\0")
    }

    /// Answer one ioctl: its status and the bytes the host reads back.
    fn ioctl(&mut self, command: u32, input: &[u8], output: usize) -> (i16, Vec<u8>) {
        let name = || {
            let end = input.iter().position(|&b| b == 0).unwrap_or(input.len());
            String::from_utf8_lossy(&input[..end]).into_owned()
        };
        match command {
            ioctl::GET_VERSION => (0, 2u32.to_le_bytes().to_vec()),
            ioctl::UP => {
                self.up = true;
                (0, Vec::new())
            }
            ioctl::DOWN => {
                self.up = false;
                (0, Vec::new())
            }
            ioctl::GET_VAR if name() == "sta_info" => match self.sta_info() {
                Some(value) => (0, value),
                // The host asks for address zero at its setup, to learn
                // whether the firmware has it (`configureTrgDisc`
                // 0x1000f77e4): no such station is yes, unsupported is no.
                None => (BCME_BADADDR, Vec::new()),
            },
            ioctl::GET_VAR => {
                let name = name();
                match self.get_var(&name, output) {
                    Some(value) => (0, value),
                    None => {
                        self.unsupported(format!("get {name}"));
                        (BCME_UNSUPPORTED, Vec::new())
                    }
                }
            }
            ioctl::SET_VAR => {
                let name = name();
                // No AWDL interface comes: the host would wait 3 s for its
                // event and then reset the chip (`createChipInterface`,
                // 0x100073724, boot 47).
                if name == "awdl_if" {
                    self.unsupported(format!("set {name}"));
                    return (BCME_UNSUPPORTED, Vec::new());
                }
                let value = input.get(name.len() + 1..).unwrap_or_default().to_vec();
                self.set_var(&name, &value);
                (0, Vec::new())
            }
            ioctl::SET_SSID => {
                // `brcmf_join_params_le`: the SSID, then the association
                // parameters' BSSID.
                self.candidates = candidates(input);
                self.join(input, 36);
                (0, Vec::new())
            }
            ioctl::SET_WSEC_PMK => {
                self.credential = Credential::from_wsec_pmk(input);
                (0, Vec::new())
            }
            ioctl::SET_WSEC => {
                self.wsec = get32(input, 0);
                (0, Vec::new())
            }
            ioctl::SET_WPA_AUTH => {
                self.wpa_auth = get32(input, 0);
                (0, Vec::new())
            }
            ioctl::GET_UP => (0, u32::from(self.up).to_le_bytes().to_vec()),
            ioctl::GET_WSEC => (0, self.wsec.to_le_bytes().to_vec()),
            ioctl::GET_WPA_AUTH => (0, self.wpa_auth.to_le_bytes().to_vec()),
            // macOS leaves a network whose rates it cannot read:
            // `WCLNetManager::setCurrentBSS` (IO80211DriverKit 0x180816354)
            // wants the driver's `getExtendedBssInfo` (0x1001e592c), which is
            // this and `cur_rateset` (boot 51).
            ioctl::GET_CURR_RATESET => {
                let rates = self.rates();
                let mut answer = vec![0u8; 20];
                put32(&mut answer, 0, rates.len() as u32);
                answer[4..4 + rates.len()].copy_from_slice(&rates);
                (0, answer)
            }
            ioctl::GET_RATE => (0, RATE_500K.to_le_bytes().to_vec()),
            ioctl::GET_BCNPRD => {
                let period = self
                    .joined_bss
                    .as_ref()
                    .map_or(100, |bss| bss.beacon_period);
                (0, u32::from(period).to_le_bytes().to_vec())
            }
            // The TIM's DTIM period.
            ioctl::GET_DTIMPRD => {
                let period = self.element(5).and_then(|tim| tim.get(1).copied());
                (0, u32::from(period.unwrap_or(1)).to_le_bytes().to_vec())
            }
            ioctl::GET_COUNTRY => (0, self.country.to_vec()),
            // `brcmf_rev_info_le`, whose words `getHARDWARE_VERSION`
            // (DriverKit driver 0x10013072c) prints: vendor, device, radio
            // revision, chip revision, core revision, board, board vendor
            // and revision, and the chip's number at 0x2c.
            ioctl::GET_REVINFO => {
                let mut answer = vec![0u8; 0x30];
                put32(&mut answer, 0x00, u32::from(super::VENDOR));
                put32(&mut answer, 0x04, u32::from(super::DEVICE));
                put32(&mut answer, 0x0c, super::CHIP_REVISION);
                put32(&mut answer, 0x14, u32::from(super::DEVICE));
                put32(&mut answer, 0x18, u32::from(super::VENDOR));
                put32(&mut answer, 0x2c, super::CHIP_ID & 0xffff);
                (0, answer)
            }
            // 802.11ac: `updateHTAndVHTCapBasedOnHWSupport` (0x1000f4cdc)
            // takes 11 and up, but 15, for it.
            ioctl::GET_PHYTYPE => (0, 11u32.to_le_bytes().to_vec()),
            ioctl::SET_COUNTRY => {
                self.set_country(input);
                (0, Vec::new())
            }
            ioctl::GET_COUNTRY_LIST => {
                // `wl_country_list_t`: the buffer's length, band set and
                // band as the host gave them, the count, then four bytes a
                // country.
                let mut answer = vec![0u8; 16];
                let given = input.len().min(12);
                answer[..given].copy_from_slice(&input[..given]);
                for country in COUNTRIES.split_whitespace() {
                    answer.extend_from_slice(country.as_bytes());
                    answer.extend_from_slice(&[0; 2]);
                }
                let count = answer.len() as u32 / 4 - 4;
                put32(&mut answer, 12, count);
                (0, answer)
            }
            ioctl::GET_RSSI if self.linked => {
                // `scb_val_t`: the value, then the address.
                let rssi = self.joined_bss.as_ref().map_or(-50, |bss| bss.rssi);
                let mut answer = i32::from(rssi).to_le_bytes().to_vec();
                answer.extend_from_slice(&self.bssid);
                (0, answer)
            }
            ioctl::GET_RSSI => (0, vec![0; 10]),
            ioctl::DISASSOC => {
                self.requests.push_back(Request::Disconnect);
                // macOS's `WCLNetManager` waits for the link it left to go
                // down (`linkDownInd`, `verifyLinkDown`).
                if core::mem::take(&mut self.linked) {
                    let bssid = self.bssid;
                    self.event(event::LINK, event::STATUS_SUCCESS, 0, 0, bssid, &[]);
                }
                (0, Vec::new())
            }
            ioctl::GET_BSSID if self.linked => (0, self.bssid.to_vec()),
            ioctl::GET_BSSID => (BCME_NOTASSOCIATED, Vec::new()),
            ioctl::GET_SSID => {
                let mut answer = vec![0u8; 36];
                put32(&mut answer, 0, self.ssid.len() as u32);
                answer[4..4 + self.ssid.len()].copy_from_slice(&self.ssid);
                (0, answer)
            }
            ioctl::GET_BSS_INFO if self.linked => {
                let bss = self.joined_bss.clone().unwrap_or_else(|| Bss {
                    bssid: self.bssid,
                    ssid: self.ssid.clone(),
                    band: Band::Ghz2,
                    channel: 1,
                    rssi: -50,
                    capability: 0x0411,
                    beacon_period: 100,
                    ies: Vec::new(),
                });
                let mut answer = 0u32.to_le_bytes().to_vec();
                answer.extend_from_slice(&bss_info(&bss));
                let length = answer.len() as u32;
                put32(&mut answer, 0, length);
                (0, answer)
            }
            command if ioctl::ACCEPTED.contains(&command) => (0, Vec::new()),
            command => {
                self.unsupported(format!("ioctl {command}"));
                (BCME_UNSUPPORTED, Vec::new())
            }
        }
    }

    /// The contents of the joined BSS's first element `id`.
    fn element(&self, id: u8) -> Option<&[u8]> {
        let mut ies = &self.joined_bss.as_ref()?.ies[..];
        while let [kind, length, rest @ ..] = ies {
            let value = rest.get(..usize::from(*length))?;
            if *kind == id {
                return Some(value);
            }
            ies = &rest[value.len()..];
        }
        None
    }

    /// The joined BSS's rates in 500 kb/s, a basic one's top bit set, 16 at
    /// most: its supported rates elements, or its band's own.
    fn rates(&self) -> Vec<u8> {
        let mut rates = self.element(1).unwrap_or_default().to_vec();
        rates.extend_from_slice(self.element(50).unwrap_or_default());
        if rates.is_empty() {
            rates.extend_from_slice(&[0x8c, 18, 0x98, 36, 0xb0, 72, 96, 108]);
        }
        rates.truncate(16);
        rates
    }

    /// `wl_rateset_args` without a version, as a firmware of interface
    /// version 3 has it (`updateMCSSet`, DriverKit driver 0x100016a8c): the
    /// rates, 16 bytes of HT MCS map, then the VHT one, a word for each
    /// number of streams. Two streams where the BSS has the element.
    fn rateset(&self) -> Vec<u8> {
        let rates = self.rates();
        let mut answer = vec![0u8; 0x34];
        put32(&mut answer, 0, rates.len() as u32);
        answer[4..4 + rates.len()].copy_from_slice(&rates);
        if self.element(45).is_some() {
            answer[0x14..0x16].fill(0xff);
        }
        if self.element(191).is_some() {
            put16(&mut answer, 0x24, 0x3ff);
            put16(&mut answer, 0x26, 0x3ff);
        }
        answer
    }

    /// The RSN element of the guest's association: the network's group
    /// cipher, CCMP, and the key management and frame protection macOS set
    /// for this join. The host station may use another the network offers;
    /// what macOS chose is what it is told.
    fn rsn(&self) -> Vec<u8> {
        let akm = match self.wpa_auth {
            0x40 => 1,
            0x80 => 2,
            auth if auth & 0x8_0000 != 0 => 9,
            auth if auth & 0x4_0000 != 0 => 8,
            auth if auth & 0x8000 != 0 => 6,
            auth if auth & 0x1000 != 0 => 5,
            auth if auth & 0x80 != 0 => 2,
            auth if auth & 0x40 != 0 => 1,
            _ => return Vec::new(),
        };
        let group = self
            .element(48)
            .and_then(|rsn| rsn.get(2..6))
            .unwrap_or(&[0x00, 0x0f, 0xac, 4]);
        let protection = match self.vars.get("mfp").map(|value| get32(value, 0)) {
            Some(2) => 0xc0,
            Some(1) => 0x80,
            _ => 0,
        };
        let mut rsn = vec![48, 20, 1, 0];
        rsn.extend_from_slice(group);
        rsn.extend_from_slice(&[1, 0, 0x00, 0x0f, 0xac, 4, 1, 0, 0x00, 0x0f, 0xac, akm]);
        rsn.extend_from_slice(&[protection, 0]);
        rsn
    }

    /// `wl_sta_info` version 4 of the access point, while joined. macOS
    /// leaves a network after 60 s without a beacon or a frame counted
    /// (`WCLNetManager::assocTimerAction`, IO80211DriverKit 0x1808168e0),
    /// and the driver counts frames by `rx_tot_pkts` here
    /// (`updateLinkQualityMetrics`, 0x1000048e0). The host station watches
    /// the beacons, so each reading counts one more frame than it had.
    fn sta_info(&mut self) -> Option<Vec<u8>> {
        if !self.linked {
            return None;
        }
        self.traffic.polls = self.traffic.polls.wrapping_add(1);
        let traffic = self.traffic;
        let received = traffic.received.wrapping_add(traffic.polls);
        let bss = self.joined_bss.as_ref()?;
        let rssi = bss.rssi as u8;
        let mut info = vec![0u8; 0x108];
        put16(&mut info, 0x00, 4);
        put16(&mut info, 0x02, 0xc8);
        // Authenticated, associated, authorized.
        put32(&mut info, 0x08, 0x38);
        info[0x10..0x16].copy_from_slice(&self.bssid);
        let rates = self.rates();
        put32(&mut info, 0x18, rates.len() as u32);
        info[0x1c..0x1c + rates.len()].copy_from_slice(&rates);
        put32(&mut info, 0x34, traffic.sent);
        put32(&mut info, 0x3c, received);
        // The rates, in kb/s: the band's usual, as the station's own is not
        // known here.
        let rate = match bss.band {
            Band::Ghz2 => 144_000,
            _ => 866_000,
        };
        put32(&mut info, 0x44, rate);
        put32(&mut info, 0x48, rate);
        put32(&mut info, 0x4c, traffic.received);
        put32(&mut info, 0x54, traffic.sent);
        put32(&mut info, 0x58, received);
        info[0x60..0x68].copy_from_slice(&traffic.sent_bytes.to_le_bytes());
        info[0x68..0x70].copy_from_slice(&traffic.received_bytes.to_le_bytes());
        info[0x70..0x78].copy_from_slice(&traffic.sent_bytes.to_le_bytes());
        info[0x80..0x88].copy_from_slice(&traffic.received_bytes.to_le_bytes());
        info[0x90..0x92].fill(rssi);
        info[0x94..0x96].fill(NOISE_DBM as u8);
        put16(&mut info, 0x98, 1);
        info[0xa8..0xaa].fill(rssi);
        put32(&mut info, 0xac, traffic.sent);
        put32(&mut info, 0xb4, traffic.sent);
        Some(info)
    }

    /// The country the host set: two letters, then zeros.
    fn set_country(&mut self, value: &[u8]) {
        if let Some(&[first, second, ..]) = value.get(..4) {
            self.country = [first, second, 0, 0];
        }
    }

    fn unsupported(&mut self, what: String) {
        if !self.unknown.contains(&what) {
            self.log.push(format!("WLAN unsupported {what}\n"));
            self.unknown.push(what);
        }
    }

    /// An iovar's value: the model's own answers, then what the host set.
    fn get_var(&self, name: &str, output: usize) -> Option<Vec<u8>> {
        let text = |text: &str| {
            let mut bytes = text.as_bytes().to_vec();
            bytes.push(0);
            bytes
        };
        Some(match name {
            "ver" => text(
                "wl0: Dec  4 2026 00:00:00 version 23.10.1000.0 (Stambha modeled BCM4387) FWID 01-00000000\n",
            ),
            // Few features: AWDL, NAN, proximity and the rest stay off.
            // `evt_ext` has the host set its event mask by `event_msgs_ext`:
            // without it `writeEventBitField` (DriverKit driver
            // 0x10014ae8c) reports a fault for each write of a mask with
            // events past 127, a second of register dumps each (boot 47).
            // SAE with hash-to-element, which the host station's own SAE
            // runs whenever the AP's RSNXE offers it, so a WPA3 network
            // that requires it (every 6 GHz one) is one macOS may join.
            "cap" => text(
                "sta wme 802.11d 802.11h dualband ampdu ampdu_tx ampdu_rx amsdurx mfp sae sae_h2e \
                 evt_ext",
            ),
            "cur_etheraddr" => self.mac.to_vec(),
            "cur_rateset" => self.rateset(),
            // The channel the radio is on: the joined BSS's, or the one it
            // starts on.
            "chanspec" => {
                let channel = self
                    .joined_bss
                    .as_ref()
                    .filter(|_| self.linked)
                    .map_or(chanspec(Band::Ghz2, 1), |bss| {
                        chanspec(bss.band, bss.channel)
                    });
                u32::from(channel).to_le_bytes().to_vec()
            }
            "nrate" => RATE_500K.to_le_bytes().to_vec(),
            "wpaie" if self.linked => {
                let mut rsn = self.rsn();
                rsn.resize(rsn.len().max(1), 0);
                rsn
            }
            // No vendor elements of the firmware's own.
            "vndr_ie" => vec![0; 4],
            // 802.11's default access categories, best effort first.
            "wme_ac_sta" => vec![
                0x03, 0xa4, 0, 0, 0x27, 0xa4, 0, 0, 0x42, 0x43, 94, 0, 0x62, 0x32, 47, 0,
            ],
            // Minimum power consumption is on until the host sets it;
            // Apple's driver reads it first, and an error ends its setup
            // (`set_mpc_state`, 0xfffffe0009018a94).
            "mpc" => self
                .vars
                .get(name)
                .cloned()
                .unwrap_or_else(|| 1u32.to_le_bytes().to_vec()),
            // What `updateHTAndVHTCapBasedOnHWSupport` (0x1000f4cdc) builds
            // the interface's HT and VHT capabilities from: two streams,
            // 20, 40 and 80 MHz, short guard intervals, LDPC, 64 KiB
            // aggregates.
            "rxstreams" => 2u32.to_le_bytes().to_vec(),
            "bw_cap" => 7u32.to_le_bytes().to_vec(),
            "sgi_rx" | "ampdu_rx_factor" => 3u32.to_le_bytes().to_vec(),
            "ldpc_cap" => 1u32.to_le_bytes().to_vec(),
            "ampdu_rx_density" => 6u32.to_le_bytes().to_vec(),
            "chanspecs" => chanspecs(),
            "clmver" => text("API: 20.0 Data: Stambha.Model Compiler: 1.0 ClmImport: 1.0"),
            "txcapver" => text("Stambha model"),
            "clmload_status" | "txcapload_status" | "calload_status" => vec![0; 4],
            "event_msgs" | "event_msgs_ext" => self
                .vars
                .get(name)
                .cloned()
                .unwrap_or_else(|| vec![0; output.max(4)]),
            _ => return self.vars.get(name).cloned(),
        })
    }

    fn set_var(&mut self, name: &str, value: &[u8]) {
        // Each name once, never its value: the first hardware boot's log
        // shows which iovars carry macOS's keys and settings.
        if self.set_names.len() < SET_NAMES && !self.set_names.iter().any(|seen| seen == name) {
            self.set_names.push(String::from(name));
            self.log
                .push(format!("WLAN set iovar {name} ({} bytes)\n", value.len()));
        }
        match name {
            "escan" => {
                // `brcmf_escan_params_le`: version, action, sync ID. An
                // abort (`ScanAdapter::abortEventScan`, action 3) has a
                // sync ID of its own.
                let sync_id = get16(value, 6);
                if get16(value, 4) == ESCAN_ABORT {
                    self.requests.push_back(Request::AbortScans);
                    self.log.push(String::from("WLAN scan abort requested\n"));
                } else {
                    self.requests.push_back(Request::Scan {
                        sync_id,
                        params: value.to_vec(),
                    });
                    self.log
                        .push(format!("WLAN scan requested, sync {sync_id}\n"));
                }
            }
            "cur_etheraddr" if value.len() >= 6 => {
                self.mac.copy_from_slice(&value[..6]);
            }
            // `brcmf_ext_join_params_le`: the SSID, 20 bytes of scan
            // parameters, then the association parameters' BSSID.
            "join" => {
                self.candidates.clear();
                self.join(value, 56);
            }
            "country" => self.set_country(value),
            "wsec" => self.wsec = get32(value, 0),
            "wpa_auth" => self.wpa_auth = get32(value, 0),
            // `brcmf_wsec_sae_pwd_le`: the SAE password's length and bytes.
            "sae_password" => {
                let length = usize::from(get16(value, 0)).min(128);
                if let Some(password) = value.get(2..2 + length) {
                    self.credential = Some(Credential::Passphrase(zeroize::Zeroizing::new(
                        password.to_vec(),
                    )));
                }
            }
            "wsec_info" => {
                if let Some(password) = Credential::from_wsec_info(value) {
                    self.credential = Some(password);
                }
            }
            _ => {}
        }
        // Keys are not kept where `get_var` would read them back.
        if !matches!(name, "sae_password" | "wsec_info" | "join") {
            self.vars.insert(String::from(name), value.to_vec());
        }
    }

    /// A join the guest asked for: the SSID at the start of `params`, the
    /// BSSID at `bssid_at` when present, with the key the guest gave.
    fn join(&mut self, params: &[u8], bssid_at: usize) {
        let length = (get32(params, 0) as usize).min(32);
        self.ssid = params.get(4..4 + length).unwrap_or_default().to_vec();
        let bssid = params
            .get(bssid_at..bssid_at + 6)
            .map_or([0; 6], |bytes| bytes.try_into().expect("six bytes"));
        let credential = if self.wsec == 0 && self.wpa_auth == 0 {
            Credential::Open
        } else {
            // Given before each join (`performJoin`), so an earlier
            // network's is never this one's.
            self.credential.take().unwrap_or(Credential::Missing)
        };
        self.log.push(format!(
            "WLAN join requested: {} bytes of SSID, {}, wsec {:#x} wpa_auth {:#x}\n",
            self.ssid.len(),
            credential.kind(),
            self.wsec,
            self.wpa_auth
        ));
        self.requests.push_back(Request::Join {
            ssid: self.ssid.clone(),
            bssid,
            credential,
        });
    }

    // Events.

    fn event(
        &mut self,
        kind: u32,
        status: u32,
        reason: u32,
        flags: u16,
        address: [u8; 6],
        data: &[u8],
    ) {
        self.act(format!("event {kind}/{status}/{reason}/{flags}"));
        let mut packet = Vec::with_capacity(14 + 10 + 48 + data.len());
        packet.extend_from_slice(&self.mac);
        packet.extend_from_slice(&self.mac);
        packet.extend_from_slice(&0x886cu16.to_be_bytes());
        // `brcmf_event` bcmeth header: subtype, length, version, OUI,
        // user subtype.
        packet.extend_from_slice(&0x8001u16.to_be_bytes());
        packet.extend_from_slice(&((10 + 48 + data.len()) as u16).to_be_bytes());
        packet.push(0);
        packet.extend_from_slice(&[0x00, 0x10, 0x18]);
        packet.extend_from_slice(&1u16.to_be_bytes());
        // `brcmf_event_msg_be`.
        packet.extend_from_slice(&2u16.to_be_bytes());
        packet.extend_from_slice(&flags.to_be_bytes());
        packet.extend_from_slice(&kind.to_be_bytes());
        packet.extend_from_slice(&status.to_be_bytes());
        packet.extend_from_slice(&reason.to_be_bytes());
        packet.extend_from_slice(&0u32.to_be_bytes());
        packet.extend_from_slice(&(data.len() as u32).to_be_bytes());
        packet.extend_from_slice(&address);
        let mut ifname = [0u8; 16];
        ifname[..3].copy_from_slice(b"wl0");
        packet.extend_from_slice(&ifname);
        packet.push(0);
        packet.push(0);
        packet.extend_from_slice(data);
        if self.events.len() < FRAME_BACKLOG {
            self.events.push_back(packet);
        }
    }

    pub fn scan_result(&mut self, sync_id: u16, bss: &Bss) {
        let info = bss_info(bss);
        let mut result = Vec::with_capacity(12 + info.len());
        result.extend_from_slice(&((12 + info.len()) as u32).to_le_bytes());
        result.extend_from_slice(&BSS_INFO_VERSION.to_le_bytes());
        result.extend_from_slice(&sync_id.to_le_bytes());
        result.extend_from_slice(&1u16.to_le_bytes());
        result.extend_from_slice(&info);
        self.event(
            event::ESCAN_RESULT,
            event::STATUS_PARTIAL,
            0,
            0,
            [0; 6],
            &result,
        );
    }

    pub fn scan_done(&mut self, sync_id: u16) {
        self.scan_end(sync_id, event::STATUS_SUCCESS);
        self.log.push(format!("WLAN scan {sync_id} complete\n"));
    }

    pub fn scan_aborted(&mut self, sync_id: u16) {
        self.scan_end(sync_id, event::STATUS_ABORT);
        self.log.push(format!("WLAN scan {sync_id} aborted\n"));
    }

    fn scan_end(&mut self, sync_id: u16, status: u32) {
        let mut result = Vec::with_capacity(12);
        result.extend_from_slice(&12u32.to_le_bytes());
        result.extend_from_slice(&BSS_INFO_VERSION.to_le_bytes());
        result.extend_from_slice(&sync_id.to_le_bytes());
        result.extend_from_slice(&0u16.to_le_bytes());
        self.event(event::ESCAN_RESULT, status, 0, 0, [0; 6], &result);
    }

    pub fn joined(&mut self, bss: Option<&Bss>) {
        match bss {
            Some(bss) => {
                let bssid = match self.candidates.first() {
                    Some(&named) if !self.candidates.contains(&bss.bssid) => named,
                    _ => bss.bssid,
                };
                self.station_bssid = bss.bssid;
                self.bssid = bssid;
                self.joined_bss = Some(Bss {
                    bssid,
                    ..bss.clone()
                });
                self.linked = true;
                self.event(event::AUTH, event::STATUS_SUCCESS, 0, 0, bssid, &[]);
                self.event(event::ASSOC, event::STATUS_SUCCESS, 0, 0, bssid, &[]);
                self.event(event::LINK, event::STATUS_SUCCESS, 0, 1, bssid, &[]);
                self.event(event::SET_SSID, event::STATUS_SUCCESS, 0, 0, bssid, &[]);
                // Last, as the 4-way handshake follows the association: the
                // driver's `handleSupplicantEvent` ends its join here. For an
                // open network too: macOS's join ends with the driver's
                // connect-complete message alone (`WCLJoinManager::
                // handleJoinConnectComplete`), which nothing else of an
                // infrastructure join that succeeds sends.
                self.event(event::PSK_SUP, event::SUP_KEYED, 0, 0, bssid, &[]);
                self.log.push(String::from("WLAN joined\n"));
            }
            None => {
                self.event(event::SET_SSID, event::STATUS_FAIL, 0, 0, [0; 6], &[]);
                self.log.push(String::from("WLAN join failed\n"));
            }
        }
    }

    /// The join the guest asked for failed, as the firmware reports each
    /// cause [Inference: from brcmfmac's handling and Broadcom's
    /// `bcmevent.h`; Apple's reading of them shows on hardware]: a key the
    /// network refused as its 4-way handshake timing out
    /// (`WLC_E_PSK_SUP` with `WLC_SUP_TIMEOUT` and `WLC_E_SUP_WPA_PSK_TMO`,
    /// then a deauthentication with 802.11 reason 15), a network not found
    /// as `WLC_E_SET_SSID` with `NO_NETWORKS`, and the rest as a failed or
    /// timed-out `WLC_E_SET_SSID`.
    pub fn join_failed(&mut self, failure: JoinFailure) {
        let status = match failure {
            JoinFailure::Key => {
                let reason = event::REASON_PSK_TIMEOUT;
                self.event(event::PSK_SUP, event::SUP_TIMEOUT, reason, 0, [0; 6], &[]);
                self.event(
                    event::DEAUTH_IND,
                    event::STATUS_SUCCESS,
                    reason,
                    0,
                    [0; 6],
                    &[],
                );
                event::STATUS_FAIL
            }
            JoinFailure::NotFound => event::STATUS_NO_NETWORKS,
            JoinFailure::Refused => {
                self.event(event::AUTH, event::STATUS_FAIL, 0, 0, [0; 6], &[]);
                event::STATUS_FAIL
            }
            JoinFailure::Timeout => event::STATUS_TIMEOUT,
        };
        self.linked = false;
        self.event(event::SET_SSID, status, 0, 0, [0; 6], &[]);
        self.log.push(format!("WLAN join failed: {failure:?}\n"));
    }

    /// The station moved to another BSS of the network joined.
    pub fn roamed(&mut self, bss: &Bss) {
        self.bssid = bss.bssid;
        self.station_bssid = bss.bssid;
        self.joined_bss = Some(bss.clone());
        self.event(event::ROAM, event::STATUS_SUCCESS, 0, 0, bss.bssid, &[]);
        self.event(event::LINK, event::STATUS_SUCCESS, 0, 1, bss.bssid, &[]);
        self.log
            .push(String::from("WLAN roamed to another BSS of the network\n"));
    }

    /// The joined BSS as the station last heard it: its signal, and the
    /// channel it is on, which an AP may leave with its stations. macOS reads
    /// both (`WLC_GET_BSS_INFO`) and is told of neither.
    pub fn heard(&mut self, bss: &Bss) {
        let Some(joined) = &mut self.joined_bss else {
            return;
        };
        let moved = (joined.band, joined.channel) != (bss.band, bss.channel);
        *joined = Bss {
            bssid: joined.bssid,
            ..bss.clone()
        };
        if moved {
            self.log.push(format!(
                "WLAN the network joined is on channel {} now\n",
                bss.channel
            ));
        }
    }

    pub fn disconnected(&mut self, reason: u32) {
        let bssid = self.bssid;
        self.linked = false;
        self.event(
            event::DEAUTH_IND,
            event::STATUS_SUCCESS,
            reason,
            0,
            bssid,
            &[],
        );
        self.event(event::LINK, event::STATUS_SUCCESS, reason, 0, bssid, &[]);
    }

    pub fn deliver(&mut self, frame: &[u8]) -> bool {
        if !self.linked || self.received.len() >= FRAME_BACKLOG {
            return false;
        }
        self.traffic.received = self.traffic.received.wrapping_add(1);
        self.traffic.received_bytes += frame.len() as u64;
        self.received.push_back(frame.to_vec());
        true
    }

    /// Put waiting answers, events and frames into the buffers the host
    /// posted for them, queueing their completions.
    fn fill_buffers(&mut self, host: &mut dyn HostMemory) -> Result<(), Refusal> {
        while !self.answers.is_empty() && !self.ioctl_buffers.is_empty() {
            let (transaction, command, status, answer) = self.answers.pop_front().expect("checked");
            let buffer = self.ioctl_buffers.pop_front().expect("checked");
            let length = answer.len().min(usize::from(buffer.bytes));
            host.write(buffer.address, &answer[..length])?;
            let mut done = header(kind::IOCTL_CMPLT, buffer.id);
            put16(&mut done, 8, status as u16);
            put16(&mut done, 12, length as u16);
            put16(&mut done, 14, transaction);
            put32(&mut done, 16, command);
            self.outbox.push_back((D2H_CONTROL, done));
        }
        while !self.events.is_empty() && !self.event_buffers.is_empty() {
            let mut packet = self.events.pop_front().expect("checked");
            let buffer = self.event_buffers.pop_front().expect("checked");
            let room = usize::from(buffer.bytes).saturating_sub(EVENT_SPARE);
            packet.resize(packet.len() + EVENT_TAIL, 0);
            let length = packet.len().min(room);
            host.write(buffer.address, &packet[..length])?;
            let mut done = header(kind::WL_EVENT, buffer.id);
            put16(&mut done, 12, length as u16);
            self.outbox.push_back((D2H_CONTROL, done));
        }
        while !self.received.is_empty() && !self.rx_buffers.is_empty() {
            let frame = self.received.pop_front().expect("checked");
            let buffer = self.rx_buffers.pop_front().expect("checked");
            let length = frame.len().min(usize::from(buffer.bytes));
            host.write(buffer.address, &frame[..length])?;
            let mut done = vec![0u8; usize::from(RX_COMPLETE.1)];
            done[..8].copy_from_slice(&header(kind::RX_CMPLT, buffer.id)[..8]);
            put16(&mut done, 10, 1);
            put16(&mut done, 14, length as u16);
            // `BRCMF_MSGBUF_PKT_FLAGS_FRAME_802_3`.
            put16(&mut done, 18, 1);
            // The rate and the signal `rxCompRingDrain` (DriverKit driver 0x100211218) keeps
            // for each packet.
            put32(&mut done, 20, RATE_500K);
            done[28] = self.joined_bss.as_ref().map_or(-50, |bss| bss.rssi) as u8;
            self.outbox.push_back((D2H_RX, done));
        }
        Ok(())
    }

    /// Write queued completions while their rings have room.
    fn flush(&mut self, ram: &mut RamView<'_>, host: &mut dyn HostMemory) -> Result<(), Refusal> {
        let mut written = [false; 8];
        let mut blocked = [false; 8];
        let mut kept = VecDeque::new();
        while let Some((index, mut message)) = self.outbox.pop_front() {
            // A deleted flow ring's frames have their statuses on the ring
            // before the answer: the host frees the ring with it.
            if blocked[index] || message[0] == kind::FLOW_RING_DELETE_CMPLT && blocked[D2H_TX] {
                blocked[index] = true;
                kept.push_back((index, message));
                continue;
            }
            let mut ring = self.d2h[index];
            if index < usize::from(D2H_COMMON) {
                self.common_ring(ram, usize::from(H2D_COMMON) + index, &mut ring);
            }
            if ring.base == 0 {
                blocked[index] = true;
                kept.push_back((index, message));
                continue;
            }
            let read_at = self.index_address(ram, 0x2c, D2H_R, index);
            let read = self.read_index(ram, read_at, host)?;
            let next = (ring.index + 1) % ring.items;
            if next == read {
                blocked[index] = true;
                kept.push_back((index, message));
                continue;
            }
            match ring.even_lap {
                true => message[2] &= !PHASE,
                false => message[2] |= PHASE,
            }
            message.resize(usize::from(ring.item_bytes), 0);
            host.write(
                ring.base + u64::from(ring.index) * u64::from(ring.item_bytes),
                &message,
            )?;
            ring.even_lap ^= next == 0;
            ring.index = next;
            self.d2h[index] = ring;
            written[index] = true;
            self.flushed = true;
        }
        self.outbox = kept;
        for (index, _) in written.iter().enumerate().filter(|(_, written)| **written) {
            let write_at = self.index_address(ram, 0x24, D2H_W, index);
            let value = self.d2h[index].index;
            Self::write_index(ram, write_at, value, host)?;
            self.raise = true;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum IndexAt {
    Host(u64),
    Ram(u32),
}

/// A frame the guest sent, its type in its header: the host may write it as
/// 802.3 with a length there and an LLC and SNAP header after it
/// (`fwRingFill`, DriverKit driver 0x100093984).
fn ethernet(mut frame: Vec<u8>) -> Vec<u8> {
    const SNAP: [u8; 6] = [0xaa, 0xaa, 0x03, 0, 0, 0];
    let length = frame
        .get(12..14)
        .map(|at| u16::from_be_bytes([at[0], at[1]]));
    if length.is_some_and(|length| length <= 1500) && frame.get(14..20) == Some(&SNAP[..]) {
        frame.drain(12..20);
    }
    frame
}

fn posted(item: &[u8]) -> Posted {
    Posted {
        id: get32(item, 4),
        address: get64(item, 16),
        bytes: get16(item, 8),
    }
}

/// The BSSs a `WLC_SET_SSID` names, as `performJoin` (DriverKit driver
/// 0x10003e1a4) lays them out for a firmware without `wlc_ver`: their count
/// at 0x2a, then at 0x30 a chanspec for each and a BSSID for each.
fn candidates(params: &[u8]) -> Vec<[u8; 6]> {
    let count = usize::from(get16(params, 0x2a)).min(10);
    let first = 0x30 + 2 * count;
    (0..count)
        .filter_map(|index| params.get(first + 6 * index..)?.first_chunk().copied())
        .filter(|bssid| *bssid != [0; 6])
        .collect()
}

/// A completion's common header (24 bytes for the control ring).
fn header(kind: u8, request: u32) -> Vec<u8> {
    let mut message = vec![0u8; 24];
    message[0] = kind;
    put32(&mut message, 4, request);
    message
}

/// The most IE bytes one BSS of a scan result carries, so that its event
/// fits an event buffer (Linux posts 2 KiB ones): longer lists end at the
/// last whole element that fits.
pub const SCAN_IES_MAX: usize = 1536;

/// `ies` cut at the last whole element within `max` bytes.
pub fn trim_ies(ies: &[u8], max: usize) -> &[u8] {
    let mut end = 0;
    while let Some(&length) = ies.get(end + 1) {
        let next = end + 2 + usize::from(length);
        if next > ies.len() || next > max {
            break;
        }
        end = next;
    }
    &ies[..end]
}

/// `wl_bss_info` version 109 with its IEs.
pub fn bss_info(bss: &Bss) -> Vec<u8> {
    let ies = trim_ies(&bss.ies, SCAN_IES_MAX);
    let mut info = vec![0u8; BSS_INFO_BYTES];
    put32(&mut info, 0, BSS_INFO_VERSION);
    put32(&mut info, 4, (BSS_INFO_BYTES + ies.len()) as u32);
    info[8..14].copy_from_slice(&bss.bssid);
    put16(&mut info, 14, bss.beacon_period);
    put16(&mut info, 16, bss.capability);
    let ssid = &bss.ssid[..bss.ssid.len().min(32)];
    info[18] = ssid.len() as u8;
    info[19..19 + ssid.len()].copy_from_slice(ssid);
    put16(&mut info, 72, chanspec(bss.band, bss.channel));
    put16(&mut info, 78, bss.rssi as u16);
    // The noise floor, which the SNR below is over.
    info[80] = NOISE_DBM as i8 as u8;
    info[88] = bss.channel.min(255) as u8;
    put16(&mut info, 116, BSS_INFO_BYTES as u16);
    put32(&mut info, 120, ies.len() as u32);
    put16(&mut info, 124, (bss.rssi - NOISE_DBM).max(0) as u16);
    info.extend_from_slice(ies);
    info
}

/// The `chanspecs` iovar's list (a count, then a chanspec in each 32-bit
/// word), from which macOS learns the channels it may scan and join on
/// (`getSupportedChannelsMatching`, 0xfffffe0009070768): every 20 MHz
/// channel of the 2.4 and 5 GHz bands.
fn chanspecs() -> Vec<u8> {
    let low = (1..=13).map(|channel| chanspec(Band::Ghz2, channel));
    let high = (36..=64)
        .step_by(4)
        .chain((100..=144).step_by(4))
        .chain((149..=165).step_by(4))
        .map(|channel| chanspec(Band::Ghz5, channel));
    let list: Vec<u32> = low.chain(high).map(u32::from).collect();
    let mut answer = (list.len() as u32).to_le_bytes().to_vec();
    for spec in list {
        answer.extend_from_slice(&spec.to_le_bytes());
    }
    answer
}

/// A 20 MHz chanspec in the 802.11ac encoding (brcmu `d11ac` chanspecs,
/// bandwidth 0x1000): band 0x0000 for 2.4 GHz and 0xc000 for 5 GHz, and
/// 0x4000 for 6 GHz, the slot Broadcom's newer `bcmwifi_channels.h` gives
/// `WL_CHANSPEC_BAND_6G`. [Inference: the 4387 firmware's own encoding;
/// a 6 GHz network listed with a wrong band shows in the guest's scan.]
pub fn chanspec(band: Band, channel: u16) -> u16 {
    let band = match band {
        Band::Ghz2 => 0x0000,
        Band::Ghz5 => 0xc000,
        Band::Ghz6 => 0x4000,
    };
    (channel & 0xff) | 0x1000 | band
}

fn put16(buffer: &mut [u8], at: usize, value: u16) {
    buffer[at..at + 2].copy_from_slice(&value.to_le_bytes());
}
fn put32(buffer: &mut [u8], at: usize, value: u32) {
    buffer[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
fn get16(buffer: &[u8], at: usize) -> u16 {
    buffer
        .get(at..at + 2)
        .map_or(0, |bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
}
fn get32(buffer: &[u8], at: usize) -> u32 {
    buffer.get(at..at + 4).map_or(0, |bytes| {
        u32::from_le_bytes(bytes.try_into().expect("four bytes"))
    })
}
fn get64(buffer: &[u8], at: usize) -> u64 {
    u64::from(get32(buffer, at)) | u64::from(get32(buffer, at + 4)) << 32
}

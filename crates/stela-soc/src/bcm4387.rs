//! The BCM4387 Wi-Fi function a `--wifi-native` boot presents behind the
//! T8112 root complex's port 0 (`crate::apcie`), so that macOS 27's own
//! `AppleBCMWLANBusInterfacePCIe` and `AppleBCMWLANCore` drive it as on an
//! M2 Mac mini. The model plays the chip and its firmware: it takes the
//! firmware download into its RAM and discards it, then answers the
//! host-to-dongle message rings itself ([`msgbuf`]), its scans, joins and
//! frames handed to the host's own radio by the boot (`take_request`,
//! `scan_result`, `deliver`).
//!
//! Identity and address map, from `com.apple.driver.
//! AppleBCMWLANBusInterfacePCIe` of the 26B123 kernelcache (static tables
//! `kBCOM4387Chip*` at 0xfffffe000736f790..0xfffffe000736fa34, which
//! `AppleBCMWLANChipManagerPCIe4387::initWithChip`, 0xfffffe0008f2fe08,
//! installs) and Linux brcmfmac (`pcie.c`, `chip.c`, `msgbuf.c`):
//! - PCI ID 14e4:4433 (`brcm_hw_ids.h` `BRCM_PCIE_4387_DEVICE_ID`); the
//!   driver's `IOPCIMatch` is `0x400014e4&0xf000ffff`.
//! - The backplane cores (`kBCOM4387ChipCores`, id, base): chipcommon 0 at
//!   0x1800_0000, 3 at 0x1800_1000 (the PCIe core: `getDARSecurityStatusReg`,
//!   0xfffffe0008f13a68, reads its 0xa74), 6 at 0x1801_0000 (GCI:
//!   `checkHardware` 0x...8f30184 writes 4 to its 0x40 and reads it back,
//!   and wants 0x204 bit 14 clear; `prepareHardware` 0x...8f3009c sets bit 0
//!   of 0xe64), 8 at 0x1801_1000 (the GCI's second page, where the user
//!   OTP sits at 0x13c, `kBCOM4387ChipUserOTP` = {0x13c, 0x2e0}, Linux's
//!   GCI offset 0x113c), 9 at 0x1c00_0000.
//! - BAR0 windows (`kBCOM4387ChipBackplaneWindows`): 0x0000 through
//!   configuration register 0x80, 0x1000 (wrappers) through 0x70, 0x4000
//!   through 0x74, 0x5000 (wrappers) through 0x78, and fixed windows at
//!   0x2000 and 0x6000 (core 3), 0x3000 and 0x7000 (core 0) and 0x8000
//!   (core 9). `AppleBCMWLANChipBackplane::mapCore` (0x...8f31c38) writes a
//!   core's base into a window register and reads through it.
//! - Memories (`kBCOM4387ChipMemories`, id, backplane base, bytes): BAR2
//!   offsets are backplane addresses, `AppleBCMWLANChipMemory::initWithMap`
//!   (0xfffffe0008f2c750) mapping each row at BAR2 plus its base. The
//!   firmware's RAM is row 0x20004, 0x1f_9000 bytes at 0x74_0000 (brcmfmac's
//!   4387 `rambase`): `loadImage` (0x...8f50410) writes the image at its
//!   offset 0 and the NVRAM size token to its last word, and
//!   `createFirmwarePCIeIPC` (0x...8f51ac4) reads the shared structure's
//!   address from that word and requires it inside the row ([`RAM_BASE`]).
//!
//! Firmware boot (`AppleBCMWLANBusInterfacePCIe::loadChipImage`,
//! 0xfffffe0008f4f100; brcmfmac `brcmf_chip_cr4_set_active` does the same):
//! the host puts the ARM core's wrapper (`ChipWrapperID` 2, 0x1813_0000) in
//! reset, clocks it halted (I/O control 0x23, reset control 0, I/O control
//! 0x21: `CPUHALT` set), writes the image, the NVRAM and its token, then
//! lets the core run (I/O control 0x3, reset control 0, I/O control 0x1:
//! `CPUHALT` clear) and waits for the boot MSI, then reads RAM's last word
//! until it no longer holds the token (0x...8f4f810..0x...8f4fb18). The
//! model's firmware starts when the core runs after such a halt; nothing it
//! was given runs. Halting the core again stops it: no DMA reaches the rings
//! of a driver that went away, and the next run starts the firmware anew.
pub mod bridge;
pub mod host;
pub mod msgbuf;
pub mod otp;

use crate::apcie::config::{Bar, ConfigSpace};
use crate::apcie::function::{Function, HostMemory};
use alloc::{
    boxed::Box, collections::BTreeMap, collections::VecDeque, format, string::String, vec::Vec,
};
use core::any::Any;
use stela_contracts::Refusal;
use stela_contracts::bus::Width;
use stela_contracts::refuse;
pub use stela_drivers::net::Scanned;
pub use stela_drivers::net::wifi::Band;

pub const VENDOR: u16 = 0x14e4;
pub const DEVICE: u16 = 0x4433;
/// Chip revision 7, which brcmfmac names C2 (`BRCMF_FW_ENTRY(...4387...)`).
pub const CHIP_REVISION: u32 = 7;
/// Chipcommon's ID register: chip 0x4387, revision, 10 cores
/// (`kBCOM4387ChipCores`), AXI backplane (type 1).
pub const CHIP_ID: u32 = 0x4387 | CHIP_REVISION << 16 | 10 << 24 | 1 << 28;
/// BAR0 holds every window `kBCOM4387ChipBackplaneWindows` names (up to
/// 0x9000), BAR2 the RAM.
pub const BAR0_BYTES: u64 = 0x1_0000;
pub const BAR2_BYTES: u64 = 0x100_0000;
/// The firmware's RAM (`kBCOM4387ChipMemories` id 0x20004): its backplane
/// address, which is its BAR2 offset, and its bytes.
pub const RAM_BASE: u32 = 0x74_0000;
pub const RAM_BYTES: u32 = 0x1f_9000;
/// RAM's last word: the NVRAM size token, which the firmware replaces with
/// its shared structure's address.
pub const SHARED_WORD: u32 = RAM_BASE + RAM_BYTES - 4;

const CHIPCOMMON: u32 = 0x1800_0000;
const PCIE_CORE: u32 = 0x1800_1000;
const DAR: u32 = 0x1c00_0000;
/// The backplane's wrapper space (`kBCOM4387ChipWrappers`, 0x1810_0000..).
const WRAPPERS: core::ops::Range<u32> = 0x1810_0000..0x1820_0000;
/// A wrapper's I/O control (`BCMA_IOCTL`) and reset control
/// (`BCMA_RESET_CTL`).
const WRAPPER_IO_CONTROL: u32 = 0x408;
const WRAPPER_RESET_CONTROL: u32 = 0x800;
/// I/O control's ARM halt (`ARMCR4_BCMA_IOCTL_CPUHALT`); only an ARM core's
/// wrapper has it.
const IO_CONTROL_CPU_HALT: u32 = 1 << 5;
/// The PCI Express capability, after the vendor block.
const EXPRESS: u16 = 0xac;
/// Configuration registers selecting BAR0 windows.
const WINDOW_0: u16 = 0x80;
const WRAPPER_WINDOW_0: u16 = 0x70;
const WINDOW_1: u16 = 0x74;
const WRAPPER_WINDOW_1: u16 = 0x78;

/// PCIe core mailbox registers, at the PCIe2 offsets brcmfmac uses for core
/// revisions below 64 and from 64 (`BRCMF_PCIE_PCIE2REG_MAILBOXINT` 0x48,
/// `_64_PCIE2REG_MAILBOXINT` 0xc30, masks 0x4c and 0xc34, host-to-dongle
/// mailboxes 0x140/0x144 and 0xa20/0xa24). The model keeps one state for both.
const MAILBOX_STATUS: [u32; 2] = [0x48, 0xc30];
const MAILBOX_MASK: [u32; 2] = [0x4c, 0xc34];
const H2D_MAILBOX_0: [u32; 2] = [0x140, 0xa20];
const H2D_MAILBOX_1: [u32; 2] = [0x144, 0xa24];
/// The doorbell bits a dongle-to-host message sets: D2H0 doorbells 0 and 1
/// for both core generations (`BRCMF_PCIE_MB_INT_D2H0_DB0`/`DB1` and the
/// `_64_` ones).
const D2H_DOORBELLS: u32 = 0x3 | 0x3_0000;
/// The least time between two of the chip's interrupts while it has work:
/// 1 ms, up to 1000 a second.
const INTERRUPT_HOLDOFF: u64 = crate::counter::FREQUENCY_HZ / 1000;

/// What the chip asks of the host's radio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Scan, answering with [`Bcm4387::scan_result`] and [`Bcm4387::scan_done`].
    Scan { sync_id: u16 },
    /// End the scans not yet answered ([`Bcm4387::scan_aborted`]).
    AbortScans,
    /// Join `ssid` (and `bssid` when nonzero) with the key the guest gave.
    Join {
        ssid: Vec<u8>,
        bssid: [u8; 6],
        credential: host::Credential,
    },
    /// Leave the network.
    Disconnect,
}

/// One network a host scan found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bss {
    pub bssid: [u8; 6],
    pub ssid: Vec<u8>,
    pub band: Band,
    pub channel: u16,
    pub rssi: i16,
    pub capability: u16,
    pub beacon_period: u16,
    /// The information elements after the fixed beacon fields.
    pub ies: Vec<u8>,
}

impl From<&Scanned> for Bss {
    /// A BSS the host station's scan heard, as the chip reports it.
    fn from(heard: &Scanned) -> Self {
        Self {
            bssid: heard.bssid.0,
            ssid: heard.ssid.clone(),
            band: heard.band,
            channel: heard.channel,
            rssi: i16::from(heard.signal_dbm),
            capability: heard.capabilities,
            beacon_period: heard.beacon_interval,
            ies: heard.elements.clone(),
        }
    }
}

/// The BCM4387 function.
pub struct Bcm4387 {
    config: Box<ConfigSpace>,
    backplane: BTreeMap<u32, u32>,
    ram: BTreeMap<u32, Box<[u8; 4096]>>,
    ram_written: u64,
    /// The ARM core's wrapper, once the host halted it through `CPUHALT`.
    arm: Option<u32>,
    /// The host halted the ARM core since the firmware last started.
    halted: bool,
    mailbox_status: u32,
    mailbox_mask: u32,
    /// An interrupt message waits to be sent ([`Self::raise`]).
    message: bool,
    doorbell: bool,
    /// The machine's counter at the last transfer ([`Function::note_time`]).
    now: u64,
    /// No completions are posted, and so no interrupt raised, before this
    /// counter: [`INTERRUPT_HOLDOFF`] after the last one. A model no
    /// transfer gave a time (`now` 0, as in tests stepped by hand) is not
    /// held.
    quiet_until: u64,
    dongle: Option<msgbuf::Dongle>,
    mac: [u8; 6],
    /// The host station's address, once the boot's network gave it.
    host_mac: Option<[u8; 6]>,
    /// What the guest asked of the host station and waits for.
    guest: host::Guest,
    /// Whether macOS's driver has read or written the BARs since the last
    /// reset, brought the interface up, and how many resets it made since
    /// the interface last stayed up ([`host::STEADY_MS`]).
    touched: bool,
    /// Reads narrower than a word since the last traced access.
    narrow: u32,
    up_seen: bool,
    resets: u32,
    watch: host::Watch,
    /// Why the chip fell back to the USB Ethernet bridge, once it has
    /// ([`Self::fail`]).
    failed: Option<String>,
    /// Whether the guest's network is the chip's ([`Self::carrying`]), and
    /// since when the guest has been off the network it joined.
    carries: bool,
    left_ms: Option<u64>,
    /// The refusal the firmware's last look at its rings ended with, and
    /// when the service first saw it.
    refused: Option<(String, Option<u64>)>,
    /// When the activity line was last taken.
    activity_ms: u64,
    trace: VecDeque<String>,
    traced: u32,
}

/// Trace lines kept for the boot log.
const TRACE_LINES: usize = 2048;
/// Register accesses traced in full before only changes are.
const TRACE_ACCESSES: u32 = 2000;

impl Bcm4387 {
    pub fn new(mac: [u8; 6]) -> Self {
        Self {
            config: Self::power_on(),
            backplane: initial_backplane(),
            ram: BTreeMap::new(),
            ram_written: 0,
            arm: None,
            halted: false,
            mailbox_status: 0,
            mailbox_mask: 0,
            message: false,
            now: 0,
            quiet_until: 0,
            doorbell: false,
            dongle: None,
            mac,
            host_mac: None,
            guest: host::Guest::default(),
            touched: false,
            narrow: 0,
            up_seen: false,
            resets: 0,
            watch: host::Watch::default(),
            failed: None,
            carries: false,
            left_ms: None,
            refused: None,
            activity_ms: 0,
            trace: VecDeque::new(),
            traced: 0,
        }
    }

    fn power_on() -> Box<ConfigSpace> {
        let mut config = ConfigSpace::new(VENDOR, DEVICE, CHIP_REVISION as u8, 0x02_8000, false);
        config.bar(
            0,
            Bar {
                size: BAR0_BYTES,
                wide: true,
                prefetchable: false,
            },
        );
        config.bar(
            2,
            Bar {
                size: BAR2_BYTES,
                wide: true,
                prefetchable: false,
            },
        );
        config.set16(0x2c, VENDOR);
        config.set16(0x2e, DEVICE);
        // The capabilities where the chip has them (brcmfmac's
        // `BRCMF_PCIE_CFGREG_PM_CSR` 0x4c, `_MSI_CAP` 0x58 and
        // `_LINK_STATUS_CTRL` 0xbc; Apple's `kBCOMPCIeConfigSpaceRegPCIECap`
        // 0xac), clear of the backplane window registers from 0x70 on.
        config.power_management(None, 0x48);
        config.msi(Some(0x48), 0x58);
        config.express(Some(0x58), EXPRESS, 0, 2, 0);
        // The chip resets its function on its own (FLR): macOS's recovery
        // after a Wi-Fi driver crash asks for one (`AppleOLYHAL::
        // resetChipWithFLR`, 0xfffffe0009b5c9f4, which panics when the reset
        // fails), and IOPCIFamily refuses it to a function that does not
        // advertise it ("Function %u:%u:%u does not support FLR").
        config.function_level_reset_capable();
        config.set16(EXPRESS + 0x12, 2 | 1 << 4);
        // The vendor block: the backplane windows, the interrupt registers
        // and the indirect backplane access.
        config.writable_range(0x68, EXPRESS);
        config
    }

    /// The boot-log lines since the last call.
    pub fn take_trace(&mut self) -> Vec<String> {
        self.trace.drain(..).collect()
    }

    fn note(&mut self, line: String) {
        if self.trace.len() < TRACE_LINES {
            self.trace.push_back(line);
        }
    }

    /// macOS's driver cannot use the chip: the guest's network goes back to
    /// the USB Ethernet bridge, the guest's Wi-Fi is no longer joined, and
    /// the chip refuses its joins from now on. The first reason is kept and
    /// logged, whatever the trace holds.
    pub fn fail(&mut self, reason: String) {
        if self.failed.is_some() {
            return;
        }
        if self.trace.len() >= TRACE_LINES {
            self.trace.pop_front();
        }
        self.trace.push_back(format!(
            "WIFI NATIVE fallback: {reason}; macOS's network goes back to the USB Ethernet \
             bridge\n"
        ));
        if self.linked() {
            self.disconnected(0);
        }
        self.failed = Some(reason);
    }

    /// Whether the guest may join through the chip: no fallback.
    pub fn active(&self) -> bool {
        self.failed.is_none()
    }

    /// Whether the guest's network is the chip's, its USB Ethernet cable
    /// unplugged: from the guest's join on, and for [`host::RETURN_MS`]
    /// after it left, or until a join it asked for ended. The two are never
    /// both up: they are one host station with one address, and macOS would
    /// have two ways to one network.
    pub fn carrying(&self) -> bool {
        self.carries && self.active()
    }

    /// Choose who has the guest's network after a service turn.
    fn choose_carrier(&mut self, now_ms: u64) {
        let before = self.carries;
        if self.failed.is_some() {
            self.carries = false;
        } else if self.linked() {
            self.carries = true;
            self.left_ms = None;
        } else if self.carries {
            let left = *self.left_ms.get_or_insert(now_ms);
            self.carries = self.guest.joining() || now_ms < left.saturating_add(host::RETURN_MS);
        }
        if self.carries != before {
            self.note(String::from(if self.carries {
                "WIFI NATIVE macOS's network is its Wi-Fi: its USB Ethernet cable is unplugged\n"
            } else {
                "WIFI NATIVE macOS's network is its USB Ethernet: the cable is plugged in until \
                 it joins by Wi-Fi\n"
            }));
        }
    }

    /// Why the chip fell back, once it has.
    pub fn fallback(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    /// The next thing the chip asks of the host's radio.
    pub fn take_request(&mut self) -> Option<Request> {
        self.dongle.as_mut()?.requests.pop_front()
    }

    /// A network the host's scan found, for scan `sync_id`.
    pub fn scan_result(&mut self, sync_id: u16, bss: &Bss) {
        if let Some(dongle) = &mut self.dongle {
            dongle.scan_result(sync_id, bss);
        }
    }

    /// The host's scan ended.
    pub fn scan_done(&mut self, sync_id: u16) {
        if let Some(dongle) = &mut self.dongle {
            dongle.scan_done(sync_id);
        }
    }

    /// The guest aborted scan `sync_id`.
    pub fn scan_aborted(&mut self, sync_id: u16) {
        if let Some(dongle) = &mut self.dongle {
            dongle.scan_aborted(sync_id);
        }
    }

    /// The host's radio joined `bss` (`Some`) or failed to (`None`).
    pub fn joined(&mut self, bss: Option<&Bss>) {
        if let Some(dongle) = &mut self.dongle {
            dongle.joined(bss);
        }
    }

    /// The join the guest asked for failed ([`msgbuf::Dongle::join_failed`]).
    pub fn join_failed(&mut self, failure: msgbuf::JoinFailure) {
        if let Some(dongle) = &mut self.dongle {
            dongle.join_failed(failure);
        }
    }

    /// The host's radio moved to `bss`, of the network joined.
    pub fn roamed(&mut self, bss: &Bss) {
        if let Some(dongle) = &mut self.dongle {
            dongle.roamed(bss);
        }
    }

    /// The joined BSS's signal, in dBm.
    pub fn set_signal(&mut self, rssi: i16) {
        if let Some(dongle) = &mut self.dongle {
            dongle.set_signal(rssi);
        }
    }

    /// The host's radio lost the network.
    pub fn disconnected(&mut self, reason: u32) {
        if let Some(dongle) = &mut self.dongle {
            dongle.disconnected(reason);
        }
    }

    /// An 802.3 frame from the network for the guest, addressed to the host
    /// station ([`bridge::incoming`]); false when the guest is not joined or
    /// its backlog is full.
    pub fn deliver(&mut self, frame: &[u8]) -> bool {
        let host = self.host_mac;
        self.dongle.as_mut().is_some_and(|dongle| {
            let mut frame = frame.to_vec();
            if let Some(host) = host {
                bridge::incoming(&mut frame, dongle.mac(), host);
            }
            dongle.deliver(&frame)
        })
    }

    /// Whether a frame from the network has room ([`Self::deliver`]).
    pub fn has_room(&self) -> bool {
        self.dongle.as_ref().is_some_and(msgbuf::Dongle::has_room)
    }

    /// Whether [`Self::take_frame`] has a frame.
    pub fn has_frame(&self) -> bool {
        self.dongle
            .as_ref()
            .is_some_and(|dongle| !dongle.transmitted.is_empty())
    }

    /// The next 802.3 frame the guest sent, from the host station
    /// ([`bridge::outgoing`]).
    pub fn take_frame(&mut self) -> Option<Vec<u8>> {
        let host = self.host_mac;
        let dongle = self.dongle.as_mut()?;
        let mut frame = dongle.transmitted.pop_front()?;
        if let Some(host) = host {
            bridge::outgoing(&mut frame, dongle.mac(), host);
        }
        Some(frame)
    }

    /// Answer what the guest asked of the radio from the host station as
    /// `view` shows it ([`host`]), and say what the station is to do for
    /// it. Before the firmware starts, the chip takes the station's address
    /// as its own.
    pub fn serve(&mut self, view: &host::HostView<'_>) -> Vec<host::HostCommand> {
        let commands = self.serve_turn(view);
        self.choose_carrier(view.now_ms);
        commands
    }

    fn serve_turn(&mut self, view: &host::HostView<'_>) -> Vec<host::HostCommand> {
        if let Some((refusal, since)) = &mut self.refused {
            let since = *since.get_or_insert(view.now_ms);
            if view.now_ms >= since.saturating_add(host::REFUSED_MS) {
                let reason =
                    format!("the chip model refused what macOS's Wi-Fi driver asked: {refusal}");
                self.refused = None;
                self.fail(reason);
            } else {
                self.doorbell = true;
            }
        }
        if view.now_ms >= self.activity_ms.saturating_add(host::ACTIVITY_MS) {
            self.activity_ms = view.now_ms;
            if let Some(line) = self.dongle.as_mut().and_then(msgbuf::Dongle::take_activity) {
                self.note(line);
            }
        }
        self.up_seen |= self.dongle.as_ref().is_some_and(|dongle| dongle.up);
        if self.failed.is_none() {
            let progress = host::Progress {
                touched: self.touched,
                booted: self.dongle.is_some(),
                up: self.up_seen,
                stalled: self.dongle.as_mut().is_some_and(msgbuf::Dongle::stalled),
                resets: self.resets,
                crashes: view.driver_crashes,
            };
            if let Some(reason) = self.watch.check(view.now_ms, view.guest_alive, progress) {
                self.fail(reason);
            }
            if self.watch.steady() {
                self.resets = 0;
            }
        }
        if self.dongle.is_none() {
            self.mac = view.station;
            return Vec::new();
        }
        self.host_mac = Some(view.station);
        let mut guest = core::mem::take(&mut self.guest);
        let commands = guest.serve(self, view);
        self.guest = guest;
        commands
    }

    /// Whether the guest's interface is up and joined.
    pub fn linked(&self) -> bool {
        self.dongle.as_ref().is_some_and(|dongle| dongle.linked)
    }

    // RAM.

    fn ram_read(&self, address: u32, buffer: &mut [u8]) {
        for (index, byte) in buffer.iter_mut().enumerate() {
            let at = address.wrapping_add(index as u32);
            *byte = self
                .ram
                .get(&(at >> 12))
                .map_or(0, |page| page[(at & 0xfff) as usize]);
        }
    }

    fn ram_write(&mut self, address: u32, data: &[u8]) {
        for (index, &byte) in data.iter().enumerate() {
            let at = address.wrapping_add(index as u32);
            let page = self
                .ram
                .entry(at >> 12)
                .or_insert_with(|| Box::new([0; 4096]));
            page[(at & 0xfff) as usize] = byte;
        }
        self.ram_written += data.len() as u64;
    }

    fn ram32(&self, address: u32) -> u32 {
        let mut word = [0; 4];
        self.ram_read(address, &mut word);
        u32::from_le_bytes(word)
    }

    /// The firmware's start, when the host lets the ARM core run after
    /// halting it: the shared structure goes into RAM the host left free,
    /// its address replaces the NVRAM token in RAM's last word, and a
    /// doorbell rings.
    fn boot(&mut self) {
        if self.dongle.is_some() {
            return;
        }
        let nvram = self.ram32(SHARED_WORD);
        let mut dongle = msgbuf::Dongle::new(self.mac);
        dongle.refuse_setup = self.failed.is_some();
        let mut image = Vec::new();
        let shared = dongle.publish(self.free_ram(msgbuf::SHARED_BYTES), &mut image);
        for (address, bytes) in image {
            self.ram_write(address, &bytes);
        }
        self.ram_write(SHARED_WORD, &shared.to_le_bytes());
        self.dongle = Some(dongle);
        self.raise();
        // The boot ROM's message, which the mask does not hold back:
        // `loadChipImage` waits 1 s for it before it looks at the RAM
        // (0x1001933c4, `isBootMSISupported`).
        self.message = true;
        let (module, vendor, version) = otp::MODULE;
        self.note(format!(
            "WLAN chip booted: {} RAM bytes written, NVRAM token {nvram:#010x}, shared at \
             {shared:#x}, OTP module {module} vendor {vendor} version {version}\n",
            self.ram_written
        ));
    }

    /// Where the firmware's structures of `bytes` go: the first page-aligned
    /// run of RAM above the image that the host left zero (its free space,
    /// which `loadImage` clears), or RAM's start when there is none. The
    /// image never runs, so writing over it changes nothing the host reads.
    fn free_ram(&self, bytes: u32) -> u32 {
        let pages = bytes.div_ceil(0x1000);
        let zero = |page: u32| {
            self.ram
                .get(&page)
                .is_none_or(|data| data.iter().all(|&b| b == 0))
        };
        let last = SHARED_WORD >> 12;
        let mut page = RAM_BASE >> 12;
        while page < last && !zero(page) {
            page += 1;
        }
        let (mut start, mut run) = (page, 0);
        while page < last {
            if zero(page) {
                run += 1;
                if run == pages {
                    return start << 12;
                }
            } else {
                (start, run) = (page + 1, 0);
            }
            page += 1;
        }
        RAM_BASE
    }

    /// Whether the core behind `wrapper` runs: out of reset and, for an ARM
    /// core, not halted.
    fn core_runs(&self, wrapper: u32) -> bool {
        let held = |offset: u32| {
            self.backplane
                .get(&(wrapper + offset))
                .copied()
                .unwrap_or(0)
        };
        held(WRAPPER_RESET_CONTROL) & 1 == 0 && held(WRAPPER_IO_CONTROL) & IO_CONTROL_CPU_HALT == 0
    }

    /// A write of `value` to wrapper register `address`: halting the ARM
    /// core stops the firmware, letting it run after a halt starts it.
    fn wrapper_write(&mut self, address: u32, value: u32) {
        let wrapper = address & !0xfff;
        let offset = address & 0xfff;
        let before = self.core_runs(wrapper);
        self.backplane.insert(address, value);
        if offset == WRAPPER_IO_CONTROL && value & IO_CONTROL_CPU_HALT != 0 {
            self.arm = Some(wrapper);
        }
        if self.arm != Some(wrapper) {
            return;
        }
        let after = self.core_runs(wrapper);
        if !after {
            self.halted = true;
            if before && self.dongle.take().is_some() {
                self.doorbell = false;
                self.note(format!(
                    "WLAN chip firmware stopped: the host halted the ARM core at {wrapper:#x}\n"
                ));
            }
        } else if !before && core::mem::take(&mut self.halted) {
            self.note(format!(
                "WLAN chip ARM core at {wrapper:#x} runs after {} RAM bytes written\n",
                self.ram_written
            ));
            self.boot();
        }
    }

    /// The firmware rings the host: each ring is a message of its own
    /// while the mask lets one of its doorbells through, whatever the
    /// status already holds. macOS's `InterruptOccurredHelper` (DriverKit
    /// driver, 0x1001b0ee0) neither reads nor clears the status.
    fn raise(&mut self) {
        self.mailbox_status |= D2H_DOORBELLS;
        self.message |= self.mailbox_mask & D2H_DOORBELLS != 0;
    }

    // Backplane.

    fn window(&self, offset: u64) -> Option<u32> {
        let selected = |register: u16| self.config.read32(register);
        let base = match offset >> 12 {
            0 => selected(WINDOW_0),
            1 => selected(WRAPPER_WINDOW_0),
            2 | 6 => PCIE_CORE,
            3 | 7 => CHIPCOMMON,
            4 => selected(WINDOW_1),
            5 => selected(WRAPPER_WINDOW_1),
            8 => DAR,
            _ => return None,
        };
        Some(base.wrapping_add((offset & 0xfff) as u32))
    }

    fn backplane_read(&mut self, address: u32) -> u32 {
        if let Some(index) = otp::offset(address) {
            return otp::word(index);
        }
        let core = address & !0xfff;
        let offset = address & 0xfff;
        if core == PCIE_CORE || core == DAR {
            if MAILBOX_STATUS.contains(&offset) {
                return self.mailbox_status;
            }
            if MAILBOX_MASK.contains(&offset) {
                return self.mailbox_mask;
            }
        }
        if Self::in_ram(address) {
            return self.ram32(address);
        }
        self.backplane.get(&address).copied().unwrap_or(0)
    }

    /// Whether the backplane word at `address` is the firmware's RAM.
    fn in_ram(address: u32) -> bool {
        (RAM_BASE..RAM_BASE + RAM_BYTES).contains(&address)
    }

    fn backplane_write(&mut self, address: u32, value: u32) {
        let core = address & !0xfff;
        let offset = address & 0xfff;
        if core == PCIE_CORE || core == DAR {
            if MAILBOX_STATUS.contains(&offset) {
                self.mailbox_status &= !value;
                return;
            }
            if MAILBOX_MASK.contains(&offset) {
                self.mailbox_mask = value;
                return;
            }
            if H2D_MAILBOX_0.contains(&offset) || H2D_MAILBOX_1.contains(&offset) {
                self.doorbell = true;
                if H2D_MAILBOX_1.contains(&offset)
                    && let Some(dongle) = &mut self.dongle
                {
                    dongle.host_mailbox = true;
                }
            }
        }
        if WRAPPERS.contains(&address)
            && (offset == WRAPPER_RESET_CONTROL || offset == WRAPPER_IO_CONTROL)
        {
            return self.wrapper_write(address, value);
        }
        if Self::in_ram(address) {
            return self.ram_write(address, &value.to_le_bytes());
        }
        self.backplane.insert(address, value);
    }

    fn trace_access(
        &mut self,
        write: bool,
        bar: usize,
        offset: u64,
        address: Option<u32>,
        value: u64,
    ) {
        self.touched = true;
        match core::mem::take(&mut self.narrow) {
            0 => {}
            reads => self.note(format!("WLAN bar0 {reads} narrow reads so far in a row\n")),
        }
        // While the firmware runs, the host's doorbells and the register
        // dumps of its fault reports would bury the commands' lines.
        let doorbell = address.is_some_and(|address| {
            H2D_MAILBOX_0.contains(&(address & 0xfff)) || H2D_MAILBOX_1.contains(&(address & 0xfff))
        });
        if self.traced >= TRACE_ACCESSES || self.dongle.is_some() && (!write || doorbell) {
            return;
        }
        self.traced += 1;
        let target = address.map_or(String::new(), |address| format!(" bp={address:#010x}"));
        self.note(format!(
            "WLAN bar{bar} {} {offset:#07x}{target} {value:#010x}\n",
            if write { "w" } else { "r" }
        ));
    }
}

/// The backplane's state at power-on: chipcommon's ID.
fn initial_backplane() -> BTreeMap<u32, u32> {
    let mut backplane = BTreeMap::new();
    backplane.insert(CHIPCOMMON, CHIP_ID);
    backplane
}

impl Function for Bcm4387 {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }

    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn bar_read(&mut self, bar: usize, offset: u64, width: Width) -> Result<u64, Refusal> {
        match bar {
            0 => {
                if width == Width::Double {
                    return Err(refuse!(
                        "BCM4387 BAR0 {width} read at {offset:#x}",
                        ?width,
                        offset
                    ));
                }
                // `readOTP` copies the OTP 16 bits at a time
                // (`AppleBCMWLANChipBackplane::copyRegisters16`,
                // 0xfffffe0008f32550): part of the word there. Its 880 reads
                // would fill the log, so only where a run of them starts
                // and how long it was are traced.
                if width != Width::Word {
                    self.touched = true;
                    let address = self.window(offset & !3);
                    if self.narrow == 0 {
                        self.note(format!(
                            "WLAN bar0 {width:?} reads from {offset:#07x} bp={:#010x}\n",
                            address.unwrap_or(u32::MAX)
                        ));
                    }
                    self.narrow += 1;
                    let word = address.map_or(u32::MAX, |address| self.backplane_read(address));
                    return Ok(u64::from(word >> (8 * (offset & 3))) & width.mask());
                }
                let address = self.window(offset);
                let value = address.map_or(u32::MAX, |address| self.backplane_read(address));
                self.trace_access(false, bar, offset, address, u64::from(value));
                Ok(u64::from(value))
            }
            2 => {
                self.touched = true;
                let mut bytes = [0; 8];
                let length = width.bytes() as usize;
                self.ram_read(offset as u32, &mut bytes[..length]);
                Ok(u64::from_le_bytes(bytes))
            }
            _ => Err(refuse!("BCM4387 has no BAR{bar}", bar)),
        }
    }

    fn bar_write(
        &mut self,
        bar: usize,
        offset: u64,
        width: Width,
        value: u64,
    ) -> Result<(), Refusal> {
        match bar {
            0 => {
                if width != Width::Word {
                    return Err(refuse!(
                        "BCM4387 BAR0 {width} write at {offset:#x}",
                        ?width,
                        offset
                    ));
                }
                let address = self.window(offset);
                if let Some(address) = address {
                    self.backplane_write(address, value as u32);
                }
                self.trace_access(true, bar, offset, address, value);
                Ok(())
            }
            2 => {
                self.touched = true;
                let length = width.bytes() as usize;
                // Only a doorbell has the firmware look at its rings: until
                // it rings the host may have written half of an address.
                self.ram_write(offset as u32, &value.to_le_bytes()[..length]);
                Ok(())
            }
            _ => Err(refuse!("BCM4387 has no BAR{bar}", bar)),
        }
    }

    fn take_message(&mut self) -> bool {
        core::mem::take(&mut self.message)
    }

    /// The chip starts over; what decides its fallback carries across,
    /// with the reset counted and the bring-up's deadline started again at
    /// the driver's next touch.
    fn reset(&mut self) {
        let mac = self.mac;
        let trace = core::mem::take(&mut self.trace);
        let mut watch = core::mem::take(&mut self.watch);
        let (resets, failed) = (self.resets + 1, self.failed.take());
        let (carries, left_ms) = (self.carries, self.left_ms);
        *self = Self::new(mac);
        watch.rearm();
        self.watch = watch;
        self.resets = resets;
        self.failed = failed;
        (self.carries, self.left_ms) = (carries, left_ms);
        self.trace = trace;
        self.note(format!(
            "WLAN chip reset ({resets} since its interface last stayed up)\n"
        ));
    }

    fn note_time(&mut self, now: u64) {
        self.now = now;
    }

    /// Interrupt moderation, as a real chip's firmware does under load:
    /// within [`INTERRUPT_HOLDOFF`] of the last interrupt, the work waits,
    /// so the completions of that time go out under one message. macOS's
    /// handler (`AppleBCMWLANBusInterfacePCIe::InterruptOccurred_Impl`)
    /// reads every ring each time, and each run of it is costly translated.
    fn pending(&self) -> bool {
        self.dongle
            .as_ref()
            .is_some_and(|dongle| self.doorbell || dongle.has_work())
            && (self.now == 0 || self.now >= self.quiet_until)
    }

    fn service(&mut self, memory: &mut dyn HostMemory) -> Result<(), Refusal> {
        self.doorbell = false;
        let Some(mut dongle) = self.dongle.take() else {
            return Ok(());
        };
        let mut ram = RamView { chip: self };
        let result = dongle.service(&mut ram, memory);
        let raised = core::mem::take(&mut dongle.raise);
        let lines: Vec<String> = core::mem::take(&mut dongle.log);
        let unanswered = dongle.unanswered.take();
        self.dongle = Some(dongle);
        if raised {
            self.raise();
            self.quiet_until = self.now.saturating_add(INTERRUPT_HOLDOFF);
            if let Some(dongle) = self.dongle.as_mut() {
                dongle.interrupts = dongle.interrupts.wrapping_add(1);
            }
        }
        for line in lines {
            self.note(line);
        }
        // A refusal (a DMA address with no mapping) is tried again, at the
        // next doorbell and each service turn, and ends the guest's native
        // Wi-Fi once it has lasted ([`host::REFUSED_MS`]). A message the
        // model cannot answer ends it at once; the machine runs on.
        match result {
            Ok(()) => self.refused = None,
            Err(refusal) => {
                let refusal = format!("{refusal}");
                if self.refused.is_none() {
                    self.note(format!("WLAN refused for now: {refusal}\n"));
                    self.refused = Some((refusal, None));
                }
            }
        }
        if let Some(message) = unanswered {
            self.fail(format!(
                "macOS's Wi-Fi driver sent {message}, which the chip model cannot answer"
            ));
        }
        Ok(())
    }

    fn describe(&self) -> &'static str {
        "BCM4387 14e4:4433 (modeled chip and firmware)"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// The chip's RAM, as the dongle reads and writes its shared structures.
pub struct RamView<'a> {
    chip: &'a mut Bcm4387,
}

impl RamView<'_> {
    pub fn read(&self, address: u32, buffer: &mut [u8]) {
        self.chip.ram_read(address, buffer)
    }
    pub fn write(&mut self, address: u32, data: &[u8]) {
        self.chip.ram_write(address, data)
    }
    pub fn read32(&self, address: u32) -> u32 {
        self.chip.ram32(address)
    }
    pub fn read64(&self, address: u32) -> u64 {
        u64::from(self.read32(address)) | u64::from(self.read32(address + 4)) << 32
    }
    pub fn write32(&mut self, address: u32, value: u32) {
        self.write(address, &value.to_le_bytes())
    }
}

#[cfg(test)]
mod tests;

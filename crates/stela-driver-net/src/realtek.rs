// SPDX-License-Identifier: GPL-2.0-only AND GPL-2.0-or-later
// Generic PHY link sampling from Linux phy_device.c (GPL-2.0-or-later):
// Copyright (c) 2004 Freescale Semiconductor, Inc.
// Author: Andy Fleming
// Copyright (c) 2002 ShuChen <shuchen@realtek.com.tw>
// Copyright (c) 2003-2007 Francois Romieu <romieu@fr.zoreil.com>
// Copyright (c) a lot of people too. Please respect their work.
// Copyright (c) 2026 Stela contributors
//! Realtek copper Ethernet, one queue without VLAN/checksum/TSO offloads.
//!
//! Native Rust adaptation of Linux r8169 at
//! `a804c5742bff224d4cb4d25dd383554d598be32b`, including its ordered MAC
//! revision table, analogue PHY sequences and firmware-script instruction set.
//! See NOTICE and `LICENSES/GPL-2.0-only.txt`.
//!
//! This slice implements MAC versions 02..06 (8169S/SB/SC, 8110S/SB/SC),
//! 17..26 (8168B/C/CP/D, 8111B/C/CP/D), 28/31 (8168DP/8111DP), 32..36 (8168E/E-VL/F,
//! 8111E/E-VL/F), 38 (RTL8411), 40/42 (8168G/8111G), 44 (RTL8411B) and
//! 46 (8168H/8111H and 8168M), 51 (8168EP/8111EP) and 52 (8168FP/8117).
//! PHY IDs `001c:c800` (internal FE/GE) and `001c:c912` (RTL8211B) are accepted only
//! with copper-gigabit capabilities. Versions 25/26 require their exact
//! `rtl_nic/rtl8168d-1.fw`/`rtl_nic/rtl8168d-2.fw` resource and matching PHY
//! firmware-readiness sentinel; 34 requires `rtl_nic/rtl8168e-3.fw`.
//! Versions 32/33/35/36/38/40/42/44/46 require exact revision firmware and the
//! internal FE/GE PHY; external PHY initialization is outside these new paths.
//! E1/E2 return an observable warning: optional EEE cleanup is not performed
//! and EEE advertisement state is unverified. External `.fw` image bytes are
//! never embedded or copied.
//!
//! MAC40/42/44 use checked PHY/MAC OCP, explicit shared FIFO ownership, and
//! their exact PHY/start paths; MAC44 keeps the donor's licensed RX fix.
//! MAC46 adds real ADC-bias calibration and saw-count timer programming;
//! EEE advertisement and MAC TX-LPI are cleared, including on link-up.
//! MAC51/52 use the exact EP/FP OOB ERI namespace and bounded CMAC ownership.
//! MAC52 XID54a requires MAC-only `rtl_nic/rtl8168fp-3.fw` after MAC tuning;
//! XID54b and MAC51 require none. Their PHY/EPHY/start paths stay distinct.
//! MAC61/63/64/65/66/70 (RTL8125/8126) require a checked BAR through 0x604a, their exact
//! revision firmware, a validated internal NBASE PHY and real 2.5G
//! capability. Their distinct FIFO/IRQ/doorbell/RX/EPHY and legacy descriptor
//! setup precede DMA. Carrier uses polled PHY BMCR/BMSR with a 10 ms
//! cache; EEE is disabled; advertising is capped to PHY and MAC capability.
//! MAC28/31 use the DP MDIO gate and bounded initial DASH driver-start
//! notification/acknowledgement. Their integrated RTL8211B identity erratum
//! is an observable classification correction; MDIO returns values.
//! Failed DP command ports require reset/reinitialization, without retries.
//! RTL9151AS keeps the raw extended XID, verifies the larger 0x60b4 aperture,
//! and binds firmware to the full primary/extended identity; unlisted values fail.
//! Versions 18 and later with a completion signal in the handoff send it
//! from one MSI-X or MSI vector when a frame arrives or the link changes,
//! as rtl_alloc_irq allows; earlier versions are polled.
//! RTL8139, 100Mbps-only chips, ancient unsupported version 01, external PHY
//! variants, SFP/TBI, DASH stop/release and power lifecycle, suspend/resume,
//! and jumbo frames are
//! outside this slice. This is not a whole-family hardware validation.
//!
//! Drop stops the chip and resets its MAC, as rtl8169_down does; DASH
//! firmware is not told the driver stopped (its EP/FP stop waits seconds).
//! DMA buffers live until reboot when that reset is not observed, and on
//! startup/transmit errors. OWN is the sole ownership transfer; timed-out
//! transmit slots are never overwritten.

use super::{Link, LinkError, MAX_FRAME, MIN_FRAME, Mac, check_frame};
use crate::{
    Handoff,
    block::BlockError,
    bus::{
        dma::DmaAllocator,
        irq::MsiMessage,
        mmio::Mmio,
        pci::{self, ConfigSpace, Function},
        virtio::retarget_msix,
    },
    firmware as resources, registers as map_registers,
};
use alloc::{format, string::String, vec::Vec};
use core::{
    fmt,
    mem::ManuallyDrop,
    sync::atomic::{AtomicBool, Ordering, fence},
};
mod firmware;
mod hardware;
mod phy;
mod registers;
mod revision;
mod ring;
mod start;
use firmware::Script;
use hardware::Hardware;
use registers::*;
pub use revision::{PCI_DEVICES, Revision};
use ring::Ring;
const NBASE_LINK_POLL_US: u64 = 10_000;
/// The events that send the completion signal: rtl8169's RTL_EVENT_NAPI_RX
/// and its link change.
const SIGNALLED_EVENTS: u16 = RX_OK | RX_ERROR | LINK_CHANGE;

/// The size of an MSI-X table entry (PCI 3.0 section 6.8.2).
const MSIX_ENTRY_BYTES: u64 = 16;

/// Whether an adapter started from now on keeps its MSI-X table entry for
/// [`Link::retarget`] ([`allow_retarget`]).
static RETARGET: AtomicBool = AtomicBool::new(false);

/// Let the adapters started after this move their receive signal to another
/// processor. Off unless the boot asks for it (`--network-retarget`): Linux
/// rewrites the entry of a running chip the same way when an interrupt's
/// affinity changes, but this driver's rewrite has not run on a real one.
pub fn allow_retarget() {
    RETARGET.store(true, Ordering::Relaxed);
}

/// The MSI-X table entry [`Function::enable_message`] programmed, which it
/// chooses over MSI wherever `interrupts` has it; none for a function that
/// signals by MSI, whose message lives in configuration space.
fn msix_entry(
    handoff: &Handoff,
    bars: &[Option<pci::Bar>],
    interrupts: pci::Interrupts,
) -> Option<Mmio> {
    let msix = interrupts.msix?;
    let bar = bars.get(usize::from(msix.table_bar)).copied().flatten();
    map_registers(handoff, bar, u64::from(msix.table_offset), MSIX_ENTRY_BYTES).ok()
}

/// The entry a start keeps for [`Link::retarget`]: [`msix_entry`]'s where the
/// function `signalled` and the boot `allowed` the move. Otherwise none, and
/// `interrupts` is not asked, so a start without the option reads nothing
/// more of the chip than it did.
fn movable_entry(
    signalled: bool,
    allowed: bool,
    handoff: &Handoff,
    bars: &[Option<pci::Bar>],
    interrupts: impl FnOnce() -> Option<pci::Interrupts>,
) -> Option<Mmio> {
    if !(signalled && allowed) {
        return None;
    }
    msix_entry(handoff, bars, interrupts()?)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Device(BlockError),
    Firmware(resources::Error),
    Script(&'static str),
    UnknownMac(u32),
    UnknownExtendedMac { primary: u16, extended: u32 },
    UnsupportedRevision(Revision),
    UnsupportedPhy(u32),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Device(e) => e.fmt(f),
            Self::Firmware(e) => e.fmt(f),
            Self::Script(e) => write!(f, "Realtek firmware/PHY: {e}"),
            Self::UnknownMac(u32::MAX) => {
                f.write_str("Realtek registers read all ones: the chip does not answer")
            }
            Self::UnknownMac(tx) => write!(
                f,
                "unknown Realtek chip revision XID {:03x} (TxConfig {tx:#010x})",
                (tx >> 20) & 0xfcf
            ),
            Self::UnknownExtendedMac { primary, extended } => write!(
                f,
                "unknown Realtek MAC XID {primary:03x} extended {extended:08x} (classification {:08x})",
                extended & 0x7fff_ffff
            ),
            Self::UnsupportedRevision(r) => {
                write!(f, "{} MAC version {} XID {:03x}", r.name, r.version, r.xid)?;
                if let Some(raw) = r.extended_xid {
                    write!(f, " extended {raw:08x}")?;
                }
                write!(f, " startup is not implemented")
            }
            Self::UnsupportedPhy(id) => write!(
                f,
                "Realtek copper PHY {id:#010x} startup is not implemented"
            ),
        }
    }
}
impl core::error::Error for Error {}
impl From<BlockError> for Error {
    fn from(e: BlockError) -> Self {
        Self::Device(e)
    }
}
impl From<resources::Error> for Error {
    fn from(e: resources::Error) -> Self {
        Self::Firmware(e)
    }
}
fn block_error(e: BlockError) -> Error {
    e.into()
}

/// Candidate PCI IDs; the constructor additionally requires an exact supported
/// MAC revision and copper PHY. PCI-ID recognition alone does not claim support.
pub fn matches<C: ConfigSpace>(function: &Function<C>) -> bool {
    matches_identity(&function.identity())
}

/// Candidate selection from copied identity DATA; owned attachment still
/// revalidates configuration and platform requirements.
pub fn matches_identity(function: &crate::bus::pci::Identity) -> bool {
    revision::pci_device(function.vendor, function.device).is_some() && function.class == [2, 0, 0]
}
trait Registers {
    fn read8(&self, offset: usize) -> u8;
    fn read16(&self, offset: usize) -> u16;
    fn read32(&self, offset: usize) -> u32;
    fn write8(&self, offset: usize, value: u8);
    fn write16(&self, offset: usize, value: u16);
    fn write32(&self, offset: usize, value: u32);
}
impl Registers for Mmio {
    fn read8(&self, o: usize) -> u8 {
        #[cfg(test)]
        tests::reading(o);
        self.read8(o)
    }
    fn read16(&self, o: usize) -> u16 {
        #[cfg(test)]
        tests::reading(o);
        self.read16(o)
    }
    fn read32(&self, o: usize) -> u32 {
        #[cfg(test)]
        tests::reading(o);
        self.read32(o)
    }
    fn write8(&self, o: usize, v: u8) {
        self.write8(o, v)
    }
    fn write16(&self, o: usize, v: u16) {
        self.write16(o, v)
    }
    fn write32(&self, o: usize, v: u32) {
        self.write32(o, v)
    }
}
trait Timer {
    fn now(&self) -> u64;
    #[track_caller]
    fn delay(&self, microseconds: u64) -> Result<(), BlockError>;
}
impl Timer for crate::timing::Timing {
    fn now(&self) -> u64 {
        self.now_us()
    }
    #[track_caller]
    fn delay(&self, us: u64) -> Result<(), BlockError> {
        crate::timing::Timing::delay(self, us)
    }
}

/// A tolerated, observable limitation of otherwise completed initialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warning {
    /// MAC32/33's optional donor EEE cleanup has no C45 bus implementation.
    /// The optional cleanup is not performed; EEE advertisement is unverified.
    EeeAdvertisementDisableUnavailable,
    /// Exact MAC28/31 integrated RTL8211B reports the generic FE/GE ID.
    /// The raw register read remains available; only driver classification changes.
    DpPhyIdentityCorrected { reported: u32, selected: u32 },
    /// The chip's firmware file was not supplied, or was refused: as Linux
    /// r8169 does, the chip starts without it, on its built-in parameters.
    FirmwareSkipped { name: &'static str, supplied: bool },
    /// An RTL8168D PHY's readiness sentinel differed, so its firmware was
    /// skipped, as Linux `rtl8168d_apply_firmware_cond` skips it.
    PhyNotReadyForFirmware { readiness: u16 },
    /// The DMA memory had no room for Linux's receive buffers
    /// (`Ring::receive_ring`): the ring runs on packed 2 KiB buffers,
    /// without Linux's descriptor fetch mode ([`receive_config_for`]).
    PackedReceiveBuffers,
    /// The link's power saving (ASPM L0s and L1) could not be turned off:
    /// the chip starts with it as it is, as Linux r8169 goes on when
    /// `pci_disable_link_state` fails.
    LinkPowerUnchanged,
}
impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DpPhyIdentityCorrected { reported, selected } => write!(f,
                "RTL8168DP PHY identity erratum: reported {reported:08x}, selected {selected:08x} RTL8211B initialization"),
            Self::EeeAdvertisementDisableUnavailable => f.write_str(
                "optional EEE advertisement cleanup not performed: C45 access unsupported; EEE advertisement state unverified",
            ),
            Self::FirmwareSkipped { name, supplied } => write!(
                f,
                "firmware \"{name}\" {}: started without it, on the chip's built-in parameters, as Linux does",
                if *supplied { "refused" } else { "not supplied" }
            ),
            Self::PhyNotReadyForFirmware { readiness } => write!(
                f,
                "RTL8168D PHY not ready for firmware (sentinel {readiness:04x}): started without it, as Linux does"
            ),
            Self::PackedReceiveBuffers => f.write_str(
                "no DMA memory for 16 KiB receive buffers: started on packed 2 KiB buffers, without Linux's descriptor fetch mode",
            ),
            Self::LinkPowerUnchanged => f.write_str(
                "the PCIe link's power saving could not be turned off: started with it as it is, as Linux does",
            ),
        }
    }
}

/// `--realtek-link-per-run`: a chip whose link is one register read
/// (PHYstatus) has it read once per run of received frames already complete
/// in the ring, not once per frame ([`Realtek::receive_frame`]). The boot sets it once from its
/// options, before any device starts, and each adapter keeps what it
/// started with. Off unless given, until it has run on the chips whose
/// receive ring has gone wrong before (the RTL8168H).
pub static LINK_PER_RUN: AtomicBool = AtomicBool::new(false);

/// How long a run of received frames goes on one PHYstatus read at most
/// ([`LINK_PER_RUN`]): about eight full frames at 1 Gbit/s. The first frame
/// after this reads the link again, so a long backlog still sees it change.
const RUN_LINK_US: u64 = 100;

pub struct Realtek {
    device: Mmio,
    clock: crate::timing::Timing,
    receive: ManuallyDrop<Ring>,
    transmit: ManuallyDrop<Ring>,
    mac: Mac,
    link: RuntimeLink,
    revision: Revision,
    warnings: Vec<Warning>,
    /// The PCI function number, which selects per-function OCP state.
    function: u8,
    pub location: String,
    /// Whether the function's vector sends the handoff's completion signal.
    signalled: bool,
    /// The MSI-X entry that sends it, for [`Link::retarget`]; none by MSI,
    /// or where the boot did not [`allow_retarget`].
    msix: Option<Mmio>,
    /// The receive events acknowledged so far, for [`Link::diagnostic`].
    events: Events,
    /// Whether Linux's fetch mode was left for a frame that missed its
    /// buffer ([`Realtek::leave_multiple_fetch`]).
    fetch_left: bool,
    jam: Jam,
    /// [`LINK_PER_RUN`] as this adapter started.
    link_per_run: bool,
}

/// How long a receiver overflows its FIFO without a frame, and how many
/// such events are seen, before it counts as jammed.
const JAM_US: u64 = 2_000_000;
const JAM_EVENTS: u32 = 64;
/// The restarts tried, each after twice the wait of the one before.
const JAM_RESTARTS: u32 = 6;
/// How long frames arrive after a restart before it counts as having
/// worked, and the next jam starts from the first wait again.
const JAM_HEALTHY_US: u64 = 60_000_000;

/// A receiver that overflows its FIFO again and again while it hands over
/// no frame and owns every slot of its ring. An RTL8168H (XID 541) did for
/// whole boots, 10,000 overflows a second with the cable in and the link
/// up, and received again only when the PC was started anew. Linux has no
/// rule for it. A frame, or the overflows' end, ends the count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Jam {
    /// The first overflow since the last frame, and the overflows since.
    since: Option<u64>,
    events: u32,
    restarts: u32,
    /// The first frame since the last restart.
    healthy: Option<u64>,
}
impl Jam {
    /// A frame at `now`. One [`JAM_HEALTHY_US`] after the first since the
    /// last restart takes the restarts back: that one worked.
    fn received(&mut self, now: impl FnOnce() -> u64) {
        (self.since, self.events) = (None, 0);
        if self.restarts != 0 {
            let now = now();
            if now.wrapping_sub(*self.healthy.get_or_insert(now)) >= JAM_HEALTHY_US {
                (self.restarts, self.healthy) = (0, None);
            }
        }
    }
    /// An overflow at `now` with no frame: whether the chip is to be
    /// restarted.
    fn overflowed(&mut self, now: u64) -> bool {
        let since = *self.since.get_or_insert(now);
        self.events = self.events.saturating_add(1);
        self.restarts < JAM_RESTARTS
            && self.events >= JAM_EVENTS
            && now.wrapping_sub(since) >= JAM_US << self.restarts
    }
    fn restarted(&mut self) {
        (self.since, self.events, self.healthy) = (None, 0, None);
        self.restarts += 1;
    }
}

/// How often each receive event was among those acknowledged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Events {
    descriptors_empty: u32,
    fifo_overflow: u32,
    receive_error: u32,
    link_change: u32,
}
impl Events {
    fn note(&mut self, pending: u16) {
        let count = |bit: u16| u32::from(pending & bit != 0);
        self.descriptors_empty += count(RX_DESCRIPTORS_EMPTY);
        self.fifo_overflow += count(RX_FIFO_OVERFLOW);
        self.receive_error += count(RX_ERROR);
        self.link_change += count(LINK_CHANGE);
    }
}

/// The diagnostic line ([`Link::diagnostic`]): the link, command, interrupt
/// and configuration registers, whether the station address registers
/// still hold `mac` (never the address itself), the receive buffers' size,
/// both rings' positions and ownership, and what the receive path took,
/// dropped, found missing from its own buffer and skipped to follow the
/// chip.
fn diagnostic_line<R: Registers>(
    r: &R,
    revision: Revision,
    mac: Mac,
    receive: &Ring,
    transmit: &Ring,
    events: Events,
    signalled: bool,
) -> String {
    let (status, mask) = if revision.nbase() {
        (
            r.read32(NBASE_INTERRUPT_STATUS),
            r.read32(NBASE_INTERRUPT_MASK),
        )
    } else {
        (
            u32::from(r.read16(INTERRUPT_STATUS)),
            u32::from(r.read16(INTERRUPT_MASK)),
        )
    };
    let station = station(r.read32(MAC0), r.read32(MAC4)) == Some(mac);
    let own: String = receive
        .owned::<4>()
        .iter()
        .map(|&owned| if owned { 'd' } else { 'h' })
        .collect();
    format!(
        "phystatus={:#04x} chipcmd={:#04x} isr={status:#x} imr={mask:#x} rxconfig={:#010x} \
         txconfig={:#010x} cpcmd={:#06x} rxmax={} station={} rx buffers={} next={} own={own} \
         taken={} dropped={} misplaced={} resyncs={} skipped={} device_owned={} tx next={} \
         device_owned={} events \
         descriptors_empty={} fifo_overflow={} receive_error={} link_change={} signalled={signalled}",
        r.read8(PHY_STATUS),
        r.read8(COMMAND),
        r.read32(RX_CONFIG),
        r.read32(TX_CONFIG),
        r.read16(CPLUS),
        r.read16(RX_MAXIMUM),
        if station { "kept" } else { "differs" },
        receive.stride(),
        receive.next(),
        receive.taken,
        receive.dropped,
        receive.misplaced,
        receive.resyncs,
        receive.skipped,
        receive.device_owned(),
        transmit.next(),
        transmit.device_owned(),
        events.descriptors_empty,
        events.fifo_overflow,
        events.receive_error,
        events.link_change,
    )
}

/// The PHY's part of the diagnostic line: its control, status,
/// advertisement, link partner and 1000BASE-T registers (clause 22
/// registers 0, 1, 4, 5, 9 and 10), read once, and which setup the start
/// ran: the MAC version's PHY sequence and whether its firmware file was
/// applied. A link that stays down is then told apart: no partner at all
/// (no cable, a dead port), a partner whose negotiation never completes,
/// or a negotiated link the MAC does not report.
fn phy_line<R: Registers, T: Timer>(hw: &Hardware<'_, R, T>, warnings: &[Warning]) -> String {
    let firmware = match hw.revision.firmware {
        None => "none",
        Some(_)
            if warnings.iter().any(|warning| {
                matches!(
                    warning,
                    Warning::FirmwareSkipped { .. } | Warning::PhyNotReadyForFirmware { .. }
                )
            }) =>
        {
            "skipped"
        }
        Some(_) => "applied",
    };
    let words: Result<Vec<u16>, BlockError> = [PHY_CONTROL, MII_STATUS, 4, 5, 9, 10]
        .into_iter()
        .map(|register| hw.phy_read(register))
        .collect();
    match words {
        Ok(words) => format!(
            "phy bmcr={:#06x} bmsr={:#06x} advertise={:#06x} partner={:#06x} ctrl1000={:#06x} \
             stat1000={:#06x} setup=version {} firmware {firmware}",
            words[0], words[1], words[2], words[3], words[4], words[5], hw.revision.version
        ),
        Err(error) => format!(
            "phy unread ({error}) setup=version {} firmware {firmware}",
            hw.revision.version
        ),
    }
}

impl Realtek {
    /// What the start tolerated, each said once.
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    /// Whether the diagnostic line may be read while the link is up. It
    /// reads BMSR, whose link bit holds a drop until it is read, and a 2.5G
    /// or faster chip's link is polled from that bit ([`RuntimeLink`]): the
    /// line would take a short drop from the poll. The others' link comes
    /// from the MAC's `PHY_STATUS`, which the line's reads do not change.
    pub fn states_while_up(&self) -> bool {
        !self.revision.nbase()
    }

    /// Initialize one exclusively owned physical function after ExitBootServices.
    /// The provider's exact binding is `driver=realtek`, lowercase PCI identity
    /// (e.g. `10ec:8168`), `revision=xid-2c8`, `board=None`. XID contains every
    /// TxConfig bit used by Linux's version table, even bits its mask ignores.
    /// The image is borrowed only for this call; its allocation is never copied.
    ///
    /// # Safety
    /// Caller exclusively owns the controller and its segment's PCI
    /// configuration. Handoff ECAM/MMIO and DMA resources must be mapped
    /// uncached/device-accessible machine ranges. Firmware and other drivers
    /// must not access them, including during BAR sizing and upstream ASPM edits.
    pub unsafe fn new(
        function: &mut Function,
        handoff: &Handoff,
        dma: &mut dyn DmaAllocator,
        provider: &dyn resources::Provider,
        minimum: alloc::rc::Rc<dyn crate::bus::pci::power::Timer>,
    ) -> Result<Self, Error> {
        let clock = crate::timing::Timing::checked(handoff.clock, minimum)?;
        if !matches(function) {
            return Err(
                BlockError::Unsupported("not a supported Realtek PCI Ethernet candidate").into(),
            );
        }
        let mut link_power_failed = false;
        let pcie_link_control = prepare_pcie_link(function, |function| {
            // SAFETY: caller grants exclusive PCI segment access and valid ECAM.
            link_power_failed = unsafe { pci::disable_aspm_link(function, handoff) }.is_err();
            Ok(())
        })?;
        function.power_up(clock.minimum())?;
        let bars = function.bars()?;
        let bar = bars
            .into_iter()
            .flatten()
            .find(|b| matches!(b, pci::Bar::Memory { .. }));
        let device = map_registers(handoff, bar, 0, 256)?;
        function.enable_polled()?;
        let txconfig = device.read32(TX_CONFIG);
        // A window panics on an access past its length, so each read goes
        // through one that covers it: the extended identity word, then
        // every register the detected revision's start and runtime reach.
        let device = widen(handoff, bar, device, identity_aperture(txconfig))?;
        let revision = detect_revision(&device, txconfig, |bytes| {
            map_registers(handoff, bar, 0, bytes).map(|_| ())
        })?;
        let device = widen(handoff, bar, device, register_aperture(revision))?;
        let family = revision::pci_device(function.vendor, function.device).ok_or(
            BlockError::Unsupported("not a Realtek Ethernet ID this driver takes"),
        )?;
        admit_revision(family, pcie_link_control, revision)?;
        if tbi_mode(revision, device.read8(PHY_STATUS)) {
            return Err(BlockError::Unsupported("Realtek TBI/fiber mode").into());
        }
        // rtl_alloc_irq keeps versions before 18 on INTx, which stays off.
        let signalled = match handoff.completion {
            Some(message) if revision.version >= 18 => {
                function.enable_message(handoff, &bars, message)?
            }
            _ => false,
        };
        // Without its entry the signal stays where it is: no reason to fail
        // a start that has already programmed it.
        let allowed = RETARGET.load(Ordering::Relaxed);
        let msix = movable_entry(signalled, allowed, handoff, &bars, || {
            function.interrupts().ok()
        });
        let subsystem = function.config().read32(0x2c)?;
        let mut hardware = Hardware::new(&device, &clock, revision, function.address.function);
        if revision.nbase() && hardware.mac_ocp_read(0xd006)? & 0xff == 7 {
            return Err(BlockError::Unsupported("Realtek SFP mode").into());
        }
        hardware.initialize_modern()?;
        hardware.reset()?;
        hardware.dp_start()?;
        hardware.ep_start()?;
        if revision.version <= 6 {
            function.config().write16(0x0c, 0x4008)?; // Linux cache-line/latency values, narrow config write.
            device.write8(0x82, 1);
        }
        let mac = read_station(&hardware)?;
        let identity = format!("{:04x}:{:04x}", function.vendor, function.device);
        let mut warnings = Vec::new();
        if link_power_failed {
            warnings.push(Warning::LinkPowerUnchanged);
        }
        let script = optional_firmware(provider, &identity, revision, &mut warnings);
        warnings.extend(hardware.configure_phy(script.as_ref(), subsystem == 0xe000_1458)?);
        hardware.reset()?; // Linux resets the MAC again after PHY initialization.
        hardware.configure_mac(script.as_ref())?;
        if revision.version == 28 {
            // The exact DP4 start branch enables CLKREQ after EPHY setup.
            // ASPM link states remain disabled by the shared PCI boundary.
            let offset = pcie_link_control.ok_or(BlockError::Unsupported(
                "Realtek DP without PCIe link control",
            ))?;
            clock_request(function.config(), offset, true)?;
        }
        // Nothing has a descriptor address yet. Allocation faults cannot start DMA.
        let mut net = Self {
            device,
            clock,
            receive: ManuallyDrop::new(Ring::receive_ring(dma, revision.version >= 18)?),
            transmit: ManuallyDrop::new(Ring::new(dma, revision.version >= 18)?),
            mac,
            link: RuntimeLink::default(),
            revision,
            warnings,
            function: function.address.function,
            location: format!(
                "{} {} XID {:03x}",
                function.address, revision.name, revision.xid
            ),
            signalled,
            msix,
            events: Events::default(),
            fetch_left: false,
            jam: Jam::default(),
            link_per_run: LINK_PER_RUN.load(Ordering::Relaxed),
        };
        if !net.receive.linux_layout() {
            net.warnings.push(Warning::PackedReceiveBuffers);
        }
        net.receive.initialize(true);
        net.transmit.initialize(false);
        let hardware = Hardware::new(&net.device, &net.clock, revision, function.address.function);
        if let Err(error) = publish(&hardware, &net.receive, &net.transmit, mac) {
            // Buffers remain boot-owned even if a disconnected/stuck device fails reset.
            let _ =
                Hardware::new(&net.device, &net.clock, revision, function.address.function).reset();
            return Err(error.into());
        }
        if net.signalled {
            hardware.interrupts_on(SIGNALLED_EVENTS);
        }
        Ok(net)
    }

    /// Whether this adapter reads its link once per run of received frames
    /// ([`LINK_PER_RUN`]), for the state line's log: its counts are what the
    /// option is judged by on a chip.
    pub fn link_per_run(&self) -> bool {
        self.link_per_run
    }

    fn update_link(&mut self) -> Result<bool, LinkError> {
        let hardware = Hardware::new(&self.device, &self.clock, self.revision, self.function);
        let looked = self.link.update(&hardware);
        self.link_error(looked)
    }

    /// [`Self::update_link`] for a receive that found its next descriptor
    /// complete, with [`LINK_PER_RUN`].
    fn update_link_for_run(&mut self) -> Result<(), LinkError> {
        let ring = &self.receive;
        let (taken, completed) = (ring.taken, || ring.completed());
        let hardware = Hardware::new(&self.device, &self.clock, self.revision, self.function);
        let looked = self.link.update_for_run(&hardware, taken, completed);
        self.link_error(looked)
    }

    fn link_error<T>(&self, looked: Result<T, BlockError>) -> Result<T, LinkError> {
        looked.map_err(|error| {
            if matches!(error, BlockError::PciPower(_)) {
                return LinkError::Pci(error);
            }
            LinkError::Adapter(format!("{} link configuration: {error}", self.location))
        })
    }
}

/// Link-programming errors leave command completion and filter state uncertain.
/// There is no retry or in-place recovery: only a fresh constructor after the
/// caller's explicit device reset/reinitialization can regain ownership.
#[derive(Default)]
struct RuntimeLink {
    status: Option<u8>,
    failure: Option<BlockError>,
    last_phy_poll: Option<u64>,
    /// The run of received frames going on ([`Self::update_for_run`]): when
    /// the link was read for it, and the receive ring's count of taken
    /// descriptors that uses up those complete before that read. None
    /// between runs.
    run: Option<(u64, u64)>,
    /// PHYstatus reads made, for the state line.
    reads: u64,
}
impl RuntimeLink {
    /// [`Self::update`] for a receive whose next descriptor is complete, as
    /// the ring's count `taken` stands: the link is read for the descriptors
    /// `completed` counts before the read, and not again until those are
    /// taken or [`RUN_LINK_US`] has passed. A descriptor that completes
    /// after the read gets a read of its own, since the earlier one says
    /// nothing of its data. Nor does a send's or a carrier look's, so only
    /// this starts a run.
    fn update_for_run<R: Registers, T: Timer>(
        &mut self,
        hw: &Hardware<'_, R, T>,
        taken: u64,
        completed: impl FnOnce() -> usize,
    ) -> Result<(), BlockError> {
        let now = hw.timer.now();
        if self.failure.is_none()
            && self
                .run
                .is_some_and(|(read, until)| taken < until && now.wrapping_sub(read) < RUN_LINK_US)
        {
            return Ok(());
        }
        // Counted before the read, which is what orders their data.
        let until = taken + completed() as u64;
        self.update(hw)?;
        self.run = Some((now, until));
        Ok(())
    }

    fn update<R: Registers, T: Timer>(
        &mut self,
        hw: &Hardware<'_, R, T>,
    ) -> Result<bool, BlockError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if hw.revision.nbase()
            && self
                .last_phy_poll
                .is_some_and(|last| hw.timer.now().wrapping_sub(last) < NBASE_LINK_POLL_US)
        {
            return Ok(self.status.is_some_and(|status| status & LINK_STATUS != 0));
        }
        let observed: Result<u8, BlockError> = if hw.revision.nbase() {
            // genphy_update_link's polled BMCR/BMSR sequence preserves a
            // latch-low drop while up, and retries a low sample while down.
            // A 10 ms cache keeps PHY polling out of the per-packet fast path.
            // A register that reads all ones is taken as read, as Linux
            // does: a BMCR of all ones has its restart bit set, so the link
            // reads down until a later poll. Only a PHY access that does not
            // complete, or a function whose registers read all ones, ends
            // link polling, as phylib's PHY_ERROR state does.
            (|| {
                let read = |reg| hw.phy_read(reg);
                if read(PHY_CONTROL)? & BMCR_RESTART_AUTONEGOTIATION != 0 {
                    return Ok(0);
                }
                let previous_up = self.status.is_some_and(|status| status & LINK_STATUS != 0);
                let mut status = read(MII_STATUS)?;
                if !previous_up && status & BMSR_LINK == 0 {
                    status = read(MII_STATUS)?;
                }
                // This driver always configures autonegotiation: an old
                // link indication must not outlive a cleared AN-complete bit.
                let up = BMSR_LINK | BMSR_AUTONEGOTIATION_COMPLETE;
                Ok(if status & up == up { LINK_STATUS } else { 0 })
            })()
        } else {
            self.reads += 1;
            Ok(hw.registers.read8(PHY_STATUS))
        };
        let status = match observed {
            Ok(status) => status,
            Err(error) => {
                self.failure = Some(error.clone());
                return Err(error);
            }
        };
        let result = if status == u8::MAX {
            Err(BlockError::Device { status: 255 })
        } else if self.status != Some(status)
            && status & LINK_STATUS != 0
            && matches!(hw.revision.version, 34..=36 | 38 | 46 | 51 | 52 | 61 | 63..=66 | 70)
        {
            link_patch(hw, status)
        } else {
            Ok(())
        };
        if let Err(error) = result {
            self.failure = Some(error.clone());
            return Err(error);
        }
        self.status = Some(status);
        if hw.revision.nbase() {
            self.last_phy_poll = Some(hw.timer.now());
        }
        Ok(status & LINK_STATUS != 0)
    }
}

fn clock_request<C: ConfigSpace>(
    config: &mut C,
    link_control: u16,
    enabled: bool,
) -> Result<(), BlockError> {
    let value = config.read16(link_control)?;
    if value == u16::MAX {
        return Err(BlockError::Device {
            status: u32::from(value),
        });
    }
    config.write16(
        link_control,
        (value & !(1 << 8)) | (u16::from(enabled) << 8),
    )?;
    Ok(())
}

fn prepare_pcie_link<C: ConfigSpace>(
    function: &mut Function<C>,
    disable_aspm: impl FnOnce(&mut Function<C>) -> Result<(), BlockError>,
) -> Result<Option<u16>, BlockError> {
    let invalid = || BlockError::Unsupported("invalid Realtek PCIe capabilities");
    let mut control = None;
    for entry in crate::bus::pci::capability::capabilities(function.config()) {
        let entry = entry?;
        if entry.id == 0x10 {
            let offset = entry.offset + 0x10;
            if offset + 2 > 0x100 || control.replace(offset).is_some() {
                return Err(invalid());
            }
        }
    }
    if let Some(offset) = control {
        // The shared ASPM boundary validates link type and topology before
        // either MMIO decoding or bus mastering is enabled by this constructor.
        disable_aspm(function)?;
        clock_request(function.config(), offset, false)?;
        read_request_4096(function.config(), offset - 8)?;
    }
    Ok(control)
}

/// Linux `rtl_jumbo_config`'s `pcie_set_readrq(pdev, 4096)` for a PCIe
/// gigabit chip without jumbo frames: Device Control's Max_Read_Request_Size
/// (bits 14:12) asks for 4096 bytes, where the firmware's value, often 512,
/// stayed.
fn read_request_4096<C: ConfigSpace>(
    config: &mut C,
    device_control: u16,
) -> Result<(), BlockError> {
    let value = config.read16(device_control)?;
    if value == u16::MAX {
        return Err(BlockError::Device {
            status: u32::from(value),
        });
    }
    let wanted = (value & !(7 << 12)) | (5 << 12);
    if wanted != value {
        config.write16(device_control, wanted)?;
    }
    Ok(())
}

/// Whether the chip runs its TBI (fiber) interface, which this driver does
/// not: PHYstatus bit 7 says so only on the 8169 family, versions 02..06.
/// Older Linux read it as TBI only there (`rtl_tbi_enabled`), and the pinned
/// source has dropped TBI altogether. 8168 chips set the bit with their
/// copper PHY (an ASUS board's RTL8111H does), so it is no refusal there.
fn tbi_mode(revision: Revision, phy_status: u8) -> bool {
    revision.version <= 6 && phy_status & TBI_ENABLE != 0
}

fn admit_revision(device: u16, pcie_control: Option<u16>, revision: Revision) -> Result<(), Error> {
    if !revision::pci_family(device, revision) || !revision.implemented() {
        return Err(Error::UnsupportedRevision(revision));
    }
    if revision.version > 6 && pcie_control.is_none() {
        return Err(
            BlockError::Unsupported("Realtek PCIe revision without PCIe capability").into(),
        );
    }
    Ok(())
}

/// The registers the identity reads span: the first 256 bytes, and through
/// the extended word where TxConfig says the chip has one.
fn identity_aperture(txconfig: u32) -> u64 {
    if revision::needs_extended(txconfig) {
        EXTENDED_REGISTER_BYTES
    } else {
        256
    }
}

/// `device`, or a window of `bytes` over the same BAR when it is shorter.
/// The BAR must cover and map the wider range.
fn widen(
    handoff: &Handoff,
    bar: Option<pci::Bar>,
    device: Mmio,
    bytes: u64,
) -> Result<Mmio, BlockError> {
    if bytes <= device.len() as u64 {
        return Ok(device);
    }
    map_registers(handoff, bar, 0, bytes)
}

/// The registers a revision's start and runtime span.
fn register_aperture(revision: Revision) -> u64 {
    if revision.nbase() {
        NBASE_REGISTER_BYTES
    } else {
        256
    }
}

fn kick_transmit(registers: &impl Registers, revision: Revision) {
    if revision.nbase() {
        registers.write16(NBASE_TX_POLL, 1);
    } else {
        registers.write8(TX_POLL, POLL_NORMAL);
    }
}

fn detect_revision<R: Registers>(
    registers: &R,
    txconfig: u32,
    require_range: impl FnOnce(u64) -> Result<(), BlockError>,
) -> Result<Revision, Error> {
    if !revision::needs_extended(txconfig) {
        let revision = revision::detect(txconfig).ok_or(Error::UnknownMac(txconfig))?;
        if revision.nbase() {
            // PCI aliases do not imply a layout: validate the detected NBASE
            // range before returning a revision that can reach extended I/O.
            require_range(register_aperture(revision))?;
        }
        return Ok(revision);
    }
    // The first BAR must cover and map the extended word before I/O.
    require_range(EXTENDED_REGISTER_BYTES)?;
    let raw = registers.read32(TX_CONFIG_V2);
    if raw == u32::MAX {
        return Err(BlockError::Device { status: raw }.into());
    }
    revision::detect_extended(txconfig, raw).ok_or(Error::UnknownExtendedMac {
        primary: ((txconfig >> 20) & 0xfcf) as u16,
        extended: raw,
    })
}

/// The `revision` label of a firmware target: the chip's XID, and its
/// extended word where it has one.
fn target_revision(revision: Revision) -> String {
    match revision.extended_xid {
        Some(raw) => format!("xid-{:03x}-ext-{raw:08x}", revision.xid),
        None => format!("xid-{:03x}", revision.xid),
    }
}

/// Every firmware request an admitted chip can make, as its PCI device,
/// the file and the target's `revision` label: the requests setup's pinned
/// files must answer.
pub fn firmware_requests() -> impl Iterator<Item = (u16, &'static str, String)> {
    PCI_DEVICES.iter().flat_map(|&device| {
        revision::with_firmware()
            .filter(move |&revision| revision::pci_family(device, revision))
            .filter_map(move |revision| {
                Some((device, revision.firmware?, target_revision(revision)))
            })
    })
}

fn load_firmware<'a>(
    provider: &'a dyn resources::Provider,
    hardware: &str,
    revision: Revision,
) -> Result<Option<resources::Image<'a>>, Error> {
    let xid = target_revision(revision);
    revision
        .firmware
        .map(|name| {
            provider
                .load(resources::Requirement {
                    name,
                    target: resources::Target {
                        driver: "realtek",
                        hardware,
                        revision: &xid,
                        board: None,
                    },
                    minimum_bytes: 4,
                })
                .map_err(Error::from)
        })
        .transpose()
}

/// Linux `rtl_request_firmware`: every chip's file is optional. One that is
/// missing or fails its checks is left out, said once in `warnings`, and
/// the chip starts on its built-in parameters. A file that passes is
/// parsed here once and its script returned.
fn optional_firmware<'a>(
    provider: &'a dyn resources::Provider,
    hardware: &str,
    revision: Revision,
    warnings: &mut Vec<Warning>,
) -> Option<Script<'a>> {
    let supplied = match load_firmware(provider, hardware, revision) {
        Ok(None) => return None,
        Ok(Some(image)) => match Script::parse(image.bytes()) {
            Ok(script) => return Some(script),
            Err(_) => true,
        },
        Err(error) => !matches!(
            error,
            Error::Firmware(resources::Error {
                kind: resources::ErrorKind::Missing,
                ..
            })
        ),
    };
    warnings.extend(
        revision
            .firmware
            .map(|name| Warning::FirmwareSkipped { name, supplied }),
    );
    None
}

/// Linux `rtl_link_chg_patch`: per-speed ERI FIFO thresholds and EEE state
/// at link-up. The donor gives these vendor offsets and values no names.
fn link_patch<R: Registers, T: Timer>(
    hw: &Hardware<'_, R, T>,
    status: u8,
) -> Result<(), BlockError> {
    if hw.revision.nbase() {
        hw.mac_ocp_modify(0xe040, 3, 0)?;
        if hw.revision.version == 61 {
            hw.mac_ocp_modify(0xeb62, 6, 0)?;
        }
        return Ok(());
    }
    if matches!(hw.revision.version, 46 | 51 | 52) {
        // EEE stays disabled, including stale MAC TX-LPI state at link-up.
        hw.registers.write8(0x1b, hw.mmio8(0x1b)? & !7);
        return hw.eri_modify(0x1b0, 3, 0);
    }
    let (first, mut second) = match status & 0x1c {
        0x10 => (0x11, 0x05),
        0x08 => (0x1f, 0x05),
        0x04 => (0x1f, 0x3f),
        _ => {
            return Err(BlockError::Unsupported(
                "Realtek link reports an unknown copper speed",
            ));
        }
    };
    if matches!(hw.revision.version, 35 | 36) && status & 0x1c != 0x10 {
        second = 0x3f;
    }
    hw.eri_write(0x1bc, 15, first)?;
    hw.eri_write(0x1dc, 15, second)?;
    if matches!(hw.revision.version, 34 | 38) {
        hw.eri_modify(0xdc, 1, 0)?;
        hw.eri_modify(0xdc, 0, 1)?;
    }
    Ok(())
}
fn read_station<R: Registers, T: Timer>(hw: &Hardware<'_, R, T>) -> Result<Mac, BlockError> {
    if hw.revision.nbase()
        && let Some(mac) = station(
            hw.mmio32(NBASE_MAC0_BACKUP)?,
            hw.mmio32(NBASE_MAC0_BACKUP + 4)?,
        )
    {
        return Ok(mac);
    }
    if matches!(
        hw.revision.version,
        35 | 36 | 38 | 40 | 42 | 44 | 46 | 51 | 52
    ) && let Some(mac) = station(hw.eri_read(0xe0)?, hw.eri_read(0xe4)?)
    {
        return Ok(mac);
    }
    station(hw.registers.read32(MAC0), hw.registers.read32(MAC4)).ok_or(BlockError::Unsupported(
        "Realtek without a valid station MAC",
    ))
}
fn station(low: u32, high: u32) -> Option<Mac> {
    let a = low.to_le_bytes();
    let b = high.to_le_bytes();
    let mac = Mac([a[0], a[1], a[2], a[3], b[0], b[1]]);
    (!mac.is_multicast() && mac.0 != [0; 6]).then_some(mac)
}
/// RxConfig's FIFO, DMA and fetch bits per MAC version: Linux
/// `rtl_init_rxcfg`.
fn receive_config(version: u8) -> u32 {
    match version {
        2..=17 => RX_FIFO_THRESHOLD | RX_DMA_BURST,
        18..=24 | 34..=36 | 38 => RX_128_INTERRUPTS | RX_MULTI_EN | RX_DMA_BURST,
        40..=53 => RX_128_INTERRUPTS | RX_MULTI_EN | RX_DMA_BURST | RX_EARLY_OFF,
        61 => RX_FETCH_8125 | RX_DMA_BURST,
        // Bit 11 is RX_PAUSE_SLOT_ON on these: the same bit as RX_EARLY_OFF.
        63..=66 | 70 => RX_FETCH_8125 | RX_DMA_BURST | RX_EARLY_OFF,
        _ => RX_128_INTERRUPTS | RX_DMA_BURST,
    }
}

/// [`receive_config`] for `receive`'s layout and what it has seen.
///
/// Linux and the vendor's drivers run versions 18..24, 34..36, 38 and
/// 40..52 with `RX_MULTI_EN` set, and no driver runs them without it. Both
/// give each descriptor a buffer of its own on a page boundary. An RTL8168H
/// (version 46) with the bit set and 2 KiB buffers packed in one allocation
/// wrote runs of frames into one slot's buffer: the descriptors came back
/// complete and error-free and their own buffers were never written. With
/// the bit clear on that layout it received, but the same chip on other
/// PCs then lost its place in the ring: it reported the ring exhausted
/// during the first pass, left one slot unwritten and wrote the others
/// again, so DHCP, DNS and large transfers got no answer.
///
/// So a ring laid out as Linux's runs Linux's value. The packed layout,
/// used only where the DMA memory has no room for Linux's, and a ring in
/// which a frame missed its own buffer run with the bit clear. On the
/// 8169 family (through 17) the bit is part of the FIFO threshold.
fn receive_config_for(version: u8, receive: &Ring) -> u32 {
    let config = receive_config(version);
    if version >= 18 && (!receive.linux_layout() || receive.misplaced != 0) {
        return config & !RX_MULTI_EN;
    }
    config
}

/// Linux rtl_rar_set's writes of `mac` to the station address registers,
/// high word first, each read back through the bus; the configuration
/// registers are unlocked around it by the caller.
fn write_station<R: Registers, T: Timer>(
    hw: &Hardware<'_, R, T>,
    mac: Mac,
) -> Result<(), BlockError> {
    let r = hw.registers;
    let low = u32::from_le_bytes(mac.0[..4].try_into().expect("MAC low word"));
    let high = u32::from(u16::from_le_bytes([mac.0[4], mac.0[5]]));
    r.write32(MAC4, high);
    r.read8(COMMAND);
    r.write32(MAC0, low);
    r.read8(COMMAND);
    if hw.revision.version == 34 {
        // Linux rtl_rar_exgmac_set: both EXGMAC address representations,
        // including reserved bytes which may keep stale firmware state.
        hw.eri_write(0xe0, 15, low)?;
        hw.eri_write(0xe4, 15, high)?;
        hw.eri_write(
            0xf0,
            15,
            u32::from(u16::from_le_bytes([mac.0[0], mac.0[1]])) << 16,
        )?;
        hw.eri_write(
            0xf4,
            15,
            u32::from_le_bytes(mac.0[2..].try_into().expect("MAC upper word")),
        )?;
    }
    Ok(())
}

/// A running chip's station address changed to `mac`, as Linux's
/// rtl_set_mac_address does: rtl_rar_set with the configuration registers
/// unlocked, and locked again whatever came of it.
fn adopt_station<R: Registers, T: Timer>(
    hw: &Hardware<'_, R, T>,
    mac: Mac,
) -> Result<(), BlockError> {
    let r = hw.registers;
    r.write8(CONFIG_LOCK, CONFIG_UNLOCKED);
    let result = write_station(hw, mac);
    r.write8(CONFIG_LOCK, CONFIG_LOCKED);
    result
}

fn publish<R: Registers, T: Timer>(
    hw: &Hardware<'_, R, T>,
    rx: &Ring,
    tx: &Ring,
    mac: Mac,
) -> Result<(), BlockError> {
    let r = hw.registers;
    let revision = hw.revision;
    r.write8(CONFIG_LOCK, CONFIG_UNLOCKED);
    let result: Result<(), BlockError> = (|| {
        write_station(hw, mac)?;
        // Linux rtl_set_rx_max_size, where rtl_hw_start writes it: no frame
        // passes one receive buffer.
        r.write16(RX_MAXIMUM, rx.receive_maximum());
        // Linux requires high-before-low descriptor base writes on some systems.
        r.write32(TX_HIGH, (tx.descriptors.physical() >> 32) as u32);
        r.write32(TX_LOW, tx.descriptors.physical() as u32);
        r.write32(RX_HIGH, (rx.descriptors.physical() >> 32) as u32);
        r.write32(RX_LOW, rx.descriptors.physical() as u32);
        Ok(())
    })();
    r.write8(CONFIG_LOCK, CONFIG_LOCKED);
    result?;
    r.read8(COMMAND);
    fence(Ordering::SeqCst);
    r.write8(COMMAND, ENABLE);
    // No promiscuous, error, runt or VLAN-stripping acceptance.
    r.write32(
        RX_CONFIG,
        receive_config_for(revision.version, rx) | RX_ACCEPT,
    );
    r.write32(MAR0, u32::MAX);
    r.write32(MAR0 + 4, u32::MAX);
    let auto_fifo = match (34..=52).contains(&revision.version) {
        true => TX_AUTO_FIFO,
        false => 0,
    };
    r.write32(TX_CONFIG, TX_DMA_BURST | TX_INTER_FRAME_GAP | auto_fifo);
    hw.interrupts_off();
    let command = r.read8(COMMAND);
    if command == u8::MAX {
        return Err(BlockError::Device { status: 255 });
    }
    if command & ENABLE != ENABLE {
        return Err(BlockError::Timeout);
    }
    Ok(())
}
impl Drop for Realtek {
    /// Linux `rtl8169_down`'s register sequence ([`Hardware::stop`]). The
    /// rings are freed only once the MAC reset completed; otherwise they
    /// stay allocated. A function that left the bus reads all ones and
    /// gets no write.
    ///
    /// This drives the controller's registers, so the owner drops it where
    /// its MMIO window is mapped; anywhere else the first read faults.
    fn drop(&mut self) {
        if self.device.read32(TX_CONFIG) == u32::MAX {
            return;
        }
        let hardware = Hardware::new(&self.device, &self.clock, self.revision, self.function);
        if hardware.stop().is_ok() {
            // SAFETY: the completed MAC reset stopped every descriptor and
            // buffer access, and neither ring is used after this.
            unsafe {
                ManuallyDrop::drop(&mut self.receive);
                ManuallyDrop::drop(&mut self.transmit);
            }
        }
    }
}

impl Link for Realtek {
    fn mac(&self) -> Mac {
        self.mac
    }
    fn carrier(&mut self) -> bool {
        self.update_link().unwrap_or(false)
    }
    fn transmit(&mut self, frame: &[u8]) -> Result<(), LinkError> {
        check_frame(frame)?;
        // Linux stops the queue while the carrier is off; queued descriptors
        // stay with the controller and leave once the link returns.
        if !self.update_link()? {
            return Err(LinkError::NoCarrier);
        }
        if !self.transmit.available() {
            return Err(LinkError::Busy);
        }
        self.transmit.transmit(frame)?;
        fence(Ordering::SeqCst);
        kick_transmit(&self.device, self.revision);
        Ok(())
    }
    fn signals(&self) -> bool {
        self.signalled
    }
    /// An event the chip has while its entry is masked goes to the new
    /// processor once unmasked. Were one lost, the next host service turn
    /// still reads the ring and acknowledges the event, which arms the
    /// vector again ([`Realtek::receive_frame`]).
    fn retarget(&mut self, message: MsiMessage) -> bool {
        match self.msix.as_ref() {
            Some(entry) => {
                retarget_msix(entry, message);
                true
            }
            None => false,
        }
    }
    fn adopts_station(&self) -> bool {
        true
    }
    /// The station address registers rewritten ([`adopt_station`]); the
    /// receive filter keeps its broadcast, multicast and own-address
    /// acceptance, which now names `mac`.
    fn adopt_station(&mut self, mac: Mac) -> bool {
        if !mac.is_valid() || self.device.read32(TX_CONFIG) == u32::MAX {
            return false;
        }
        let hardware = Hardware::new(&self.device, &self.clock, self.revision, self.function);
        let adopted = adopt_station(&hardware, mac).is_ok();
        if adopted {
            self.mac = mac;
        }
        adopted
    }
    fn diagnostic(&mut self) -> Option<String> {
        if self.device.read32(TX_CONFIG) == u32::MAX {
            return Some(String::from(
                "registers read all ones: the chip does not answer",
            ));
        }
        let line = diagnostic_line(
            &self.device,
            self.revision,
            self.mac,
            &self.receive,
            &self.transmit,
            self.events,
            self.signalled,
        );
        let hardware = Hardware::new(&self.device, &self.clock, self.revision, self.function);
        let mut line = format!(
            "{line} restarts={} {}",
            self.jam.restarts,
            phy_line(&hardware, &self.warnings)
        );
        if self.link_per_run {
            line.push_str(&format!(
                " link_per_run=true link_reads={}",
                self.link.reads
            ));
        }
        Some(line)
    }
    fn receive(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        self.receive_frame(<[u8]>::to_vec)
    }
    /// The stack's receive path: the frame is copied into its reused
    /// buffer, so a received frame allocates nothing.
    fn receive_reusing(&mut self, frame: &mut Vec<u8>) -> Result<bool, LinkError> {
        self.receive_frame(|bytes| {
            frame.clear();
            frame.extend_from_slice(bytes);
        })
        .map(|received| received.is_some())
    }
}

impl Realtek {
    /// The next good frame in the receive ring, passed to `take` while its
    /// buffer is still held.
    ///
    /// The link is read first, for every frame, an uncached read over PCIe
    /// each. Linux's `rtl_rx` reads no register per frame. With
    /// [`LINK_PER_RUN`] the ring is looked at first, in memory, and the link
    /// is read once for all the frames complete in it
    /// ([`RuntimeLink::update_for_run`]), before any of them is copied: the
    /// answer to a read pushes ahead of it the writes the chip made before,
    /// those frames' data among them. An RTL8168H has completed descriptors
    /// whose buffers were not written, so a frame that completes after the
    /// run's read is not taken on it, but gets a read of its own. An empty look checks the link and
    /// the events as without the option, and ends the run. A chip that has
    /// once completed a descriptor without its frame goes back to a read per
    /// frame, and one with an NBASE PHY keeps its own cache
    /// ([`RuntimeLink::update`]). Sends are left alone: each one's read also
    /// keeps its doorbell apart from the one before, and Linux notes that
    /// this family loses doorbells rung too close together (`rtl_tx`).
    fn receive_frame<T>(
        &mut self,
        mut take: impl FnMut(&[u8]) -> T,
    ) -> Result<Option<T>, LinkError> {
        let run = self.link_per_run
            && !self.revision.nbase()
            && self.receive.misplaced == 0
            && self.receive.available();
        match run {
            true => self.update_link_for_run()?,
            false => {
                self.update_link()?;
            }
        }
        let frame = self.receive.receive_with(&mut take);
        self.leave_multiple_fetch();
        if frame.is_some() {
            self.jam.received(|| self.clock.now());
            return Ok(frame);
        }
        self.link.run = None;
        if run {
            // Completed descriptors, but none with a good frame: an empty
            // look like any other, which checks the link.
            self.update_link()?;
        }
        // rtl8169_interrupt acknowledges every event it read (rtl_ack_events
        // of the whole status), so the next frame or link change raises the
        // vector again. Among them are the receive ring's exhaustion and the
        // receive FIFO's overflow: an RTL8168H (XID 541) that had them left
        // pending received nothing more after a download's first burst. A
        // frame that arrived before the acknowledgement is in the ring.
        let hardware = Hardware::new(&self.device, &self.clock, self.revision, self.function);
        let pending = hardware.acknowledge();
        self.events.note(pending);
        if pending & LINK_CHANGE != 0 {
            self.link.last_phy_poll = None;
            self.update_link()?;
        }
        let mut frame = self.receive.receive_with(&mut take);
        self.leave_multiple_fetch();
        // Nothing at the driver's slot: the chip may have passed it and be
        // writing the slots after it (`Ring::follow_the_chip`).
        if frame.is_none() && self.receive.follow_the_chip() {
            frame = self.receive.receive_with(take);
            self.leave_multiple_fetch();
        }
        if frame.is_some() {
            self.jam.received(|| self.clock.now());
        } else if pending & RX_FIFO_OVERFLOW != 0
            && self.jam.overflowed(self.clock.now())
            && self.receive.device_owned() == DESCRIPTORS
        {
            self.restart();
        }
        Ok(frame)
    }

    /// Restarts a jammed chip ([`Jam`]) as Linux's `rtl_reset_work` does:
    /// its paths drained and the MAC reset ([`Hardware::stop`]), both rings
    /// as new, the MAC configured and started again. The PHY and its link
    /// stay. Only the revision seen to jam; one that does not stop is left
    /// as it is, as it may still write its rings.
    fn restart(&mut self) {
        self.jam.restarted();
        if self.revision.version != 46 || self.device.read32(TX_CONFIG) == u32::MAX {
            return;
        }
        let mut hardware = Hardware::new(&self.device, &self.clock, self.revision, self.function);
        if hardware.stop().is_err() {
            return;
        }
        self.receive.restart(true);
        self.transmit.restart(false);
        // The revision's start takes no firmware script.
        if hardware.configure_mac(None).is_ok()
            && publish(&hardware, &self.receive, &self.transmit, self.mac).is_ok()
            && self.signalled
        {
            hardware.interrupts_on(SIGNALLED_EVENTS);
        }
        // The next look at the link applies what its speed needs.
        self.link = RuntimeLink {
            reads: self.link.reads,
            ..RuntimeLink::default()
        };
    }

    /// Clears `RX_MULTI_EN` once, after the first completed descriptor
    /// whose own buffer the chip left unwritten ([`receive_config_for`]):
    /// the frames that follow arrive in the mode that received on such a
    /// chip. The receiver takes the change while it runs. The diagnostic
    /// line shows it as `rxconfig` and `misplaced`.
    fn leave_multiple_fetch(&mut self) {
        if self.fetch_left || self.receive.misplaced == 0 {
            return;
        }
        self.fetch_left = true;
        let config = self.device.read32(RX_CONFIG);
        let wanted = receive_config_for(self.revision.version, &self.receive);
        if config != u32::MAX && config & RX_MULTI_EN != wanted & RX_MULTI_EN {
            self.device.write32(RX_CONFIG, config & !RX_MULTI_EN);
        }
    }
}

#[cfg(test)]
mod tests;

impl From<pci::ConfigError> for Error {
    fn from(error: pci::ConfigError) -> Self {
        Self::Device(BlockError::Config(error))
    }
}
impl From<pci::CapabilityError> for Error {
    fn from(error: pci::CapabilityError) -> Self {
        Self::Device(BlockError::PciCapability(error))
    }
}

#[cfg(test)]
use crate::Clock;

//! Guest-physical apertures for a copy-only hosted Reims device.
//!
//! The host transport owns the outer PCI resources. The inner guest sees the
//! graphics registers below MSI-X, the command region and the doorbell pages.
//! MSI-X and the guest's own RAM have separate ownership and are not forwarded.
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::{
    Refusal,
    bus::{self, Access, AdvancePolicy, Bus, DeviceId, Direction, MapError, MmioDevice, MmioError, Width},
    interrupt::{AicInput, Wire},
};

/// Values from the Reims graphics wire and its C transport header.
const MAGIC: u64 = 1481000786;
const VERSION_OFFSET: u64 = 4;
/// Outer host wire versions this relay accepts. Comparing Reims vGPU `3731afd`
/// (wire v2) against `c3f4008` (wire v3, commit `1b8cf2f69`) shows identical
/// record sizes, register offsets and message numbers: only `RGFX_VERSION`
/// changed from `2` to `3`, while the v3 additions (`GUEST_BUNDLE` at 84,
/// `FEATURES_EXT` at 88, `DRIVER_FEATURES_EXT` at 92, and their messages) sit
/// at previously unused offsets or behind new feature bits.
pub const OUTER_VERSIONS: [u64; 2] = [2, 3];
/// Wire version reported to the inner ARM64 guest on reads of register 4.
/// Stage A keeps `2` for the existing wire-v2 guest kext and Metal bundle;
/// Stage B switches this single constant to `3` with the rebuilt guest driver.
pub const INNER_VERSION: u64 = 3;
const SURFACE_PAGES: u64 = 1;
const POOL_FEATURES_HI: u64 = (1 << 25) | (1 << 27);
const DOORBELL_PAGES_HI: u64 = 1 << (46 - 32);
pub const REGISTER_BYTES: u64 = 2048;
pub const REGION_BYTES: u64 = 1 << 30;
pub const DOORBELL_BYTES: u64 = 4 << 20;
/// Outer QEMU's hosted-only interrupt and RAM-map control registers in BAR4.
pub const HOST_RAM_GUEST_PA_LO_OFFSET: u64 = DOORBELL_BYTES - 0x2c;
pub const HOST_RAM_GUEST_PA_HI_OFFSET: u64 = DOORBELL_BYTES - 0x28;
pub const HOST_RAM_HOST_GPA_LO_OFFSET: u64 = DOORBELL_BYTES - 0x24;
pub const HOST_RAM_HOST_GPA_HI_OFFSET: u64 = DOORBELL_BYTES - 0x20;
pub const HOST_RAM_BYTES_LO_OFFSET: u64 = DOORBELL_BYTES - 0x1c;
pub const HOST_RAM_BYTES_HI_OFFSET: u64 = DOORBELL_BYTES - 0x18;
pub const HOST_RAM_CMD_OFFSET: u64 = DOORBELL_BYTES - 0x14;
pub const HOST_RAM_SIGNATURE_OFFSET: u64 = DOORBELL_BYTES - 0x10;
pub const HOST_RAM_SIGNATURE: u32 = 0x524d_4150;
pub const HOST_RAM_CMD_CLEAR: u32 = 1;
pub const HOST_RAM_CMD_ADD: u32 = 2;
pub const HOST_RAM_CMD_COMMIT: u32 = 3;
pub const HOST_CONTROL_MIN_OFFSET: u64 = HOST_RAM_GUEST_PA_LO_OFFSET;
pub const HOST_IRQ_SIGNATURE_OFFSET: u64 = DOORBELL_BYTES - 8;
pub const HOST_IRQ_GENERATION_OFFSET: u64 = DOORBELL_BYTES - 4;
pub const HOST_IRQ_SIGNATURE: u32 = 0x5249_5251;
/// Guest read returns the observed generation. A matching write acknowledges it.
pub const GUEST_IRQ_TOKEN: u64 = REGISTER_BYTES - 4;
const ARM_PAGE: u64 = 16 << 10;
// Adaptive host IRQ polling intervals in the guest system counter's 24 MHz ticks:
// 1.0 ms active cadence for 50 ms after activity or IRQ, decaying to 5.0 ms idle.
const ACTIVE_POLL_TICKS: u64 = 24_000;
const IDLE_POLL_TICKS: u64 = 120_000;
const ACTIVE_WINDOW_TICKS: u64 = 1_200_000;
const EVENT_SAFETY_POLL_TICKS: u64 = 2_400_000;

// Separate device offsets distinguish the three guest-physical mappings.
const REGION_OFFSET: u64 = 1 << 32;
const DOORBELL_OFFSET: u64 = 2 << 32;
const NAME: &str = "Reims hosted graphics";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bar {
    Registers,
    Region,
    Doorbells,
}

/// The service that owns the outer device's three BARs. Values occupy the low
/// bytes in little-endian order. Implementations must preserve the order in
/// which the bus calls them and use the publication semantics of the wire.
pub trait Transport {
    fn read(&mut self, bar: Bar, offset: u64, width: Width) -> Result<u64, Refusal>;
    fn write(&mut self, bar: Bar, offset: u64, width: Width, value: u64) -> Result<(), Refusal>;

    /// A wrapping counter published by the host after it writes completion
    /// data. None means the transport has no notification channel.
    fn interrupt_generation(&mut self) -> Result<Option<u32>, Refusal> {
        Ok(None)
    }

    /// True once the hosted translator has published its inner ARM64 DRAM map
    /// to outer QEMU via the RMAP mailbox, allowing zero-copy SURFACE_PAGES.
    fn guest_ram_mapped(&self) -> bool {
        false
    }

    /// True when host completion wakes arrive via an event interrupt rather
    /// than adaptive 1 ms / 5 ms polling.
    fn event_driven(&self) -> bool {
        false
    }

    /// Monotonic host interrupt signal count observed for this transport.
    fn signal_count(&self) -> u64 {
        0
    }
}

/// Snapshot of hosted Reims interrupt delivery across all four stages:
/// host signal wake -> host token poll -> AIC assertion -> guest token ACK.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IrqStats {
    pub event_driven: bool,
    pub seen: u32,
    pub polls: u64,
    pub msi_wakes: u64,
    pub fallback_polls: u64,
    pub injects: u64,
    pub coalesced: u64,
    pub token_reads: u64,
    pub acks: u64,
    pub stale_acks: u64,
    pub ack_lat_sum_ticks: u64,
    pub ack_lat_max_ticks: u64,
    pub ack_lat_samples: u64,
    pub first_inject_ticks: u64,
    pub first_ack_ticks: u64,
}

#[derive(Debug, Default)]
pub struct IrqMetrics {
    event_driven: AtomicBool,
    seen: AtomicU32,
    polls: AtomicU64,
    msi_wakes: AtomicU64,
    fallback_polls: AtomicU64,
    injects: AtomicU64,
    coalesced: AtomicU64,
    token_reads: AtomicU64,
    acks: AtomicU64,
    stale_acks: AtomicU64,
    ack_lat_sum_ticks: AtomicU64,
    ack_lat_max_ticks: AtomicU64,
    ack_lat_samples: AtomicU64,
    first_inject_ticks: AtomicU64,
    first_ack_ticks: AtomicU64,
}

impl IrqMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> IrqStats {
        IrqStats {
            event_driven: self.event_driven.load(Ordering::Relaxed),
            seen: self.seen.load(Ordering::Relaxed),
            polls: self.polls.load(Ordering::Relaxed),
            msi_wakes: self.msi_wakes.load(Ordering::Relaxed),
            fallback_polls: self.fallback_polls.load(Ordering::Relaxed),
            injects: self.injects.load(Ordering::Relaxed),
            coalesced: self.coalesced.load(Ordering::Relaxed),
            token_reads: self.token_reads.load(Ordering::Relaxed),
            acks: self.acks.load(Ordering::Relaxed),
            stale_acks: self.stale_acks.load(Ordering::Relaxed),
            ack_lat_sum_ticks: self.ack_lat_sum_ticks.load(Ordering::Relaxed),
            ack_lat_max_ticks: self.ack_lat_max_ticks.load(Ordering::Relaxed),
            ack_lat_samples: self.ack_lat_samples.load(Ordering::Relaxed),
            first_inject_ticks: self.first_inject_ticks.load(Ordering::Relaxed),
            first_ack_ticks: self.first_ack_ticks.load(Ordering::Relaxed),
        }
    }
}

/// The ARM guest's physical bases, aligned to its 16 KiB page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Apertures {
    pub registers: u64,
    pub region: u64,
    pub doorbells: u64,
}

impl Apertures {
    /// Place the 1 GiB region first, followed by the registers and doorbells.
    pub fn at(base: u64) -> Option<Self> {
        if base == 0 || !base.is_multiple_of(REGION_BYTES) {
            return None;
        }
        let registers = base.checked_add(REGION_BYTES)?;
        let doorbells = registers.checked_add(DOORBELL_BYTES)?;
        doorbells.checked_add(DOORBELL_BYTES)?;
        Some(Self { registers, region: base, doorbells })
    }

    /// Whether any of the device's three mappings intersects a RAM range.
    pub fn overlaps(self, start: u64, bytes: u64) -> bool {
        bytes != 0
            && [
                (self.registers, REGISTER_BYTES),
                (self.region, REGION_BYTES),
                (self.doorbells, DOORBELL_BYTES),
            ]
            .into_iter()
            .any(|(base, size)| {
                base < start.saturating_add(bytes) && start < base.saturating_add(size)
            })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum InstallError {
    Alignment,
    WireVersion,
    GuestRamFeatures,
    ControlGeometry,
    InterruptUnavailable,
    InterruptInput,
    Transport(Refusal),
    Mapping(MapError),
}

/// Check the outer device's protocol before exposing it to the ARM guest,
/// returning the outer wire version read from register 4.
pub fn validate_wire(transport: &mut impl Transport) -> Result<u64, InstallError> {
    let guest_ram_mapped = transport.guest_ram_mapped();
    let mut register =
        |offset| transport.read(Bar::Registers, offset, Width::Word).map_err(InstallError::Transport);
    if register(0)? != MAGIC {
        return Err(InstallError::WireVersion);
    }
    let version = register(VERSION_OFFSET)?;
    if !OUTER_VERSIONS.contains(&version) {
        return Err(InstallError::WireVersion);
    }
    let lo = register(8)?;
    let hi = register(12)?;
    if (!guest_ram_mapped && lo & SURFACE_PAGES != 0) || hi & POOL_FEATURES_HI != 0 {
        return Err(InstallError::GuestRamFeatures);
    }
    if hi & DOORBELL_PAGES_HI == 0 || register(20)? != REGION_BYTES || register(24)? != 0 {
        return Err(InstallError::ControlGeometry);
    }
    Ok(version)
}

/// Install the three ranges as one bus owner. The outer device must advertise
/// the command region and doorbells without importing the inner guest's RAM.
pub fn install(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, None, false, None)
}

/// Install the device with a level AIC input serviced through GUEST_IRQ_TOKEN.
pub fn install_with_interrupt(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
    input: AicInput,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, Some(input), false, None)
}

/// [`install_with_interrupt`] exporting live interrupt metrics.
pub fn install_with_interrupt_metrics(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
    input: AicInput,
    metrics: Arc<IrqMetrics>,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, Some(input), false, Some(metrics))
}

/// Install only registers and doorbells on the MMIO bus when BAR2 (the command
/// and allocation region) is mapped directly in guest physical RAM.
pub fn install_direct_region(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, None, true, None)
}

/// [`install_direct_region`] with a level AIC input serviced through GUEST_IRQ_TOKEN.
pub fn install_direct_region_with_interrupt(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
    input: AicInput,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, Some(input), true, None)
}

/// [`install_direct_region_with_interrupt`] exporting live interrupt metrics.
pub fn install_direct_region_with_interrupt_metrics(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
    input: AicInput,
    metrics: Arc<IrqMetrics>,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, Some(input), true, Some(metrics))
}

fn install_inner(
    bus: &mut Bus,
    addresses: Apertures,
    mut transport: impl Transport + 'static,
    input: Option<AicInput>,
    direct_region: bool,
    metrics: Option<Arc<IrqMetrics>>,
) -> Result<DeviceId, InstallError> {
    if [addresses.registers, addresses.region, addresses.doorbells]
        .into_iter()
        .any(|address| !address.is_multiple_of(ARM_PAGE))
    {
        return Err(InstallError::Alignment);
    }
    validate_wire(&mut transport)?;
    let irq = if let Some(input) = input {
        let seen = transport
            .interrupt_generation()
            .map_err(InstallError::Transport)?
            .ok_or(InstallError::InterruptUnavailable)?;
        let metrics = metrics.unwrap_or_else(|| Arc::new(IrqMetrics::new()));
        metrics
            .event_driven
            .store(transport.event_driven(), Ordering::Relaxed);
        metrics.seen.store(seen, Ordering::Relaxed);
        Some(Interrupt {
            input,
            seen,
            next_poll: 0,
            active_until: 0,
            last_signal: transport.signal_count(),
            pending: false,
            pending_since: 0,
            metrics,
        })
    } else {
        None
    };
    let device = Box::new(Device { transport, irq });
    if direct_region {
        bus.install(
            device,
            &[
                (addresses.registers, REGISTER_BYTES, 0),
                (addresses.doorbells, DOORBELL_BYTES, DOORBELL_OFFSET),
            ],
        )
        .map_err(InstallError::Mapping)
    } else {
        bus.install(
            device,
            &[
                (addresses.registers, REGISTER_BYTES, 0),
                (addresses.region, REGION_BYTES, REGION_OFFSET),
                (addresses.doorbells, DOORBELL_BYTES, DOORBELL_OFFSET),
            ],
        )
        .map_err(InstallError::Mapping)
    }
}

struct Device<T> {
    transport: T,
    irq: Option<Interrupt>,
}

struct Interrupt {
    input: AicInput,
    seen: u32,
    next_poll: u64,
    active_until: u64,
    last_signal: u64,
    pending: bool,
    pending_since: u64,
    metrics: Arc<IrqMetrics>,
}

fn register(offset: u64, width: Width, direction: Direction) -> Result<(Bar, u64), MmioError> {
    if (REGION_OFFSET..REGION_OFFSET + REGION_BYTES).contains(&offset) {
        return Ok((Bar::Region, offset - REGION_OFFSET));
    }
    if width == Width::Word {
        if offset < REGISTER_BYTES {
            return Ok((Bar::Registers, offset));
        }
        if (DOORBELL_OFFSET..DOORBELL_OFFSET + DOORBELL_BYTES).contains(&offset) {
            return Ok((Bar::Doorbells, offset - DOORBELL_OFFSET));
        }
    }
    Err(bus::refuse(
        NAME,
        offset,
        width,
        direction,
        "graphics registers and doorbells take 32-bit accesses",
    ))
}

impl<T: Transport + 'static> MmioDevice for Device<T> {
    fn name(&self) -> &'static str {
        NAME
    }

    fn advance_policy(&self) -> AdvancePolicy {
        if self.irq.is_some() {
            AdvancePolicy::Always
        } else {
            AdvancePolicy::Passive
        }
    }

    fn advance(&mut self, access: &mut Access<'_>) -> Result<Option<u64>, MmioError> {
        let Some(irq) = &mut self.irq else {
            return Ok(None);
        };
        let event_driven = self.transport.event_driven();
        irq.metrics
            .event_driven
            .store(event_driven, Ordering::Relaxed);
        let signals = self.transport.signal_count();
        let signal_bumped = event_driven && signals != irq.last_signal;
        let timer_due = access.now >= irq.next_poll;
        let should_poll = if event_driven {
            signal_bumped || timer_due
        } else {
            timer_due
        };
        if should_poll {
            irq.metrics.polls.fetch_add(1, Ordering::Relaxed);
            if event_driven {
                if signal_bumped {
                    irq.metrics.msi_wakes.fetch_add(1, Ordering::Relaxed);
                    irq.last_signal = signals;
                } else {
                    irq.metrics.fallback_polls.fetch_add(1, Ordering::Relaxed);
                }
            }
            let generation = self.transport.interrupt_generation().map_err(|error| {
                bus::refuse(NAME, GUEST_IRQ_TOKEN, Width::Word, Direction::Read, error)
            })?;
            let Some(generation) = generation else {
                return Err(bus::refuse(
                    NAME, GUEST_IRQ_TOKEN, Width::Word, Direction::Read,
                    "the host notification channel disappeared",
                ));
            };
            if generation != irq.seen {
                let delta = u64::from(generation.wrapping_sub(irq.seen));
                if irq.pending {
                    irq.metrics.coalesced.fetch_add(delta, Ordering::Relaxed);
                } else {
                    irq.metrics.injects.fetch_add(1, Ordering::Relaxed);
                    if delta > 1 {
                        irq.metrics.coalesced.fetch_add(delta - 1, Ordering::Relaxed);
                    }
                    irq.pending = true;
                    irq.pending_since = access.now;
                    let _ = irq.metrics.first_inject_ticks.compare_exchange(
                        0,
                        access.now.max(1),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                }
                irq.seen = generation;
                irq.metrics.seen.store(generation, Ordering::Relaxed);
                access.interrupts.set_level(Wire::Aic(irq.input), true);
                if !event_driven {
                    irq.active_until = access.now.saturating_add(ACTIVE_WINDOW_TICKS);
                }
            }
            if event_driven {
                irq.next_poll = access.now.saturating_add(EVENT_SAFETY_POLL_TICKS);
            } else {
                let interval = if access.now < irq.active_until {
                    ACTIVE_POLL_TICKS
                } else {
                    IDLE_POLL_TICKS
                };
                irq.next_poll = access.now.saturating_add(interval);
            }
        }
        Ok(Some(irq.next_poll))
    }

    fn read(&mut self, offset: u64, width: Width, _: &mut Access<'_>) -> Result<u64, MmioError> {
        let (bar, at) = register(offset, width, Direction::Read)?;
        if bar == Bar::Registers && at == VERSION_OFFSET {
            return Ok(INNER_VERSION);
        }
        if let Some(irq) = &self.irq
            && bar == Bar::Registers
            && at == GUEST_IRQ_TOKEN
        {
            irq.metrics.token_reads.fetch_add(1, Ordering::Relaxed);
            return Ok(u64::from(irq.seen));
        }
        self.transport
            .read(bar, at, width)
            .map_err(|error| bus::refuse(NAME, offset, width, Direction::Read, error))
    }

    fn write(
        &mut self,
        offset: u64,
        width: Width,
        value: u64,
        access: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        let (bar, at) = register(offset, width, Direction::Write)?;
        if let Some(irq) = &mut self.irq
            && bar == Bar::Registers
            && at == GUEST_IRQ_TOKEN
        {
            if value as u32 == irq.seen {
                access.interrupts.set_level(Wire::Aic(irq.input), false);
                irq.metrics.acks.fetch_add(1, Ordering::Relaxed);
                let _ = irq.metrics.first_ack_ticks.compare_exchange(
                    0,
                    access.now.max(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                if irq.pending {
                    let lat = access.now.saturating_sub(irq.pending_since);
                    irq.metrics.ack_lat_sum_ticks.fetch_add(lat, Ordering::Relaxed);
                    irq.metrics.ack_lat_max_ticks.fetch_max(lat, Ordering::Relaxed);
                    irq.metrics.ack_lat_samples.fetch_add(1, Ordering::Relaxed);
                    irq.pending = false;
                }
                if !self.transport.event_driven() {
                    irq.active_until = access.now.saturating_add(ACTIVE_WINDOW_TICKS);
                }
            } else {
                irq.metrics.stale_acks.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(());
        }
        let event_driven = self.transport.event_driven();
        self.transport
            .write(bar, at, width, value)
            .map_err(|error| bus::refuse(NAME, offset, width, Direction::Write, error))?;
        if matches!(bar, Bar::Doorbells | Bar::Registers)
            && !event_driven
            && let Some(irq) = &mut self.irq
        {
            irq.active_until = access.now.saturating_add(ACTIVE_WINDOW_TICKS);
            irq.next_poll = irq.next_poll.min(access.now.saturating_add(ACTIVE_POLL_TICKS));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupt::InterruptLatch;
    use alloc::{rc::Rc, vec::Vec};
    use core::cell::{Cell, RefCell};

    const ADDRESSES: Apertures = Apertures {
        registers: 0x2000_0000,
        region: 0x4000_0000,
        doorbells: 0x8040_0000,
    };

    type Reads = Rc<RefCell<Vec<(Bar, u64, Width)>>>;
    type Writes = Rc<RefCell<Vec<(Bar, u64, Width, u64)>>>;

    struct FakeHost {
        version: u64,
        surface_pages: bool,
        reads: Reads,
        writes: Writes,
        generation: Option<Rc<Cell<u32>>>,
    }

    impl Transport for FakeHost {
        fn read(&mut self, bar: Bar, offset: u64, width: Width) -> Result<u64, Refusal> {
            self.reads.borrow_mut().push((bar, offset, width));
            Ok(match (bar, offset) {
                (Bar::Registers, 0) => MAGIC,
                (Bar::Registers, 4) => self.version,
                (Bar::Registers, 8) => u64::from(self.surface_pages),
                (Bar::Registers, 12) => DOORBELL_PAGES_HI,
                (Bar::Registers, 20) => REGION_BYTES,
                (Bar::Region, 256) => 0x4433_2211,
                _ => 0,
            })
        }

        fn write(&mut self, bar: Bar, offset: u64, width: Width, value: u64) -> Result<(), Refusal> {
            self.writes.borrow_mut().push((bar, offset, width, value));
            Ok(())
        }

        fn interrupt_generation(&mut self) -> Result<Option<u32>, Refusal> {
            Ok(self.generation.as_deref().map(Cell::get))
        }
    }

    #[test]
    fn forwards_the_three_graphics_apertures_excluding_outer_msix() {
        let writes = Writes::default();
        let mut bus = Bus::new();
        let host = FakeHost {
            version: INNER_VERSION,
            surface_pages: false,
            reads: Reads::default(),
            writes: Rc::clone(&writes),
            generation: None,
        };
        install(&mut bus, ADDRESSES, host).unwrap();
        let mut interrupts = InterruptLatch::new();
        let mut access = Access::new(0, 0, &mut interrupts);
        assert_eq!(bus.read(ADDRESSES.registers, Width::Word, &mut access), Ok(MAGIC));
        assert_eq!(bus.read(ADDRESSES.region + 256, Width::Word, &mut access), Ok(0x4433_2211));
        assert!(bus.write(ADDRESSES.registers + 32, Width::Word, 0, &mut access).is_ok());
        assert!(bus.write(ADDRESSES.region + 8, Width::Double, 16, &mut access).is_ok());
        assert!(bus.write(ADDRESSES.doorbells + ARM_PAGE, Width::Word, 5, &mut access).is_ok());
        assert!(matches!(
            bus.write(ADDRESSES.registers + REGISTER_BYTES, Width::Word, 0, &mut access),
            Err(MmioError::Unmapped { .. })
        ));
        assert!(matches!(
            bus.write(ADDRESSES.doorbells, Width::Byte, 1, &mut access),
            Err(MmioError::Unsupported { .. })
        ));
        assert_eq!(
            &*writes.borrow(),
            &[
                (Bar::Registers, 32, Width::Word, 0),
                (Bar::Region, 8, Width::Double, 16),
                (Bar::Doorbells, ARM_PAGE, Width::Word, 5),
            ]
        );
    }

    #[test]
    fn accepts_outer_wire_v3_and_tells_the_guest_the_inner_version() {
        for outer in OUTER_VERSIONS {
            let mut host = FakeHost {
                version: outer,
                surface_pages: false,
                reads: Reads::default(),
                writes: Writes::default(),
                generation: None,
            };
            assert_eq!(validate_wire(&mut host), Ok(outer));
            let mut bus = Bus::new();
            install(&mut bus, ADDRESSES, host).unwrap();
            let mut interrupts = InterruptLatch::new();
            let mut access = Access::new(0, 0, &mut interrupts);
            assert_eq!(
                bus.read(ADDRESSES.registers + VERSION_OFFSET, Width::Word, &mut access),
                Ok(INNER_VERSION)
            );
        }
    }

    #[test]
    fn refuses_unsupported_outer_wire_versions_before_mapping_any_aperture() {
        for unsupported in [0, 1, 4, u32::MAX as u64] {
            let mut host = FakeHost {
                version: unsupported,
                surface_pages: false,
                reads: Reads::default(),
                writes: Writes::default(),
                generation: None,
            };
            assert_eq!(validate_wire(&mut host), Err(InstallError::WireVersion));
            let mut bus = Bus::new();
            assert_eq!(install(&mut bus, ADDRESSES, host), Err(InstallError::WireVersion));
            assert_eq!(bus.name_at(ADDRESSES.registers), None);
            assert_eq!(bus.name_at(ADDRESSES.region), None);
            assert_eq!(bus.name_at(ADDRESSES.doorbells), None);
        }
    }

    #[test]
    fn answers_version_register_reads_locally_without_reaching_the_transport() {
        let reads = Reads::default();
        let writes = Writes::default();
        let mut bus = Bus::new();
        let host = FakeHost {
            version: 3,
            surface_pages: false,
            reads: Rc::clone(&reads),
            writes: Rc::clone(&writes),
            generation: None,
        };
        install(&mut bus, ADDRESSES, host).unwrap();
        reads.borrow_mut().clear();

        let mut interrupts = InterruptLatch::new();
        let mut access = Access::new(0, 0, &mut interrupts);
        assert_eq!(
            bus.read(ADDRESSES.registers + VERSION_OFFSET, Width::Word, &mut access),
            Ok(INNER_VERSION)
        );
        assert!(matches!(
            bus.read(ADDRESSES.registers + VERSION_OFFSET, Width::Byte, &mut access),
            Err(MmioError::Unsupported { .. })
        ));
        assert!(reads.borrow().is_empty());

        // Writes to register 4 continue to pass through to the outer read-only register.
        assert_eq!(
            bus.write(ADDRESSES.registers + VERSION_OFFSET, Width::Word, 0, &mut access),
            Ok(())
        );
        assert_eq!(
            &*writes.borrow(),
            &[(Bar::Registers, VERSION_OFFSET, Width::Word, 0)]
        );
    }

    #[test]
    fn refuses_outer_ram_features_and_conflicts_before_mapping_any_aperture() {
        let mut bus = Bus::new();
        let host = |surface_pages| FakeHost {
            version: INNER_VERSION,
            surface_pages,
            reads: Reads::default(),
            writes: Writes::default(),
            generation: None,
        };
        assert_eq!(install(&mut bus, ADDRESSES, host(true)), Err(InstallError::GuestRamFeatures));
        assert_eq!(bus.name_at(ADDRESSES.registers), None);
        let conflict = Apertures { doorbells: ADDRESSES.region, ..ADDRESSES };
        assert_eq!(
            install(&mut bus, conflict, host(false)),
            Err(InstallError::Mapping(MapError::ProposedOverlap))
        );
        assert_eq!(bus.name_at(ADDRESSES.registers), None);
        assert_eq!(bus.name_at(ADDRESSES.region), None);
    }

    #[test]
    fn a_stale_irq_ack_keeps_an_observed_completion_pending() {
        let generation = Rc::new(Cell::new(u32::MAX));
        let mut bus = Bus::new();
        let input = AicInput::new(0, 740);
        let host = FakeHost {
            version: INNER_VERSION,
            surface_pages: false,
            reads: Reads::default(),
            writes: Writes::default(),
            generation: Some(Rc::clone(&generation)),
        };
        install_with_interrupt(&mut bus, ADDRESSES, host, input).unwrap();
        let mut latch = InterruptLatch::new();
        let token = ADDRESSES.registers + GUEST_IRQ_TOKEN;
        let mut access = Access::new(0, 0, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(IDLE_POLL_TICKS)));
        assert!(latch.take_aic_inputs().is_empty());

        generation.set(0);
        let first_irq = IDLE_POLL_TICKS;
        let mut access = Access::new(0, first_irq, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(first_irq + ACTIVE_POLL_TICKS)));
        assert_eq!(bus.read(token, Width::Word, &mut access), Ok(0));
        assert_eq!(latch.take_aic_inputs().as_slice(), &[(input, true)]);

        generation.set(1);
        let second_irq = first_irq + ACTIVE_POLL_TICKS;
        let mut access = Access::new(0, second_irq, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(second_irq + ACTIVE_POLL_TICKS)));
        bus.write(token, Width::Word, 0, &mut access).unwrap();
        assert!(latch.take_aic_inputs().is_empty());

        let mut access = Access::new(0, second_irq, &mut latch);
        bus.write(token, Width::Word, 1, &mut access).unwrap();
        assert_eq!(latch.take_aic_inputs().as_slice(), &[(input, false)]);
    }

    #[test]
    fn adaptive_irq_polling_runs_1ms_active_and_decays_to_5ms_idle() {
        let generation = Rc::new(Cell::new(0));
        let mut bus = Bus::new();
        let input = AicInput::new(0, 740);
        let host = FakeHost {
            version: INNER_VERSION,
            surface_pages: false,
            reads: Reads::default(),
            writes: Writes::default(),
            generation: Some(Rc::clone(&generation)),
        };
        install_with_interrupt(&mut bus, ADDRESSES, host, input).unwrap();
        let mut latch = InterruptLatch::new();

        // Initially idle: 5 ms cadence.
        let mut access = Access::new(0, 0, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(IDLE_POLL_TICKS)));

        // A doorbell write pulls next_poll in to 1 ms and opens the 50 ms active window.
        let doorbell_at = 10_000;
        let mut access = Access::new(0, doorbell_at, &mut latch);
        bus.write(ADDRESSES.doorbells + ARM_PAGE, Width::Word, 1, &mut access).unwrap();
        assert_eq!(bus.advance(&mut access), Ok(Some(doorbell_at + ACTIVE_POLL_TICKS)));

        // Stays at 1 ms cadence throughout the active window.
        let mut t = doorbell_at + ACTIVE_POLL_TICKS;
        while t < doorbell_at + ACTIVE_WINDOW_TICKS {
            let mut access = Access::new(0, t, &mut latch);
            assert_eq!(bus.advance(&mut access), Ok(Some(t + ACTIVE_POLL_TICKS)));
            t += ACTIVE_POLL_TICKS;
        }

        // At active_until (50 ms elapsed), cadence decays back to 5 ms idle.
        let mut access = Access::new(0, doorbell_at + ACTIVE_WINDOW_TICKS, &mut latch);
        assert_eq!(
            bus.advance(&mut access),
            Ok(Some(doorbell_at + ACTIVE_WINDOW_TICKS + IDLE_POLL_TICKS))
        );

        // An observed IRQ generation change also switches back to 1 ms cadence.
        let irq_at = doorbell_at + ACTIVE_WINDOW_TICKS + IDLE_POLL_TICKS;
        generation.set(1);
        let mut access = Access::new(0, irq_at, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(irq_at + ACTIVE_POLL_TICKS)));
        assert_eq!(latch.take_aic_inputs().as_slice(), &[(input, true)]);
    }

    #[test]
    fn event_driven_waits_for_signal_or_safety_timer_and_tracks_metrics() {
        struct EventHost {
            generation: Rc<Cell<u32>>,
            signals: Rc<Cell<u64>>,
            polls: Rc<Cell<u64>>,
        }
        impl Transport for EventHost {
            fn read(&mut self, bar: Bar, offset: u64, _: Width) -> Result<u64, Refusal> {
                match (bar, offset) {
                    (Bar::Registers, 0) => Ok(MAGIC),
                    (Bar::Registers, 4) => Ok(INNER_VERSION),
                    (Bar::Registers, 8) => Ok(0),
                    (Bar::Registers, 12) => Ok(DOORBELL_PAGES_HI),
                    (Bar::Registers, 20) => Ok(REGION_BYTES),
                    (Bar::Registers, 24) => Ok(0),
                    _ => Ok(0),
                }
            }
            fn write(&mut self, _: Bar, _: u64, _: Width, _: u64) -> Result<(), Refusal> {
                Ok(())
            }
            fn interrupt_generation(&mut self) -> Result<Option<u32>, Refusal> {
                self.polls.set(self.polls.get() + 1);
                Ok(Some(self.generation.get()))
            }
            fn event_driven(&self) -> bool {
                true
            }
            fn signal_count(&self) -> u64 {
                self.signals.get()
            }
        }

        let mut bus = Bus::new();
        let input = AicInput::new(0, 45);
        let generation = Rc::new(Cell::new(0));
        let signals = Rc::new(Cell::new(0));
        let polls = Rc::new(Cell::new(0));
        let metrics = Arc::new(IrqMetrics::new());
        let host = EventHost {
            generation: generation.clone(),
            signals: signals.clone(),
            polls: polls.clone(),
        };
        install_with_interrupt_metrics(&mut bus, ADDRESSES, host, input, metrics.clone()).unwrap();
        let mut latch = InterruptLatch::new();

        // Install read generation once; at t=0 timer_due fires initial safety poll -> next_poll = 100 ms.
        assert_eq!(polls.get(), 1);
        let mut access = Access::new(0, 0, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(EVENT_SAFETY_POLL_TICKS)));
        assert_eq!(polls.get(), 2);

        // Doorbell write in event-driven mode does not shrink next_poll to 1 ms.
        let mut access = Access::new(0, 10_000, &mut latch);
        bus.write(ADDRESSES.doorbells + ARM_PAGE, Width::Word, 1, &mut access).unwrap();
        assert_eq!(bus.advance(&mut access), Ok(Some(EVENT_SAFETY_POLL_TICKS)));
        assert_eq!(polls.get(), 2);

        // Signal bump triggers immediate poll even far before EVENT_SAFETY_POLL_TICKS.
        generation.set(2);
        signals.set(1);
        let irq_at = 25_000;
        let mut access = Access::new(0, irq_at, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(irq_at + EVENT_SAFETY_POLL_TICKS)));
        assert_eq!(polls.get(), 3);
        assert_eq!(latch.take_aic_inputs().as_slice(), &[(input, true)]);

        // Guest reads token, writes stale ack, then writes matching ack.
        let ack_at = 27_400;
        let mut access = Access::new(0, ack_at, &mut latch);
        assert_eq!(bus.read(ADDRESSES.registers + GUEST_IRQ_TOKEN, Width::Word, &mut access), Ok(2));
        bus.write(ADDRESSES.registers + GUEST_IRQ_TOKEN, Width::Word, 1, &mut access).unwrap();
        assert!(latch.take_aic_inputs().is_empty());
        let mut access = Access::new(0, ack_at, &mut latch);
        bus.write(ADDRESSES.registers + GUEST_IRQ_TOKEN, Width::Word, 2, &mut access).unwrap();
        assert_eq!(latch.take_aic_inputs().as_slice(), &[(input, false)]);

        let stats = metrics.snapshot();
        assert!(stats.event_driven);
        assert_eq!(stats.seen, 2);
        assert_eq!(stats.polls, 2);
        assert_eq!(stats.msi_wakes, 1);
        assert_eq!(stats.fallback_polls, 1);
        assert_eq!(stats.injects, 1);
        assert_eq!(stats.coalesced, 1);
        assert_eq!(stats.token_reads, 1);
        assert_eq!(stats.acks, 1);
        assert_eq!(stats.stale_acks, 1);
        assert_eq!(stats.ack_lat_samples, 1);
        assert_eq!(stats.ack_lat_sum_ticks, 2_400);
        assert_eq!(stats.ack_lat_max_ticks, 2_400);
        assert_eq!(stats.first_inject_ticks, irq_at);
        assert_eq!(stats.first_ack_ticks, ack_at);
    }
}

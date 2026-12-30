//! Host PCI access for the copy-only Reims ARM64 transport.
use super::{NativeServices, services::claim_unmastered};
use crate::bus::{
    irq::MsiMessage,
    mmio::owned::Mapping,
    pci::{self, Address, Function, owned::OwnedConfig, requester::preparation::Attachment},
};
use core::ptr::NonNull;
use stela_contracts::{
    Refusal,
    bus::Width,
    refuse,
    reims_hosted::{
        self, Bar, DOORBELL_BYTES, HOST_CONTROL_MIN_OFFSET, HOST_IRQ_GENERATION_OFFSET,
        HOST_IRQ_SIGNATURE, HOST_IRQ_SIGNATURE_OFFSET, HOST_RAM_BYTES_HI_OFFSET,
        HOST_RAM_BYTES_LO_OFFSET, HOST_RAM_CMD_ADD, HOST_RAM_CMD_CLEAR, HOST_RAM_CMD_COMMIT,
        HOST_RAM_CMD_OFFSET, HOST_RAM_GUEST_PA_HI_OFFSET, HOST_RAM_GUEST_PA_LO_OFFSET,
        HOST_RAM_HOST_GPA_HI_OFFSET, HOST_RAM_HOST_GPA_LO_OFFSET, HOST_RAM_SIGNATURE,
        HOST_RAM_SIGNATURE_OFFSET, REGION_BYTES, REGISTER_BYTES, Transport,
    },
};

pub const VENDOR: u16 = 0x1234;
pub const DEVICE: u16 = 0x5247;
// The physical BAR includes MSI-X data above the wire's register window.
const REGISTER_BAR_BYTES: u64 = 4096;

/// The host function and its uncached BAR mappings. The original PCI owner
/// keeps bus mastering sealed off. MSI-X is not part of this transport.
#[derive(Clone, Copy)]
pub struct GpuSignal {
    pub message: MsiMessage,
    pub counter: fn() -> u64,
}

pub struct PciTransport {
    registers: Mapping,
    region: Option<Mapping>,
    region_base: u64,
    doorbells: Mapping,
    hosted_irq: bool,
    guest_ram_mapped: bool,
    wire_version: u64,
    event_signal: Option<fn() -> u64>,
    _attachment: Option<Attachment>,
    _function: Function<OwnedConfig>,
}

impl PciTransport {
    pub fn open(services: &dyn NativeServices, address: Address) -> Result<Self, Refusal> {
        Self::open_inner(services, address, None, None)
    }

    pub fn open_with_signal(
        services: &dyn NativeServices,
        address: Address,
        signal: Option<GpuSignal>,
    ) -> Result<Self, Refusal> {
        Self::open_inner(services, address, None, signal)
    }

    /// Open the host PCI function while leaving BAR2 unmapped in the uncached
    /// MMIO aperture because the loader already mapped BAR2 write-back into
    /// guest physical RAM at `expected_region`.
    pub fn open_direct_region(
        services: &dyn NativeServices,
        address: Address,
        expected_region: u64,
    ) -> Result<Self, Refusal> {
        Self::open_inner(services, address, Some(expected_region), None)
    }

    pub fn open_direct_region_with_signal(
        services: &dyn NativeServices,
        address: Address,
        expected_region: u64,
        signal: Option<GpuSignal>,
    ) -> Result<Self, Refusal> {
        Self::open_inner(services, address, Some(expected_region), signal)
    }

    fn open_inner(
        services: &dyn NativeServices,
        address: Address,
        direct_region: Option<u64>,
        signal: Option<GpuSignal>,
    ) -> Result<Self, Refusal> {
        let (attachment, mut function) = if signal.is_some() {
            let preparing = services
                .prepare_requester(address)
                .map_err(|error| refuse!("Reims PCI preparation: {error}", %error))?;
            // SAFETY: Bus Master, MSI, MSI-X, and INTx are disabled while
            // parked; hosted Reims performs no DMA or MSI-X before guest
            // doorbells are written after device attachment.
            let bound = unsafe { preparing.acknowledge_quiescence() }
                .finalize()
                .map_err(|failure| {
                    let error = failure.error;
                    core::mem::forget(failure);
                    refuse!("Reims PCI requester bind: {error}", %error)
                })?;
            (Some(bound.attachment), bound.requester.into_function())
        } else {
            let requester = claim_unmastered(services, address)
                .map_err(|error| refuse!("Reims PCI ownership: {error}", %error))?;
            (None, requester.into_function())
        };
        if function.vendor != VENDOR || function.device != DEVICE {
            return Err(refuse!("Reims PCI identity changed after enumeration"));
        }
        let bars = function.bars().map_err(|error| refuse!("Reims PCI BARs: {error}", %error))?;
        let memory = |index: usize, bytes: u64| {
            let Some(bar @ pci::Bar::Memory { .. }) = bars[index] else {
                return Err(refuse!("Reims PCI BAR {index} is not memory", index));
            };
            let span = bar
                .memory()
                .ok_or_else(|| refuse!("Reims PCI BAR {index} is unassigned", index))?;
            if span.start == 0 || span.end - span.start != bytes {
                return Err(refuse!("Reims PCI BAR {index} has unexpected geometry", index));
            }
            Ok((bar, span.start))
        };
        let (registers, _) = memory(0, REGISTER_BAR_BYTES)?;
        let (region_bar, region_base) = memory(2, REGION_BYTES)?;
        let (doorbells, _) = memory(4, DOORBELL_BYTES)?;
        let map = |index, bar| {
            services
                .map_bar(address, bar)
                .map_err(|error| refuse!("Reims PCI BAR {index}: {error}", index, %error))
        };
        let registers = map(0, registers)?;
        let region = match direct_region {
            Some(expected) => {
                if region_base != expected {
                    return Err(refuse!(
                        "Reims PCI BAR 2 moved after firmware capture ({region_base:#x} != {expected:#x})",
                        region_base,
                        expected
                    ));
                }
                None
            }
            None => Some(map(2, region_bar)?),
        };
        let doorbells = map(4, doorbells)?;
        function
            .enable_polled_decode()
            .map_err(|error| refuse!("Reims PCI memory decoding: {error}", ?error))?;
        let hosted_irq = doorbells
            .read32(HOST_IRQ_SIGNATURE_OFFSET as usize)
            .map_err(|error| refuse!("Reims host IRQ signature: {error}", ?error))?
            == HOST_IRQ_SIGNATURE;
        let event_signal = if let Some(GpuSignal { message, counter }) = signal {
            if !hosted_irq {
                return Err(refuse!("Reims host IRQ signature absent for MSI-X event mode"));
            }
            let interrupts = function
                .interrupts()
                .map_err(|error| refuse!("Reims PCI interrupts: {error}", ?error))?;
            let msix = interrupts
                .msix
                .ok_or_else(|| refuse!("Reims PCI device lacks MSI-X capability"))?;
            if msix.table_bar != 0
                || msix.vectors < 1
                || u64::from(msix.table_offset) < REGISTER_BYTES
                || u64::from(msix.table_offset).saturating_add(16) > REGISTER_BAR_BYTES
            {
                return Err(refuse!("Reims PCI MSI-X table geometry unsupported"));
            }
            let table_offset = msix.table_offset as usize;
            function
                .enable_bus_master()
                .map_err(|error| refuse!("Reims PCI bus master: {error}", ?error))?;
            function
                .enable_msix(msix, || {
                    let map_err = |_| crate::block::BlockError::Protocol("Reims MSI-X table write");
                    registers.write32(table_offset, message.address as u32).map_err(map_err)?;
                    registers
                        .write32(table_offset + 4, (message.address >> 32) as u32)
                        .map_err(map_err)?;
                    registers.write32(table_offset + 8, message.data).map_err(map_err)?;
                    registers.write32(table_offset + 12, 0).map_err(map_err)?;
                    Ok(())
                })
                .map_err(|error| refuse!("Reims PCI MSI-X enable: {error}", ?error))?;
            Some(counter)
        } else {
            None
        };
        let mut transport = Self {
            registers,
            region,
            region_base,
            doorbells,
            hosted_irq,
            guest_ram_mapped: false,
            wire_version: 0,
            event_signal,
            _attachment: attachment,
            _function: function,
        };
        transport.wire_version = reims_hosted::validate_wire(&mut transport)
            .map_err(|error| refuse!("Reims graphics wire: {error}", ?error))?;
        Ok(transport)
    }

    /// Outer wire version read from register 4 when the transport opened.
    pub fn wire_version(&self) -> u64 {
        self.wire_version
    }

    /// Verify the mapped wire and report its outer wire version and host
    /// apertures in a diagnostic boot.
    pub fn probe_wire(
        services: &dyn NativeServices,
        address: Address,
    ) -> Result<(u64, [u64; 3]), Refusal> {
        let mut transport = Self::open(services, address)?;
        let version = transport.wire_version;
        let bases = transport.bases();
        if let Some(region) = &mut transport.region {
            // SAFETY: this transport has only read its wire registers; no
            // driver, callback or raw pointer can still access the mapping.
            unsafe { region.retire() }
                .map_err(|error| refuse!("retire Reims PCI BAR: {error}", ?error))?;
        }
        for mapping in [&mut transport.doorbells, &mut transport.registers] {
            // SAFETY: this transport has only read its wire registers; no
            // driver, callback or raw pointer can still access the mapping.
            unsafe { mapping.retire() }
                .map_err(|error| refuse!("retire Reims PCI BAR: {error}", ?error))?;
        }
        bases.map(|bases| (version, bases))
    }

    /// Verify the mapped wire and report its host apertures in a diagnostic boot.
    pub fn probe(services: &dyn NativeServices, address: Address) -> Result<[u64; 3], Refusal> {
        Self::probe_wire(services, address).map(|(_, bases)| bases)
    }

    pub fn bases(&self) -> Result<[u64; 3], Refusal> {
        let base = |mapping: &Mapping| {
            mapping
                .physical_span()
                .map(|span| span.start())
                .map_err(|error| refuse!("Reims PCI BAR mapping: {error}", ?error))
        };
        let region = match &self.region {
            Some(mapping) => base(mapping)?,
            None => self.region_base,
        };
        Ok([base(&self.registers)?, region, base(&self.doorbells)?])
    }

    /// Publish the inner ARM64 guest DRAM `(guest_pa, host_gpa, bytes)` ranges to
    /// outer QEMU's `reims-graphics-pci` BAR4 RMAP mailbox to enable zero-copy
    /// `RGFX_FEATURE_SURFACE_PAGES`. Returns `Ok(None)` on older QEMU without RMAP.
    pub fn publish_guest_ram(&mut self, ranges: &[(u64, u64, u64)]) -> Result<Option<u32>, Refusal> {
        let sig = self
            .doorbells
            .read32(HOST_RAM_SIGNATURE_OFFSET as usize)
            .map_err(|error| refuse!("Reims RMAP signature: {error}", ?error))?;
        if sig != HOST_RAM_SIGNATURE {
            return Ok(None);
        }
        let write32 = |off: u64, val: u32| -> Result<(), Refusal> {
            self.doorbells
                .write32(off as usize, val)
                .map_err(|error| refuse!("Reims RMAP write: {error}", ?error))
        };
        write32(HOST_RAM_CMD_OFFSET, HOST_RAM_CMD_CLEAR)?;
        for &(guest_pa, host_gpa, bytes) in ranges {
            if bytes == 0 {
                continue;
            }
            write32(HOST_RAM_GUEST_PA_LO_OFFSET, guest_pa as u32)?;
            write32(HOST_RAM_GUEST_PA_HI_OFFSET, (guest_pa >> 32) as u32)?;
            write32(HOST_RAM_HOST_GPA_LO_OFFSET, host_gpa as u32)?;
            write32(HOST_RAM_HOST_GPA_HI_OFFSET, (host_gpa >> 32) as u32)?;
            write32(HOST_RAM_BYTES_LO_OFFSET, bytes as u32)?;
            write32(HOST_RAM_BYTES_HI_OFFSET, (bytes >> 32) as u32)?;
            write32(HOST_RAM_CMD_OFFSET, HOST_RAM_CMD_ADD)?;
        }
        write32(HOST_RAM_CMD_OFFSET, HOST_RAM_CMD_COMMIT)?;
        let committed = self
            .doorbells
            .read32(HOST_RAM_CMD_OFFSET as usize)
            .map_err(|error| refuse!("Reims RMAP status: {error}", ?error))?;
        self.guest_ram_mapped = committed > 0;
        Ok(Some(committed))
    }

    fn address(&self, bar: Bar, offset: u64, width: Width) -> Result<NonNull<u8>, Refusal> {
        let (mapping, limit) = match bar {
            Bar::Registers => (&self.registers, REGISTER_BYTES),
            Bar::Region => (
                self.region
                    .as_ref()
                    .ok_or_else(|| refuse!("Reims PCI BAR 2 is direct-mapped RAM"))?,
                REGION_BYTES,
            ),
            Bar::Doorbells => (&self.doorbells, DOORBELL_BYTES),
        };
        let bytes = width.bytes();
        if !offset.is_multiple_of(bytes)
            || offset.checked_add(bytes).is_none_or(|end| end > limit)
            || (bar != Bar::Region && width != Width::Word)
        {
            return Err(refuse!("Reims PCI access outside its aligned aperture"));
        }
        mapping
            .address(offset as usize, bytes as usize)
            .map_err(|error| refuse!("Reims PCI BAR access: {error}", ?error))
    }
}

impl Transport for PciTransport {
    fn read(&mut self, bar: Bar, offset: u64, width: Width) -> Result<u64, Refusal> {
        let address = self.address(bar, offset, width)?;
        if bar == Bar::Doorbells && offset >= HOST_CONTROL_MIN_OFFSET {
            return Ok(0);
        }
        // SAFETY: the live uncached mapping covers this naturally aligned
        // access. The transport has the only owner that can access the BAR.
        Ok(unsafe {
            match width {
                Width::Byte => u64::from(address.read_volatile()),
                Width::Half => u64::from(u16::from_le(address.cast::<u16>().read_volatile())),
                Width::Word => u64::from(u32::from_le(address.cast::<u32>().read_volatile())),
                Width::Double => u64::from_le(address.cast::<u64>().read_volatile()),
            }
        })
    }

    fn write(&mut self, bar: Bar, offset: u64, width: Width, value: u64) -> Result<(), Refusal> {
        if bar == Bar::Doorbells && offset >= HOST_CONTROL_MIN_OFFSET {
            return Ok(());
        }
        let address = self.address(bar, offset, width)?;
        // SAFETY: as for read; the uncached x86 mapping orders the accesses
        // to the ring before a subsequent MMIO doorbell.
        unsafe {
            match width {
                Width::Byte => address.write_volatile(value as u8),
                Width::Half => address.cast::<u16>().write_volatile((value as u16).to_le()),
                Width::Word => address.cast::<u32>().write_volatile((value as u32).to_le()),
                Width::Double => address.cast::<u64>().write_volatile(value.to_le()),
            }
        }
        Ok(())
    }

    fn interrupt_generation(&mut self) -> Result<Option<u32>, Refusal> {
        if !self.hosted_irq {
            return Ok(None);
        }
        self.doorbells
            .read32(HOST_IRQ_GENERATION_OFFSET as usize)
            .map(Some)
            .map_err(|error| refuse!("Reims host IRQ generation: {error}", ?error))
    }

    fn guest_ram_mapped(&self) -> bool {
        self.guest_ram_mapped
    }

    fn event_driven(&self) -> bool {
        self.event_signal.is_some()
    }

    fn signal_count(&self) -> u64 {
        self.event_signal.map_or(0, |counter| counter())
    }
}

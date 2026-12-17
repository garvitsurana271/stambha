//! The function a root port's link reaches: its configuration space, its
//! BAR registers and the MSI it raises.
use super::config::ConfigSpace;
use alloc::boxed::Box;
use core::any::Any;
use stela_contracts::Refusal;
use stela_contracts::bus::Width;

/// Host memory as a function's DMA reaches it: I/O addresses through the
/// port's DART stream.
pub trait HostMemory {
    fn read(&mut self, iova: u64, buffer: &mut [u8]) -> Result<(), Refusal>;
    fn write(&mut self, iova: u64, data: &[u8]) -> Result<(), Refusal>;
}

impl HostMemory for stela_contracts::dma::Port<'_, '_> {
    fn read(&mut self, iova: u64, buffer: &mut [u8]) -> Result<(), Refusal> {
        stela_contracts::dma::Port::read(self, iova, buffer).map_err(|error| {
            stela_contracts::refuse!("PCIe DMA read at {iova:#x}: {error}", iova, ?error)
        })
    }
    fn write(&mut self, iova: u64, data: &[u8]) -> Result<(), Refusal> {
        stela_contracts::dma::Port::write(self, iova, data).map_err(|error| {
            stela_contracts::refuse!("PCIe DMA write at {iova:#x}: {error}", iova, ?error)
        })
    }
}

/// A PCIe function behind a root port.
pub trait Function: Any {
    fn config(&self) -> &ConfigSpace;
    fn config_mut(&mut self) -> &mut ConfigSpace;
    /// A read of `width` at `offset` in BAR `bar`.
    fn bar_read(&mut self, bar: usize, offset: u64, width: Width) -> Result<u64, Refusal>;
    /// A write of `width` at `offset` in BAR `bar`.
    fn bar_write(
        &mut self,
        bar: usize,
        offset: u64,
        width: Width,
        value: u64,
    ) -> Result<(), Refusal>;
    /// Whether the function sends an interrupt message (MSI) now; asking
    /// takes it.
    fn take_message(&mut self) -> bool {
        false
    }
    /// PERST#, a link down or a Function Level Reset its configuration space
    /// initiated reset the function to its power-on state.
    fn reset(&mut self) {}
    /// The machine's counter at the transfer about to ask
    /// [`Function::pending`], for a function that paces its work.
    fn note_time(&mut self, _now: u64) {}
    /// Whether the function has DMA work for [`Function::service`].
    fn pending(&self) -> bool {
        false
    }
    /// Run the function's DMA work, reaching host memory through `memory`.
    fn service(&mut self, _memory: &mut dyn HostMemory) -> Result<(), Refusal> {
        Ok(())
    }
    /// A one-line identity for the boot log.
    fn describe(&self) -> &'static str;
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// QEMU's PCI test device identity (`1b36:0005`, `hw/misc/pci-testdev.c`,
/// `PCI_DEVICE_ID_REDHAT_TEST`), a vendor and device no macOS driver
/// matches, with the unassigned class 0xff (PCI Code and ID Assignment 1.11
/// §1.19). M0 presents it so that macOS's own PCIe stack trains the link and
/// enumerates a function, and no Wi-Fi driver binds.
pub const PLACEHOLDER_VENDOR: u16 = 0x1b36;
pub const PLACEHOLDER_DEVICE: u16 = 0x0005;
/// Its one 16 KiB memory BAR.
pub const PLACEHOLDER_BAR_BYTES: u64 = 0x4000;

/// The neutral function of `--wifi-native-port`: a header, power
/// management, one MSI and a PCI Express endpoint capability, and a BAR that
/// reads 0 and keeps no writes. Nothing in it starts work.
pub struct Placeholder {
    config: Box<ConfigSpace>,
}

impl Placeholder {
    pub fn new() -> Self {
        Self {
            config: Self::power_on(),
        }
    }

    fn power_on() -> Box<ConfigSpace> {
        let mut config =
            ConfigSpace::new(PLACEHOLDER_VENDOR, PLACEHOLDER_DEVICE, 0, 0xff_0000, false);
        config.bar(
            0,
            super::config::Bar {
                size: PLACEHOLDER_BAR_BYTES,
                wide: false,
                prefetchable: false,
            },
        );
        config.power_management(None, 0x40);
        config.msi(Some(0x40), 0x50);
        config.express(Some(0x50), 0x70, 0, 2, 0);
        // Link status: generation 2, x1.
        config.set16(0x70 + 0x12, 2 | 1 << 4);
        config
    }
}

impl Default for Placeholder {
    fn default() -> Self {
        Self::new()
    }
}

impl Function for Placeholder {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }
    fn bar_read(&mut self, _: usize, _: u64, _: Width) -> Result<u64, Refusal> {
        Ok(0)
    }
    fn bar_write(&mut self, _: usize, _: u64, _: Width, _: u64) -> Result<(), Refusal> {
        Ok(())
    }
    fn reset(&mut self) {
        self.config = Self::power_on();
    }
    fn describe(&self) -> &'static str {
        "placeholder 1b36:0005 class ff0000"
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

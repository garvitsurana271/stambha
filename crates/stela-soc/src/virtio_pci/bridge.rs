//! Single-function ECAM root for a reserved, exclusively owned queue window.
//! The board supplies ECAM and MMIO ranges, DART stream and dedicated AIC line.
//! This is not a model of the T8112 port training or power registers.
use super::{Backend, Error, Function, Result, address};
#[cfg(any(test, feature = "virtio-pci-probe"))]
pub mod probe;
#[cfg(any(test, feature = "j473-pcie"))]
pub mod j473;
#[cfg(any(test, feature = "vma2-pcie"))]
pub mod vma2;
use stela_contracts::{
    dma::Port,
    interrupt::{AicInput, InterruptSink, Wire},
};

pub struct Root<B> {
    function: Function,
    backend: B,
    irq: AicInput,
    level: bool,
    stream: usize,
    window: u64,
    failed: bool,
}

const SIZE: usize = 4096;
impl<B: Backend> Root<B> {
    pub fn new(
        function: Function,
        backend: B,
        irq: AicInput,
        stream: usize,
        window: u64,
    ) -> Result<Self> {
        if window % SIZE as u64 != 0 || window.checked_add(SIZE as u64).is_none() {
            return Err(Error::Dma);
        }
        Ok(Self {
            function,
            backend,
            irq,
            level: false,
            stream,
            window,
            failed: false,
        })
    }

    fn route(&mut self, sink: &mut dyn InterruptSink) {
        let asserted = self.function.interrupt();
        if asserted != self.level {
            sink.set_level(Wire::Aic(self.irq), asserted);
            self.level = asserted;
        }
    }

    /// One bus, device zero, function zero. Other BDFs return all ones.
    pub fn ecam(
        &mut self,
        offset: usize,
        width: usize,
        write: Option<u32>,
        sink: &mut dyn InterruptSink,
    ) -> Result<u32> {
        if offset >= 1 << 20 || !matches!(width, 1 | 2 | 4) || offset % width != 0 {
            return Err(Error::Access);
        }
        if offset >= 4096 {
            return Ok(u32::MAX >> ((4 - width) * 8));
        }
        if offset >= 256 {
            return Ok(0);
        }
        if let Some(value) = write {
            self.function.config_write(offset, width, value)?;
            self.route(sink);
            Ok(0)
        } else {
            self.function.config_read(offset, width)
        }
    }

    /// PCI memory addresses after outbound translation. DMA uses the
    /// caller's IOMMU for both directions, never a fallback physical port.
    pub fn mmio(
        &mut self,
        pci: u64,
        width: usize,
        write: Option<u32>,
        port: &mut Port<'_, '_>,
    ) -> Result<u32> {
        let off = self.function.decode(pci, width).ok_or(Error::Access)?;
        let result = if let Some(value) = write {
            if self.function.bar_write(off, width, value)? {
                if self.failed || port.stream != self.stream {
                    return Err(Error::State);
                }
                if let Err(e) = self.transfer(port) {
                    // A partial DMA write or a backend side effect must not be replayed.
                    self.failed = true;
                    self.function.common[20] |= 64;
                    self.function.isr |= 2;
                    self.route(port.access.interrupts);
                    return Err(e);
                }
            } else if (off, width, value) == (20, 1, 0) {
                self.failed = false;
            }
            0
        } else {
            self.function.bar_read(off, width)?
        };
        self.route(port.access.interrupts);
        Ok(result)
    }

    fn transfer(&mut self, port: &mut Port<'_, '_>) -> Result<()> {
        // The entire page belongs to this queue, not arbitrary guest RAM.
        // Serialize the producer with the doorbell until publication finishes.
        let mut page = vec![0; SIZE];
        port.read(self.window, &mut page).map_err(|_| Error::Dma)?;
        port.check(self.window, SIZE, true)
            .map_err(|_| Error::Dma)?;
        let mut next = page.clone();
        let count = self
            .function
            .service(self.window, &mut next, &mut self.backend)?;
        if count == 0 {
            return Ok(());
        }
        // service validated the whole used ring. Publish its index last.
        let idx = (address(&self.function.common, 48) - self.window) as usize + 2;
        for range in [0..idx, idx + 2..SIZE] {
            let mut i = range.start;
            while i < range.end {
                if next[i] == page[i] {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < range.end && next[i] != page[i] {
                    i += 1;
                }
                port.write(self.window + start as u64, &next[start..i])
                    .map_err(|_| Error::Dma)?;
            }
        }
        port.write(self.window + idx as u64, &next[idx..idx + 2])
            .map_err(|_| Error::Dma)
    }
}

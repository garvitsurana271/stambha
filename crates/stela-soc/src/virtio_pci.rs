//! Device side of a modern PCI function (OASIS Virtio 1.2 §§2, 3, 4.1).
//! One split queue, optional block size for storage, level INTx. The caller owns the
//! PCI root, interrupt routing and a pre-translated exclusive DMA aperture.
//! No function is installed by default. No Apple protocol is assumed.

use core::ops::Range;
pub mod bridge;
#[cfg(any(test, feature = "j473-pcie", feature = "vma2-pcie"))]
mod live;

#[cfg(test)]
#[path = "virtio_pci/tests.rs"]
mod tests;

const MAX: u16 = 64;
const BAR_SIZE: u32 = 4096;
const READY: u8 = 15;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Access,
    State,
    Queue,
    Dma,
    Backend,
}

type Result<T> = core::result::Result<T, Error>;

fn region(base: u64, len: usize, addr: u64, size: usize, align: u64) -> Result<Range<usize>> {
    if addr % align != 0 || addr.checked_add(size as u64).is_none() {
        return Err(Error::Dma);
    }
    let start =
        usize::try_from(addr.checked_sub(base).ok_or(Error::Dma)?).map_err(|_| Error::Dma)?;
    let end = start
        .checked_add(size)
        .filter(|e| *e <= len)
        .ok_or(Error::Dma)?;
    Ok(start..end)
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// One bounded request/reply exchange. Return the number of bytes produced.
pub trait Backend {
    fn exchange(&mut self, request: &[u8], reply: &mut [u8]) -> Result<usize>;
}

pub struct Function {
    config: [u8; 256],
    common: [u8; 56],
    features: [u32; 2],
    consumed: u16,
    isr: u8,
}

fn word(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn dword(data: &[u8], offset: usize) -> u32 {
    u32::from(word(data, offset)) | (u32::from(word(data, offset + 2)) << 16)
}

fn address(data: &[u8], offset: usize) -> u64 {
    u64::from(dword(data, offset)) | (u64::from(dword(data, offset + 4)) << 32)
}

fn read(data: &[u8], offset: usize, width: usize) -> Result<u32> {
    if !matches!(width, 1 | 2 | 4) || offset % width != 0 {
        return Err(Error::Access);
    }
    let mut bytes = [0; 4];
    bytes[..width].copy_from_slice(
        data.get(offset..offset.saturating_add(width))
            .ok_or(Error::Access)?,
    );
    Ok(u32::from_le_bytes(bytes))
}

impl Function {
    /// Process at most one queue's worth of pending chains. The caller must
    /// exclude concurrent access to this mapping for the duration of the call.
    /// This initial backend accepts one readable and/or one writable segment.
    pub fn service(
        &mut self,
        base: u64,
        mem: &mut [u8],
        backend: &mut impl Backend,
    ) -> Result<u16> {
        if self.common[20] != READY || self.config[4] & 6 != 6 {
            return Err(Error::State);
        }
        let n = word(&self.common, 24);
        let map = |offset, size, align| {
            region(base, mem.len(), address(&self.common, offset), size, align)
        };
        let desc = map(32, 16 * usize::from(n), 16)?;
        let avail = map(40, 6 + 2 * usize::from(n), 2)?;
        let used = map(48, 6 + 8 * usize::from(n), 4)?;
        if overlaps(&desc, &avail) || overlaps(&desc, &used) || overlaps(&avail, &used) {
            return Err(Error::Queue);
        }
        let pending = word(mem, avail.start + 2).wrapping_sub(self.consumed);
        if pending > n {
            return Err(Error::Queue);
        }
        for _ in 0..pending {
            let slot = usize::from(self.consumed % n);
            let head = word(mem, avail.start + 4 + 2 * slot);
            let mut id = head;
            let mut input = 0..0;
            let mut output = 0..0;
            loop {
                if id >= n {
                    return Err(Error::Queue);
                }
                let p = desc.start + 16 * usize::from(id);
                let flags = word(mem, p + 12);
                let buf = region(
                    base,
                    mem.len(),
                    address(mem, p),
                    dword(mem, p + 8) as usize,
                    1,
                )?;
                if buf.is_empty() || [&desc, &avail, &used].iter().any(|r| overlaps(r, &buf)) {
                    return Err(Error::Dma);
                }
                match flags {
                    0 | 1 if input.is_empty() => input = buf,
                    2 if !overlaps(&input, &buf) => output = buf,
                    _ => return Err(Error::Queue),
                }
                if flags & 1 == 0 {
                    break;
                }
                id = word(mem, p + 14);
                if id >= n || word(mem, desc.start + 16 * usize::from(id) + 12) != 2 {
                    return Err(Error::Queue);
                }
            }
            // Split the exclusive borrow without constructing guest pointers.
            let capacity = output.len();
            let written = if input.end <= output.start {
                let (r, w) = mem.split_at_mut(output.start);
                backend.exchange(&r[input], &mut w[..capacity])?
            } else {
                let (w, r) = mem.split_at_mut(input.start);
                backend.exchange(&r[..input.len()], &mut w[output])?
            };
            if written > capacity {
                return Err(Error::Backend);
            }
            let p = used.start + 4 + 8 * slot;
            mem[p..p + 4].copy_from_slice(&u32::from(head).to_le_bytes());
            mem[p + 4..p + 8].copy_from_slice(&(written as u32).to_le_bytes());
            self.consumed = self.consumed.wrapping_add(1);
            mem[used.start + 2..used.start + 4].copy_from_slice(&self.consumed.to_le_bytes());
            if word(mem, avail.start) & 1 == 0 {
                self.isr |= 1;
            }
        }
        Ok(pending)
    }

    /// Standard modern virtio PCI IDs, not vendor-specific aliases.
    pub fn new(device_type: u8) -> Result<Self> {
        if !(1..=63).contains(&device_type) {
            return Err(Error::Access);
        }
        let mut config = [0; 256];
        config[..2].copy_from_slice(&0x1af4u16.to_le_bytes());
        config[2..4].copy_from_slice(&(0x1040 + u16::from(device_type)).to_le_bytes());
        config[6] = 0x10; // capabilities list
        config[8] = 1;
        config[11] = 0xff; // unclassified
        config[0x34] = 0x40;
        config[0x3d] = 1; // INTA
        for (p, next, len, kind, offset, size) in [
            (0x40, 0x50, 16, 1, 0u32, 56u32),
            (0x50, 0x64, 20, 2, 0x100, 2),
            (0x64, 0, 16, 3, 0x200, 1),
        ] {
            config[p..p + 4].copy_from_slice(&[9, next, len, kind]);
            config[p + 8..p + 12].copy_from_slice(&offset.to_le_bytes());
            config[p + 12..p + 16].copy_from_slice(&size.to_le_bytes());
        }
        let mut f = Self {
            config,
            common: [0; 56],
            features: [0; 2],
            consumed: 0,
            isr: 0,
        };
        f.reset();
        Ok(f)
    }

    fn reset(&mut self) {
        self.common.fill(0);
        self.common[16..18].fill(0xff); // no MSI-X
        self.common[18] = 1;
        self.common[24..26].copy_from_slice(&MAX.to_le_bytes());
        self.common[26..28].fill(0xff);
        self.features = [0; 2];
        self.consumed = 0;
        self.isr = 0;
    }

    pub fn config_read(&self, offset: usize, width: usize) -> Result<u32> {
        let mut cfg = self.config;
        if self.interrupt() {
            cfg[6] |= 8;
        }
        read(&cfg, offset, width)
    }

    pub fn config_write(&mut self, offset: usize, width: usize, value: u32) -> Result<()> {
        read(&self.config, offset, width)?;
        match (offset, width) {
            (4, 2 | 4) => {
                self.config[4..6].copy_from_slice(&((value as u16) & 0x406).to_le_bytes())
            }
            (16, 4) => {
                self.config[16..20].copy_from_slice(&(value & !(BAR_SIZE - 1)).to_le_bytes())
            }
            (0x3c, 1) => self.config[0x3c] = value as u8,
            _ => (), // read-only and unimplemented BARs
        }
        Ok(())
    }

    pub fn interrupt(&self) -> bool {
        self.isr != 0 && self.config[5] & 4 == 0
    }

    /// Decode an address in PCI memory space after the bridge's translation.
    /// Reject unassigned windows, overflow and accesses crossing BAR0.
    pub fn decode(&self, pci_address: u64, width: usize) -> Option<usize> {
        let bar = dword(&self.config, 16);
        if self.config[4] & 2 == 0 || bar == 0 || !matches!(width, 1 | 2 | 4) {
            return None;
        }
        let offset = usize::try_from(pci_address.checked_sub(u64::from(bar))?).ok()?;
        (offset % width == 0 && offset.checked_add(width)? <= BAR_SIZE as usize).then_some(offset)
    }

    fn optional_features(&self) -> u32 {
        // VIRTIO_BLK_F_BLK_SIZE only for the VMApple storage function.
        if self.config[..4] == 0x1a00106bu32.to_le_bytes() { 1 << 6 } else { 0 }
    }

    /// BAR-relative accesses after address decoding by the parent bus.
    pub fn bar_read(&mut self, offset: usize, width: usize) -> Result<u32> {
        if self.config[4] & 2 == 0 {
            return Err(Error::State);
        }
        match (offset, width) {
            (4, 4) => Ok(match dword(&self.common, 0) {
                0 => self.optional_features(),
                1 => 1, // VERSION_1
                _ => 0,
            }),
            (12, 4) => Ok(self
                .features
                .get(dword(&self.common, 8) as usize)
                .copied()
                .unwrap_or(0)),
            (0x200, 1) => Ok(u32::from(core::mem::take(&mut self.isr))),
            (24..=55, _) if word(&self.common, 22) != 0 => Err(Error::Queue),
            _ => read(&self.common, offset, width),
        }
    }

    /// A true return asks the bus to run service() on the guest aperture.
    pub fn bar_write(&mut self, offset: usize, width: usize, value: u32) -> Result<bool> {
        if self.config[4] & 2 == 0 {
            return Err(Error::State);
        }
        let status = self.common[20];
        if (offset, width) == (0x100, 2) {
            if status != READY || value != 0 || self.config[4] & 4 == 0 {
                return Err(Error::State);
            }
            return Ok(true);
        }
        read(&self.common, offset, width)?;
        match (offset, width) {
            (20, 1) => match (status, value) {
                (_, 0) => self.reset(),
                (0, 1) | (1, 3) => self.common[20] = value as u8,
                (3, 11) if self.features[1] == 1 && self.features[0] & !self.optional_features() == 0 => self.common[20] = 11,
                (3, 11) => (), // reject unsupported bits by clearing FEATURES_OK
                (11, 15) if word(&self.common, 28) == 1 => self.common[20] = READY,
                (_, v) if v <= 255 && v & 128 != 0 => self.common[20] = status | 128,
                (_, v) if v == u32::from(status) => (),
                _ => return Err(Error::State),
            },
            (0 | 8, 4) | (22, 2) => {
                self.common[offset..offset + width].copy_from_slice(&value.to_le_bytes()[..width])
            }
            (12, 4) if status == 3 => {
                let i = dword(&self.common, 8) as usize;
                *self.features.get_mut(i).ok_or(Error::Access)? = value;
            }
            _ if status != 11 || word(&self.common, 22) != 0 || word(&self.common, 28) != 0 => {
                return Err(Error::State);
            }
            (24, 2) if value.is_power_of_two() && value <= u32::from(MAX) => {
                self.common[24..26].copy_from_slice(&(value as u16).to_le_bytes())
            }
            (32..=52, 4) => self.common[offset..offset + 4].copy_from_slice(&value.to_le_bytes()),
            (28, 2) if value == 1 => self.common[28] = 1,
            _ => return Err(Error::Access),
        }
        Ok(false)
    }
}

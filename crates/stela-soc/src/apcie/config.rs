//! PCI configuration spaces: 4 KiB of bytes with a write mask and a
//! write-one-to-clear mask per byte, which is all a function's header and
//! capabilities need ([PCI Local Bus 3.0] §6, [PCIe Base 4.0] §7).
//!
//! BARs are sized the PCI way: their address bits below the BAR's size are
//! not writable, so software that writes all-ones reads back the size mask
//! (PCI 3.0 §6.2.5.1). The low bits are the BAR's fixed type flags.
use alloc::boxed::Box;
use stela_contracts::bus::Width;

/// Bytes of one function's configuration space (PCIe extended space).
pub const BYTES: usize = 0x1000;

pub const VENDOR: u16 = 0x00;
pub const COMMAND: u16 = 0x04;
pub const STATUS: u16 = 0x06;
pub const REVISION: u16 = 0x08;
pub const HEADER_TYPE: u16 = 0x0e;
pub const BAR0: u16 = 0x10;
pub const PRIMARY_BUS: u16 = 0x18;
pub const SECONDARY_BUS: u16 = 0x19;
pub const SUBORDINATE_BUS: u16 = 0x1a;
pub const CAPABILITIES: u16 = 0x34;
/// Command register: memory space enable.
pub const COMMAND_MEMORY: u16 = 1 << 1;
/// Command register: bus master enable.
pub const COMMAND_MASTER: u16 = 1 << 2;
/// Status register: the function has a capability list.
const STATUS_CAPABILITIES: u16 = 1 << 4;

/// Capability IDs (PCI 3.0 Appendix H).
pub const CAP_PM: u8 = 0x01;
pub const CAP_MSI: u8 = 0x05;
pub const CAP_EXPRESS: u8 = 0x10;

/// One memory BAR: its size and whether it is 64-bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bar {
    pub size: u64,
    pub wide: bool,
    pub prefetchable: bool,
}

/// A function's configuration space.
#[derive(Clone)]
pub struct ConfigSpace {
    bytes: [u8; BYTES],
    writable: [u8; BYTES],
    clear: [u8; BYTES],
    bars: [Option<Bar>; 6],
    msi: Option<u16>,
    express: Option<u16>,
}

/// PCI Express device capabilities: Function Level Reset capability
/// ([PCIe Base 4.0] §7.5.3.3).
const DEVICE_CAPABILITIES_FLR: u32 = 1 << 28;
/// PCI Express device control: Initiate Function Level Reset, which always
/// reads zero (§7.5.3.4).
const DEVICE_CONTROL_FLR: u16 = 1 << 15;

impl core::fmt::Debug for ConfigSpace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ConfigSpace")
            .field("vendor", &self.read16(VENDOR))
            .field("device", &self.read16(VENDOR + 2))
            .finish()
    }
}

impl ConfigSpace {
    /// A function with `vendor`:`device`, `revision` and 24-bit `class`;
    /// `bridge` selects a type 1 header. Command bits for memory, bus
    /// mastering, parity, SERR and INTx disable are writable, the status
    /// error bits clear by writing one.
    pub fn new(vendor: u16, device: u16, revision: u8, class: u32, bridge: bool) -> Box<Self> {
        let mut space = Box::new(Self {
            bytes: [0; BYTES],
            writable: [0; BYTES],
            clear: [0; BYTES],
            bars: [None; 6],
            msi: None,
            express: None,
        });
        space.set16(VENDOR, vendor);
        space.set16(VENDOR + 2, device);
        space.set32(REVISION, u32::from(revision) | class << 8);
        space.set8(HEADER_TYPE, u8::from(bridge));
        space.writable16(COMMAND, 0x0546);
        space.clear16(STATUS, 0xf900);
        // Cache line size and latency timer.
        space.writable16(0x0c, 0xffff);
        // Interrupt line.
        space.writable8(0x3c, 0xff);
        space
    }

    pub fn set8(&mut self, offset: u16, value: u8) {
        self.bytes[usize::from(offset)] = value;
    }
    pub fn set16(&mut self, offset: u16, value: u16) {
        let at = usize::from(offset);
        self.bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    pub fn set32(&mut self, offset: u16, value: u32) {
        let at = usize::from(offset);
        self.bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    pub fn writable8(&mut self, offset: u16, mask: u8) {
        self.writable[usize::from(offset)] = mask;
    }
    pub fn writable16(&mut self, offset: u16, mask: u16) {
        let at = usize::from(offset);
        self.writable[at..at + 2].copy_from_slice(&mask.to_le_bytes());
    }
    pub fn writable32(&mut self, offset: u16, mask: u32) {
        let at = usize::from(offset);
        self.writable[at..at + 4].copy_from_slice(&mask.to_le_bytes());
    }
    /// Every byte of `[start, end)` reads back what was written.
    pub fn writable_range(&mut self, start: u16, end: u16) {
        self.writable[usize::from(start)..usize::from(end)].fill(0xff);
    }
    pub fn clear16(&mut self, offset: u16, mask: u16) {
        let at = usize::from(offset);
        self.clear[at..at + 2].copy_from_slice(&mask.to_le_bytes());
    }
    pub fn clear32(&mut self, offset: u16, mask: u32) {
        let at = usize::from(offset);
        self.clear[at..at + 4].copy_from_slice(&mask.to_le_bytes());
    }

    pub fn read8(&self, offset: u16) -> u8 {
        self.bytes[usize::from(offset)]
    }
    pub fn read16(&self, offset: u16) -> u16 {
        let at = usize::from(offset);
        u16::from_le_bytes([self.bytes[at], self.bytes[at + 1]])
    }
    pub fn read32(&self, offset: u16) -> u32 {
        let at = usize::from(offset);
        u32::from_le_bytes(self.bytes[at..at + 4].try_into().expect("four bytes"))
    }

    /// A naturally aligned read of `width` (1, 2 or 4 bytes).
    pub fn read(&self, offset: u16, width: Width) -> u32 {
        match width {
            Width::Byte => u32::from(self.read8(offset)),
            Width::Half => u32::from(self.read16(offset & !1)),
            _ => self.read32(offset & !3),
        }
    }

    /// A naturally aligned write of `width`: writable bits take the value,
    /// write-one-to-clear bits clear where it has ones, the rest stay.
    pub fn write(&mut self, offset: u16, width: Width, value: u32) {
        let (offset, bytes) = match width {
            Width::Byte => (offset, 1),
            Width::Half => (offset & !1, 2),
            _ => (offset & !3, 4),
        };
        for index in 0..bytes {
            let at = usize::from(offset) + index;
            let byte = (value >> (8 * index)) as u8;
            let writable = self.writable[at];
            let clear = self.clear[at] & byte;
            self.bytes[at] = (self.bytes[at] & !writable | byte & writable) & !clear;
        }
    }

    /// Declare memory BAR `index` of `bar.size` bytes (a power of two of at
    /// least 16). A 64-bit BAR also takes the next register for its high
    /// half.
    pub fn bar(&mut self, index: usize, bar: Bar) {
        assert!(bar.size.is_power_of_two() && bar.size >= 16 && index < 6);
        let offset = BAR0 + 4 * index as u16;
        let flags = if bar.wide { 0x4 } else { 0 } | if bar.prefetchable { 0x8 } else { 0 };
        self.set32(offset, flags);
        self.writable32(offset, (!(bar.size - 1) as u32) & 0xffff_fff0);
        if bar.wide {
            self.writable32(offset + 4, (!(bar.size - 1) >> 32) as u32);
        }
        self.bars[index] = Some(bar);
    }

    /// The PCI address BAR `index` decodes, when it is a declared BAR.
    pub fn bar_address(&self, index: usize) -> Option<(u64, u64)> {
        let bar = self.bars.get(index).copied().flatten()?;
        let offset = BAR0 + 4 * index as u16;
        let low = u64::from(self.read32(offset) & 0xffff_fff0);
        let high = if bar.wide {
            u64::from(self.read32(offset + 4)) << 32
        } else {
            0
        };
        Some((high | low, bar.size))
    }

    /// The BAR and offset an access at PCI address `address` reaches, when
    /// memory decoding is on and a BAR holds a nonzero address.
    pub fn decode(&self, address: u64) -> Option<(usize, u64)> {
        if self.read16(COMMAND) & COMMAND_MEMORY == 0 {
            return None;
        }
        (0..6).find_map(|index| {
            let (base, size) = self.bar_address(index)?;
            (base != 0 && (base..base + size).contains(&address)).then(|| (index, address - base))
        })
    }

    /// Chain a capability of `id` at `offset` after the previous one (or the
    /// header's pointer for the first) and mark the status bit.
    pub fn capability(&mut self, previous: Option<u16>, offset: u16, id: u8) {
        match previous {
            None => self.set8(CAPABILITIES, offset as u8),
            Some(previous) => self.set8(previous + 1, offset as u8),
        }
        self.set8(offset, id);
        let status = self.read16(STATUS);
        self.set16(STATUS, status | STATUS_CAPABILITIES);
    }

    /// A power-management capability at `offset` (version 1.2, D0 and D3hot)
    /// whose power state and PME bits software sets.
    pub fn power_management(&mut self, previous: Option<u16>, offset: u16) {
        self.capability(previous, offset, CAP_PM);
        self.set16(offset + 2, 0x0003);
        self.writable16(offset + 4, 0x0103);
        self.clear16(offset + 4, 0x8000);
    }

    /// A 64-bit MSI capability at `offset` with one message.
    pub fn msi(&mut self, previous: Option<u16>, offset: u16) {
        self.capability(previous, offset, CAP_MSI);
        self.set16(offset + 2, 1 << 7);
        self.writable16(offset + 2, 0x0071);
        self.writable32(offset + 4, 0xffff_fffc);
        self.writable32(offset + 8, 0xffff_ffff);
        self.writable16(offset + 12, 0xffff);
        self.msi = Some(offset);
    }

    /// The MSI data the function sends, when software enabled its MSI.
    pub fn msi_data(&self) -> Option<u16> {
        let offset = self.msi?;
        (self.read16(offset + 2) & 1 != 0).then(|| self.read16(offset + 12))
    }

    /// A PCI Express capability (version 2) at `offset` for a port of
    /// `kind` (0 endpoint, 4 root port) on a x1 link of generation `speed`.
    /// Device and link control are writable; `link_status` is set by the
    /// owner. A root port also has writable root control and reports data
    /// link layer active in its link status (`port` numbers it).
    pub fn express(&mut self, previous: Option<u16>, offset: u16, kind: u16, speed: u32, port: u8) {
        self.capability(previous, offset, CAP_EXPRESS);
        self.express = Some(offset);
        self.set16(offset + 2, 0x0002 | kind << 4);
        // Device capabilities: 256-byte max payload, role-based errors.
        self.set32(offset + 4, 0x0000_8001);
        self.writable16(offset + 8, 0x7fff);
        self.clear16(offset + 10, 0x000f);
        // Link capabilities: speed, x1, ASPM L0s and L1, data link layer
        // active reporting (root ports), port number.
        let active = if kind == 4 { 1 << 20 } else { 0 };
        self.set32(
            offset + 12,
            speed | 1 << 4 | 3 << 10 | active | u32::from(port) << 24,
        );
        self.writable16(offset + 16, 0x0fff);
        self.clear16(offset + 18, 0xc000);
        if kind == 4 {
            self.writable16(offset + 0x1c, 0x001f);
            self.clear32(offset + 0x20, 1 << 16);
        }
        self.writable16(offset + 0x28, 0xffff);
        // Link capabilities 2: every speed up to `speed`.
        self.set32(offset + 0x2c, ((1 << (speed + 1)) - 2) & 0xfe);
        self.writable16(offset + 0x30, 0xffff);
    }

    /// Advertise Function Level Reset in the PCI Express capability.
    pub fn function_level_reset_capable(&mut self) {
        let offset = self.express.expect("an Express capability") + 4;
        self.set32(offset, self.read32(offset) | DEVICE_CAPABILITIES_FLR);
    }

    /// Whether a write of `value` (`width` at `offset`) initiates a Function
    /// Level Reset: it sets device control's Initiate FLR and the function
    /// advertises the capability. The bit itself is never kept.
    pub fn initiates_flr(&self, offset: u16, width: Width, value: u32) -> bool {
        let Some(express) = self.express else {
            return false;
        };
        if self.read32(express + 4) & DEVICE_CAPABILITIES_FLR == 0 {
            return false;
        }
        let (start, bytes) = match width {
            Width::Byte => (offset, 1),
            Width::Half => (offset & !1, 2),
            _ => (offset & !3, 4),
        };
        let byte = express + 8 + 1;
        (start..start + bytes).contains(&byte)
            && (value >> (8 * (byte - start))) as u8 & (DEVICE_CONTROL_FLR >> 8) as u8 != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bar_reads_back_its_size_mask_and_decodes_when_memory_is_on() {
        let mut space = ConfigSpace::new(0x14e4, 0x4433, 3, 0x02_8000, false);
        space.bar(
            0,
            Bar {
                size: 0x8000,
                wide: true,
                prefetchable: false,
            },
        );
        space.write(BAR0, Width::Word, 0xffff_ffff);
        space.write(BAR0 + 4, Width::Word, 0xffff_ffff);
        assert_eq!(space.read(BAR0, Width::Word), 0xffff_8004);
        assert_eq!(space.read(BAR0 + 4, Width::Word), 0xffff_ffff);
        space.write(BAR0, Width::Word, 0xc010_0000);
        space.write(BAR0 + 4, Width::Word, 0);
        assert_eq!(space.decode(0xc010_0010), None, "memory decoding is off");
        space.write(COMMAND, Width::Half, u32::from(COMMAND_MEMORY));
        assert_eq!(space.decode(0xc010_0010), Some((0, 0x10)));
        assert_eq!(space.decode(0xc010_8000), None);
    }

    #[test]
    fn read_only_bytes_keep_and_status_errors_clear_by_writing_one() {
        let mut space = ConfigSpace::new(0x106b, 0x100c, 1, 0x06_0400, true);
        space.write(VENDOR, Width::Word, 0);
        assert_eq!(space.read(VENDOR, Width::Word), 0x100c_106b);
        space.set16(STATUS, 0x8010);
        space.write(STATUS, Width::Half, 0x8000);
        assert_eq!(space.read(STATUS, Width::Half), 0x0010);
    }

    #[test]
    fn capabilities_chain_from_the_header_pointer() {
        let mut space = ConfigSpace::new(0x1b36, 5, 0, 0xff_0000, false);
        space.power_management(None, 0x40);
        space.msi(Some(0x40), 0x50);
        space.express(Some(0x50), 0x70, 0, 2, 0);
        assert_eq!(space.read8(CAPABILITIES), 0x40);
        assert_eq!(space.read16(0x40), 0x5001);
        assert_eq!(space.read16(0x50), 0x7005);
        assert_eq!(space.read16(0x70), 0x0010);
        assert_eq!(space.msi_data(), None);
        space.write(0x5c, Width::Half, 0x21);
        space.write(0x52, Width::Half, 1);
        assert_eq!(space.msi_data(), Some(0x21));
    }
}

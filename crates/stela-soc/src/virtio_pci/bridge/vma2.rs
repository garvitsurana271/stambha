//! VirtualMac2,1 (Golden Gate 26B131). PCI is a flat bus, not a T8112
//! root port. The board owns the GIC and supplies the DMA memory owner.
use super::super::{Function, live::Identity};
use super::{Error, Result};
use alloc::boxed::Box;
pub mod gic;
mod storage;
use stela_contracts::{
    adt::Node,
    bus::{
        Access, AdvancePolicy, Bus, DeviceId, Direction, MapError, MmioDevice, MmioError, Width,
    },
    dma::Port,
    refuse,
};
use stela_drivers::block::BlockDevice;
use storage::Disk;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    pub distributor: u64,
    pub redistributors: u64,
    pub msi_frame: u64,
    pub ecam: u64,
    pub mmio: u64,
    pub pci_base: u64,
    pub bytes: u64,
    pub interrupt_base: u32,
}

impl Platform {
    pub const AES_REGS: u64 = 0x3022_0000;
    pub const AES_DISABLE: u64 = 0x3023_0000;
    pub const AES_IRQ: u32 = 50;

    // Match the complete known layout. Never take a device-supplied address
    // and install it on another board, even for an otherwise valid tree.
    pub fn parse(tree: &[u8]) -> Option<Self> {
        let root = Node::root_exact(tree)?;
        let io = root.child("arm-io")?;
        let p = io.child("pcie")?;
        let g = io.child("gic")?;
        let aes = io.child("aes")?;
        if !aes.compatible("aes,s8000")
            || aes.cells32("aes-version")? != [3]
            || aes.cells32("interrupts")? != [Self::AES_IRQ, 1]
            || aes.first_u32("interrupt-parent")? != g.first_u32("AAPL,phandle")?
            || aes.property("reg")?.len() != 32
            || ["address-width", "sioaesdisable-offset", "sioaesdisableuid1-offset",
                "sioaesdisablegid0-offset", "sioaesdisablegid1-offset"]
                .iter().any(|key| aes.property(key).is_some())
        {
            return None;
        }
        if !root.compatible("VMA2MACOSAP")
            || !root.compatible("AppleVirtualPlatformARM")
            || root.property("model")? != b"VirtualMac2,1\0"
            || !root.child("pmgr")?.compatible("ARM,psci")
            || !io.compatible("arm-io,vmapple1")
            || !p.compatible("pcie,vmapple1")
            || !g.compatible("ARM,gicv3")
            || !g.compatible("gic,vmapple1")
            || g.property("reg")?.len() != 48
            || p.property("reg")?.len() != 16
            || p.property("ranges")?.len() != 28
            || p.cells32("bus-range")? != [0, 8]
            || p.first_u32("msi-frame-index")? != 2
            || p.first_u32("device-interrupt-parent")? != g.first_u32("AAPL,phandle")?
        {
            return None;
        }
        let regs = g.pairs("reg")?;
        let translate = |(offset, len): (u64, u64), size| {
            if len == size {
                io.translate_range(offset, len)
            } else {
                None
            }
        };
        let windows = aes.pairs("reg")?;
        if translate(windows[0], crate::aes::BLOCK_BYTES)? != Self::AES_REGS
            || translate(windows[1], 0x4000)? != Self::AES_DISABLE
        {
            return None;
        }
        let r = p.cells32("ranges")?;
        if r[0] != 0x02000000 || r[2] != 0 || r[4] != 0 || r[6] != 0 {
            return None;
        }
        let bytes = u64::from(r[5]);
        let map = Self {
            distributor: translate(regs[0], 0x10000)?,
            redistributors: translate(regs[1], 0x400000)?,
            msi_frame: translate(regs[2], 0x10000)?,
            ecam: translate(p.pairs("reg")?[0], 0x10000000)?,
            pci_base: u64::from(r[1]),
            mmio: io.translate_range(u64::from(r[3]), bytes)?,
            bytes,
            interrupt_base: p.first_u32("interrupt-base")?,
        };
        (map == Self::GOLDEN_GATE).then_some(map)
    }

    pub const GOLDEN_GATE: Self = Self {
        distributor: 0x10000000,
        redistributors: 0x10010000,
        msi_frame: 0x1fff0000,
        ecam: 0x40000000,
        mmio: 0x50000000,
        pci_base: 0x50000000,
        bytes: 0x2fff0000,
        interrupt_base: 64,
    };

    pub fn install(
        self,
        bus: &mut Bus,
        ecid: Option<u64>,
    ) -> core::result::Result<DeviceId, MapError> {
        if self != Self::GOLDEN_GATE {
            return Err(MapError::InvalidSharedView);
        }
        let mut endpoint = Function::new(63).expect("valid device type");
        endpoint.config[..4].copy_from_slice(&0x1a0c106bu32.to_le_bytes());
        bus.install(
            Box::new(Host {
                platform: self,
                endpoint,
                identity: Identity(ecid),
                disk: None,
                pending: false,
            }),
            &[
                (self.ecam, 0x10000000, self.ecam),
                (self.mmio, self.bytes, self.mmio),
            ],
        )
    }
}

pub struct Host {
    platform: Platform,
    endpoint: Function,
    identity: Identity,
    disk: Option<Disk>,
    pending: bool,
}
impl Host {
    pub fn attach(&mut self, device: Box<dyn BlockDevice>) -> Result<()> {
        if self.disk.is_some() {
            return Err(Error::State);
        }
        self.disk = Some(Disk::new(device)?);
        Ok(())
    }

    pub fn disk_irq(&self) -> bool {
        self.disk.as_ref().is_some_and(|d| d.function.interrupt())
    }

    pub(crate) fn disk_io(&self) -> Option<[u64; 2]> {
        Some(self.disk.as_ref()?.io)
    }
    /// Level of slot zero INTA, in GIC INTID space (not AIC numbering).
    pub fn intx(&self) -> (u32, bool) {
        (self.platform.interrupt_base, self.endpoint.interrupt())
    }

    pub fn service(&mut self, port: &mut Port<'_, '_>) -> Result<u16> {
        let done = if let Some(disk) = &mut self.disk {
            disk.service(port)?
        } else {
            0
        };
        if !core::mem::take(&mut self.pending) {
            return Ok(done);
        }
        let result = self.endpoint.service_dma(port, &mut self.identity);
        if result.is_err() {
            self.endpoint.common[20] |= 64;
            self.endpoint.isr |= 2;
        }
        result.map(|n| n + done)
    }

    fn access(&mut self, pa: u64, width: Width, write: Option<u64>) -> Result<u64> {
        let map = self.platform;
        let size = width.bytes() as usize;
        if pa % width.bytes() != 0 {
            return Err(Error::Access);
        }
        if width == Width::Double {
            let lo = self.access(pa, Width::Word, write.map(|w| w & 0xffffffff))?;
            let hi = self.access(
                pa.checked_add(4).ok_or(Error::Access)?,
                Width::Word,
                write.map(|w| w >> 32),
            )?;
            return Ok(lo | (hi << 32));
        }
        if (map.ecam..map.mmio).contains(&pa) {
            let off = (pa - map.ecam) as usize;
            if (0x8000..0x9000).contains(&off)
                && let Some(disk) = &mut self.disk
            {
                let off = off - 0x8000;
                if off >= 256 {
                    return Ok(0);
                }
                if let Some(v) = write {
                    disk.function.config_write(off, size, v as u32)?;
                    return Ok(0);
                }
                return disk.function.config_read(off, size).map(u64::from);
            }
            if off >= 4096 {
                return Ok(width.mask());
            }
            if off >= 256 {
                return Ok(0);
            }
            if let Some(value) = write {
                self.endpoint.config_write(off, size, value as u32)?;
                return Ok(0);
            }
            return self.endpoint.config_read(off, size).map(u64::from);
        }
        if !(map.mmio..map.mmio + map.bytes).contains(&pa) {
            return Err(Error::Access);
        }
        if let Some(disk) = &mut self.disk
            && let Some(off) = disk.function.decode(pa - map.mmio + map.pci_base, size)
        {
            return disk.access(off, size, write);
        }
        let Some(off) = self.endpoint.decode(pa - map.mmio + map.pci_base, size) else {
            return Ok(width.mask());
        };
        if let Some(value) = write {
            if self.endpoint.bar_write(off, size, value as u32)? {
                self.pending = true;
            }
            if off == 20 && size == 1 && value == 0 {
                self.pending = false;
            }
            Ok(0)
        } else {
            self.endpoint.bar_read(off, size).map(u64::from)
        }
    }
}

impl MmioDevice for Host {
    fn name(&self) -> &'static str {
        "VMA2-PCI"
    }
    fn advance_policy(&self) -> AdvancePolicy {
        AdvancePolicy::Passive
    }
    fn read(
        &mut self,
        offset: u64,
        width: Width,
        _: &mut Access<'_>,
    ) -> core::result::Result<u64, MmioError> {
        self.access(offset, width, None)
            .map_err(|_| MmioError::Unsupported {
                device: self.name(),
                offset,
                width,
                direction: Direction::Read,
                reason: refuse!("unsupported VMA2 PCI read"),
            })
    }
    fn write(
        &mut self,
        offset: u64,
        width: Width,
        value: u64,
        _: &mut Access<'_>,
    ) -> core::result::Result<(), MmioError> {
        self.access(offset, width, Some(value))
            .map(|_| ())
            .map_err(|_| MmioError::Unsupported {
                device: self.name(),
                offset,
                width,
                direction: Direction::Write,
                reason: refuse!("unsupported VMA2 PCI write"),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use stela_contracts::adt::encode;
    fn fixture(parent: u32, window: u32) -> Vec<u8> {
        let cells = |data: &[u32]| {
            data.iter()
                .flat_map(|x| x.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let g = encode(
            &[
                ("name", b"gic\0"),
                ("compatible", b"gic,vmapple1\0ARM,gicv3\0"),
                ("AAPL,phandle", &57u32.to_le_bytes()),
                (
                    "reg",
                    &cells(&[
                        0, 0, 65536, 0, 65536, 0, 0x400000, 0, 0xfff0000, 0, 65536, 0,
                    ]),
                ),
            ],
            &[],
        );
        let p = encode(
            &[
                ("name", b"pcie\0"),
                ("compatible", b"pcie,vmapple1\0"),
                ("bus-range", &cells(&[0, 8])),
                ("device-interrupt-parent", &parent.to_le_bytes()),
                ("msi-frame-index", &2u32.to_le_bytes()),
                ("interrupt-base", &64u32.to_le_bytes()),
                ("reg", &cells(&[0x30000000, 0, 0x10000000, 0])),
                (
                    "ranges",
                    &cells(&[0x02000000, 0x50000000, 0, 0x40000000, 0, window, 0]),
                ),
            ],
            &[],
        );
        let aes = encode(
            &[
                ("name", b"aes\0"),
                ("compatible", b"aes,s8000\0"),
                ("aes-version", &cells(&[3])),
                ("interrupt-parent", &cells(&[57])),
                ("interrupts", &cells(&[50, 1])),
                ("reg", &cells(&[0x20220000, 0, 0x4000, 0, 0x20230000, 0, 0x4000, 0])),
            ],
            &[],
        );
        let io = encode(
            &[
                ("name", b"arm-io\0"),
                ("compatible", b"arm-io,vmapple1\0"),
                ("ranges", &cells(&[0, 0, 0x10000000, 0, 0x70000000, 0])),
            ],
            &[g, p, aes],
        );
        let pm = encode(&[("name", b"pmgr\0"), ("compatible", b"ARM,psci\0")], &[]);
        encode(
            &[
                ("name", b"device-tree\0"),
                ("model", b"VirtualMac2,1\0"),
                (
                    "compatible",
                    b"VMA2MACOSAP\0VirtualMac2,1\0AppleVirtualPlatformARM\0",
                ),
            ],
            &[pm, io],
        )
    }
    #[test]
    fn vma2_real_or_fixture_tree() {
        let map = Platform::parse(&fixture(57, 0x2fff0000)).unwrap();
        assert_eq!(super::super::probe::vma2_round_trip(map), Ok(()));
        if let Some(path) = std::env::var_os("STELA_TEST_VMA2_ADT") {
            assert_eq!(Platform::parse(&std::fs::read(path).unwrap()), Some(map));
        }
    }
    #[test]
    fn rejects_wrong_parent_truncation_and_invalid_aperture() {
        assert_eq!(Platform::parse(&fixture(58, 0x2fff0000)), None);
        assert_eq!(Platform::parse(&fixture(57, 0xffffffff)), None);
        let mut bytes = fixture(57, 0x2fff0000);
        bytes.pop();
        assert_eq!(Platform::parse(&bytes), None);
    }
    #[test]
    fn conflicting_map_never_replaces_existing_owner() {
        let mut bus = Bus::new();
        let map = Platform::GOLDEN_GATE;
        let id = map.install(&mut bus, None).unwrap();
        assert!(map.install(&mut bus, None).is_err());
        assert_eq!(bus.route(map.ecam, Width::Word).unwrap().0, id);
        assert_eq!(bus.route(map.mmio, Width::Word).unwrap().0, id);
        assert!(bus.route(map.mmio + map.bytes, Width::Word).is_err());
    }
}

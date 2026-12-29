//! Firmware smoke test. All RAM, translations and interrupt lines are private.
use super::*;
use crate::dart::Dart;
use alloc::vec::Vec;
use stela_contracts::{
    bus::{Access, MmioDevice, Width},
    dma::{DmaError, Memory},
    interrupt::InterruptLatch,
};

const RAM: u64 = 0x8_0000_0000;
const PAGE: usize = 0x4000;
const IO: u64 = 0x200_4000;
const BAR: u64 = 0x8000_0000;
struct Scratch(Vec<u8>);
impl Scratch {
    fn range(&self, pa: u64, len: usize) -> Option<core::ops::Range<usize>> {
        let off = usize::try_from(pa.checked_sub(RAM)?).ok()?;
        Some(off..off.checked_add(len).filter(|end| *end <= self.0.len())?)
    }
}
impl Memory for Scratch {
    fn read(&mut self, pa: u64, b: &mut [u8]) -> bool {
        let Some(r) = self.range(pa, b.len()) else {
            return false;
        };
        b.copy_from_slice(&self.0[r]);
        true
    }
    fn write(&mut self, pa: u64, b: &[u8]) -> bool {
        let Some(r) = self.range(pa, b.len()) else {
            return false;
        };
        self.0[r].copy_from_slice(b);
        true
    }
    fn check_range(&mut self, pa: u64, len: usize, _: bool) -> core::result::Result<(), DmaError> {
        self.range(pa, len).map(|_| ()).ok_or(DmaError::Memory)
    }
}

struct Loopback;
impl Backend for Loopback {
    fn exchange(&mut self, req: &[u8], out: &mut [u8]) -> Result<usize> {
        if req != b"ping" || out.len() != 4 {
            return Err(Error::Backend);
        }
        out.copy_from_slice(b"pong");
        Ok(4)
    }
}

pub fn run() -> Result<()> {
    let mut ram = Scratch(vec![0; 3 * PAGE]);
    // Two-level T8110 walk on stream 1, same layout as dart/tests.rs.
    for (offset, entry) in [
        (8, ((RAM + 0x4000) >> 4) | 1),
        (PAGE + 8, ((RAM + 0x8000) >> 4) | 1 | (0xfff << 40)),
    ] {
        ram.0[offset..offset + 8].copy_from_slice(&entry.to_le_bytes());
    }
    let bytes = &mut ram.0[2 * PAGE..];
    for (offset, addr, flags) in [(0, IO + 192, 1), (16, IO + 208, 2)] {
        bytes[offset..offset + 8].copy_from_slice(&addr.to_le_bytes());
        bytes[offset + 8] = 4;
        bytes[offset + 12] = flags;
        bytes[offset + 14] = 1;
    }
    bytes[66] = 1;
    bytes[192..196].copy_from_slice(b"ping");
    let line = AicInput::new(0, 3);
    let mut root = Root::new(Function::new(2)?, Loopback, line, 1, IO)?;
    let mut latch = InterruptLatch::new();
    if root.ecam(0, 4, None, &mut latch)? != 0x10421af4
        || root.ecam(4096, 4, None, &mut latch)? != u32::MAX
    {
        return Err(Error::Access);
    }
    root.ecam(16, 4, Some(BAR as u32), &mut latch)?;
    root.ecam(4, 2, Some(6), &mut latch)?;
    let mut dart = Dart::new(16, None);
    let mut access = Access::new(0, 0, &mut latch);
    for (offset, value) in [(0xc00, 2), (0x1004, 1), (0x1404, (RAM >> 14) << 2 | 1)] {
        dart.write(offset, Width::Word, value, &mut access)
            .map_err(|_| Error::Dma)?;
    }
    let mut port = Port {
        memory: &mut ram,
        iommu: &mut dart,
        stream: 1,
        access: &mut access,
    };
    let i = IO as u32;
    for (p, w, x) in [
        (20, 1, 1),
        (20, 1, 3),
        (8, 4, 1),
        (12, 4, 1),
        (20, 1, 11),
        (24, 2, 2),
        (32, 4, i),
        (40, 4, i + 64),
        (48, 4, i + 128),
        (28, 2, 1),
        (20, 1, 15),
        (256, 2, 0),
    ] {
        root.mmio(BAR + p, w, Some(x), &mut port)?;
    }
    if root.mmio(BAR + 512, 1, None, &mut port)? != 1
        || latch.take_aic_inputs() != [(line, true), (line, false)]
    {
        return Err(Error::State);
    }
    let bytes = &ram.0[2 * PAGE..];
    if &bytes[208..212] != b"pong" || bytes[130] != 1 || bytes[136] != 4 {
        return Err(Error::Queue);
    }
    Ok(())
}
#[test]
fn firmware_round_trip() {
    assert_eq!(run(), Ok(()));
}

/// Exercise the same ECAM, doorbell, translated queues and INTx as the VM,
/// against a private DART and disposable RAM, never the installed disk.
#[cfg(any(test, feature = "j473-pcie"))]
pub fn identity_round_trip() -> Result<()> {
    use alloc::boxed::Box;
    use stela_contracts::bus::{Bus, Width::*};
    let mut ram = Scratch(vec![0; 3 * PAGE]);
    for (offset, entry) in [
        (8, ((RAM + 0x4000) >> 4) | 1),
        (PAGE + 8, ((RAM + 0x8000) >> 4) | 1 | (0xfff << 40)),
    ] {
        ram.0[offset..offset + 8].copy_from_slice(&entry.to_le_bytes());
    }
    let b = &mut ram.0[2 * PAGE..];
    for (i, (off, len, flags)) in [(192, 4, 1), (196, 4, 1), (4096, 8, 3), (8192, 32, 2)]
        .into_iter()
        .enumerate()
    {
        let pos = i * 16;
        b[pos..pos + 8].copy_from_slice(&(IO + off).to_le_bytes());
        b[pos + 8] = len;
        b[pos + 12] = flags;
        b[pos + 14] = i as u8 + 1;
    }
    b[66] = 1;
    b[192..200].copy_from_slice(b"SVID\x01\0\0\0");
    let mut bus = Bus::new();
    let id = super::j473::mount(&mut bus, |_, _| {}, Some(Some(7))).map_err(|_| Error::Access)?;
    let dart = bus.add(Box::new(Dart::new(16, None)));
    let mut latch = InterruptLatch::new();
    let a = &mut Access::new(0, 0, &mut latch);
    let ecam = 0x6_9010_0000;
    let bar = 0x6_c000_4000;
    let port = 0x6_8100_0000;
    if bus.read(ecam, Word, a) != Ok(0x1a0c106b) {
        return Err(Error::Access);
    }
    for (addr, w, x) in [
        (port + 0x828, Word, 0x80010100),
        (port + 0x104, Word, 0xfffffffe),
        (ecam + 16, Word, 0xc0004000),
        (ecam + 4, Half, 6),
        (bar + 20, Byte, 1),
        (bar + 20, Byte, 3),
        (bar + 8, Word, 1),
        (bar + 12, Word, 1),
        (bar + 20, Byte, 11),
        (bar + 24, Half, 4),
        (bar + 32, Word, IO),
        (bar + 40, Word, IO + 64),
        (bar + 48, Word, IO + 128),
        (bar + 28, Half, 1),
        (bar + 20, Byte, 15),
        (bar + 256, Half, 0),
    ] {
        bus.write(addr, w, x, a).map_err(|_| Error::Access)?;
    }
    let (ctrl, dart) = bus
        .pair_mut::<super::j473::Controller, Dart>(id, dart)
        .ok_or(Error::Dma)?;
    for (off, v) in [(0xc00, 2), (0x1004, 1), (0x1404, (RAM >> 14) << 2 | 1)] {
        dart.write(off, Word, v, a).map_err(|_| Error::Dma)?;
    }
    ctrl.pump(dart, &mut ram, a);
    let b = &ram.0[2 * PAGE..];
    let mut expected = [0; 40];
    super::super::live::Identity(Some(7)).exchange(&b[192..200], &mut expected)?;
    if b[130] != 1
        || b[136] != 40
        || b[4096..4104] != expected[..8]
        || b[8192..8224] != expected[8..]
        || bus.read(bar + 512, Byte, a) != Ok(1)
        || latch.take_aic_inputs()
            != [
                (AicInput::new(0, 781), true),
                (AicInput::new(0, 781), false),
            ]
    {
        return Err(Error::Queue);
    }
    Ok(())
}

#[test]
fn j473_translated_identity_queue() {
    assert_eq!(identity_round_trip(), Ok(()));
}

#[test]
fn vma2_disk_queue() {
    use super::vma2::{Host, Platform};
    use stela_contracts::{
        bus::{Bus, Width::*},
        dma::Physical,
    };
    use stela_drivers::block::RamDisk;
    let map = Platform::GOLDEN_GATE;
    let mut bus = Bus::new();
    let id = map.install(&mut bus, None).unwrap();
    let mut disk = RamDisk::new("root", 4, 4096);
    disk.bytes[4096..8192].fill(0xa5);
    bus.device_mut::<Host>(id)
        .unwrap()
        .attach(alloc::boxed::Box::new(disk))
        .unwrap();
    let mut ram = Scratch(vec![0; PAGE]);
    let mut latch = InterruptLatch::new();
    let a = &mut Access::new(0, 0, &mut latch);
    let c = map.ecam + 0x8000;
    let bar = map.mmio + 0x8000;
    assert_eq!(bus.read(c, Word, a), Ok(0x1a00106b));
    for (addr, w, v) in [
        (c + 16, Word, map.pci_base + 0x8000),
        (c + 4, Half, 6),
        (bar + 20, Byte, 1),
        (bar + 20, Byte, 3),
        (bar + 8, Word, 0),
        (bar + 12, Word, 64),
        (bar + 8, Word, 1),
        (bar + 12, Word, 1),
        (bar + 20, Byte, 11),
        (bar + 24, Half, 4),
        (bar + 32, Double, RAM),
        (bar + 40, Double, RAM + 64),
        (bar + 48, Double, RAM + 128),
        (bar + 28, Half, 1),
        (bar + 20, Byte, 15),
    ] {
        bus.write(addr, w, v, a).unwrap();
    }
    assert_eq!(bus.read(bar + 0x300, Double, a), Ok(32));
    assert_eq!(bus.read(bar + 4, Word, a), Ok(64));
    for (i, byte) in 4096u32.to_le_bytes().iter().enumerate() {
        bus.write(bar + 0x314 + i as u64, Byte, u64::from(*byte), a).unwrap();
    }
    assert!(bus.write(bar + 0x315, Byte, 2, a).is_err());
    assert_eq!(bus.read(bar + 0x314, Word, a), Ok(4096));
    assert_eq!(bus.read(bar + 0x33c, Word, a), Ok(1));
    for (n, (op, sector, expected)) in [
        (0u32, 8u64, 0),
        (1, 16, 0),
        (0, 16, 0),
        (0, 32, 1),
        (0, 1, 1),
    ]
    .into_iter()
    .enumerate()
    {
        for (i, (off, len, flags)) in [
            (256, 16u32, 1),
            (512, 4096, if op == 1 { 1 } else { 3 }),
            (5000, 1, 2),
        ]
        .into_iter()
        .enumerate()
        {
            let p = i * 16;
            ram.0[p..p + 8].copy_from_slice(&(RAM + off).to_le_bytes());
            ram.0[p + 8..p + 12].copy_from_slice(&len.to_le_bytes());
            ram.0[p + 12] = flags;
            ram.0[p + 14] = (i + 1) as u8;
        }
        ram.0[256..260].copy_from_slice(&op.to_le_bytes());
        ram.0[264..272].copy_from_slice(&sector.to_le_bytes());
        ram.0[512..4608].fill(if op == 1 { 0x37 } else { 0 });
        ram.0[5000] = 0xff;
        ram.0[66] = (n + 1) as u8;
        bus.write(bar + 256, Half, 0, a).unwrap();
        let host = bus.device_mut::<Host>(id).unwrap();
        assert_eq!(
            host.service(&mut Port {
                memory: &mut ram,
                iommu: &mut Physical,
                stream: 0,
                access: a
            }),
            Ok(1)
        );
        assert!(host.disk_irq());
        assert_eq!(bus.read(bar + 512, Byte, a), Ok(1));
        assert!(!bus.device::<Host>(id).unwrap().disk_irq());
        assert_eq!(ram.0[5000], expected);
        assert_eq!(ram.0[130], (n + 1) as u8);
        if expected == 0 && op == 0 {
            assert!(
                ram.0[512..4608]
                    .iter()
                    .all(|&b| b == if n == 0 { 0xa5 } else { 0x37 })
            );
        }
    }
}

/// Direct VMA2 PCI transaction on a private bus. The DMA owner rejects
/// every address outside the scratch page. No installed guest is modified.
#[cfg(any(test, feature = "vma2-pcie"))]
pub fn vma2_round_trip(map: super::vma2::Platform) -> Result<()> {
    use super::vma2::Host;
    use stela_contracts::{
        bus::{Bus, Width::*},
        dma::Physical,
    };
    let mut bus = Bus::new();
    let id = map.install(&mut bus, Some(7)).map_err(|_| Error::Access)?;
    let mut ram = Scratch(vec![0; PAGE]);
    for (pos, offset, len, flags) in [(0, 192, 8, 1), (16, 256, 40, 2)] {
        ram.0[pos..pos + 8].copy_from_slice(&(RAM + offset).to_le_bytes());
        ram.0[pos + 8] = len;
        ram.0[pos + 12] = flags;
        ram.0[pos + 14] = 1;
    }
    ram.0[66] = 1;
    ram.0[192..200].copy_from_slice(b"SVID\x01\0\0\0");
    let mut latch = InterruptLatch::new();
    let a = &mut Access::new(0, 0, &mut latch);
    let c = map.ecam;
    let bar = map.mmio + 0x4000;
    if bus.read(c, Word, a) != Ok(0x1a0c106b)
        || bus.read(c + 0x1000, Word, a) != Ok(u32::MAX as u64)
        || bus.read(c + 0x100000, Word, a) != Ok(u32::MAX as u64)
    {
        return Err(Error::Access);
    }
    for (addr, w, v) in [
        (c + 16, Word, map.pci_base + 0x4000),
        (c + 4, Half, 6),
        (bar + 20, Byte, 1),
        (bar + 20, Byte, 3),
        (bar + 8, Word, 1),
        (bar + 12, Word, 1),
        (bar + 20, Byte, 11),
        (bar + 24, Half, 2),
        (bar + 32, Double, RAM),
        (bar + 40, Double, RAM + 64),
        (bar + 48, Double, RAM + 128),
        (bar + 28, Half, 1),
        (bar + 20, Byte, 15),
        (bar + 256, Half, 0),
    ] {
        bus.write(addr, w, v, a).map_err(|_| Error::Access)?;
    }
    let host = bus.device_mut::<Host>(id).ok_or(Error::State)?;
    let mut port = Port {
        memory: &mut ram,
        iommu: &mut Physical,
        stream: 0,
        access: a,
    };
    if host.service(&mut port)? != 1
        || host.service(&mut port)? != 0
        || host.intx() != (64, true)
        || bus.read(bar + 512, Byte, a) != Ok(1)
        || bus.device::<Host>(id).ok_or(Error::State)?.intx() != (64, false)
        || ram.0[130] != 1
        || ram.0[136] != 40
        || ram.0[256..264] != ram.0[192..200]
        || ram.0[264..296] == [0; 32]
        || !latch.take_aic_inputs().is_empty()
    {
        return Err(Error::Queue);
    }
    Ok(())
}

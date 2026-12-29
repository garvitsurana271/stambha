//! VMApple auxiliary block interface. Register and descriptor layout:
//! https://github.com/qemu/qemu/blob/master/hw/vmapple/bdif.c
//! The backing device is a dedicated partition. Root stays on VirtIO.
use super::*;
use stela_contracts::bus::Direction;

const BASE: u64 = 0x3001_0000;
const READ: u32 = 0x30001;
const WRITE: u32 = 0x10001;

pub(super) struct Aux {
    disk: Box<dyn BlockDevice>,
    request: Option<u64>,
    counts: [u64; 4],
}

impl AppleDevices {
    pub fn install_bdif(&mut self, disk: Box<dyn BlockDevice>) -> Result<u64, MapError> {
        let board = self.vma2.as_mut().ok_or(MapError::UnknownDevice)?;
        let id = disk.identity();
        let blocks = id.blocks;
        if board.bdif.is_some() || id.read_only || id.block_size != 512 || blocks != 65536 {
            return Err(MapError::InvalidSharedView);
        }
        let aux = Aux {
            disk,
            request: None,
            counts: [0; 4],
        };
        board.bdif = Some(self.bus.install(Box::new(aux), &[(BASE, 0x10000, 0)])?);
        Ok(blocks)
    }

    pub fn bdif_stats(&self) -> Option<[u64; 4]> {
        Some(self.bus.device::<Aux>(self.vma2.as_ref()?.bdif?)?.counts)
    }
}

impl MmioDevice for Aux {
    fn name(&self) -> &'static str {
        "VMA2-BDIF-AUX"
    }
    fn read(&mut self, off: u64, width: Width, _: &mut Access<'_>) -> Result<u64, MmioError> {
        self.counts[0] += 1;
        let value = match off {
            0 | 0x400 => 1,
            4 => 2,
            8 => 0x420,
            0x10 => u64::from(self.request.is_none()),
            0x420 => self.disk.identity().blocks,
            0x434 => 0,
            _ => u64::MAX,
        };
        Ok(value & width.mask())
    }
    fn write(
        &mut self,
        off: u64,
        width: Width,
        value: u64,
        _: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        if off == 0x408 {
            if self.request.is_some() || !matches!(width, Width::Word | Width::Double) {
                return Err(MmioError::Unsupported {
                    device: self.name(),
                    offset: off,
                    width,
                    direction: Direction::Write,
                    reason: stela_contracts::refuse!("invalid BDIF submission"),
                });
            }
            self.request = Some(value);
        }
        Ok(())
    }
}

fn word(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

#[test]
fn bdif_round_trip_and_refusals() {
    extern crate std;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use stela_drivers::block::{BlockError, Identity, RamDisk};
    struct FileDisk(File, Identity);
    impl BlockDevice for FileDisk {
        fn identity(&self) -> &Identity {
            &self.1
        }
        fn read(&mut self, lba: u64, dst: &mut [u8]) -> Result<(), BlockError> {
            self.0.seek(SeekFrom::Start(lba * 512)).unwrap();
            self.0.read_exact(dst).unwrap();
            Ok(())
        }
        fn write(&mut self, lba: u64, src: &[u8]) -> Result<(), BlockError> {
            self.0.seek(SeekFrom::Start(lba * 512)).unwrap();
            self.0.write_all(src).unwrap();
            Ok(())
        }
        fn flush_cache(&mut self) -> Result<(), BlockError> {
            self.0.sync_all().unwrap();
            Ok(())
        }
    }
    use stela_contracts::interrupt::InterruptLatch;
    let mut ram = Ram([0; 8192]);
    let path = std::env::temp_dir().join(format!("stela-bdif-{}.raw", std::process::id()));
    let open = |new| {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(new)
            .open(&path)
            .unwrap();
        if new {
            file.set_len(2048).unwrap();
        }
        let mut id = RamDisk::new("aux", 4, 512).identity;
        id.features.write_cache = true;
        Aux {
            disk: Box::new(FileDisk(file, id)),
            request: None,
            counts: [0; 4],
        }
    };
    let mut aux = open(true);
    let mut latch = InterruptLatch::new();
    let mut access = Access::new(0, 0, &mut latch);
    let mut guard = ctrr::DmaGuard(Some((4096, 8191)));
    let mut submit = |aux: &mut Aux, ram: &mut Ram, flags: u32, sector: u32, addr: u64| {
        let b = &mut ram.0;
        b[..8].copy_from_slice(&64u64.to_le_bytes());
        b[8..12].copy_from_slice(&16u32.to_le_bytes());
        b[16..24].copy_from_slice(&addr.to_le_bytes());
        b[24..28].copy_from_slice(&512u32.to_le_bytes());
        b[28..32].copy_from_slice(&flags.to_le_bytes());
        b[32..40].copy_from_slice(&96u64.to_le_bytes());
        b[40..44].copy_from_slice(&1u32.to_le_bytes());
        b[72..76].copy_from_slice(&sector.to_le_bytes());
        b[96] = 255;
        aux.write(0x408, Width::Double, 0, &mut access).unwrap();
        aux.service(&mut Port {
            memory: ram,
            iommu: &mut guard,
            stream: 0,
            access: &mut access,
        });
        ram.0[96]
    };
    ram.0[512..1024].fill(42);
    assert_eq!(submit(&mut aux, &mut ram, WRITE, 3, 512), 0);
    assert_eq!(aux.counts, [0, 0, 1, 0]);
    drop(aux);
    let mut aux = open(false);
    assert_eq!(submit(&mut aux, &mut ram, WRITE, 4, 512), 1);
    assert_eq!(submit(&mut aux, &mut ram, WRITE, 3, u64::MAX), 1);
    assert_eq!(submit(&mut aux, &mut ram, READ, 3, 4096), 1);
    assert_eq!(submit(&mut aux, &mut ram, READ, 3, 3840), 1);
    assert_eq!(submit(&mut aux, &mut ram, READ, 3, 1024), 0);
    assert_eq!(ram.0[1024..1536], [42; 512]);
    assert!(ram.0[3840..].iter().all(|&b| b == 0));
    assert_eq!(aux.counts, [0, 1, 0, 4]);
    drop(aux);
    std::fs::remove_file(path).unwrap();
}
fn address(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

impl Aux {
    pub(super) fn service(&mut self, port: &mut Port<'_, '_>) {
        let Some(pa) = self.request.take() else {
            return;
        };
        let mut req = [0; 48];
        if port.read(pa, &mut req).is_err() || word(&req, 40) != 1 {
            self.counts[3] += 1;
            return;
        }
        let status = address(&req, 32);
        if port.check(status, 1, true).is_err() {
            self.counts[3] += 1;
            return;
        }
        let result = self.transfer(port, &req);
        if port.write(status, &[u8::from(result.is_err())]).is_err() || result.is_err() {
            self.counts[3] += 1;
        }
    }

    fn transfer(&mut self, port: &mut Port<'_, '_>, req: &[u8; 48]) -> Result<(), DmaError> {
        let len = word(req, 24) as usize;
        let flags = word(req, 28);
        if word(req, 8) != 16
            || len == 0
            || !len.is_multiple_of(512)
            || !matches!(flags, READ | WRITE)
        {
            return Err(DmaError::Memory);
        }
        let mut header = [0; 16];
        port.read(address(req, 0), &mut header)?;
        let sector = u64::from(word(&header, 8));
        if sector + (len / 512) as u64 > self.disk.identity().blocks {
            return Err(DmaError::Memory);
        }
        let data = address(req, 16);
        port.check(data, len, flags == READ).map_err(|e| e.error)?;
        // Stage the entire transfer before committing any guest write to disk.
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| DmaError::Memory)?;
        bytes.resize(len, 0);
        if flags == READ {
            self.disk
                .read(sector, &mut bytes)
                .map_err(|_| DmaError::Memory)?;
            port.write(data, &bytes)?;
            self.counts[1] += 1;
        } else {
            port.read(data, &mut bytes)?;
            self.disk
                .write(sector, &bytes)
                .map_err(|_| DmaError::Memory)?;
            if self.disk.identity().features.write_cache {
                self.disk.flush_cache().map_err(|_| DmaError::Memory)?;
            }
            self.counts[2] += 1;
        }
        Ok(())
    }
}

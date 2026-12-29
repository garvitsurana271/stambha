//! Slot 1, VMApple root disk. VirtIO sectors always count 512 bytes.
use super::{BlockDevice, Box, Error, Function, Port, Result};
use crate::virtio_pci::{Backend, read};

// The Stambha partition may contain a 4K GPT followed by host state.
// Validate both headers before changing the advertised block size.
fn header(h: &mut [u8; 512], here: u64) -> Result<u64> {
    let crc = u32::from_le_bytes(h[16..20].try_into().unwrap());
    h[16..20].fill(0);
    if &h[..8] != b"EFI PART" || h[12..16] != 92u32.to_le_bytes()
        || h[24..32] != here.to_le_bytes()
        || stela_contracts::crc::crc32_ieee(&h[..92]) != crc
    {
        return Err(Error::Backend);
    }
    Ok(u64::from_le_bytes(h[32..40].try_into().unwrap()))
}

fn geometry(d: &mut dyn BlockDevice, sectors: u64, size: u32) -> Result<(u64, u32)> {
    if size != 512 || sectors < 104 {
        return Ok((sectors, size));
    }
    let mut h = [0; 512];
    d.read(1, &mut h).map_err(|_| Error::Backend)?;
    if &h[..8] == b"EFI PART" {
        return Ok((sectors, size));
    }
    d.read(8, &mut h).map_err(|_| Error::Backend)?;
    if &h[..8] != b"EFI PART" {
        return Ok((sectors, size));
    }
    let last = header(&mut h, 1)?;
    if last < 12 || last >= sectors / 8 {
        return Err(Error::Backend);
    }
    let mut backup = [0; 512];
    d.read(last * 8, &mut backup).map_err(|_| Error::Backend)?;
    if header(&mut backup, last)? != 1 || h[40..72] != backup[40..72] || h[80..92] != backup[80..92] {
        return Err(Error::Backend);
    }
    Ok(((last + 1) * 8, 4096))
}

pub(super) struct Disk {
    pub function: Function,
    config: [u8; 64],
    pending: bool,
    pub(super) io: [u64; 2],
    sectors: u64,
    device: Box<dyn BlockDevice>,
}

impl Disk {
    pub fn new(mut device: Box<dyn BlockDevice>) -> Result<Self> {
        let id = device.identity();
        if !matches!(id.block_size, 512 | 4096) || id.blocks == 0 {
            return Err(Error::Backend);
        }
        let sectors = id
            .blocks
            .checked_mul(u64::from(id.block_size / 512))
            .ok_or(Error::Backend)?;
        let size = id.block_size;
        let (sectors, size) = geometry(&mut *device, sectors, size)?;
        let mut function = Function::new(2)?;
        function.config[..4].copy_from_slice(&0x1a00106bu32.to_le_bytes());
        function.config[10..12].copy_from_slice(&[0x80, 1]);
        function.config[0x65] = 0x74;
        function.config[0x74..0x78].copy_from_slice(&[9, 0, 16, 4]);
        function.config[0x7c..0x80].copy_from_slice(&0x300u32.to_le_bytes());
        function.config[0x80] = 64;
        let mut config = [0; 64];
        config[..8].copy_from_slice(&sectors.to_le_bytes());
        config[20..24].copy_from_slice(&size.to_le_bytes());
        // VMApple root variant at max_secure_erase_sectors.
        config[60] = 1;
        Ok(Self {
            function,
            config,
            pending: false,
            io: [0; 2],
            sectors,
            device,
        })
    }
    pub fn access(&mut self, off: usize, size: usize, write: Option<u64>) -> Result<u64> {
        if off >= 0x300 {
            if let Some(value) = write {
                // AppleVirtIOStorage writes blk_size back one byte at a time.
                // Only accept the existing geometry, never change the backing.
                if (0x314..0x318).contains(&off) && size == 1
                    && value == u64::from(self.config[off - 0x300])
                {
                    return Ok(0);
                }
                return Err(Error::Access);
            }
            return read(&self.config, off - 0x300, size).map(u64::from);
        }
        if let Some(v) = write {
            self.pending |= self.function.bar_write(off, size, v as u32)?;
            if off == 20 && size == 1 && v == 0 {
                self.pending = false;
            }
            Ok(0)
        } else {
            self.function.bar_read(off, size).map(u64::from)
        }
    }
    pub fn service(&mut self, port: &mut Port<'_, '_>) -> Result<u16> {
        if !core::mem::take(&mut self.pending) {
            return Ok(0);
        }
        self.io[0] += 1;
        let result = self.function.service_dma(port, &mut Io(&mut *self.device, self.sectors));
        if let Ok(count) = &result {
            self.io[1] += u64::from(*count);
        }
        if result.is_err() {
            self.function.common[20] |= 64;
            self.function.isr |= 2;
        }
        result
    }
}

struct Io<'a>(&'a mut dyn BlockDevice, u64);

#[test]
fn nested_4k_gpt_limits_io_to_visible_disk() {
    let mut disk = stela_drivers::block::RamDisk::new("root", 160, 512);
    for (here, other) in [(1u64, 15u64), (15, 1)] {
        let start = here as usize * 4096;
        let h = &mut disk.bytes[start..start+92];
        h[..8].copy_from_slice(b"EFI PART");
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&here.to_le_bytes());
        h[32..40].copy_from_slice(&other.to_le_bytes());
        let crc = stela_contracts::crc::crc32_ieee(h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
    }
    assert_eq!(geometry(&mut disk, 160, 512), Ok((128, 4096)));
    let mut req = [0xa5; 528];
    req[0..8].copy_from_slice(&1u64.to_le_bytes());
    req[8..16].copy_from_slice(&128u64.to_le_bytes());
    let mut status = [0];
    Io(&mut disk, 128).exchange(&req, &mut status).unwrap();
    assert_eq!(status, [1]);
    assert_eq!(disk.bytes[128 * 512], 0);
    disk.bytes[15 * 4096 + 16] ^= 1;
    assert!(geometry(&mut disk, 160, 512).is_err());
}
impl Backend for Io<'_> {
    fn exchange(&mut self, req: &[u8], out: &mut [u8]) -> Result<usize> {
        let (status, data) = out.split_last_mut().ok_or(Error::Queue)?;
        let (header, payload) = req.split_at_checked(16).ok_or(Error::Queue)?;
        let op = u32::from_le_bytes(header[..4].try_into().unwrap());
        let sector = u64::from_le_bytes(header[8..].try_into().unwrap());
        let id = self.0.identity();
        let block = id.block_size as usize;
        let lba = sector / (block as u64 / 512);
        let len = if op == 0 { data.len() } else { payload.len() };
        let fits = sector.is_multiple_of(block as u64 / 512)
            && len > 0
            && len.is_multiple_of(block)
            && lba
                .checked_add((len / block) as u64)
                .is_some_and(|end| end <= self.1 / (block as u64 / 512));
        let flush = id.features.write_cache;
        *status = match op {
            0 if payload.is_empty() && fits => u8::from(self.0.read(lba, data).is_err()),
            1 if data.is_empty() && fits && !id.read_only => u8::from(
                self.0.write(lba, payload).is_err() || (flush && self.0.flush_cache().is_err()),
            ),
            4 if data.is_empty() && payload.is_empty() => {
                u8::from(flush && self.0.flush_cache().is_err())
            }
            0 | 1 | 4 => 1,
            _ => 2,
        };
        Ok(out.len())
    }
}

//! Slot 1, VMApple root disk. VirtIO sectors always count 512 bytes.
use super::{BlockDevice, Box, Error, Function, Port, Result};
use crate::virtio_pci::{Backend, read};

pub(super) struct Disk {
    pub function: Function,
    config: [u8; 64],
    pending: bool,
    device: Box<dyn BlockDevice>,
}

impl Disk {
    pub fn new(device: Box<dyn BlockDevice>) -> Result<Self> {
        let id = device.identity();
        if !matches!(id.block_size, 512 | 4096) || id.blocks == 0 {
            return Err(Error::Backend);
        }
        let sectors = id
            .blocks
            .checked_mul(u64::from(id.block_size / 512))
            .ok_or(Error::Backend)?;
        let mut function = Function::new(2)?;
        function.config[..4].copy_from_slice(&0x1a00106bu32.to_le_bytes());
        function.config[10..12].copy_from_slice(&[0x80, 1]);
        function.config[0x65] = 0x74;
        function.config[0x74..0x78].copy_from_slice(&[9, 0, 16, 4]);
        function.config[0x7c..0x80].copy_from_slice(&0x300u32.to_le_bytes());
        function.config[0x80] = 64;
        let mut config = [0; 64];
        config[..8].copy_from_slice(&sectors.to_le_bytes());
        config[20..24].copy_from_slice(&id.block_size.to_le_bytes());
        // VMApple root variant at max_secure_erase_sectors.
        config[60] = 1;
        Ok(Self {
            function,
            config,
            pending: false,
            device,
        })
    }
    pub fn access(&mut self, off: usize, size: usize, write: Option<u64>) -> Result<u64> {
        if off >= 0x300 {
            if write.is_some() {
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
        let result = self.function.service_dma(port, &mut Io(&mut *self.device));
        if result.is_err() {
            self.function.common[20] |= 64;
            self.function.isr |= 2;
        }
        result
    }
}

struct Io<'a>(&'a mut dyn BlockDevice);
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
                .is_some_and(|end| end <= id.blocks);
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

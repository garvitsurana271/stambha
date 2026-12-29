//! PL061 on the VMA2 buttons node. Inputs stay low with no host buttons pressed.
use super::*;
use stela_contracts::bus::Direction;

#[derive(Default)]
pub(super) struct Buttons {
    output: u8,
    dir: u8,
    level: u8,
    both: u8,
    high: u8,
    mask: u8,
    alt: u8,
}
impl Buttons {
    fn raw(&self) -> u8 {
        self.level & !self.high & !self.dir
    }
    pub(super) fn irq(&self) -> bool {
        self.raw() & self.mask != 0
    }
}
impl MmioDevice for Buttons {
    fn name(&self) -> &'static str {
        "PL061 buttons"
    }
    fn read(&mut self, offset: u64, width: Width, _: &mut Access<'_>) -> Result<u64, MmioError> {
        let value = match offset {
            0..=0x3ff => self.output & self.dir & (offset >> 2) as u8,
            0x400 => self.dir,
            0x404 => self.level,
            0x408 => self.both,
            0x40c => self.high,
            0x410 => self.mask,
            0x414 => self.raw(),
            0x418 => self.raw() & self.mask,
            0x420 => self.alt,
            0xfe0..=0xffc => {
                [0x61, 0x10, 0x04, 0, 0x0d, 0xf0, 5, 0xb1][((offset - 0xfe0) / 4) as usize]
            }
            _ => {
                return Err(MmioError::Unsupported {
                    device: self.name(),
                    offset,
                    width,
                    direction: Direction::Read,
                    reason: stela_contracts::refuse!("unknown PL061 register"),
                });
            }
        };
        Ok(value.into())
    }
    fn write(
        &mut self,
        offset: u64,
        width: Width,
        value: u64,
        _: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        let v = value as u8;
        match offset {
            0..=0x3ff => {
                let mask = (offset >> 2) as u8 & self.dir;
                self.output = (self.output & !mask) | (v & mask);
            }
            0x400 => self.dir = v,
            0x404 => self.level = v,
            0x408 => self.both = v,
            0x40c => self.high = v,
            0x410 => self.mask = v,
            // No edge latch without an external transition.
            0x41c => {}
            0x420 => self.alt = v,
            _ => {
                return Err(MmioError::Unsupported {
                    device: self.name(),
                    offset,
                    width,
                    direction: Direction::Write,
                    reason: stela_contracts::refuse!("unknown PL061 register"),
                });
            }
        }
        Ok(())
    }
}

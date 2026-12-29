//! VMA2 APV_GFX, separate from the IOSurface mapper and Reims scanout.
//! No host PVG command processor is attached on the Windows firmware path.
use super::*;
use stela_contracts::bus::Direction;

#[derive(Default)]
pub(super) struct Graphics {
    // Identification reads, version proposals, version reads.
    pub(super) probes: [u64; 3],
}

impl MmioDevice for Graphics {
    fn name(&self) -> &'static str {
        "APV_GFX"
    }

    fn read(&mut self, offset: u64, width: Width, _: &mut Access<'_>) -> Result<u64, MmioError> {
        match (width, offset) {
            (Width::Word, 0x1018 | 0x1014) => self.probes[0] += 1,
            // setupVersion in 26B131 treats zero as a host without a GPU.
            // Never echo the proposed revision without a matching backend.
            (Width::Word, 0x1034) => self.probes[2] += 1,
            _ => {
                return Err(MmioError::Unsupported {
                    device: self.name(),
                    offset,
                    width,
                    direction: Direction::Read,
                    reason: stela_contracts::refuse!("unsupported PVG read"),
                });
            }
        }
        Ok(0)
    }

    fn write(
        &mut self,
        offset: u64,
        width: Width,
        value: u64,
        _: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        // The driver clears control during teardown after declining a version.
        // With no queues or interrupts active the device is already idle.
        if width == Width::Word && offset == 0x1000 && value == 0 {
            return Ok(());
        }
        if width == Width::Word && offset == 0x1034 {
            self.probes[1] += 1;
            return Ok(());
        }
        Err(MmioError::Unsupported {
            device: self.name(),
            offset,
            width,
            direction: Direction::Write,
            reason: stela_contracts::refuse!("no PVG command backend"),
        })
    }
}

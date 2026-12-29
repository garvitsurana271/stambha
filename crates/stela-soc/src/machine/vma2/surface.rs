use super::*;
use stela_contracts::bus::Direction;

// AppleParavirtIOSurface 26B131, legacy 8-byte descriptors.
// The device owns no host mapping backend. Never publish a completion
// for a wire/unwire request that hasn't actually run.
#[derive(Default)]
pub(super) struct Mapper {
    table: u64,
    count: u64,
    ring: u64,
    pub(super) accesses: u64,
}
impl MmioDevice for Mapper {
    fn name(&self) -> &'static str {
        "AppleParavirtIOSurface"
    }
    fn read(&mut self, offset: u64, width: Width, _: &mut Access<'_>) -> Result<u64, MmioError> {
        self.accesses += 1;
        Ok(match (width, offset) {
            (Width::Double, 0x1000) => self.table,
            (Width::Double, 0x1008) => self.count,
            (Width::Double, 0x1010) => self.ring,
            (Width::Double, 0x1018 | 0x1020 | 0x1028 | 0x1030) => 0,
            _ => {
                return Err(MmioError::Unsupported {
                    device: self.name(),
                    offset,
                    width,
                    direction: Direction::Read,
                    reason: stela_contracts::refuse!("unknown IOSurface mapper read"),
                });
            }
        })
    }
    fn write(
        &mut self,
        offset: u64,
        width: Width,
        v: u64,
        _: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        self.accesses += 1;
        match (width, offset) {
            (Width::Double, 0x1000) if v % 8 == 0 => self.table = v,
            (Width::Double, 0x1010) if v % 16 == 0 => self.ring = v,
            (Width::Double, 0x1008)
                if v.checked_mul(16)
                    .and_then(|size| self.ring.checked_add(size))
                    .is_some() =>
            {
                self.count = v
            }
            (Width::Double, 0x1018 | 0x1020 | 0x1030) if v == 0 => {}
            _ => {
                return Err(MmioError::Unsupported {
                    device: self.name(),
                    offset,
                    width,
                    direction: Direction::Write,
                    reason: stela_contracts::refuse!(
                        "invalid IOSurface setup or unavailable host mapping"
                    ),
                });
            }
        }
        Ok(())
    }
}

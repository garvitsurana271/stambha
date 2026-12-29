use super::*;
use stela_contracts::bus::Direction;

const HZ: u64 = 24_000_000;
const AVP: u64 = 0x1000;

#[derive(Default)]
pub(super) struct Clocks {
    epoch: u64,
    origin: u64,
    // Loading PL031 must not change the AVP timebase.
    loaded: Option<(u32, u64)>,
    compare: u32,
    alarm: Option<u64>,
    pending: bool,
    mask: bool,
    enabled: bool,
    avp_mask: u64,
    pub(super) accesses: [u64; 2],
}

impl Clocks {
    pub(super) fn new(epoch: u64, origin: u64) -> Self {
        Self {
            epoch,
            origin,
            ..Self::default()
        }
    }
    fn seconds(&self, now: u64) -> u32 {
        let (base, tick) = self.loaded.unwrap_or((self.epoch as u32, self.origin));
        base.wrapping_add((now.saturating_sub(tick) / HZ) as u32)
    }
    fn arm(&mut self, now: u64) {
        let start = self.loaded.map_or(self.origin, |(_, tick)| tick);
        let delta = self.compare.wrapping_sub(self.seconds(now));
        let phase = now.saturating_sub(start) % HZ;
        self.alarm = now.checked_add((u64::from(delta) * HZ).saturating_sub(phase));
        self.update(now);
    }
    pub(super) fn update(&mut self, now: u64) -> bool {
        if self.alarm.is_some_and(|t| now >= t) {
            self.pending = true;
            self.alarm = None;
        }
        self.pending && self.mask
    }
}
impl MmioDevice for Clocks {
    fn name(&self) -> &'static str {
        "VMA2 RTC"
    }
    fn advance(&mut self, a: &mut Access<'_>) -> Result<Option<u64>, MmioError> {
        self.update(a.now);
        Ok(self.alarm)
    }
    fn read(&mut self, offset: u64, width: Width, a: &mut Access<'_>) -> Result<u64, MmioError> {
        let irq = self.update(a.now);
        self.accesses[usize::from(offset >= AVP)] += 1;
        Ok(match (width, offset) {
            (Width::Word, 0) => self.seconds(a.now).into(),
            (Width::Word, 4) => self.compare.into(),
            (Width::Word, 8) => self.loaded.map_or(0, |(v, _)| v.into()),
            (Width::Word, 12) => 1,
            (Width::Word, 16) => self.mask.into(),
            (Width::Word, 20) => self.pending.into(),
            (Width::Word, 24) => irq.into(),
            (Width::Word, 28) => 0,
            (Width::Word, 0xfe0..=0xffc) => {
                [0x31, 0x10, 0x14, 0, 0x0d, 0xf0, 5, 0xb1][((offset - 0xfe0) / 4) as usize]
            }
            (Width::Double, AVP) => self
                .epoch
                .saturating_mul(1_000_000)
                .saturating_add(a.now.saturating_sub(self.origin) / (HZ / 1_000_000)),
            (Width::Double, 0x1018) => self.enabled.into(),
            (Width::Double, 0x1020) => self.avp_mask,
            // No host clock steps or suspend events are injected.
            (Width::Double, 0x1028 | 0x1030) => 0,
            _ => {
                return Err(MmioError::Unsupported {
                    device: self.name(),
                    offset,
                    width,
                    direction: Direction::Read,
                    reason: stela_contracts::refuse!("unknown RTC read"),
                });
            }
        })
    }
    fn write(
        &mut self,
        offset: u64,
        width: Width,
        v: u64,
        a: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        self.update(a.now);
        self.accesses[usize::from(offset >= AVP)] += 1;
        match (width, offset) {
            (Width::Word, 4) => {
                self.compare = v as u32;
                self.arm(a.now);
            }
            (Width::Word, 8) => {
                self.loaded = Some((v as u32, a.now));
                self.arm(a.now);
            }
            (Width::Word, 12) => {}
            (Width::Word, 16) => self.mask = v & 1 != 0,
            (Width::Word, 28) => self.pending &= v & 1 == 0,
            (Width::Double, 0x1018) => self.enabled = v & 1 != 0,
            (Width::Double, 0x1020) => self.avp_mask = v,
            (Width::Double, 0x1038) => {}
            _ => {
                return Err(MmioError::Unsupported {
                    device: self.name(),
                    offset,
                    width,
                    direction: Direction::Write,
                    reason: stela_contracts::refuse!("unknown RTC write"),
                });
            }
        }
        Ok(())
    }
}

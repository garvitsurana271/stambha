//! Single-security-state GICv3. Flat Aff0 numbering follows the VMA2 ADT.
use super::*;
use alloc::{vec, vec::Vec};
use stela_compiler::aarch64::system::registers::Encoding;

#[derive(Clone, Default)]
struct Bank {
    group1: u32,
    enabled: u32,
    pending: u32,
    active: u32,
    level: u32,
    priority: [u8; 32],
}
#[derive(Clone, Default)]
struct Pe {
    local: Bank,
    mask: u8,
    group: [bool; 2],
    bpr: [u8; 2],
    asleep: bool,
}
pub struct Gic {
    pub(crate) msi_stats: [u64; 2],
    ctl: u32,
    shared: [Bank; 4],
    pe: Vec<Pe>,
    route: [u64; 128],
}

impl Gic {
    pub fn install(bus: &mut Bus, count: usize) -> core::result::Result<DeviceId, MapError> {
        if !(1..=32).contains(&count) {
            return Err(MapError::InvalidSharedView);
        }
        let p = Platform::GOLDEN_GATE;
        bus.install(
            Box::new(Self::new(count)),
            &[
                (p.distributor, 0x10000, 0),
                (p.redistributors, 0x20000 * count as u64, 0x10000),
                (p.msi_frame, 0x10000, 0x800000),
            ],
        )
    }
    fn new(count: usize) -> Self {
        Self {
            msi_stats: [0; 2],
            ctl: 0,
            shared: Default::default(),
            pe: vec![Pe::default(); count],
            route: [0; 128],
        }
    }
    pub fn line(&mut self, id: usize, on: bool) {
        if !(32..128).contains(&id) {
            return;
        }
        let b = &mut self.shared[id / 32];
        let mask = 1 << (id % 32);
        if on {
            b.level |= mask;
        } else {
            b.level &= !mask;
        }
    }
    fn candidate(&self, cpu: usize, group: usize) -> Option<usize> {
        let pe = self.pe.get(cpu)?;
        if pe.asleep || !pe.group[group] || self.ctl & (1 << group) == 0 {
            return None;
        }
        let mut best = None;
        let mut limit = pe.mask;
        for i in 0..4 {
            let b = if i == 0 { &pe.local } else { &self.shared[i] };
            let mut bits = (b.pending | b.level) & b.enabled & !b.active;
            bits &= if group == 1 { b.group1 } else { !b.group1 };
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let id = i * 32 + bit;
                if (i == 0 || self.route[id] == cpu as u64) && b.priority[bit] < limit {
                    limit = b.priority[bit];
                    best = Some(id);
                }
            }
        }
        best
    }
    pub fn irq(&self, cpu: usize) -> bool {
        self.candidate(cpu, 1).is_some()
    }
    pub fn fiq(&self, cpu: usize) -> bool {
        self.candidate(cpu, 0).is_some()
    }
    pub fn serves(e: Encoding) -> bool {
        e.op0() == 3
            && e.op1() == 0
            && matches!(
                (e.crn(), e.crm(), e.op2()),
                (4, 6, 0) | (12, 8, 0..=3) | (12, 12, 0..=7) | (12, 11, 1 | 5 | 7)
            )
    }
    pub fn register(&mut self, cpu: usize, e: Encoding, w: Option<u64>) -> Option<u64> {
        if !Self::serves(e) || cpu >= self.pe.len() {
            return None;
        }
        let v = w.unwrap_or(0);
        Some(match (e.crn(), e.crm(), e.op2()) {
            (4, 6, 0) => {
                if w.is_some() {
                    self.pe[cpu].mask = v as u8;
                }
                self.pe[cpu].mask as u64
            }
            (12, 8 | 12, 3) => {
                let group = usize::from(e.crm() == 12);
                let point = &mut self.pe[cpu].bpr[group];
                if w.is_some() {
                    *point = (v & 7) as u8;
                }
                u64::from((*point).max(2 + group as u8))
            }
            (12, 12, 6 | 7) => {
                let enable = &mut self.pe[cpu].group[usize::from(e.op2() == 7)];
                if w.is_some() {
                    *enable = v & 1 != 0;
                }
                *enable as u64
            }
            (12, 12, 5) => 7,
            (12, 12, 4) => 4 << 8,
            (12, 8 | 12, 0 | 2) if w.is_none() => {
                let Some(id) = self.candidate(cpu, usize::from(e.crm() == 12)) else {
                    return Some(1023);
                };
                if e.op2() == 0 {
                    let b = if id < 32 {
                        &mut self.pe[cpu].local
                    } else {
                        &mut self.shared[id / 32]
                    };
                    b.active |= 1 << (id % 32);
                    b.pending &= !(1 << (id % 32));
                }
                id as u64
            }
            (12, 8 | 11 | 12, 1) if w.is_some() && v < 128 => {
                let b = if v < 32 {
                    &mut self.pe[cpu].local
                } else {
                    &mut self.shared[v as usize / 32]
                };
                let bit = 1 << (v % 32);
                if e.crm() == 11 || (b.group1 & bit != 0) == (e.crm() == 12) {
                    b.active &= !bit;
                }
                0
            }
            (12, 11, 5 | 7) if w.is_some() => {
                for (i, p) in self.pe.iter_mut().enumerate() {
                    let target = if v & (1 << 40) != 0 {
                        i != cpu
                    } else {
                        i / 16 == ((v >> 44) & 15) as usize && v & (1 << (i % 16)) != 0
                    };
                    let bit = 1 << ((v >> 24) & 15);
                    if target && (p.local.group1 & bit != 0) == (e.op2() == 5) {
                        p.local.pending |= bit;
                    }
                }
                0
            }
            _ => 0,
        })
    }
    fn access(&mut self, addr: u64, width: Width, w: Option<u64>) -> u64 {
        let v = w.unwrap_or(0);
        if addr >= 0x800000 {
            return match (addr - 0x800000, width, w) {
                // AppleVirtualPlatformPCIEMSIController checks bit 31
                // before extracting the 13-bit SPI base and vector count.
                (8, Width::Word, None) => {
                    self.msi_stats[0] += 1;
                    (1 << 31) | (96 << 16) | 32
                }
                (0x40, Width::Word, Some(96..=127)) => {
                    self.msi_stats[1] += 1;
                    self.shared[3].pending |= 1 << (v - 96);
                    0
                }
                _ => 0,
            };
        }
        let local = addr >= 0x10000;
        let idx = addr.saturating_sub(0x10000) as usize / 0x20000;
        let off = if local {
            (addr - 0x10000) % 0x20000
        } else {
            addr
        };
        if off == 0xffe8 {
            return 0x30;
        }
        if local && off < 0x10000 {
            let last = idx + 1 == self.pe.len();
            let Some(p) = self.pe.get_mut(idx) else {
                return 0;
            };
            return match off {
                8 => ((idx as u64) << 32) | ((idx as u64) << 8) | ((last as u64) << 4),
                12 => idx as u64,
                20 => {
                    if w.is_some() {
                        p.asleep = v & 2 != 0;
                    }
                    if p.asleep { 6 } else { 0 }
                }
                _ => 0,
            };
        }
        if !local {
            match off {
                0 => {
                    if w.is_some() {
                        self.ctl = v as u32 & 3;
                    }
                    return u64::from(self.ctl | 0x50);
                }
                4 => return 3 | (6 << 19),
                0x6100..=0x63ff => {
                    let r = &mut self.route[((off - 0x6000) / 8) as usize];
                    let shift = (off & 4) * 8;
                    if w.is_some() {
                        *r = (*r & !(width.mask() << shift)) | ((v & width.mask()) << shift);
                    }
                    return *r >> shift;
                }
                _ => (),
            }
        }
        let reg = off & 0xffff;
        let priority = (0x400..0x480).contains(&reg);
        let bank = if priority {
            (reg - 0x400) / 32
        } else {
            (reg & 127) / 4
        } as usize;
        if bank >= 4 || local != (bank == 0) {
            return 0;
        }
        let b = if local {
            &mut self.pe[idx].local
        } else {
            &mut self.shared[bank]
        };
        if priority {
            let i = (reg % 32) as usize;
            let n = width.bytes() as usize;
            if i + n > 32 {
                return 0;
            }
            if w.is_some() {
                b.priority[i..i + n].copy_from_slice(&v.to_le_bytes()[..n]);
            }
            let mut bytes = [0; 8];
            bytes[..n].copy_from_slice(&b.priority[i..i + n]);
            return u64::from_le_bytes(bytes);
        }
        let field = match reg & !127 {
            0x80 => {
                if w.is_some() {
                    b.group1 = v as u32;
                }
                return u64::from(b.group1);
            }
            0x100 | 0x180 => &mut b.enabled,
            0x200 | 0x280 => &mut b.pending,
            0x300 | 0x380 => &mut b.active,
            _ => return 0,
        };
        if w.is_some() {
            if reg & 128 == 0 {
                *field |= v as u32
            } else {
                *field &= !(v as u32)
            }
        }
        u64::from(
            *field
                | if matches!(reg & !127, 0x200 | 0x280) {
                    b.level
                } else {
                    0
                },
        )
    }
}
impl MmioDevice for Gic {
    fn name(&self) -> &'static str {
        "VMA2-GICv3"
    }
    fn advance_policy(&self) -> AdvancePolicy {
        AdvancePolicy::Passive
    }
    fn read(
        &mut self,
        off: u64,
        width: Width,
        _: &mut Access<'_>,
    ) -> core::result::Result<u64, MmioError> {
        Ok(self.access(off, width, None) & width.mask())
    }
    fn write(
        &mut self,
        off: u64,
        width: Width,
        v: u64,
        _: &mut Access<'_>,
    ) -> core::result::Result<(), MmioError> {
        self.access(off, width, Some(v));
        Ok(())
    }
}

#[test]
fn vma2_spi_route_ack_eoi() {
    let mut g = Gic::new(2);
    g.access(0x88, Width::Word, Some(2));
    g.access(0, Width::Word, Some(2));
    g.access(0x108, Width::Word, Some(2));
    g.access(0x6208, Width::Double, Some(1));
    for i in 0..2 {
        g.register(i, Encoding::new(3, 0, 4, 6, 0), Some(255));
        g.register(i, Encoding::new(3, 0, 12, 12, 7), Some(1));
    }
    g.line(65, true);
    assert!(!g.irq(0) && g.irq(1));
    assert_eq!(
        g.register(1, Encoding::new(3, 0, 12, 12, 0), None),
        Some(65)
    );
    assert!(!g.irq(1));
    g.register(1, Encoding::new(3, 0, 12, 12, 1), Some(65));
    assert!(g.irq(1));
    g.line(65, false);
    assert!(!g.irq(1));
}

#[test]
fn vma2_group_zero_fiq() {
    let mut g = Gic::new(1);
    let reg = |m, op| Encoding::new(3, 0, 12, m, op);
    g.access(0, Width::Word, Some(1));
    g.access(0x108, Width::Word, Some(2));
    assert_eq!(g.register(0, reg(8, 3), Some(0)), Some(2));
    g.register(0, Encoding::new(3, 0, 4, 6, 0), Some(255));
    g.register(0, reg(12, 6), Some(1));
    g.line(65, true);
    assert!(g.fiq(0) && !g.irq(0));
    assert_eq!(g.register(0, reg(12, 0), None), Some(1023));
    assert_eq!(g.register(0, reg(8, 0), None), Some(65));
    g.register(0, reg(12, 1), Some(65));
    assert!(!g.fiq(0));
    g.register(0, reg(8, 1), Some(65));
    assert!(g.fiq(0));
}

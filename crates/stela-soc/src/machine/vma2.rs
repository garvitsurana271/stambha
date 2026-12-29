//! Virtual platform: no DART, PMGR or AIC in the PCI path.
use super::*;
use crate::uart::ConsoleSink;
pub(super) use crate::virtio_pci::bridge::vma2::gic::Gic;
use crate::virtio_pci::bridge::vma2::{Host, Platform};
use stela_contracts::dma::{DmaError, Iommu, Port};
mod ctrr;
use ctrr::AvpCtrr;

pub(super) struct Board {
    pub ids: [u64; 2],
    pub keys: stela_engine::machine::pointer_keys::Bank,
    pub gic: DeviceId,
    ctrr: DeviceId,
    pci: DeviceId,
    online: u32,
    pub contexts: Vec<Option<u64>>,
    ram: core::ops::Range<u64>,
}

impl AppleDevices {
    pub fn install_vma2(
        &mut self,
        cpus: usize,
        ram: core::ops::Range<u64>,
        disk: Box<dyn BlockDevice>,
        console: impl ConsoleSink + 'static,
        keys: stela_engine::machine::pointer_keys::Bank,
        ids: [u64; 2],
        protected: core::ops::Range<u64>,
    ) -> Result<(), MapError> {
        let platform = Platform::GOLDEN_GATE;
        if self.vma2.is_some() || self.aic.is_some() || ram.start < 0x80000000 || ram.is_empty() {
            return Err(MapError::InvalidSharedView);
        }
        let controller = AvpCtrr::new(&ram, protected)?;
        let ctrr = self.bus.install(Box::new(controller), &[(0x30260000, 0x10000, 0)])?;
        let gic = Gic::install(&mut self.bus, cpus)?;
        let pci = platform.install(&mut self.bus, None)?;
        self.bus
            .device_mut::<Host>(pci)
            .ok_or(MapError::UnknownDevice)?
            .attach(disk)
            .map_err(|_| MapError::InvalidSharedView)?;
        self.bus.install(
            Box::new(Pl011(Box::new(console))),
            &[(0x20010000, 0x10000, 0)],
        )?;
        self.vma2 = Some(Board {
            ctrr,
            ids,
            keys,
            gic,
            pci,
            online: 1,
            contexts: alloc::vec![None;cpus],
            ram,
        });
        Ok(())
    }
}
impl Board {
    pub fn lock(&self, bus: &Bus) -> Option<(u64, u64)> {
        bus.device::<AvpCtrr>(self.ctrr).expect("installed AVP CTRR").lock()
    }
    pub fn pump(
        &self,
        bus: &mut Bus,
        memory: &mut dyn Memory,
        access: &mut Access<'_>,
    ) -> Result<(), DeviceError> {
        let mut guard = ctrr::DmaGuard(self.lock(bus));
        let (pci, gic) = bus
            .pair_mut::<Host, Gic>(self.pci, self.gic)
            .ok_or(DeviceError::NoDevice)?;
        let mut port = Port {
            memory,
            iommu: &mut guard,
            stream: 0,
            access,
        };
        let done = pci.service(&mut port);
        let (id, level) = pci.intx();
        gic.line(id as usize, level);
        gic.line(id as usize + 1, pci.disk_irq());
        done.map(|_| ()).map_err(|_| {
            DeviceError::TransferRefused(stela_contracts::refuse!("VMA2 DMA queue rejected"))
        })
    }
    pub fn call(
        &mut self,
        [fid, target, entry, context]: [u64; 4],
        starts: &mut Vec<Start>,
        reset: &mut Option<Reset>,
    ) -> Option<u64> {
        let supported = |id| {
            matches!(
                id,
                0x84000000 | 0x84000003 | 0xc4000003 | 0x84000004 | 0xc4000004 | 0x84000008
                    ..=0x8400000a
            )
        };
        let arg = |v: u64| {
            if fid & 0x40000000 == 0 {
                v as u32 as u64
            } else {
                v
            }
        };
        let cpu = arg(target) as usize;
        Some(match fid {
            // XNU osfmk/arm64/hv_hvc.h. The PAC service probe has no
            // side effects. Do not claim any unimplemented CPU/OEM service.
            0xc10000f0 => 0,
            _ if matches!(fid >> 24, 0x80 | 0x81 | 0x83 | 0x86 | 0xc0 | 0xc1 | 0xc3 | 0xc6) => u64::MAX,
            0x84000000 => 0x10000,
            0x8400000a => {
                if supported(arg(target)) {
                    0
                } else {
                    u64::MAX
                }
            }
            0x84000003 | 0xc4000003 | 0x84000004 | 0xc4000004 if cpu >= self.contexts.len() => {
                -2i64 as u64
            }
            0x84000004 | 0xc4000004 => {
                if arg(entry) != 0 {
                    -2i64 as u64
                } else {
                    u64::from(self.online & (1 << cpu) == 0)
                }
            }
            0x84000003 | 0xc4000003 => {
                if self.online & (1 << cpu) != 0 {
                    return Some(-4i64 as u64);
                }
                let address = arg(entry);
                if address & 3 != 0 || !self.ram.contains(&address) {
                    return Some(-9i64 as u64);
                }
                self.contexts[cpu] = Some(arg(context));
                self.online |= 1 << cpu;
                starts.push(Start { cpu, address });
                0
            }
            0x84000008 | 0x84000009 => {
                *reset = Some(Reset {
                    transition: if fid == 0x84000008 {
                        Transition::PowerOff
                    } else {
                        Transition::Restart
                    },
                    reason: "VMA2 PSCI".into(),
                });
                0
            }
            _ if matches!(fid >> 24, 0x84 | 0xc4) => u64::MAX,
            _ => return None,
        })
    }
}

struct Pl011(Box<dyn ConsoleSink>);
impl MmioDevice for Pl011 {
    fn name(&self) -> &'static str {
        "VMA2-PL011"
    }
    fn read(&mut self, off: u64, _: Width, _: &mut Access<'_>) -> Result<u64, MmioError> {
        Ok(match off {
            0x18 => 0x90,
            0x30 => 0x301,
            0xfe0..=0xffc => {
                [0x11, 0x10, 0x14, 0, 0x0d, 0xf0, 5, 0xb1][((off - 0xfe0) / 4) as usize]
            }
            _ => 0,
        })
    }
    fn write(&mut self, off: u64, _: Width, v: u64, _: &mut Access<'_>) -> Result<(), MmioError> {
        if off == 0 {
            let _ = self.0.transmit(v as u8);
        }
        Ok(())
    }
}

#[test]
fn vma2_psci_start() {
    use stela_drivers::block::RamDisk;
    struct Sink;
    impl ConsoleSink for Sink {
        fn transmit(&mut self, _: u8) -> Result<(), crate::uart::ConsoleBusy> {
            Ok(())
        }
    }
    let mut m = AppleDevices::new();
    assert!(m.initial_pointer_keys(0).is_none());
    assert!(stela_engine::machine::pointer_keys::Bank::fresh(|_| Err(())).is_err());
    m.install_vma2(
        2,
        0x80000000..0x90000000,
        Box::new(RamDisk::new("", 4, 512)),
        Sink,
        stela_engine::machine::pointer_keys::Bank::fresh(|b| {
            b.fill(7);
            Ok::<_, ()>(())
        }).unwrap(),
        [11, 12],
        0x81000000..0x82000000,
    )
    .unwrap();
    assert!(m.initial_pointer_keys(0).is_some());
    let mut latch = stela_contracts::interrupt::InterruptLatch::new();
    let mut access = Access::new(0, 0, &mut latch);
    assert_eq!(m.memory_lock(), [None; 4]);
    assert_eq!(m.bus.read(0x302600a0, Width::Double, &mut access), Ok(0x81000000));
    m.bus.write(0x302600b0, Width::Double, 7, &mut access).unwrap();
    assert_eq!(m.memory_lock()[0], Some((0x81000000, 0x81ffffff)));
    m.bus.write(0x302600b0, Width::Double, 0, &mut access).unwrap();
    assert_eq!(m.memory_lock()[0], Some((0x81000000, 0x81ffffff)));
    assert!(m.initial_pointer_keys(2).is_none());
    assert_eq!(m.default_pointer_ids(0), Some([11, 12]));
    assert_eq!(m.default_pointer_ids(1), m.default_pointer_ids(0));
    assert_eq!(m.default_pointer_ids(2), None);
    assert_eq!(m.psci(0, [0xc10000f0, 0, 0, 0]), Some(0));
    assert_eq!(m.psci(0, [0x8300ff01, 0, 0, 0]), Some(u64::MAX));
    assert_eq!(m.psci(0, [0xc1000006, 0, 0, 0]), Some(u64::MAX));
    let args = [0xc4000003, 1, 0x80000000, 0x1234];
    assert_eq!(
        m.psci(0, [0xc4000003, 1, 0x40000000, 0]),
        Some(-9i64 as u64)
    );
    assert_eq!(m.psci(0, args), Some(0));
    assert_eq!(m.psci(0, args), Some(-4i64 as u64));
    assert_eq!(m.take_start().unwrap().cpu, 1);
    assert_eq!(m.start_context(1), Some(0x1234));
    assert_eq!(m.start_context(1), None);
}

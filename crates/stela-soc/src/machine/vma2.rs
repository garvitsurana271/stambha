//! Virtual platform: no DART, PMGR or AIC in the PCI path.
use super::*;
use crate::uart::ConsoleSink;
pub(super) use crate::virtio_pci::bridge::vma2::gic::Gic;
use crate::virtio_pci::bridge::vma2::{Host, Platform};
use stela_contracts::dma::{DmaError, Iommu, Port};
mod ctrr;
mod bdif;
mod config_dma;
mod clocks;
mod surface;
mod graphics;
mod buttons;
#[cfg(test)]
mod peripheral_tests;
use ctrr::AvpCtrr;

pub(super) struct Board {
    pub ids: [u64; 2],
    pub keys: stela_engine::machine::pointer_keys::Bank,
    pub gic: DeviceId,
    ctrr: DeviceId,
    bdif: Option<DeviceId>,
    config_dma: DeviceId,
    aes: DeviceId,
    rtc: DeviceId,
    mapper: DeviceId,
    graphics: DeviceId,
    buttons: DeviceId,
    pci: DeviceId,
    online: u32,
    pub contexts: Vec<Option<u64>>,
    ram: core::ops::Range<u64>,
}

impl AppleDevices {
    pub fn vma2_disk_io(&self) -> Option<[u64; 2]> {
        self.bus.device::<Host>(self.vma2.as_ref()?.pci)?.disk_io()
    }

    pub fn vma2_msi_graphics_stats(&self) -> Option<([u64; 2], [u64; 3])> {
        let b = self.vma2.as_ref()?;
        Some((self.bus.device::<Gic>(b.gic)?.msi_stats,
              self.bus.device::<graphics::Graphics>(b.graphics)?.probes))
    }

    pub fn vma2_peripheral_stats(&self) -> Option<[u64; 3]> {
        let b = self.vma2.as_ref()?;
        let [pl, avp] = self.bus.device::<clocks::Clocks>(b.rtc)?.accesses;
        Some([pl, avp, self.bus.device::<surface::Mapper>(b.mapper)?.accesses])
    }

    pub fn install_vma2(
        &mut self,
        cpus: usize,
        ram: core::ops::Range<u64>,
        disk: Box<dyn BlockDevice>,
        console: impl ConsoleSink + 'static,
        keys: stela_engine::machine::pointer_keys::Bank,
        ids: [u64; 2],
        protected: core::ops::Range<u64>,
        wall: Option<stela_soc_data::pmu::WallClock>,
    ) -> Result<(), MapError> {
        let platform = Platform::GOLDEN_GATE;
        if self.vma2.is_some() || self.aic.is_some() || ram.start < 0x80000000 || ram.is_empty() {
            return Err(MapError::InvalidSharedView);
        }
        let controller = AvpCtrr::new(&ram, protected)?;
        let graphics = self.bus.install(Box::new(graphics::Graphics::default()),
            &[(0x30200000, 0x10000, 0)])?;
        let buttons = self.bus.install(Box::new(buttons::Buttons::default()),
            &[(0x20060000, 0x1000, 0)])?;
        let clocks = wall.map_or_else(clocks::Clocks::default, |w| {
            clocks::Clocks::new(w.unix_seconds, w.counter)
        });
        let rtc = self.bus.install(Box::new(clocks), &[
            (0x20050000, 0x1000, 0), (0x30240000, 0x1000, 0x1000),
        ])?;
        let mapper = self.bus.install(Box::new(surface::Mapper::default()),
            &[(0x30210000, 0x10000, 0)])?;
        // The VMA2 ADT has no DART stream, PMGR or hardware UID provider.
        // Feed the existing S8000 FIFO through the board's protected DMA port.
        let config = stela_soc_data::aes::Config {
            version: 3,
            address_width: stela_soc_data::aes::DEFAULT_ADDRESS_WIDTH,
            key_disable: stela_soc_data::aes::KeyDisable {
                bytes: 0x4000,
                word: 0,
                keys: [None; 3],
            },
        };
        let engine = Aes::new(config, None, None).map_err(|_| MapError::InvalidSharedView)?;
        let aes = self.bus.install(
            Box::new(engine),
            &[
                (Platform::AES_REGS, crate::aes::BLOCK_BYTES, 0),
                (Platform::AES_DISABLE, config.key_disable.bytes, crate::aes::BLOCK_BYTES),
            ],
        )?;
        let config_dma = self.bus.install(
            Box::new(config_dma::Config::default()),
            &[(0x4f_fff8, 8, 0), (0x40_06cc, 32, 8)],
        )?;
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
            graphics,
            buttons,
            rtc,
            mapper,
            aes,
            config_dma,
            bdif: None,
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
    pub(super) fn clock_irq(&self, bus: &mut Bus, now: u64) {
        let (rtc, gic) = bus.pair_mut::<clocks::Clocks, Gic>(self.rtc, self.gic)
            .expect("installed VMA2 RTC and GIC");
        gic.line(34, rtc.update(now));
    }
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
        self.clock_irq(bus, access.now);
        let mut port = Port {
            memory,
            iommu: &mut guard,
            stream: 0,
            access,
        };
        bus.device_mut::<config_dma::Config>(self.config_dma)
            .ok_or(DeviceError::NoDevice)?
            .service(&mut port);
        if let Some(id) = self.bdif {
            bus.device_mut::<bdif::Aux>(id).ok_or(DeviceError::NoDevice)?.service(&mut port);
        }
        let aes = bus.device_mut::<Aes>(self.aes).ok_or(DeviceError::NoDevice)?;
        if aes.pending() {
            aes.run(&mut port).map_err(describe_transfer)?;
        }
        // A write-one-to-clear can remove the level without queuing work.
        let aes_irq = aes.irq_level();
        let buttons_irq = bus.device::<buttons::Buttons>(self.buttons)
            .ok_or(DeviceError::NoDevice)?.irq();
        let (pci, gic) = bus
            .pair_mut::<Host, Gic>(self.pci, self.gic)
            .ok_or(DeviceError::NoDevice)?;
        let done = pci.service(&mut port);
        gic.line(Platform::AES_IRQ as usize, aes_irq);
        gic.line(37, buttons_irq);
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

#[cfg(test)]
struct Ram([u8; 8192]);
#[cfg(test)]
impl Memory for Ram {
    fn check_range(&mut self, pa: u64, n: usize, _: bool) -> Result<(), DmaError> {
        if pa.checked_add(n as u64).is_some_and(|end| end <= 8192) {
            Ok(())
        } else {
            Err(DmaError::Memory)
        }
    }
    fn read(&mut self, pa: u64, dst: &mut [u8]) -> bool {
        if self.check_range(pa, dst.len(), false).is_err() {
            return false;
        }
        dst.copy_from_slice(&self.0[pa as usize..][..dst.len()]);
        true
    }
    fn write(&mut self, pa: u64, src: &[u8]) -> bool {
        if self.check_range(pa, src.len(), true).is_err() {
            return false;
        }
        self.0[pa as usize..][..src.len()].copy_from_slice(src);
        true
    }
}

#[cfg(test)]
fn test_board() -> AppleDevices {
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
        None,
    )
    .unwrap();
    assert!(m.initial_pointer_keys(0).is_some());
    m
}

#[test]
fn vma2_aes_software_key_dma_ctrr_and_gic() {
    let mut m = test_board();
    let mut latch = stela_contracts::interrupt::InterruptLatch::new();
    let mut access = Access::new(0, 0, &mut latch);
    let mut ram = stela_contracts::dma::test_support::Ram::new(0x80ff_c000, 0x8000);
    let base = Platform::AES_REGS;
    assert_eq!(m.bus.read(Platform::AES_DISABLE, Width::Word, &mut access), Ok(15));
    // Enable SPI 50 in group zero on CPU 0.
    let dist = Platform::GOLDEN_GATE.distributor;
    m.bus.write(dist, Width::Word, 1, &mut access).unwrap();
    m.bus.write(dist + 0x104, Width::Word, 1 << 18, &mut access).unwrap();
    m.physical_icc(0, Encoding::new(3, 0, 4, 6, 0), Some(255));
    m.physical_icc(0, Encoding::new(3, 0, 12, 12, 6), Some(1));
    let mut send = |m: &mut AppleDevices, ram: &mut dyn Memory, off, value| {
        m.bus.write(base + off, Width::Word, value, &mut access).unwrap();
        m.vma2.as_ref().unwrap().pump(&mut m.bus, ram, &mut access).unwrap();
    };
    send(&mut m, &mut ram, 0x1c, 0x20);
    send(&mut m, &mut ram, 8, 1);
    // AES-128 ECB, all-zero software key and plaintext, then interrupting FLAG.
    for word in [0x1010_0000, 0, 0, 0, 0, 0x5000_0010, 0, 0x80ff_c000, 0x80ff_d000, 0x8800_002a] {
        send(&mut m, &mut ram, 0x200, word);
    }
    assert_eq!(&ram.bytes[0x1000..0x1010], &[0x66,0xe9,0x4b,0xd4,0xef,0x8a,0x2c,0x3b,
        0x88,0x4c,0xfa,0x59,0xca,0x34,0x2b,0x2e]);
    assert!(m.pins(0).unwrap().fiq);
    send(&mut m, &mut ram, 0x18, 0x20);
    assert!(!m.pins(0).unwrap().fiq);
    m.bus.write(0x302600b0, Width::Double, 7, &mut access).unwrap();
    for word in [0x5000_0010, 0, 0x80ff_c000, 0x8100_0000] {
        m.bus.write(base + 0x200, Width::Word, word, &mut access).unwrap();
    }
    m.vma2.as_ref().unwrap().pump(&mut m.bus, &mut ram, &mut access).unwrap();
    assert_eq!(&ram.bytes[0x4000..0x4010], &[0;16]);
    assert_ne!(m.bus.read(base + 0x18, Width::Word, &mut access).unwrap() & 16, 0);
}

#[test]
fn vma2_psci_start() {
    let mut m = test_board();
    let mut latch = stela_contracts::interrupt::InterruptLatch::new();
    let mut access = Access::new(0, 0, &mut latch);
    let mut name = Vec::new();
    for i in 0..8 {
        let word = m.bus.read(0x4006cc + 4*i, Width::Word, &mut access).unwrap();
        name.extend_from_slice(&(word as u32).to_le_bytes());
    }
    assert_eq!(&name[..14], b"Stambha-x86_64");
    assert!(name[14..].iter().all(|&b| b == 0));
    assert!(m.bus.write(0x4006cc, Width::Word, 1, &mut access).is_err());
    assert!(m.bus.read(0x4ffff8, Width::Double, &mut access).is_err());
    assert!(m.set_vma2_config_one(Vec::new()).is_err());
    m.set_vma2_config_one(b"test".to_vec()).unwrap();
    assert!(m.set_vma2_config_one(b"second".to_vec()).is_err());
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

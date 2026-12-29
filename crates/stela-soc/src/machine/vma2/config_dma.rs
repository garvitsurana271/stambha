//! Golden Gate 26B131: AppleVirtualPlatformARMPE::readDMAConfigRegister
//! submits a physical pointer to AppleVirtualPlatformDma's v1 request.
//! Complete the descriptor in the same transfer turn as the MMIO store.
use super::*;
use stela_contracts::bus::Direction;

const SIZE: usize = 24;
const MAX: u64 = 16 << 20;
const ENOENT: u64 = 2;
const ENOMEM: u64 = 12;
const EFAULT: u64 = 14;
const EINVAL: u64 = 22;

#[derive(Default)]
pub(super) struct Config {
    pending: Option<u64>,
    // Opaque local configuration. No inferred host values.
    register_one: Option<Vec<u8>>,
    // Requests, last selector, capacity, status, descriptor faults.
    stats: [u64; 5],
}

impl AppleDevices {
    pub fn vma2_config_stats(&self) -> Option<[u64; 5]> {
        Some(
            self.bus
                .device::<Config>(self.vma2.as_ref()?.config_dma)?
                .stats,
        )
    }

    /// Optional board data supplied by the machine builder before entry.
    pub fn set_vma2_config_one(&mut self, data: Vec<u8>) -> Result<(), MapError> {
        let id = self
            .vma2
            .as_ref()
            .ok_or(MapError::UnknownDevice)?
            .config_dma;
        let config = self
            .bus
            .device_mut::<Config>(id)
            .ok_or(MapError::UnknownDevice)?;
        if data.is_empty()
            || data.len() as u64 > MAX
            || config.stats[0] != 0
            || config.pending.is_some()
            || config.register_one.is_some()
        {
            return Err(MapError::InvalidSharedView);
        }
        config.register_one = Some(data);
        Ok(())
    }
}

impl MmioDevice for Config {
    fn name(&self) -> &'static str {
        "VMA2-ConfigDMA"
    }
    fn read(&mut self, offset: u64, width: Width, _: &mut Access<'_>) -> Result<u64, MmioError> {
        // AppleVirtualPlatformHostInfo::start reads eight little-endian
        // words at config + 0x6cc, separate from the DMA doorbell.
        if (8..40).contains(&offset) && width == Width::Word && offset.is_multiple_of(4) {
            let mut field = [0u8; 32];
            let name = b"Stambha-x86_64";
            field[..name.len()].copy_from_slice(name);
            let start = (offset - 8) as usize;
            return Ok(u32::from_le_bytes(field[start..start + 4].try_into().unwrap()).into());
        }
        Err(MmioError::Unsupported {
            device: self.name(),
            offset,
            width,
            direction: Direction::Read,
            reason: stela_contracts::refuse!("unsupported AVP configuration read"),
        })
    }
    fn write(
        &mut self,
        offset: u64,
        width: Width,
        value: u64,
        _: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        if offset != 0 || width != Width::Double || self.pending.is_some() {
            return Err(MmioError::Unsupported {
                device: self.name(),
                offset,
                width,
                direction: Direction::Write,
                reason: stela_contracts::refuse!("invalid AVP configuration submission"),
            });
        }
        self.pending = Some(value);
        Ok(())
    }
}

impl Config {
    pub(super) fn service(&mut self, port: &mut Port<'_, '_>) {
        let Some(pa) = self.pending.take() else {
            return;
        };
        self.stats[0] += 1;
        let mut req = [0; SIZE];
        if pa & 7 != 0
            || pa.checked_add(SIZE as u64).is_none()
            || port.read(pa, &mut req).is_err()
            || port.check(pa, SIZE, true).is_err()
        {
            self.stats[4] += 1;
            return;
        }
        let key = u32::from_le_bytes(req[4..8].try_into().unwrap());
        let dst = u64::from_le_bytes(req[8..16].try_into().unwrap());
        let cap = u64::from_le_bytes(req[16..].try_into().unwrap());
        self.stats[1] = key.into();
        self.stats[2] = cap;
        let (status, size) = if req[..4] != [1, 0, 1, 0] || cap > MAX {
            (EINVAL, 0)
        } else if let Some(data) = self.register_one.as_ref().filter(|_| key == 1) {
            let len = data.len() as u64;
            if cap < len {
                (ENOMEM, len)
            } else if dst
                .checked_add(len)
                .is_none_or(|end| dst < pa + SIZE as u64 && pa < end)
                || port.check(dst, data.len(), true).is_err()
                || port.write(dst, data).is_err()
            {
                (EFAULT, 0)
            } else {
                (0, len)
            }
        } else {
            (ENOENT, 0)
        };
        self.stats[3] = status;
        // Publish the completion flag last, after the payload and result.
        req[8..16].copy_from_slice(&status.to_le_bytes());
        req[16..].copy_from_slice(&size.to_le_bytes());
        if port.write(pa + 8, &req[8..]).is_err() || port.write(pa + 3, &[1]).is_err() {
            self.stats[4] += 1;
        }
    }
}

#[test]
fn avp_config_completion_and_bounds() {
    let mut device = Config::default();
    let mut latch = stela_contracts::interrupt::InterruptLatch::new();
    let mut access = Access::new(0, 0, &mut latch);
    let mut guard = ctrr::DmaGuard(Some((4096, 8191)));
    let mut ram = Ram([0; 8192]);
    assert!(device.write(0, Width::Word, 0, &mut access).is_err());
    let mut submit =
        |dev: &mut Config, ram: &mut Ram, pa: u64, dst: u64, cap: u64, direction: u8| {
            let desc = &mut ram.0[pa as usize..][..SIZE];
            desc[..8].copy_from_slice(&[1, 0, direction, 0, 1, 0, 0, 0]);
            desc[8..16].copy_from_slice(&dst.to_le_bytes());
            desc[16..].copy_from_slice(&cap.to_le_bytes());
            dev.write(0, Width::Double, pa, &mut access).unwrap();
            assert!(dev.write(0, Width::Double, 64, &mut access).is_err());
            dev.service(&mut Port {
                memory: ram,
                iommu: &mut guard,
                stream: 0,
                access: &mut access,
            });
            let desc = &ram.0[pa as usize..][..SIZE];
            (
                desc[3],
                u64::from_le_bytes(desc[8..16].try_into().unwrap()),
                u64::from_le_bytes(desc[16..].try_into().unwrap()),
            )
        };
    assert_eq!(
        submit(&mut device, &mut ram, 0, 128, 4096, 1),
        (1, ENOENT, 0)
    );
    device.register_one = Some(b"data".to_vec());
    assert_eq!(submit(&mut device, &mut ram, 0, 128, 3, 1), (1, ENOMEM, 4));
    assert_eq!(submit(&mut device, &mut ram, 0, 128, 4, 2), (1, EINVAL, 0));
    for dst in [16, 4094, u64::MAX] {
        assert_eq!(submit(&mut device, &mut ram, 0, dst, 4, 1), (1, EFAULT, 0));
    }
    assert_eq!(&ram.0[4094..4098], &[0; 4]);
    assert_eq!(submit(&mut device, &mut ram, 4096, 128, 4, 1), (0, 128, 4));
    assert_eq!(device.stats[4], 1);
    assert_eq!(&ram.0[128..132], &[0; 4]);
    assert_eq!(submit(&mut device, &mut ram, 0, 128, 4096, 1), (1, 0, 4));
    assert_eq!(&ram.0[128..132], b"data");
}

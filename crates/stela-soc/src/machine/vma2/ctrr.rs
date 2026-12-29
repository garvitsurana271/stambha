//! Golden Gate AVP CTRR v1. The register subset follows the 26B131
//! probe and lockdown sequence. Only the kernel bank is provisioned.
use super::*;
use core::ops::Range;
use stela_contracts::bus::Direction;

pub(super) struct AvpCtrr {
    region: Range<u64>,
    control: [u64; 8],
}

impl AvpCtrr {
    pub(super) fn new(ram: &Range<u64>, region: Range<u64>) -> Result<Self, MapError> {
        if region.is_empty()
            || region.start < ram.start
            || region.end > ram.end
            || (region.start | region.end) & 0x3fff != 0
        {
            return Err(MapError::InvalidSharedView);
        }
        Ok(Self {
            region,
            control: [0; 8],
        })
    }

    pub(super) fn lock(&self) -> Option<(u64, u64)> {
        (self.control[3] & 1 != 0).then_some((self.region.start, self.region.end - 1))
    }

    fn access(&mut self, offset: u64, width: Width, write: Option<u64>) -> Result<u64, MmioError> {
        match (offset, width, write) {
            (0, Width::Word, None) => Ok(0x63747272),
            (4, Width::Word, None) => Ok(1),
            (0x10, Width::Word, None) => Ok(u64::from(self.lock().is_some())),
            (0xa0, Width::Double, None) => Ok(self.region.start),
            (0xa8, Width::Double, None) => Ok(self.region.end - 1),
            (0x50..=0x130, Width::Double, _) if offset & 31 == 16 => {
                let i = ((offset - 0x50) / 32) as usize;
                let control = &mut self.control[i];
                if let Some(value) = write {
                    if *control & 1 == 0 {
                        *control = value & if i < 4 { 7 } else { 1 };
                    }
                }
                Ok(*control)
            }
            _ => Err(MmioError::Unsupported {
                device: self.name(),
                offset,
                width,
                direction: if write.is_some() {
                    Direction::Write
                } else {
                    Direction::Read
                },
                reason: stela_contracts::refuse!("unsupported AVP CTRR register"),
            }),
        }
    }
}

impl MmioDevice for AvpCtrr {
    fn name(&self) -> &'static str {
        "avp-ctrr"
    }
    fn read(&mut self, off: u64, width: Width, _: &mut Access<'_>) -> Result<u64, MmioError> {
        self.access(off, width, None)
    }
    fn write(
        &mut self,
        off: u64,
        width: Width,
        v: u64,
        _: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        self.access(off, width, Some(v)).map(|_| ())
    }
}

pub(super) struct DmaGuard(pub Option<(u64, u64)>);
impl DmaGuard {
    fn check(&self, first: u64, last: u64, write: bool) -> Result<u64, DmaError> {
        if first > last || (write && self.0.is_some_and(|(lo, hi)| first <= hi && lo <= last)) {
            return Err(DmaError::Memory);
        }
        Ok(first)
    }
}
impl Iommu for DmaGuard {
    fn page(&self) -> u64 {
        4096
    }
    fn translate(
        &mut self,
        _: &mut dyn Memory,
        _: usize,
        iova: u64,
        last: u64,
        write: bool,
        _: &mut Access<'_>,
    ) -> Result<u64, DmaError> {
        self.check(iova, last, write)
    }
}

#[test]
fn avp_ctrr_lockdown() {
    let ram = 0x80000000..0x90000000;
    let lo = 0x81000000;
    let end = 0x82000000;
    for bad in [lo..lo, lo + 1..end, lo..end + 1, lo..0x91000000] {
        assert!(AvpCtrr::new(&ram, bad).is_err());
    }
    let mut dev = AvpCtrr::new(&ram, lo..end).unwrap();
    assert_eq!(dev.access(0, Width::Word, None), Ok(0x63747272));
    assert_eq!(dev.access(4, Width::Word, None), Ok(1));
    assert_eq!(dev.access(0xa0, Width::Double, None), Ok(lo));
    assert!(dev.access(0xa0, Width::Double, Some(0)).is_err());
    assert!(dev.access(0xb0, Width::Word, Some(7)).is_err());
    assert!(dev.lock().is_none());
    for i in 0..8 {
        let value = if i < 4 { 7 } else { 1 };
        assert_eq!(
            dev.access(0x50 + 32 * i, Width::Double, Some(value)),
            Ok(value)
        );
        assert_eq!(dev.lock().is_some(), i >= 3);
    }
    assert_eq!(dev.access(0xb0, Width::Double, Some(0)), Ok(7));
    assert_eq!(dev.lock(), Some((lo, end - 1)));
    let dma = DmaGuard(dev.lock());
    assert!(dma.check(lo - 1, lo, true).is_err());
    assert!(dma.check(end - 1, end, true).is_err());
    assert!(dma.check(lo, end - 1, false).is_ok());
    assert!(dma.check(end, end + 7, true).is_ok());
}

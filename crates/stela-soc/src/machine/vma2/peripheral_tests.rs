use super::*;
use Width::{Double, Word};
use stela_contracts::interrupt::InterruptLatch;

#[test]
fn avp_msi_frame_valid_range_and_delivery() {
    let mut m = test_board();
    let p = Platform::GOLDEN_GATE;
    let mut latch = InterruptLatch::new();
    let mut a = Access::new(0, 0, &mut latch);
    let frame = p.msi_frame;
    let msg = frame + 0x40;
    assert_eq!(m.bus.read(frame + 8, Word, &mut a), Ok(0x80600020));
    m.bus.write(p.distributor, Word, 1, &mut a).unwrap();
    m.bus.write(p.distributor + 0x10c, Word, 0x80000001, &mut a).unwrap();
    m.physical_icc(0, Encoding::new(3, 0, 4, 6, 0), Some(255));
    m.physical_icc(0, Encoding::new(3, 0, 12, 12, 6), Some(1));
    for bad in [95, 128] {
        m.bus.write(msg, Word, bad, &mut a).unwrap();
    }
    m.bus.write(msg, Double, 96, &mut a).unwrap();
    assert!(!m.pins(0).unwrap().fiq);
    for vector in [96, 127] {
        m.bus.write(msg, Word, vector, &mut a).unwrap();
        assert!(m.pins(0).unwrap().fiq);
        assert_eq!(m.physical_icc(0, Encoding::new(3, 0, 12, 8, 0), None), Some(vector));
        m.physical_icc(0, Encoding::new(3, 0, 12, 8, 1), Some(vector));
        assert!(!m.pins(0).unwrap().fiq);
    }
    assert_eq!(m.vma2_msi_graphics_stats(), Some(([1, 2], [0; 3])));
}

#[test]
fn avp_gpu_without_renderer_declines_version() {
    let mut m = test_board();
    let mut latch = InterruptLatch::new();
    let mut a = Access::new(0, 0, &mut latch);
    let bar = 0x30201000;
    for off in [24, 20] {
        assert_eq!(m.bus.read(bar + off, Word, &mut a), Ok(0));
    }
    m.bus.write(bar + 52, Word, 252, &mut a).unwrap();
    assert_eq!(m.bus.read(bar + 52, Word, &mut a), Ok(0));
    assert!(m.bus.write(bar + 52, Double, 252, &mut a).is_err());
    assert!(m.bus.write(bar, Word, 1, &mut a).is_err());
    m.bus.write(bar, Word, 0, &mut a).unwrap();
    assert!(m.bus.write(bar, Double, 0, &mut a).is_err());
    assert_eq!(m.vma2_msi_graphics_stats(), Some(([0; 2], [2, 1, 1])));
}

#[test]
fn pl061_idle_buttons_and_masked_output() {
    let mut m = test_board();
    let mut latch = InterruptLatch::new();
    let mut a = Access::new(0, 0, &mut latch);
    let base = 0x20060000;
    for (off, value) in [(0x40c, 64), (0x410, 64), (0x404, 64)] {
        m.bus.write(base + off, Word, value, &mut a).unwrap();
    }
    assert_eq!(m.bus.read(base + 0x418, Word, &mut a), Ok(0));
    m.bus.write(base + 0x40c, Word, 0, &mut a).unwrap();
    assert_eq!(m.bus.read(base + 0x418, Word, &mut a), Ok(64));
    m.bus.write(base + 0x400, Word, 3, &mut a).unwrap();
    m.bus.write(base + 4, Word, 255, &mut a).unwrap();
    assert_eq!(m.bus.read(base + 0x3fc, Word, &mut a), Ok(1));
}

#[test]
fn shared_epoch_and_independent_load() {
    let mut latch = InterruptLatch::new();
    let mut a = Access::new(0, 100 + 36_000_000, &mut latch);
    let mut c = clocks::Clocks::new(1_800_000_000, 100);
    assert_eq!(c.read(0, Word, &mut a), Ok(1_800_000_001));
    c.write(8, Word, u32::MAX.into(), &mut a).unwrap();
    a.now += 24_000_000;
    assert_eq!(c.read(0, Word, &mut a), Ok(0));
    assert_eq!(c.read(0x1000, Double, &mut a), Ok(1_800_000_002_500_000));
}
#[test]
fn pl031_alarm_and_virtual_platform_rtc() {
    let mut m = test_board();
    let mut latch = InterruptLatch::new();
    let mut a = Access::new(0, 12_000_000, &mut latch);
    let pl = 0x20050000;
    let avp = 0x30240000;
    let dist = Platform::GOLDEN_GATE.distributor;
    m.bus.write(dist, Word, 1, &mut a).unwrap();
    m.bus.write(dist + 0x104, Word, 4, &mut a).unwrap();
    m.physical_icc(0, Encoding::new(3, 0, 4, 6, 0), Some(255));
    m.physical_icc(0, Encoding::new(3, 0, 12, 12, 6), Some(1));
    m.bus.write(pl + 4, Word, 1, &mut a).unwrap();
    assert_eq!(m.advance_to(0, a.now), Ok(Some(24_000_000)));
    a.now = 24_000_000;
    m.advance_to(0, a.now).unwrap();
    assert_eq!(m.bus.read(pl + 20, Word, &mut a), Ok(1));
    assert!(!m.pins(0).unwrap().fiq);
    m.bus.write(pl + 16, Word, 1, &mut a).unwrap();
    m.advance_to(0, a.now).unwrap();
    assert!(m.pins(0).unwrap().fiq);
    m.bus.write(pl + 28, Word, 1, &mut a).unwrap();
    m.advance_to(0, a.now).unwrap();
    assert!(!m.pins(0).unwrap().fiq);
    for (off, v) in [(0x18, 1), (0x38, 0xff_ffff_ffff_ffff), (0x20, 0), (0x20, 6)] {
        m.bus.write(avp + off, Double, v, &mut a).unwrap();
    }
    assert_eq!(m.bus.read(avp + 32, Double, &mut a), Ok(6));
    assert_eq!(m.bus.read(avp, Double, &mut a), Ok(1_000_000));
    assert!(m.bus.read(avp, Word, &mut a).is_err());
}
#[test]
fn legacy_mapper_setup_does_not_complete_host_requests() {
    let mut m = test_board();
    let mut latch = InterruptLatch::new();
    let mut a = Access::new(0, 0, &mut latch);
    let base = 0x30211000;
    assert_eq!(m.bus.read(base + 40, Double, &mut a), Ok(0));
    for (off, v) in [
        (0, 0x80000000),
        (16, 0x80010000),
        (24, 0),
        (32, 0),
        (8, 256),
    ] {
        m.bus.write(base + off, Double, v, &mut a).unwrap();
        assert_eq!(m.bus.read(base + off, Double, &mut a), Ok(v));
    }
    assert!(m.bus.write(base + 8, Double, u64::MAX, &mut a).is_err());
    assert!(m.bus.write(base + 24, Double, 1, &mut a).is_err());
    assert_eq!(m.bus.read(base + 32, Double, &mut a), Ok(0));
}

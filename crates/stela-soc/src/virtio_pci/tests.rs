use super::*;

#[test]
fn local_identity_is_scoped_and_rejects_foreign_messages() -> Result<()> {
    let query = b"SVID\x01\0\0\0";
    let mut reply = [0; 40];
    assert_eq!(live::Identity(None).exchange(query, &mut reply)?, 0);
    assert_eq!(live::Identity(Some(0)).exchange(query, &mut reply)?, 0);
    let mut vm = live::Identity(Some(123));
    assert_eq!(vm.exchange(b"unknown", &mut reply)?, 0);
    assert_eq!(vm.exchange(query, &mut reply[..39])?, 0);
    assert_eq!(reply, [0; 40]);
    assert_eq!(vm.exchange(query, &mut reply)?, 40);
    let first = reply;
    assert_eq!(vm.exchange(query, &mut reply)?, 40);
    assert_eq!(first, reply);
    live::Identity(Some(124)).exchange(query, &mut reply)?;
    assert_ne!(first, reply);
    Ok(())
}

#[test]
fn live_dma_rejects_cycles_ring_alias_and_missing_output_mapping() -> Result<()> {
    use stela_contracts::{
        bus::Access,
        dma::{Physical, Port, test_support::Ram},
        interrupt::InterruptLatch,
    };
    for (flags, addr) in [(1, 0x10d0u64), (2, 0x1080), (2, 0x1100)] {
        let (mut f, mut bytes) = fixture()?;
        bytes[28] = flags;
        bytes[16..24].copy_from_slice(&addr.to_le_bytes());
        let mut latch = InterruptLatch::new();
        let mut access = Access::new(0, 0, &mut latch);
        let mut ram = Ram::new(0x1000, 256);
        let mut port = Port {
            access: &mut access,
            stream: 1,
            memory: &mut ram,
            iommu: &mut Physical,
        };
        port.write(0x1000, &bytes).unwrap();
        assert!(f.service_dma(&mut port, &mut Echo).is_err());
        port.read(0x1000, &mut bytes).unwrap();
        assert_eq!(word(&bytes, 130), 0);
        assert!(!f.interrupt());
    }
    Ok(())
}

#[test]
fn j473_link_event_pending_masked_then_acknowledged_on_aic() {
    use stela_contracts::{
        bus::{Access, Bus, Width::*},
        interrupt::{AicInput, InterruptLatch},
    };
    let mut bus = Bus::new();
    bridge::j473::install(&mut bus, |_, _| {}).unwrap();
    let mut latch = InterruptLatch::new();
    let a = &mut Access::new(0, 0, &mut latch);
    let p = 0x6_8100_0000;
    bus.write(p + 0x80, Word, 0, a).unwrap();
    bus.write(p + 0x100, Word, 1 << 14, a).unwrap();
    bus.write(p + 0x80, Word, 1, a).unwrap();
    assert_eq!(bus.read(p + 0x100, Word, a), Ok(1 << 12));
    assert!(latch.take_aic_inputs().is_empty());
    let a = &mut Access::new(0, 1, &mut latch);
    bus.write(p + 0x104, Word, 0, a).unwrap();
    bus.write(p + 0x108, Word, 1 << 12, a).unwrap();
    bus.write(p + 0x10c, Word, 1 << 12, a).unwrap();
    bus.write(p + 0x101, Byte, 0x10, a).unwrap();
    assert_eq!(bus.read(p + 0x100, Word, a), Ok(0));
    let line = AicInput::new(0, 781);
    assert_eq!(
        latch.take_aic_inputs(),
        [(line, true), (line, false), (line, true), (line, false)]
    );
}

#[test]
fn j473_enumerates_only_port_zero_and_routes_the_memory_window() {
    use bridge::j473::install;
    use stela_contracts::{
        bus::{Access, Bus, Width::*},
        interrupt::InterruptLatch,
    };
    let mut bus = Bus::new();
    install(&mut bus, |_, _| {}).unwrap();
    assert!(install(&mut bus, |_, _| {}).is_err());
    let mut latch = InterruptLatch::new();
    let a = &mut Access::new(0, 0, &mut latch);
    let ecam = 0x6_9000_0000;
    for phy in [0x6_8008_0000, 0x6_8008_4000, 0x6_8008_8000] {
        for (request, ack, ready) in [(1, 5, 0), (3, 15, 1), (12, 0, 0)] {
            bus.write(phy, Word, request, a).unwrap();
            assert_eq!(bus.read(phy, Word, a), Ok(ack));
            assert_eq!(bus.read(phy + 8, Word, a), Ok(ready));
        }
    }
    assert_eq!(bus.read(ecam + 14, Byte, a), Ok(1));
    let cap = ecam + 0x40;
    assert_eq!(bus.read(cap + 0x2c, Word, a), Ok(2));
    bus.write(cap + 0x30, Half, 3, a).unwrap();
    assert_eq!(bus.read(cap + 0x30, Half, a), Ok(1));
    let absent = Ok(0xffff_ffff);
    for port in 1..4 {
        assert_eq!(bus.read(ecam + port * 0x8000, Word, a), absent);
    }
    assert_eq!(bus.read(ecam + 0x1000, Word, a), absent);
    assert_eq!(bus.read(ecam + 0x200000, Word, a), absent);
    assert_eq!(bus.read(ecam + 0x100000, Word, a), Ok(0x107f_1af4));
    bus.write(ecam + 0x18, Word, 0x00050500, a).unwrap();
    let ep = ecam + 0x500000;
    assert_eq!(bus.read(ecam + 0x100000, Word, a), absent);
    assert_eq!(bus.read(ep, Word, a), Ok(0x107f_1af4));
    bus.write(ep + 16, Word, 0xc0004000, a).unwrap();
    bus.write(ep + 4, Half, 2, a).unwrap();
    let bar = 0x6_c000_4000;
    bus.write(bar, Word, 1, a).unwrap();
    assert_eq!(bus.read(bar + 4, Word, a), Ok(1));
    bus.write(0x6_8100_0814, Word, 0, a).unwrap();
    assert_eq!(bus.read(ep, Word, a), absent);
    assert_eq!(bus.read(bar + 4, Word, a), absent);
    bus.write(0x6_8100_0814, Word, 1, a).unwrap();
    assert_eq!(bus.read(ep, Word, a), Ok(0x107f_1af4));
    bus.write(ecam + 4, Half, 0, a).unwrap();
    assert_eq!(bus.read(bar + 4, Word, a), absent);
}

#[test]
fn j473_preserves_existing_fabric_and_auxiliary_mappings() {
    use stela_contracts::bus::{Bus, Width};
    let mut bus = Bus::new();
    let owner = bus.add(alloc::boxed::Box::new(crate::dart::Dart::new(1, None)));
    let fabric = 0x6_8c00_0000;
    let subrange = 0x6_8008_4000;
    bus.map(owner, fabric, 0x4000, 0).unwrap();
    bus.map(owner, subrange, 0x4000, 0).unwrap();
    bridge::j473::install(&mut bus, |_, _| {}).unwrap();
    for base in [fabric, subrange] {
        assert_eq!(bus.route(base, Width::Word), Ok((owner, 0)));
    }
    assert_eq!(bus.name_at(subrange - 4), Some("J473-APCIE"));
    assert_eq!(bus.name_at(subrange + 0x4000), Some("J473-APCIE"));
}

#[test]
fn bridge_refuses_wrong_stream_and_stops_after_dma_failure() -> Result<()> {
    use stela_contracts::{
        bus::Access,
        dma::{Physical, Port, test_support::Ram},
        interrupt::{AicInput, InterruptLatch},
    };
    let (mut f, _) = fixture()?;
    f.config_write(16, 4, 0x8000)?;
    let line = AicInput::new(0, 7);
    let mut root = bridge::Root::new(f, Echo, line, 1, 0x1000)?;
    let mut latch = InterruptLatch::new();
    let mut access = Access::new(0, 0, &mut latch);
    let mut ram = Ram::new(0x1000, 256);
    let mut port = Port {
        access: &mut access,
        stream: 2,
        memory: &mut ram,
        iommu: &mut Physical,
    };
    assert_eq!(root.mmio(0x8100, 2, Some(0), &mut port), Err(Error::State));
    assert_eq!(root.mmio(0x8200, 1, None, &mut port)?, 0);
    port.stream = 1;
    assert_eq!(root.mmio(0x8100, 2, Some(0), &mut port), Err(Error::Dma));
    assert_eq!(root.mmio(0x8100, 2, Some(0), &mut port), Err(Error::State));
    assert_eq!(root.mmio(0x8014, 1, None, &mut port)?, 15 | 64);
    root.mmio(0x8014, 1, Some(0), &mut port)?;
    assert_eq!(root.mmio(0x8014, 1, None, &mut port)?, 0);
    assert_eq!(latch.take_aic_inputs(), [(line, true), (line, false)]);
    Ok(())
}

#[test]
fn bar_decode_and_bus_master_are_independent() -> Result<()> {
    let (mut f, mut m) = fixture()?;
    assert_eq!(f.decode(0, 4), None);
    f.config_write(16, 4, 0x80000000)?;
    assert_eq!(f.decode(0x80000100, 2), Some(0x100));
    for addr in [0x7fffffff, 0x80000fff, 0x80001000, u64::MAX] {
        assert_eq!(f.decode(addr, 4), None);
    }
    f.config_write(4, 2, 2)?;
    assert_eq!(f.service(0x1000, &mut m, &mut Echo), Err(Error::State));
    f.config_write(4, 2, 0)?;
    assert_eq!(f.decode(0x80000000, 4), None);
    Ok(())
}

#[test]
fn wraps_indices_and_respects_interrupt_suppression() -> Result<()> {
    let (mut f, mut m) = fixture()?;
    f.consumed = u16::MAX;
    m[64] = 1;
    m[66] = 0;
    assert_eq!(f.service(0x1000, &mut m, &mut Echo)?, 1);
    assert_eq!(word(&m, 130), 0);
    assert_eq!(dword(&m, 144), 4);
    assert!(!f.interrupt());
    Ok(())
}
struct Echo;
impl Backend for Echo {
    fn exchange(&mut self, req: &[u8], out: &mut [u8]) -> Result<usize> {
        out.get_mut(..req.len())
            .ok_or(Error::Backend)?
            .copy_from_slice(req);
        Ok(req.len())
    }
}
fn fixture() -> Result<(Function, [u8; 256])> {
    let mut f = Function::new(2)?;
    f.config_write(4, 2, 6)?;
    for (p, w, x) in [
        (20, 1, 1),
        (20, 1, 3),
        (8, 4, 1),
        (12, 4, 1),
        (20, 1, 11),
        (24, 2, 2),
        (32, 4, 0x1000),
        (40, 4, 0x1040),
        (48, 4, 0x1080),
        (28, 2, 1),
        (20, 1, 15),
    ] {
        f.bar_write(p, w, x)?;
    }
    let mut mem = [0; 256];
    for (p, addr, flags) in [(0, 0x10c0u64, 1), (16, 0x10d0, 2)] {
        mem[p..p + 8].copy_from_slice(&addr.to_le_bytes());
        mem[p + 8] = 4;
        mem[p + 12] = flags;
        mem[p + 14] = 1;
    }
    mem[66] = 1;
    mem[192..196].copy_from_slice(b"test");
    Ok((f, mem))
}
#[test]
fn capabilities_and_negotiation() -> Result<()> {
    let mut f = Function::new(2)?;
    assert_eq!(f.config_read(0, 4)?, 0x10421af4);
    f.config_write(16, 4, u32::MAX)?;
    assert_eq!(f.config_read(16, 4)?, 0xfffff000);
    let mut p = f.config_read(0x34, 1)? as usize;
    for kind in 1..=3 {
        assert_eq!(f.config_read(p, 1)?, 9);
        assert_eq!(f.config_read(p + 3, 1)?, kind);
        p = f.config_read(p + 1, 1)? as usize;
    }
    assert_eq!(p, 0);
    assert_eq!(f.bar_read(4, 4), Err(Error::State));
    f.config_write(4, 2, 2)?;
    f.bar_write(0, 4, 1)?;
    assert_eq!(f.bar_read(4, 4)?, 1);
    for s in [1, 3, 11] {
        f.bar_write(20, 1, s)?;
    }
    assert_eq!(f.bar_read(20, 1)?, 3);
    Ok(())
}
#[test]
fn notify_complete_ack_and_reset() -> Result<()> {
    let (mut f, mut m) = fixture()?;
    assert!(f.bar_write(0x100, 2, 0)?);
    assert_eq!(f.service(0x1000, &mut m, &mut Echo)?, 1);
    assert_eq!(&m[208..212], b"test");
    assert_eq!(word(&m, 130), 1);
    assert_eq!(dword(&m, 136), 4);
    assert!(f.interrupt());
    f.config_write(4, 2, 0x406)?;
    assert!(!f.interrupt());
    assert_eq!(f.bar_read(512, 1)?, 1);
    assert_eq!(f.bar_read(512, 1)?, 0);
    assert_eq!(f.service(0x1000, &mut m, &mut Echo)?, 0);
    f.bar_write(20, 1, 0)?;
    assert_eq!(f.bar_read(28, 2)?, 0);
    assert_eq!(f.service(0x1000, &mut m, &mut Echo), Err(Error::State));
    Ok(())
}
#[test]
fn malformed_chains_never_complete() -> Result<()> {
    for (offset, val) in [
        (14, 0),
        (14, 2),
        (0, 0),
        (16, 192),
        (28, 6),
        (66, 3),
        (7, 255),
        (68, 2),
    ] {
        let (mut f, mut m) = fixture()?;
        m[offset] = val;
        let before = m;
        assert!(f.service(0x1000, &mut m, &mut Echo).is_err());
        assert_eq!(m, before);
        assert!(!f.interrupt());
    }
    Ok(())
}

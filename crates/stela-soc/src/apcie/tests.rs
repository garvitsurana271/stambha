//! The bring-up `AppleT8112PCIe` and `AppleEmbeddedPCIE` perform (26B123),
//! step by step as the module documentation cites it, on a J473AP-shaped
//! controller.
use super::function::{PLACEHOLDER_DEVICE, PLACEHOLDER_VENDOR, Placeholder};
use super::*;
use stela_contracts::interrupt::InterruptLatch;
use stela_soc_data::board::{EndpointKind, PcieEndpoint};

const ECAM: u64 = 0x6_9000_0000;
const COMMON: u64 = 0x6_8000_0000;
const PHY: u64 = 0x6_8008_0000;
const PORT0: u64 = 0x6_8100_0000;
const GLUE0: u64 = 0x6_8008_4000;
const PORT_IRQ: u16 = 0x30d;
const MSI_OFFSET: u32 = 0x319;

fn controller() -> PcieController {
    PcieController {
        config: (ECAM, 0x1000_0000),
        common: COMMON,
        phy: PHY,
        windows: vec![(COMMON, 0x4000), (PHY, 0x9_0000), (PORT0, 0x8000)],
        memory: vec![
            (0x6_a000_0000, 0x6_a000_0000, 0x2000_0000),
            (0xc000_0000, 0x6_c000_0000, 0x4000_0000),
        ],
        msi_offset: MSI_OFFSET,
        msi_vectors: 32,
        ports: vec![PciePort {
            index: 0,
            registers: PORT0,
            phy_glue: GLUE0,
            irq: u32::from(PORT_IRQ),
            msi_base: 0,
            msi_vectors: 8,
            max_speed: 2,
            endpoint: Some(PcieEndpoint {
                kind: EndpointKind::Placeholder,
                iommu: 0,
            }),
        }],
    }
}

/// The placeholder, with an interrupt condition the test sets.
struct Raising {
    inner: Placeholder,
    raised: bool,
}

impl Function for Raising {
    fn config(&self) -> &ConfigSpace {
        self.inner.config()
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        self.inner.config_mut()
    }
    fn bar_read(
        &mut self,
        bar: usize,
        offset: u64,
        width: Width,
    ) -> Result<u64, stela_contracts::Refusal> {
        assert_eq!((bar, offset), (0, 0x10));
        let _ = width;
        Ok(0x1234)
    }
    fn bar_write(
        &mut self,
        _: usize,
        _: u64,
        _: Width,
        _: u64,
    ) -> Result<(), stela_contracts::Refusal> {
        Ok(())
    }
    fn take_message(&mut self) -> bool {
        core::mem::take(&mut self.raised)
    }
    fn reset(&mut self) {
        self.inner.reset();
        self.raised = false;
    }
    fn describe(&self) -> &'static str {
        "test function"
    }
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }
}

struct Bench {
    apcie: Apcie,
    latch: InterruptLatch,
}

impl Bench {
    fn new() -> Self {
        Self {
            apcie: Apcie::new(&controller(), |_| {
                Some(Box::new(Raising {
                    inner: Placeholder::new(),
                    raised: false,
                }))
            }),
            latch: InterruptLatch::new(),
        }
    }
    fn read(&mut self, address: u64, width: Width) -> u64 {
        let mut access = Access::new(0, 0, &mut self.latch);
        self.apcie.read(address, width, &mut access).unwrap()
    }
    fn write(&mut self, address: u64, width: Width, value: u64) {
        let mut access = Access::new(0, 0, &mut self.latch);
        self.apcie
            .write(address, width, value, &mut access)
            .unwrap()
    }
    fn r32(&mut self, address: u64) -> u32 {
        self.read(address, Width::Word) as u32
    }
    fn w32(&mut self, address: u64, value: u32) {
        self.write(address, Width::Word, u64::from(value))
    }
    fn or32(&mut self, address: u64, bits: u32) {
        let value = self.r32(address);
        self.w32(address, value | bits);
    }
    fn and32(&mut self, address: u64, bits: u32) {
        let value = self.r32(address);
        self.w32(address, value & bits);
    }
    fn cfg(bus: u64, device: u64, register: u64) -> u64 {
        ECAM | bus << 20 | device << 15 | register
    }
    fn asserted(&self, irq: u32) -> bool {
        self.latch
            .is_asserted(Wire::Aic(AicInput::new(0, irq as u16)))
    }
    fn raise(&mut self, raised: bool) {
        self.apcie
            .function_mut(0)
            .unwrap()
            .as_any_mut()
            .downcast_mut::<Raising>()
            .unwrap()
            .raised = raised;
        let mut access = Access::new(0, 0, &mut self.latch);
        self.apcie.update_wires(&mut access);
    }

    /// `_initializePhy`, `_waitForRefclkGood` and `_enableRootComplex`.
    fn root_complex(&mut self) {
        let control = self.r32(PHY);
        self.w32(PHY, control | 1);
        assert_ne!(self.r32(PHY) & 1 << 2, 0, "0x...9fab7c4 waits for bit 2");
        self.or32(PHY, 2);
        assert_ne!(self.r32(PHY) & 1 << 3, 0, "0x...9fab84c waits for bit 3");
        self.and32(PHY, !0x80);
        self.w32(COMMON + 0x24, 1);
        assert_ne!(self.r32(COMMON + 0x28) & 1 << 4, 0, "0x...9faa0fc");
        let reg = self.r32(COMMON + 0x34);
        self.w32(COMMON + 0x34, reg & !1);
        self.w32(COMMON + 0x54, 0x140);
        assert_eq!(self.r32(COMMON + 0x58) & 1, 0, "not ready before run");
        self.w32(COMMON + 0x50, 1);
        assert_eq!(
            self.r32(COMMON + 0x58) & 1,
            1,
            "0x...9fab590 waits for ready"
        );
    }

    /// `enablePortHardware`, `enableInterrupts`, `configMSIRange` and
    /// `enableLinkTraining` for port 0.
    fn port(&mut self) {
        self.port_hardware();
        self.or32(PORT0 + 0x80, 1);
    }

    /// `enablePortHardware`, `enableInterrupts` and `configMSIRange` for
    /// port 0: what `autoEnable` does at boot for a manual-enable port
    /// (flags 0xa, no link training).
    fn port_hardware(&mut self) {
        self.or32(PORT0 + 0x800, 1);
        assert_eq!(self.r32(PORT0 + 0x804) & 1, 1, "PORT_STATUS_READY");
        let lane = self.r32(GLUE0);
        self.w32(GLUE0, lane | 1);
        assert_ne!(self.r32(GLUE0) & 1 << 2, 0, "0x...9fa1dc8");
        self.or32(GLUE0, 2);
        assert_ne!(self.r32(GLUE0) & 1 << 3, 0, "0x...9fa1e8c");
        self.w32(PORT0 + 0x810, 1);
        self.w32(PORT0 + 0x814, 1);
        assert_eq!(
            self.r32(PORT0 + 0x208) & 1 << 2,
            0,
            "0x...9fa2074: never busy"
        );
        self.w32(PORT0 + 0x104, 0x27ff);
        self.w32(PORT0 + 0x100, 0xd800);
        assert!(!self.asserted(u32::from(PORT_IRQ)));
        self.w32(PORT0 + 0x128, 0);
        self.w32(PORT0 + 0x124, 3 << 4 | 1);
        self.w32(PORT0 + 0x168, 0xffff_f000);
        assert_eq!(self.r32(PORT0 + 0x208) & 1, 0, "down before training");
    }
}

/// J473AP's port 0 is manual-enable: `autoEnable` turns its hardware on at
/// boot without training it, and AMFM's `PrtC` enable trains it later,
/// `enableGated` sleeping until the link-up interrupt. AMFM's power cycle
/// takes it down through the PME_Turn_Off handshake and PERST#, and its
/// next enable trains it again.
#[test]
fn a_manual_port_trains_on_its_enable_and_goes_down_through_pme_turn_off() {
    let mut bench = Bench::new();
    bench.root_complex();
    bench.write(Bench::cfg(0, 0, 0x18), Width::Word, 0x0001_0100);
    bench.port_hardware();
    let function = Bench::cfg(1, 0, 0);
    assert_eq!(bench.r32(function), u32::MAX, "no function before training");
    assert!(!bench.asserted(u32::from(PORT_IRQ)));
    // AMFM's enable: `enableLinkTraining`, then the interrupt wakes
    // `enableGated` (`handleLinkUp` sets the port's state 4).
    bench.or32(PORT0 + 0x80, 1);
    assert_eq!(bench.r32(PORT0 + 0x208) & 1, 1);
    assert!(bench.asserted(u32::from(PORT_IRQ)));
    bench.w32(PORT0 + 0x100, INT_LINK_UP);
    assert_eq!(bench.r32(function) & 0xffff, u32::from(PLACEHOLDER_VENDOR));
    bench.write(function + 4, Width::Half, 6);
    // The power cycle: `requestPMEToBroadcast`, then `receivedPMEToAck`
    // and `isLinkInL2` see the handshake done at once.
    bench.or32(PORT0 + 0x8c, 0x11);
    assert_eq!(bench.r32(PORT0 + 0x8c), 0x10, "PME_TO_Ack");
    assert_ne!(bench.r32(PORT0 + 0x208) & 1 << 6, 0, "L2");
    bench.w32(PORT0 + 0x814, 0);
    assert_eq!(bench.r32(PORT0 + 0x208), 0, "down, out of L2");
    assert_eq!(bench.r32(function), u32::MAX);
    // The next enable trains the link again, to a function at power-on.
    bench.w32(PORT0 + 0x814, 1);
    bench.or32(PORT0 + 0x80, 1);
    assert_eq!(bench.r32(PORT0 + 0x208), 1);
    assert_eq!(bench.read(function + 4, Width::Half), 0);
    let (log, _) = bench.apcie.take_log();
    assert!(
        log.iter()
            .any(|line| line == "APCIE port 0 PME_Turn_Off acknowledged, link in L2\n"),
        "{log:?}"
    );
    // An untrained link acknowledges nothing.
    let mut bench = Bench::new();
    bench.root_complex();
    bench.port_hardware();
    bench.or32(PORT0 + 0x8c, 0x11);
    assert_eq!(bench.r32(PORT0 + 0x8c), 0x11);
}

#[test]
fn the_root_complex_and_port_come_up_and_the_link_up_interrupt_fires_and_clears() {
    let mut bench = Bench::new();
    bench.root_complex();
    bench.port();
    assert_eq!(bench.r32(PORT0 + 0x208) & 1, 1, "getLinkUp 0x...9fa4188");
    assert_eq!(bench.r32(PORT0 + 0x100) & INT_LINK_UP, INT_LINK_UP);
    assert!(bench.asserted(u32::from(PORT_IRQ)));
    // `clearLinkUpInterrupt` (0x...9fa0d54) writes 0x1000 to 0x100.
    bench.w32(PORT0 + 0x100, 0x1000);
    assert!(!bench.asserted(u32::from(PORT_IRQ)));
    let (log, dropped) = bench.apcie.take_log();
    assert_eq!(dropped, 0);
    assert!(
        log.iter()
            .any(|line| line.starts_with("APCIE port 0 link up gen2 x1"))
    );
    assert!(
        log.iter()
            .any(|line| line.starts_with("APCIE root complex running"))
    );
}

#[test]
fn ecam_reaches_the_root_port_then_the_function_on_its_secondary_bus() {
    let mut bench = Bench::new();
    // Before the link trains, bus 1 has no function.
    bench.root_complex();
    let root = Bench::cfg(0, 0, 0);
    assert_eq!(
        bench.r32(root),
        u32::from(ROOT_DEVICE) << 16 | u32::from(ROOT_VENDOR)
    );
    assert_eq!(bench.r32(root + 8) >> 8, 0x06_0400, "a PCI-to-PCI bridge");
    assert_eq!(bench.read(root + 0xe, Width::Byte), 1, "type 1 header");
    assert_eq!(
        bench.r32(Bench::cfg(0, 1, 0)),
        u32::MAX,
        "port 1 is not presented"
    );
    // `_expressCapOffset`: the capability walk from 0x34 reaches 0x70.
    let mut cap = bench.read(root + 0x34, Width::Byte);
    let mut express = None;
    while cap != 0 {
        if bench.read(root + cap, Width::Byte) == 0x10 {
            express = Some(cap);
        }
        cap = bench.read(root + cap + 1, Width::Byte);
    }
    assert_eq!(express, Some(0x70));
    assert_eq!(
        bench.read(root + 0x72, Width::Half) >> 4 & 0xf,
        4,
        "root port"
    );
    // IOPCIBridge numbers the buses.
    bench.write(root + 0x18, Width::Word, 0x0001_0100);
    assert_eq!(bench.r32(Bench::cfg(1, 0, 0)), u32::MAX, "link still down");
    bench.port();
    assert_ne!(bench.read(root + 0x82, Width::Half) & 1 << 13, 0, "DLLLA");
    let function = Bench::cfg(1, 0, 0);
    assert_eq!(
        bench.r32(function),
        u32::from(PLACEHOLDER_DEVICE) << 16 | u32::from(PLACEHOLDER_VENDOR)
    );
    assert_eq!(bench.r32(Bench::cfg(1, 1, 0)), u32::MAX, "one function");
    assert_eq!(bench.r32(Bench::cfg(2, 0, 0)), u32::MAX, "no bus 2");
    // The driver's DesignWare port logic keeps what it writes
    // (`_applyrcTunables` sets 0x8bc bit 0).
    bench.w32(root + 0x8bc, 1);
    assert_eq!(bench.r32(root + 0x8bc), 1);
    assert_eq!(bench.r32(root + 0x100), 0, "no extended capability");
    let (log, _) = bench.apcie.take_log();
    assert!(
        log.iter()
            .any(|line| line.contains("01:00.0 behind port 0 answers"))
    );
}

#[test]
fn a_bar_assigned_in_the_32_bit_window_reaches_the_function() {
    let mut bench = Bench::new();
    bench.root_complex();
    bench.write(Bench::cfg(0, 0, 0x18), Width::Word, 0x0001_0100);
    bench.port();
    let bar = Bench::cfg(1, 0, 0x10);
    bench.w32(bar, u32::MAX);
    assert_eq!(
        bench.r32(bar),
        0xffff_c000,
        "16 KiB, 32-bit, non-prefetchable"
    );
    bench.w32(bar, 0xc010_0000);
    bench.write(Bench::cfg(1, 0, 4), Width::Half, 2);
    assert_eq!(bench.r32(0x6_c010_0010), 0x1234);
    assert_eq!(bench.r32(0x6_c020_0000), u32::MAX, "no BAR claims it");
}

#[test]
fn each_message_of_an_enabled_msi_is_one_rise_of_its_aic_line() {
    let mut bench = Bench::new();
    bench.root_complex();
    bench.write(Bench::cfg(0, 0, 0x18), Width::Word, 0x0001_0100);
    bench.port();
    let function = Bench::cfg(1, 0, 0);
    bench.write(function + 0x5c, Width::Half, 3);
    bench.write(function + 0x52, Width::Half, 1);
    let _ = bench.latch.take_aic_inputs();
    bench.raise(true);
    assert!(
        bench.latch.take_aic_inputs().is_empty(),
        "bus mastering is off"
    );
    bench.write(function + 4, Width::Half, 6);
    let line = AicInput::new(0, (MSI_OFFSET + 3) as u16);
    for _ in 0..2 {
        bench.raise(true);
        assert_eq!(
            bench.latch.take_aic_inputs(),
            [(line, true), (line, false)],
            "one message"
        );
    }
    bench.raise(false);
    assert!(bench.latch.take_aic_inputs().is_empty());
}

#[test]
fn rid2sid_gives_the_function_its_stream_and_perst_resets_it() {
    let mut bench = Bench::new();
    bench.root_complex();
    bench.write(Bench::cfg(0, 0, 0x18), Width::Word, 0x0001_0100);
    bench.port();
    bench.write(Bench::cfg(1, 0, 4), Width::Half, 6);
    assert_eq!(bench.apcie.function_stream(0), None, "no mapping yet");
    bench.w32(PORT0 + 0x828, 1 << 31 | 1 << 16 | 0x0100);
    assert_eq!(bench.apcie.function_stream(0), Some(1));
    bench.w32(PORT0 + 0x814, 0);
    assert_eq!(bench.r32(PORT0 + 0x208) & 1, 0);
    assert_ne!(bench.r32(PORT0 + 0x100) & INT_LINK_DOWN, 0);
    assert_eq!(bench.apcie.function_stream(0), None);
    // The function lost its configuration with the reset.
    bench.w32(PORT0 + 0x814, 1);
    bench.w32(PORT0 + 0x80, 0);
    bench.w32(PORT0 + 0x80, 1);
    assert_eq!(bench.read(Bench::cfg(1, 0, 4), Width::Half), 0);
}

/// The BCM4387 advertises Function Level Reset, which macOS's recovery
/// after a Wi-Fi driver crash asks of it through device control
/// (`AppleOLYHAL::resetChipWithFLR`): the function starts over, its
/// configuration back at power-on, while the link stays up. A function that
/// does not advertise it ignores the bit.
#[test]
fn a_function_level_reset_starts_the_chip_over_and_keeps_the_link() {
    let mut bench = Bench::new();
    bench.apcie = Apcie::new(&controller(), |_| {
        Some(Box::new(crate::bcm4387::Bcm4387::new([2, 0, 0, 0, 0, 1])) as Box<dyn Function>)
    });
    bench.root_complex();
    bench.write(Bench::cfg(0, 0, 0x18), Width::Word, 0x0001_0100);
    bench.port();
    let function = Bench::cfg(1, 0, 0);
    // The chip's Express capability at 0xac: device capabilities' FLR bit.
    assert_eq!(bench.read(function + 0xac, Width::Byte), 0x10);
    assert_ne!(bench.r32(function + 0xb0) & 1 << 28, 0, "FLR capable");
    bench.w32(function + 0x10, 0xa000_0004);
    bench.write(function + 4, Width::Half, 6);
    // Initiate FLR (device control bit 15), as IOPCIFamily writes it.
    bench.write(function + 0xb4, Width::Half, 1 << 15);
    assert_eq!(bench.read(function + 4, Width::Half), 0, "command cleared");
    assert_eq!(bench.r32(function + 0x10), 4, "BAR0 back at power-on");
    assert_eq!(bench.read(function + 0xb4, Width::Half) & 1 << 15, 0);
    assert_eq!(bench.r32(PORT0 + 0x208) & 1, 1, "the link stays up");
    let (log, _) = bench.apcie.take_log();
    assert!(
        log.iter()
            .any(|line| line == "APCIE 01:00.0 behind port 0 function level reset\n"),
        "{log:?}"
    );
    let chip = bench
        .apcie
        .function_mut(0)
        .unwrap()
        .as_any_mut()
        .downcast_mut::<crate::bcm4387::Bcm4387>()
        .unwrap();
    assert!(
        chip.take_trace()
            .concat()
            .contains("WLAN chip reset (1 since")
    );
    // The placeholder advertises no FLR: the bit does nothing.
    let mut bench = Bench::new();
    bench.root_complex();
    bench.write(Bench::cfg(0, 0, 0x18), Width::Word, 0x0001_0100);
    bench.port();
    bench.write(function + 4, Width::Half, 6);
    bench.write(function + 0x78, Width::Half, 1 << 15);
    assert_eq!(bench.read(function + 4, Width::Half), 6);
}

#[test]
fn registers_are_32_bit_and_configuration_reads_are_at_most_32_bit() {
    let mut bench = Bench::new();
    let mut access = Access::new(0, 0, &mut bench.latch);
    assert!(
        bench
            .apcie
            .read(PORT0 + 0x80, Width::Half, &mut access)
            .is_err()
    );
    assert!(bench.apcie.read(ECAM, Width::Double, &mut access).is_err());
    assert!(bench.apcie.read(ECAM + 2, Width::Half, &mut access).is_ok());
}

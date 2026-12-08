//! The guest's network beside the native Wi-Fi chip: the chip owns it while
//! it runs, its USB Ethernet adapter unplugged, and its fallback plugs the
//! adapter's cable in again and gives it the frames.
use super::trackpad::cabled;
use super::*;
use stela_soc_data::board::{EndpointKind, PcieController, PcieEndpoint, PciePort};

/// J473AP's root complex with the BCM4387 on port 0 (`apcie` tests' map).
fn controller() -> PcieController {
    const COMMON: u64 = 0x6_8000_0000;
    const PHY: u64 = 0x6_8008_0000;
    const PORT0: u64 = 0x6_8100_0000;
    PcieController {
        config: (0x6_9000_0000, 0x1000_0000),
        common: COMMON,
        phy: PHY,
        windows: vec![(COMMON, 0x4000), (PHY, 0x9_0000), (PORT0, 0x8000)],
        memory: vec![
            (0x6_a000_0000, 0x6_a000_0000, 0x2000_0000),
            (0xc000_0000, 0x6_c000_0000, 0x4000_0000),
        ],
        msi_offset: 0x319,
        msi_vectors: 32,
        ports: vec![PciePort {
            index: 0,
            registers: PORT0,
            phy_glue: 0x6_8008_4000,
            irq: 0x30d,
            msi_base: 0,
            msi_vectors: 8,
            max_speed: 2,
            endpoint: Some(PcieEndpoint {
                kind: EndpointKind::Bcm4387,
                iommu: 0,
            }),
        }],
    }
}

fn with_network() -> AppleDevices {
    cabled(UsbCables {
        network: Some(Mac([2, 0, 0, 0, 0, 1])),
        ..UsbCables::default()
    })
}

fn with_chip() -> AppleDevices {
    let mut d = with_network();
    let dart = d
        .add_dart(
            Range {
                physical: 0x6_8200_0000,
                bytes: 0x4000,
            },
            16,
            None,
            None,
        )
        .unwrap();
    d.add_pcie(&controller(), &[(0, dart)]).unwrap();
    d
}

/// The DART the chip's DMA goes through, as `dart-apcie0` (its fault
/// interrupt and register window).
const DART: u64 = 0x6_8200_0000;
const DART_IRQ: u16 = 0x30e;
/// `dart,t8110`'s error status and its error flag (`dart::t8110`).
const DART_ERROR: u64 = DART + 0x100;
const DART_ERROR_FLAG: u64 = 1 << 31;

fn with_chip_and_dart_irq() -> AppleDevices {
    let mut d = with_network();
    let dart = d
        .add_dart(
            Range {
                physical: DART,
                bytes: 0x4000,
            },
            16,
            Some(AicInput::new(0, DART_IRQ)),
            None,
        )
        .unwrap();
    d.add_pcie(&controller(), &[(0, dart)]).unwrap();
    d
}

/// The link trained, bus 1 behind port 0, the chip's bus mastering on and
/// its requester ID mapped to stream 1, as macOS's PCIe stack leaves them.
fn enumerate(d: &mut AppleDevices) {
    const PORT0: u64 = 0x6_8100_0000;
    const ECAM: u64 = 0x6_9000_0000;
    d.write(0, PORT0 + 0x80, 4, 1, 0).unwrap();
    d.write(0, ECAM + 0x18, 4, 0x0001_0100, 0).unwrap();
    d.write(0, ECAM + (1 << 20) + 0x04, 4, 0x0006, 0).unwrap();
    d.write(0, PORT0 + 0x828, 4, 1 << 31 | 1 << 16 | 0x0100, 0)
        .unwrap();
}

/// The chip's firmware started as macOS's driver starts it, its control
/// submission ring at I/O address `ring` with one message waiting.
fn booted_with_a_message_at(d: &mut AppleDevices, ring: u64) {
    use crate::apcie::function::Function;
    use crate::bcm4387::{RAM_BASE, SHARED_WORD};
    use stela_contracts::bus::Width;
    let chip = d.wlan_mut(0).unwrap();
    chip.config_mut().write(0x70, Width::Word, 0x1813_0000);
    let mut arm = |offset: u64, value: u64| {
        chip.bar_write(0, 0x1000 + offset, Width::Word, value)
            .unwrap()
    };
    for (offset, value) in [(0x800, 1), (0x408, 0x23), (0x800, 0), (0x408, 0x21)] {
        arm(offset, value);
    }
    let chip = d.wlan_mut(0).unwrap();
    chip.bar_write(2, u64::from(RAM_BASE), Width::Word, 0xdead_0000)
        .unwrap();
    chip.bar_write(2, u64::from(SHARED_WORD), Width::Word, 0xffe4_001b)
        .unwrap();
    for (offset, value) in [(0x408, 0x3), (0x800, 0), (0x408, 0x1)] {
        chip.bar_write(0, 0x1000 + offset, Width::Word, value)
            .unwrap();
    }
    let mut read = |offset: u32| chip.bar_read(2, u64::from(offset), Width::Word).unwrap() as u32;
    let shared = read(SHARED_WORD);
    let info = read(shared + 0x30);
    let ring_mem = read(info);
    let h2d_write = read(info + 4);
    for (at, value) in [
        (ring_mem + 8, ring as u32),
        (ring_mem + 12, (ring >> 32) as u32),
        (h2d_write, 1),
    ] {
        chip.bar_write(2, u64::from(at), Width::Word, u64::from(value))
            .unwrap();
    }
    assert!(!chip.pending(), "nothing is read before the doorbell");
    chip.bar_write(0, 0x2a20, Width::Word, 1).unwrap();
}

/// A modeled chip's DMA to an I/O address its DART stream does not map
/// (a ring the model misread, or one a restarted driver unmapped) never
/// reaches the DART as a fault, which macOS's `AppleT8110DART` panics on
/// (`_fatalException`, 26B123 0xfffffe0009f37374): the chip falls back to
/// the USB Ethernet bridge instead, once it has lasted, and says why.
#[test]
fn a_chip_dma_the_dart_does_not_map_falls_back_without_a_dart_fault() {
    let mut d = with_chip_and_dart_irq();
    enumerate(&mut d);
    booted_with_a_message_at(&mut d, 0x1000);
    let mut ram = Ram::new(0x8_0000_0000, 0x1000);
    for now_ms in [0, crate::bcm4387::host::REFUSED_MS] {
        d.transfer_pcie(0, &mut ram, 0).unwrap();
        assert_eq!(d.wlan_mut(0).unwrap().fallback(), None);
        d.wlan_serve(&crate::bcm4387::host::HostView {
            now_ms,
            station: [2; 6],
            carrier: true,
            association: None,
            scan_generation: 0,
            scan: &[],
            join: None,
            guest_alive: true,
            driver_crashes: 0,
        });
    }
    let reason = d.wlan_mut(0).unwrap().fallback().map(String::from);
    assert!(
        reason
            .as_deref()
            .is_some_and(|reason| reason.contains("DMA read at 0x1000")),
        "{reason:?}"
    );
    assert_eq!(
        d.read(0, DART_ERROR, 4, 0).unwrap() & DART_ERROR_FLAG,
        0,
        "no DART fault"
    );
    assert!(
        !d.latch
            .is_asserted(stela_contracts::interrupt::Wire::Aic(AicInput::new(
                0, DART_IRQ
            )))
    );
}

/// A frame for the guest from the host network.
fn frame() -> Vec<u8> {
    let mut frame = vec![0xff; 6];
    frame.extend_from_slice(&[0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x08, 0x00]);
    frame.resize(60, 0);
    frame
}

/// Without the chip the USB Ethernet adapter carries the guest's network
/// as it always did: its cable follows the host link.
#[test]
fn without_the_chip_the_usb_adapter_carries_the_network() {
    let mut d = with_network();
    assert!(!d.wlan_present());
    d.network_carrier(true);
    assert!(d.usb_network().unwrap().carrier());
    d.network_carrier(false);
    assert!(!d.usb_network().unwrap().carrier());
}

/// With the chip the adapter's cable follows the host link too and the
/// frames are the adapter's while the guest has joined nothing, as they are
/// once the chip falls back, when the boot log says why.
#[test]
fn the_usb_adapter_has_the_network_until_a_join_and_after_a_fallback() {
    let mut d = with_chip();
    assert!(d.wlan_present() && d.wlan_active().is_none());
    d.network_carrier(true);
    assert!(d.usb_network().unwrap().carrier(), "nothing joined");
    assert_eq!(d.network_room(), d.usb_network().unwrap().has_room());
    assert!(d.network_take().is_none());
    d.wlan_mut(0)
        .unwrap()
        .fail(String::from("macOS's Wi-Fi driver never started"));
    assert!(d.wlan_active().is_none());
    assert!(d.wlan_present(), "the chip stays in the guest's tree");
    d.network_carrier(true);
    assert!(d.usb_network().unwrap().carrier(), "still plugged in");
    assert_eq!(d.network_room(), d.usb_network().unwrap().has_room());
    d.network_deliver_owned(frame()).unwrap();
    let log = d.take_pcie_log().concat();
    assert!(
        log.contains(
            "WIFI NATIVE fallback: macOS's Wi-Fi driver never started; macOS's network goes \
             back to the USB Ethernet bridge"
        ),
        "{log}"
    );
}

/// macOS gates the root complex's PMGR domains when it powers off. The
/// write was refused ("lifecycle sinks missing for /arm-io/apcie"); now the
/// link goes down, the port returns to its power-on registers, and the
/// chip is there again when the power is back.
#[test]
fn powering_the_root_complex_off_takes_the_link_down_and_resets_the_port() {
    const SUPPLY: u64 = 0x2_3b70_0450;
    const PORT0: u64 = 0x6_8100_0000;
    const ECAM: u64 = 0x6_9000_0000;
    let mut d = with_network();
    let dart = d
        .add_dart(
            Range {
                physical: DART,
                bytes: 0x4000,
            },
            16,
            None,
            None,
        )
        .unwrap();
    d.add_pcie(&controller(), &[(0, dart)]).unwrap();
    for device in &d.power_devices {
        assert!(!device.retention);
    }
    use stela_soc_data::board::PowerResource;
    let gate = coverage::DomainId { die: 0, device: 1 };
    let resource = |name: &str, owner| PowerResource {
        clock_role: stela_soc_data::board::ClockRole::Consumer,
        name: name.into(),
        clocks: vec![gate],
        power: vec![],
        owner: Some(owner),
        admission: coverage::Admission::Required,
    };
    let states = stela_soc_data::board::fixture_support::power_states_fixture(
        vec![(SUPPLY, 4)],
        vec![SUPPLY],
        vec![coverage::Domain {
            name: String::new(),
            id: gate,
            address: Some(SUPPLY),
            parents: [None; 4],
        }],
        vec![
            resource("/arm-io/apcie", PowerOwner::Mmio(ECAM)),
            resource("/arm-io/apcie/pci-bridge0", PowerOwner::Mmio(ECAM)),
        ],
    );
    d.add_power_states(
        &[Range {
            physical: SUPPLY,
            bytes: 4,
        }],
        &[SUPPLY],
    )
    .unwrap();
    d.connect_power_resources(&states, &[vec![dart]], &[false])
        .unwrap();
    assert!(d.power_refusals().is_empty());
    enumerate(&mut d);
    assert_eq!(d.read(0, PORT0 + 0x208, 4, 0).unwrap() & 1, 1);
    d.write(0, SUPPLY, 4, 0, 0).unwrap();
    assert_eq!(d.read(0, PORT0 + 0x208, 4, 0).unwrap() & 1, 0);
    assert_eq!(d.read(0, PORT0 + 0x828, 4, 0).unwrap(), 0);
    d.write(0, SUPPLY, 4, 0xf, 0).unwrap();
    enumerate(&mut d);
    assert_eq!(
        d.read(0, ECAM + (1 << 20), 4, 0).unwrap() & 0xffff,
        0x14e4,
        "the chip answers again"
    );
}

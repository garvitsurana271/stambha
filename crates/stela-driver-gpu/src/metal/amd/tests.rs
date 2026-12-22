use super::*;
use crate::metal::{open::PcieLink, vulkan::physical::PciBusInfo};

fn radv(device_type: PhysicalDeviceType) -> Identity {
    Identity {
        api_version: (1 << 22) | (4 << 12),
        driver_id: DriverId::MesaRadv,
        driver_version: 0,
        vendor_id: VENDOR_ID,
        device_id: 0x13c0,
        pipeline_cache_uuid: [0xad; 16],
        device_type,
        device_name: String::from("AMD Radeon Graphics (RADV RAPHAEL_MENDOCINO)"),
        conformance_version: [1, 4, 3, 0],
        pci_bus: Some(PciBusInfo {
            domain: 0,
            bus: 0x7a,
            device: 0,
            function: 0,
        }),
    }
}

fn attachment(external: bool) -> Attachment {
    Attachment {
        link: PcieLink {
            speed: 4,
            width: 16,
        },
        external,
        location_number: 3,
    }
}

/// GC 10.3.6, the graphics of Ryzen 7000 and 9000 processors, and its name
/// in amdgpu's interface.
const RAPHAEL: u32 = 149;
const NAME: Option<&str> = Some("GC_10_3_6");

#[cfg(feature = "amdgpu-port")]
#[test]
fn an_integrated_gpu_is_built_in_with_amdgpus_family_name() {
    let platform = admit_family(
        &radv(PhysicalDeviceType::IntegratedGpu),
        RAPHAEL,
        attachment(false),
    )
    .unwrap();
    assert_eq!(platform.architecture, "GC_10_3_6");
    assert_eq!(platform.location, DeviceLocation::BuiltIn);
    assert_eq!(platform.max_transfer_rate, 0);
    assert!(!platform.headless && !platform.removable);
    assert_eq!(platform.location_number, 3);
    assert_eq!(platform.linear_row_alignment, 256);
    assert_eq!(platform.linear_offset_alignment, 256);
    assert_eq!(platform.sparse_page_bytes, 64 << 10);
}

#[test]
fn a_discrete_gpu_reports_its_link_and_where_it_is() {
    let navi = 143;
    let slot = admit_named(
        &radv(PhysicalDeviceType::DiscreteGpu),
        navi,
        Some("NV"),
        attachment(false),
    )
    .unwrap();
    assert_eq!(slot.architecture, "NV");
    assert_eq!(slot.location, DeviceLocation::Slot);
    assert_eq!(
        slot.max_transfer_rate,
        attachment(false).link.bytes_per_second()
    );
    let external = admit_named(
        &radv(PhysicalDeviceType::DiscreteGpu),
        navi,
        Some("NV"),
        attachment(true),
    )
    .unwrap();
    assert_eq!(external.location, DeviceLocation::External);
    assert!(external.removable);
}

/// GC 12.0.0, the graphics of the Radeon RX 9000 series (Navi 44, the RX
/// 9060 XT) and its name in amdgpu's interface; the first generation with a
/// 128-byte row-pitch alignment.
const GC_12_0_0: u32 = 152;
const GC_12_0_0_NAME: Option<&str> = Some("GC_12_0_0");

#[test]
fn a_gfx12_gpu_addresses_128_byte_rows_in_place() {
    let navi = admit_named(
        &radv(PhysicalDeviceType::DiscreteGpu),
        GC_12_0_0,
        GC_12_0_0_NAME,
        attachment(false),
    )
    .unwrap();
    assert_eq!(navi.architecture, "GC_12_0_0");
    // GFX12 addresses a 128-byte row pitch in place (`ac_surface_get_pitch_align`);
    // the base address stays 256-byte aligned.
    assert_eq!(navi.linear_row_alignment, 128);
    assert_eq!(navi.linear_offset_alignment, 256);
}

#[test]
fn a_gfx11_gpu_keeps_its_256_byte_rows() {
    // The existing RAPHAEL (GC 10.3.6, GFX11) expectation: unchanged by the
    // GFX12 row-pitch alignment.
    let platform = admit_named(
        &radv(PhysicalDeviceType::DiscreteGpu),
        RAPHAEL,
        NAME,
        attachment(false),
    )
    .unwrap();
    assert_eq!(platform.linear_row_alignment, 256);
    assert_eq!(platform.linear_offset_alignment, 256);
}

#[test]
fn other_vendors_drivers_families_and_devices_are_refused() {
    let mut nvidia = radv(PhysicalDeviceType::DiscreteGpu);
    nvidia.vendor_id = 0x10de;
    assert_eq!(
        admit_named(&nvidia, RAPHAEL, NAME, attachment(false)),
        Err(Refusal::NotAmd { vendor_id: 0x10de })
    );
    let mut venus = radv(PhysicalDeviceType::DiscreteGpu);
    venus.driver_id = DriverId::MesaVenus;
    assert_eq!(
        admit_named(&venus, RAPHAEL, NAME, attachment(false)),
        Err(Refusal::NotRadv(DriverId::MesaVenus))
    );
    assert_eq!(
        admit_named(
            &radv(PhysicalDeviceType::DiscreteGpu),
            0,
            None,
            attachment(false)
        ),
        Err(Refusal::UnknownFamily { family: 0 })
    );
    assert_eq!(
        admit_named(
            &radv(PhysicalDeviceType::Cpu),
            RAPHAEL,
            NAME,
            attachment(false)
        ),
        Err(Refusal::NotGpu(PhysicalDeviceType::Cpu))
    );
}

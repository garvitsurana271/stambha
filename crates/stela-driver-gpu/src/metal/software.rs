//! The software Vulkan stack: lavapipe (Mesa's llvmpipe Vulkan driver) as a
//! Metal device for a GPU whose own driver cannot serve one. The device has
//! no PCI function and no display of its own: the kernel driver still drives
//! the panel, while this stack draws the frames.
//!
//! Only compiled when the image links the `swrast` driver
//! (`STELA_VULKAN_SWRAST=1 cargo xtask gpu nvk`).
use super::{
    abi::DeviceLocation,
    capabilities::Platform,
    open::{Admission, Attachment, Refusal as OpenRefusal},
    vulkan::{
        DriverId, PhysicalDeviceType,
        backend::Emulations,
        physical::{HeapLayout, Identity},
    },
};
use alloc::string::String;

/// Why a physical device is not the software Metal device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    NotSoftware(DriverId),
    NotCpu(PhysicalDeviceType),
}

/// The Vulkan device must be lavapipe's, reporting a CPU device.
pub fn admit(
    identity: &Identity,
    _chip: u32,
    attachment: Attachment,
) -> Result<Platform, OpenRefusal> {
    let software = || {
        if identity.driver_id != DriverId::MesaLlvmPipe {
            return Err(Refusal::NotSoftware(identity.driver_id));
        }
        if identity.device_type != PhysicalDeviceType::Cpu {
            return Err(Refusal::NotCpu(identity.device_type));
        }
        Ok(())
    };
    software().map_err(OpenRefusal::Software)?;
    Ok(Platform {
        architecture: String::from("llvmpipe"),
        location: DeviceLocation::BuiltIn,
        location_number: attachment.location_number,
        max_transfer_rate: 0,
        // The display is the kernel driver's, not this device's.
        headless: true,
        removable: false,
        linear_row_alignment: 16,
        linear_offset_alignment: 16,
        sparse_page_bytes: 64 << 10,
        heaps: HeapLayout::Disjoint,
    })
}

/// The software stack's Metal admission. lavapipe offers the Vulkan features
/// the binding ABI requires, so no substitutes are declared for it.
pub const ADMISSION: Admission = Admission {
    admit,
    emulations: |_| Emulations::EMPTY,
};

#[cfg(all(feature = "metal-linked", not(test), target_os = "uefi"))]
pub const DRIVER: super::native::Driver = {
    use super::native::vk;
    use core::ffi::{c_char, c_void};
    unsafe extern "system" {
        /// lavapipe's loader entry, renamed by the image build
        /// (`xtask/src/gpu/nvk.rs`).
        fn lvp_icdGetInstanceProcAddr(
            instance: vk::Instance,
            name: *const c_char,
        ) -> vk::PFN_vkVoidFunction;
    }
    unsafe extern "C" {
        /// The NIR options lavapipe builds each stage's shaders with.
        fn stela_lvp_nir_options(physical: vk::PhysicalDevice, stage: u32) -> *const c_void;
    }
    super::native::Driver {
        system_memory: None,
        get_instance_proc_addr: lvp_icdGetInstanceProcAddr,
        nir_options: stela_lvp_nir_options,
        submit_thread: None,
        refusals: None,
        keep_lost: false,
        check_first_submission: false,
        software: true,
    }
};

//! The PC firmware's own boot entries for the startup menu
//! (`stela_loader::firmware_boot`): every listed entry in `BootOrder` except
//! those that start this disk. One starts by naming it in `BootNext` and
//! restarting, so the firmware boots it as from its own boot menu, whatever
//! its path holds.
use crate::output;
use alloc::{string::String, vec::Vec};
use stela_loader::firmware_boot::{self, LoadOption};
use uefi::{
    CString16, Status,
    boot::{self, OpenProtocolAttributes, OpenProtocolParams},
    cstr16,
    proto::{device_path::DevicePath, loaded_image::LoadedImage},
    runtime::{self, ResetType, VariableAttributes, VariableVendor},
};

pub(crate) struct Entry {
    pub number: u16,
    pub name: String,
    /// It starts a system on the PC's disks (`LoadOption::on_disk`).
    pub on_disk: bool,
}

/// The firmware's listed boot entries in its order, without Stela's own.
pub(crate) fn list() -> Vec<Entry> {
    let vendor = VariableVendor::GLOBAL_VARIABLE;
    let Ok((order, _)) = runtime::get_variable_boxed(cstr16!("BootOrder"), &vendor) else {
        return Vec::new();
    };
    let own = own_path().unwrap_or_default();
    let mut entries = Vec::new();
    for number in firmware_boot::order(&order) {
        let Ok(name) = CString16::try_from(firmware_boot::variable(number).as_str()) else {
            continue;
        };
        let Ok((bytes, _)) = runtime::get_variable_boxed(&name, &vendor) else {
            continue;
        };
        match LoadOption::parse(&bytes) {
            Ok(option) if option.listed() && !option.starts_from(&own) => entries.push(Entry {
                number,
                on_disk: option.on_disk(),
                name: match option.description.is_empty() {
                    true => firmware_boot::variable(number),
                    false => option.description,
                },
            }),
            Ok(_) => {}
            Err(error) => output::arguments(format_args!(
                "FIRMWARE ENTRY {} skipped: {error}\n",
                firmware_boot::variable(number)
            )),
        }
    }
    entries
}

/// Restart into entry `number`; returns only when `BootNext` cannot be set.
pub(crate) fn start(number: u16) -> &'static str {
    let attributes = VariableAttributes::NON_VOLATILE
        | VariableAttributes::BOOTSERVICE_ACCESS
        | VariableAttributes::RUNTIME_ACCESS;
    let result = runtime::set_variable(
        cstr16!("BootNext"),
        &VariableVendor::GLOBAL_VARIABLE,
        attributes,
        &number.to_le_bytes(),
    );
    if result.is_err() {
        return "the firmware refused BootNext, so it cannot be asked to start that entry";
    }
    output::arguments(format_args!(
        "FIRMWARE ENTRY {} next; restarting\n",
        firmware_boot::variable(number)
    ));
    runtime::reset(ResetType::COLD, Status::SUCCESS, None)
}

/// The device path `stela.efi` was loaded from: the device it sits on, and
/// the file itself.
///
/// The file is what tells this image from another loader on the same
/// partition. A PC's EFI partition holds Windows Boot Manager beside
/// `\EFI\stela\stela.efi`, and a path that names only the partition made
/// every one of them look like this image, so the menu left the PC's own
/// systems out (`LoadOption::starts_from`).
fn own_path() -> Option<Vec<u8>> {
    let image = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle()).ok()?;
    let device = image.device()?;
    // SAFETY: the path is only read, while no driver changes this handle.
    let path = unsafe {
        boot::open_protocol::<DevicePath>(
            OpenProtocolParams {
                handle: device,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    }
    .ok()?;
    let mut own = path.as_bytes().to_vec();
    if let Some(file) = image.file_path() {
        // The device's own path ends with its end node, which the image's
        // file path brings its own of.
        if own.ends_with(&[0x7f, 0xff, 0x04, 0x00]) {
            own.truncate(own.len() - 4);
        }
        own.extend_from_slice(file.as_bytes());
    }
    Some(own)
}

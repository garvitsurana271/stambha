//! DRM character-device numbering over the shared Linux file service, plus
//! native `BACKLIGHT_RAW` panel brightness control.
use stela_linux::{client, owner::Errno};

/// Open DRM's character device `minor`, for a descriptor or negative errno.
///
/// # Safety
/// Entered in a Linux owner on a task; the open operation may sleep.
pub unsafe fn open(minor: u32) -> Errno {
    const DRM_MAJOR: u32 = 226;
    const MINOR_BITS: u32 = 20;
    const READ_WRITE: u32 = 2;
    // SAFETY: the caller supplies the entered owner and task.
    unsafe { client::open(DRM_MAJOR << MINOR_BITS | minor, READ_WRITE) }
}

#[cfg(feature = "linux-drm")]
unsafe extern "C" {
    fn stela_linux_backlight_info(current: *mut u32, max: *mut u32) -> core::ffi::c_int;
    fn stela_linux_backlight_set(level: u32) -> core::ffi::c_int;
    fn stela_linux_backlight_power(on: core::ffi::c_int) -> core::ffi::c_int;
    fn stela_linux_backlight_props(
        name: *mut u8,
        name_size: usize,
        owner: *mut u8,
        owner_size: usize,
        level: *mut u32,
        max: *mut u32,
    ) -> core::ffi::c_int;
}

/// The first Linux `BACKLIGHT_RAW` device as its properties hold it
/// ([`backlight_props`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BacklightProps {
    name: [u8; 32],
    owner: [u8; 32],
    pub level: u32,
    pub max: u32,
}

impl BacklightProps {
    /// Its device's name, such as `intel_backlight` or `amdgpu_bl0`.
    pub fn name(&self) -> &str {
        text(&self.name)
    }
    /// The driver and device that registered it, such as `i915 0000:00:02.0`.
    pub fn owner(&self) -> &str {
        text(&self.owner)
    }
}

/// A NUL-terminated C string in `bytes`, up to its first NUL.
fn text(bytes: &[u8]) -> &str {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    core::str::from_utf8(&bytes[..end]).unwrap_or("?")
}

/// The first registered Linux `BACKLIGHT_RAW` device's name, owner, level
/// and maximum as its properties hold them, which its driver keeps: no
/// `get_brightness` call, so no GPU register is read; or a negative errno.
///
/// # Safety
/// Entered in a Linux owner on a task; the device's lock may sleep.
#[cfg(feature = "linux-drm")]
pub unsafe fn backlight_props() -> Result<BacklightProps, i32> {
    let mut props = BacklightProps::default();
    // SAFETY: the caller supplies the entered owner and task; each buffer is
    // valid for the size given.
    let rc = unsafe {
        stela_linux_backlight_props(
            props.name.as_mut_ptr(),
            props.name.len() - 1,
            props.owner.as_mut_ptr(),
            props.owner.len() - 1,
            &mut props.level,
            &mut props.max,
        )
    };
    if rc == 0 { Ok(props) } else { Err(rc) }
}

/// Reads `(current, max)` brightness from the first registered Linux
/// `BACKLIGHT_RAW` device (e.g. `amdgpu_bl0`), or a negative errno.
///
/// # Safety
/// Entered in a Linux owner on a task; `get_brightness` may sleep.
#[cfg(feature = "linux-drm")]
pub unsafe fn backlight_info() -> Result<(u32, u32), i32> {
    let (mut current, mut max) = (0u32, 0u32);
    // SAFETY: the caller supplies the entered owner and task; pointers are valid.
    let rc = unsafe { stela_linux_backlight_info(&mut current, &mut max) };
    if rc == 0 { Ok((current, max)) } else { Err(rc) }
}

/// Sets the first registered Linux `BACKLIGHT_RAW` device to `level`.
///
/// # Safety
/// Entered in a Linux owner on a task; `update_status` may sleep.
#[cfg(feature = "linux-drm")]
pub unsafe fn backlight_set(level: u32) -> Result<(), i32> {
    // SAFETY: the caller supplies the entered owner and task.
    let rc = unsafe { stela_linux_backlight_set(level) };
    if rc == 0 { Ok(()) } else { Err(rc) }
}

/// Powers the first registered Linux `BACKLIGHT_RAW` device on or off, so a
/// mode set that left it blank can light its panel again.
///
/// # Safety
/// Entered in a Linux owner on a task; `update_status` may sleep.
#[cfg(feature = "linux-drm")]
pub unsafe fn backlight_power(on: bool) -> Result<(), i32> {
    // SAFETY: the caller supplies the entered owner and task.
    let rc = unsafe { stela_linux_backlight_power(on as core::ffi::c_int) };
    if rc == 0 { Ok(()) } else { Err(rc) }
}

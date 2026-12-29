use crate::{Result, error::Io};
use core::ptr::NonNull;
use windows_sys::Win32::System::{
    Diagnostics::Debug::FlushInstructionCache,
    Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc,
        VirtualFree, VirtualProtect,
    },
    Threading::GetCurrentProcess,
};

pub(super) fn allocate(length: usize) -> Result<NonNull<u8>> {
    // SAFETY: request dedicated private RW pages, with no address preference.
    let pointer = unsafe {
        VirtualAlloc(
            core::ptr::null(),
            length,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    NonNull::new(pointer.cast())
        .ok_or_else(std::io::Error::last_os_error)
        .io("allocate RW native code")
}

pub(super) unsafe fn protect_executable(pointer: NonNull<u8>, length: usize) -> Result<()> {
    let mut previous = 0;
    // SAFETY: the caller uniquely owns these initialized, committed pages.
    let protected = unsafe {
        VirtualProtect(
            pointer.as_ptr().cast(),
            length,
            PAGE_EXECUTE_READ,
            &mut previous,
        )
    };
    if protected == 0 {
        return Err(std::io::Error::last_os_error()).io("protect native code RX");
    }
    // SAFETY: the pages are still live in this process and are not yet published.
    let flushed =
        unsafe { FlushInstructionCache(GetCurrentProcess(), pointer.as_ptr().cast(), length) };
    if flushed == 0 {
        return Err(std::io::Error::last_os_error()).io("flush native instruction cache");
    }
    Ok(())
}

pub(super) unsafe fn release(pointer: NonNull<u8>, _length: usize) {
    // SAFETY: the caller owns the original VirtualAlloc base. MEM_RELEASE
    // requires a size of zero and releases its entire reservation.
    unsafe { VirtualFree(pointer.as_ptr().cast(), 0, MEM_RELEASE) };
}

use crate::{Result, error::Io};
use core::ptr::NonNull;
use stela_contracts::refuse;

pub(super) fn allocate(length: usize) -> Result<NonNull<u8>> {
    // SAFETY: request a new private mapping, checking the result before use.
    let pointer = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            length,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if pointer == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error()).io("allocate RW native code");
    }
    let Some(mapping) = NonNull::new(pointer.cast()) else {
        // SAFETY: address zero was returned by a successful mmap above.
        unsafe { libc::munmap(pointer, length) };
        return Err(refuse!("OS returned an unusable null native mapping").into());
    };
    Ok(mapping)
}

pub(super) unsafe fn protect_executable(pointer: NonNull<u8>, length: usize) -> Result<()> {
    // SAFETY: the caller uniquely owns this initialized allocation. On x86-64
    // instruction and data caches are coherent for the published mapping.
    let result = unsafe {
        libc::mprotect(
            pointer.as_ptr().cast(),
            length,
            libc::PROT_READ | libc::PROT_EXEC,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error()).io("protect native code RX");
    }
    Ok(())
}

pub(super) unsafe fn release(pointer: NonNull<u8>, length: usize) {
    // SAFETY: the caller exclusively owns the original allocation.
    unsafe { libc::munmap(pointer.as_ptr().cast(), length) };
}

//! Owned test mappings. A mapping is writable only while the test updates it.
use core::{ffi::c_void, ptr::NonNull};
use std::io;

pub enum Access {
    Data,
    ReadOnly,
    Code,
    None,
}

pub struct RegionMemory {
    pointer: NonNull<c_void>,
    length: usize,
}

// SAFETY: `RegionMemory` uniquely owns an `mmap` reservation and callers serialize
// page protection updates and table lookups across test threads.
unsafe impl Send for RegionMemory {}
// SAFETY: same ownership and external synchronization invariant as `Send`.
unsafe impl Sync for RegionMemory {}

impl RegionMemory {
    pub fn new(length: usize) -> io::Result<Self> {
        // SAFETY: requests a separate, initially inaccessible OS reservation.
        let pointer = unsafe { platform::allocate(length) };
        Ok(Self {
            pointer: NonNull::new(pointer).ok_or_else(io::Error::last_os_error)?,
            length,
        })
    }

    pub fn address(&self) -> u64 {
        self.pointer.as_ptr() as u64
    }

    /// The caller must keep the selected pages idle throughout the change.
    pub fn protect(&self, offset: usize, length: usize, access: Access) -> io::Result<()> {
        assert!(
            offset
                .checked_add(length)
                .is_some_and(|end| end <= self.length)
        );
        // SAFETY: this is an extent of the owned reservation, idle per contract.
        let address = unsafe { self.pointer.as_ptr().cast::<u8>().add(offset).cast() };
        if unsafe { platform::protect(address, length, access) } {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Drop for RegionMemory {
    fn drop(&mut self) {
        // SAFETY: this is the original reservation and no owner outlives it.
        assert!(unsafe { platform::release(self.pointer.as_ptr(), self.length) });
    }
}

mod platform {
    use super::{Access, c_void};

    pub unsafe fn allocate(length: usize) -> *mut c_void {
        let result = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                length,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if result == libc::MAP_FAILED {
            core::ptr::null_mut()
        } else {
            result
        }
    }

    pub unsafe fn release(pointer: *mut c_void, length: usize) -> bool {
        unsafe { libc::munmap(pointer, length) == 0 }
    }

    pub unsafe fn protect(pointer: *mut c_void, length: usize, access: Access) -> bool {
        let access = match access {
            Access::Data => libc::PROT_READ | libc::PROT_WRITE,
            Access::ReadOnly => libc::PROT_READ,
            Access::Code => libc::PROT_READ | libc::PROT_EXEC,
            Access::None => libc::PROT_NONE,
        };
        unsafe { libc::mprotect(pointer, length, access) == 0 }
    }
}

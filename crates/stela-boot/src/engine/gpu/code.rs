//! Executable pages for the image's software JIT. LLVM asks for mapped memory
//! through `llvm::sys::Memory`, which the image answers with this allocator:
//! pinned write-back pages in the GPU's shared page window, mapped with the
//! window's generated-code leaf. The pages are executable at the address
//! LLVM sees, so no second alias or relocation of LLVM's pointers is needed.
//!
//! Only the opt-in lavapipe image links a JIT, but these hooks are harmless
//! when nothing calls them. They use the same life cycle as `file.rs`: pin
//! the pages, reserve window addresses, install leaves, and remove with a
//! shootdown before the reservation and pins go back.
use super::{PAGE, Unmapped, installed, slice, unmapped};
use crate::{layout, native_memory::SOURCE, output};
use alloc::collections::BTreeMap;
use core::{
    cell::UnsafeCell,
    ffi::{c_int, c_void},
    ptr,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use stela_boot_core::page_window;
use stela_drivers::bus::dma::memory::{CacheAttribute, PageSource, PinnedPages};

const ENODEV: c_int = 19;
const EINVAL: c_int = 22;
const ENOMEM: c_int = 12;

/// One JIT allocation: the window addresses and the pages behind them.
struct Allocation {
    pages: usize,
    /// Keeps the backing pages pinned until the allocation is released.
    _held: PinnedPages,
}

#[derive(Default)]
struct Table {
    /// By the first window address of an allocation.
    allocations: BTreeMap<u64, Allocation>,
}

struct Locked {
    held: AtomicBool,
    table: UnsafeCell<Option<Table>>,
}

// SAFETY: `held` guards `table`.
unsafe impl Sync for Locked {}

static TABLE: Locked = Locked {
    held: AtomicBool::new(false),
    table: UnsafeCell::new(None),
};

/// Runs `body` over the table. Page table work takes the window's own locks,
/// so it stays outside; a slice must not end while this lock is held.
fn with<T>(body: impl FnOnce(&mut Table) -> T) -> T {
    super::slice::without_yields(|| {
        while TABLE
            .held
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: the held lock; nothing below re-enters it.
        let result = body(unsafe { &mut *TABLE.table.get() }.get_or_insert_default());
        TABLE.held.store(false, Ordering::Release);
        result
    })
}

/// The most recent code allocations, published without a lock so a fault
/// handler can say whether its address was one of them. A fault cannot take
/// the table's spinlock: it may have been taken when the fault happened.
const REPORT_SLOTS: usize = 8;
static REPORT_BASE: [AtomicU64; REPORT_SLOTS] = [const { AtomicU64::new(0) }; REPORT_SLOTS];
static REPORT_END: [AtomicU64; REPORT_SLOTS] = [const { AtomicU64::new(0) }; REPORT_SLOTS];
static REPORT_NEXT: AtomicUsize = AtomicUsize::new(0);

fn report(address: u64, end: u64) {
    let slot = REPORT_NEXT.fetch_add(1, Ordering::Relaxed) % REPORT_SLOTS;
    REPORT_END[slot].store(end, Ordering::Relaxed);
    REPORT_BASE[slot].store(address, Ordering::Release);
}

/// Whether `address` lies in one of the recent code allocations.
pub(crate) fn fault_allocation(address: u64) -> Option<(u64, u64)> {
    (0..REPORT_SLOTS).find_map(|slot| {
        let base = REPORT_BASE[slot].load(Ordering::Acquire);
        (base != 0 && (base..REPORT_END[slot].load(Ordering::Relaxed)).contains(&address))
            .then_some((base, REPORT_END[slot].load(Ordering::Relaxed)))
    })
}

/// Allocate `size` bytes of executable memory, page-rounded, in the window.
fn allocate(size: usize) -> Result<u64, c_int> {
    if size == 0 {
        return Err(EINVAL);
    }
    let count = size.div_ceil(PAGE as usize);
    // The window's locks are taken below, so no yield may happen here.
    slice::without_yields(|| {
        let gpu = installed().ok_or(ENODEV)?;
        let held = SOURCE
            .allocate(
                count * PAGE as usize,
                PAGE as usize,
                CacheAttribute::WriteBack,
            )
            .map_err(|_| ENOMEM)?;
        let address = gpu.window.reserve(count).ok_or(ENOMEM);
        let address = match address {
            Ok(address) => address,
            Err(error) => return Err(error),
        };
        for &physical in held.physical_pages() {
            // SAFETY: a page this allocation owns, in the physical map.
            unsafe { ptr::write_bytes(layout::physical(physical) as *mut u8, 0, PAGE as usize) };
        }
        let installed_all = held
            .physical_pages()
            .iter()
            .zip(0..)
            .all(|(&physical, page)| {
                gpu.window
                    .install_client(address + page * PAGE, page_window::code_leaf(physical))
            });
        if !installed_all {
            unmapped(Unmapped::Code);
            if gpu.window.remove(address, count) {
                gpu.window.release(address, count);
            }
            return Err(ENOMEM);
        }
        with(|table| {
            table
                .allocations
                .insert(address, Allocation { pages: count, _held: held })
        });
        report(address, address + count as u64 * PAGE);
        output::arguments(format_args!(
            "GPU JIT code alloc {address:#x} +{:#x} bytes ({count} pages)\n",
            count * PAGE as usize
        ));
        Ok(address)
    })
}

fn release(address: u64, size: usize) -> Result<(), c_int> {
    let count = size.div_ceil(PAGE as usize);
    let taken = with(|table| {
        let starts = table.allocations.get(&address).map(|a| a.pages);
        if starts == Some(count) {
            table.allocations.remove(&address)
        } else {
            None
        }
    });
    let Some(allocation) = taken else {
        return Err(EINVAL);
    };
    let Some(gpu) = installed() else {
        return Ok(());
    };
    unmapped(Unmapped::Code);
    // A processor that kept the translation keeps the pages until the
    // shootdown completes; `allocation` keeps its pins until then too.
    if gpu.window.remove(address, count) {
        gpu.window.release(address, count);
    }
    output::arguments(format_args!(
        "GPU JIT code release {address:#x} +{:#x} bytes\n",
        size
    ));
    drop(allocation);
    Ok(())
}

#[unsafe(no_mangle)]
extern "C" fn stela_libc_code_alloc(size: usize) -> *mut c_void {
    match allocate(size) {
        Ok(address) => address as *mut c_void,
        Err(error) => -(error as isize) as *mut c_void,
    }
}

#[unsafe(no_mangle)]
extern "C" fn stela_libc_code_release(address: *mut c_void, size: usize) -> c_int {
    release(address as u64, size).map_or_else(|error| error, |()| 0)
}

#[unsafe(no_mangle)]
extern "C" fn stela_libc_code_protect(
    address: *mut c_void,
    size: usize,
    executable: c_int,
    writable: c_int,
) -> c_int {
    let address = address as u64;
    let known = with(|table| {
        table
            .allocations
            .get(&address)
            .is_some_and(|a| size <= a.pages * PAGE as usize)
    });
    if !known {
        return 1;
    }
    // The leaves are writable and executable from the start. The IRETQ
    // serialization the translator uses for its own code window corrupts
    // register state in this release image when called from LLVM's memory
    // manager; x86 keeps its instruction cache coherent with stores, so no
    // barrier is needed here.
    output::arguments(format_args!(
        "GPU JIT code protect {address:#x} +{size:#x} bytes exec={executable} write={writable} known={known}\n"
    ));
    let _ = (executable, writable);
    0
}

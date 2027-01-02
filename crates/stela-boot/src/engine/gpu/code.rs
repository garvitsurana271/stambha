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
const EBUSY: c_int = 16;

/// One JIT allocation: the window addresses and the pages behind them.
struct Allocation {
    pages: usize,
    /// The window leaf installed for each page, so a protection request that
    /// matches it changes nothing.
    leaves: alloc::vec::Vec<u64>,
    /// Whether each page's leaf is the installed one: a failed replacement
    /// may have cleared the range first, and then no request may match and
    /// return early as if it were mapped.
    valid: alloc::vec::Vec<bool>,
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
/// Odd while a slot's record is being replaced: a fault read retries and
/// answers unknown rather than pair a new end with the old base (or the
/// reverse) when the eight-slot ring wraps.
static REPORT_STAMP: [AtomicU64; REPORT_SLOTS] = [const { AtomicU64::new(0) }; REPORT_SLOTS];
static REPORT_NEXT: AtomicUsize = AtomicUsize::new(0);

fn report(address: u64, end: u64) {
    let slot = REPORT_NEXT.fetch_add(1, Ordering::Relaxed) % REPORT_SLOTS;
    REPORT_STAMP[slot].fetch_add(1, Ordering::Relaxed);
    REPORT_END[slot].store(end, Ordering::Relaxed);
    REPORT_BASE[slot].store(address, Ordering::Relaxed);
    REPORT_STAMP[slot].fetch_add(1, Ordering::Release);
}

/// Whether `address` lies in one of the recent code allocations.
pub(crate) fn fault_allocation(address: u64) -> Option<(u64, u64)> {
    (0..REPORT_SLOTS).find_map(|slot| {
        // Bounded snapshot validation: a reused slot's new end must not be
        // paired with the old base (or vice versa); if the slot keeps
        // changing under the read, report unknown rather than wait.
        for _ in 0..3 {
            let stamp = REPORT_STAMP[slot].load(Ordering::Acquire);
            if stamp & 1 != 0 {
                continue;
            }
            let base = REPORT_BASE[slot].load(Ordering::Relaxed);
            if base == 0 {
                return None;
            }
            let end = REPORT_END[slot].load(Ordering::Relaxed);
            if REPORT_STAMP[slot].load(Ordering::Acquire) != stamp {
                continue;
            }
            return (base..end).contains(&address).then_some((base, end));
        }
        None
    })
}

/// Allocate `size` bytes of executable memory, page-rounded, in the window.
fn allocate(size: usize) -> Result<u64, c_int> {
    if size == 0 {
        return Err(EINVAL);
    }
    let count = size.div_ceil(PAGE as usize);
    // `count` pages' bytes, which the allocator and the report both name;
    // reject a request whose rounded size does not fit rather than wrap.
    let bytes = count.checked_mul(PAGE as usize).ok_or(ENOMEM)?;
    // The window's locks are taken below, so no yield may happen here.
    slice::without_yields(|| {
        let gpu = installed().ok_or(ENODEV)?;
        let held = SOURCE
            .allocate(bytes, PAGE as usize, CacheAttribute::WriteBack)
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
                return Err(ENOMEM);
            }
            // A processor may hold the old translations still: the backing
            // pages stay pinned (leaked) with their reservation rather
            // than returning to the heap under a live translation.
            core::mem::forget(held);
            return Err(ENOMEM);
        }
        let leaves: alloc::vec::Vec<u64> = held
            .physical_pages()
            .iter()
            .map(|&physical| page_window::code_leaf(physical))
            .collect();
        with(|table| {
            table.allocations.insert(
                address,
                Allocation {
                    pages: count,
                    leaves,
                    valid: alloc::vec![true; count],
                    _held: held,
                },
            )
        });
        report(address, address + bytes as u64);
        output::arguments(format_args!(
            "GPU JIT code alloc {address:#x} +{bytes:#x} bytes ({count} pages)\n"
        ));
        Ok(address)
    })
}

fn release(address: u64, size: usize) -> Result<(), c_int> {
    // No slice suspension while the window lock is held below: the table
    // guard ends before the window operations, whose shootdown may
    // allocate, and a suspended owner would strand spinners behind it.
    slice::without_yields(|| {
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
        // If the shootdown times out, the reservation stays and the backing
        // stays pinned with it (leaked deliberately): dropping it would
        // return pages another processor can still translate to the heap.
        if !gpu.window.remove(address, count) {
            // The retirement did not complete (no record could be reserved, or
            // a shootdown timed out): the backing and its reservation stay
            // pinned, and the caller is told the release did not finish rather
            // than promised one that happened.
            core::mem::forget(allocation);
            output::arguments(format_args!(
                "GPU JIT code release {address:#x} +{size:#x} bytes retained: the window did not \
             complete the retirement\n"
            ));
            return Err(EBUSY);
        }
        gpu.window.release(address, count);
        drop(allocation);
        output::arguments(format_args!(
            "GPU JIT code release {address:#x} +{size:#x} bytes\n"
        ));
        Ok(())
    })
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
    // LLVM's adapter recognizes a negative errno; a positive one reads as
    // success and leaves the mapping retained.
    release(address as u64, size).map_or_else(|error| -error, |()| 0)
}

#[unsafe(no_mangle)]
extern "C" fn stela_libc_code_protect(
    address: *mut c_void,
    size: usize,
    executable: c_int,
    writable: c_int,
) -> c_int {
    let address = address as u64;
    if size == 0 {
        return 0;
    }
    // LLVM protects a section of an allocation rather than the whole of it,
    // so accept any range inside one allocation and apply the requested
    // bits to every page the range reaches.
    let Some(end) = address.checked_add(size as u64) else {
        return -EINVAL;
    };
    let found = with(|table| {
        table
            .allocations
            .range(..=address)
            .next_back()
            .and_then(|(&base, allocation)| {
                let bytes = allocation.pages.checked_mul(PAGE as usize)?;
                let allocation_end = base.checked_add(bytes as u64)?;
                if end > allocation_end {
                    return None;
                }
                // The page the range starts in and the one it ends in.
                let first = ((address - base) / PAGE as u64) as usize;
                let last = ((end - 1 - base) / PAGE as u64) as usize;
                let pages = allocation._held.physical_pages().to_vec();
                let current = allocation.leaves[first..=last].to_vec();
                // Every page of the range must be an installed one: a
                // successful request for another range restores nothing here.
                let valid = allocation.valid[first..=last].iter().all(|&valid| valid);
                Some((base, first, last, pages, current, valid))
            })
    });
    let Some((base, first, last, pages, current, valid)) = found else {
        return -EINVAL;
    };
    let executable = executable != 0;
    let writable = writable != 0;
    const LEAF_WRITABLE: u64 = 1 << 1;
    let leaves: alloc::vec::Vec<u64> = (first..=last)
        .map(|page| {
            let mut leaf = if executable {
                page_window::code_leaf(pages[page])
            } else {
                page_window::leaf(pages[page], page_window::Cache::WriteBack)
            };
            if !writable {
                leaf &= !LEAF_WRITABLE;
            }
            leaf
        })
        .collect();
    // An allocation starts executable and writable; a later request that
    // matches the installed leaves changes nothing, and one that widens or
    // narrows them replaces them. Leaves a failed replacement left behind
    // are not installed ones: they may match nothing.
    if valid && leaves == current {
        return 0;
    }
    let Some(gpu) = installed() else {
        return -ENODEV;
    };
    let start = base + (first as u64) * PAGE;
    let count = last - first + 1;
    // Replacing an installed leaf needs the window's own lock: clearing the
    // range and its translations first, then installing the requested
    // leaves, so no processor keeps an old translation. The IRETQ
    // serialization the translator uses for its own code window corrupts
    // register state in this release image; x86 keeps its instruction cache
    // coherent with stores, so no barrier is needed here.
    let applied = slice::without_yields(|| {
        if !gpu.window.remove(start, count) {
            return Err(EBUSY);
        }
        for (page, leaf) in leaves.iter().enumerate() {
            if !gpu.window.install_client(start + page as u64 * PAGE, *leaf) {
                return Err(ENOMEM);
            }
        }
        Ok(())
    });
    match applied {
        Ok(()) => {
            with(|table| {
                if let Some(allocation) = table.allocations.get_mut(&base) {
                    allocation.leaves[first..=last].copy_from_slice(&leaves);
                    allocation.valid[first..=last].fill(true);
                }
            });
            output::arguments(format_args!(
                "GPU JIT code protect {address:#x} +{size:#x} bytes exec={executable} write={writable} pages={count}\n"
            ));
            0
        }
        Err(error) => {
            // The window may have cleared the range before it failed: those
            // pages' cached leaves are no longer installed, so a later
            // request must not match them and answer success for unmapped
            // pages.
            with(|table| {
                if let Some(allocation) = table.allocations.get_mut(&base) {
                    allocation.valid[first..=last].fill(false);
                }
            });
            -error
        }
    }
}

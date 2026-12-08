//! Why the Linux task layer stopped the boot.
//!
//! Each of the task layer's invariant checks stops its processor on `ud2`,
//! which the system engine reports as an x86 exception: a report that, with
//! about a hundred such checks, named none of them (dev64, 0.6.5 test 4).
//! Before the `ud2` a check now records its reason, its line and the value
//! that broke, which the engine's report reads back ([`first`]) into the stop
//! line the screen, the boot log and the PC's firmware keep.
//!
//! Recording takes no lock and allocates nothing: the check may be inside
//! the heap, an interrupt or the host drivers. The first stop of the boot is
//! kept; a later one on another processor names a consequence.
use core::{
    cell::UnsafeCell,
    fmt,
    mem::MaybeUninit,
    panic::Location,
    sync::atomic::{AtomicU8, Ordering},
};
use stela_driver_base::platform::work::WorkError;

/// What broke a check, where it has a value to name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Detail {
    None,
    /// A named value, shown in hexadecimal: a phase, flags or an address.
    Value(&'static str, u64),
    /// A named signed value, shown in decimal: an errno or a C status.
    Signed(&'static str, i64),
    /// A named state.
    Text(&'static str, &'static str),
    /// A named work error, with the line a corrupt context was refused at.
    Work(&'static str, WorkError),
}

impl fmt::Display for Detail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => Ok(()),
            Self::Value(name, value) => write!(f, " ({name} {value:#x})"),
            Self::Signed(name, value) => write!(f, " ({name} {value})"),
            Self::Text(name, text) => write!(f, " ({name} {text})"),
            Self::Work(name, error) => write!(f, " ({name} {error:?})"),
        }
    }
}

/// A task-layer stop: its reason, the check's line and what broke it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stop {
    pub reason: &'static str,
    pub detail: Detail,
    pub location: &'static Location<'static>,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Linux task check failed: {}{} at {}:{}",
            self.reason,
            self.detail,
            self.location.file(),
            self.location.line()
        )
    }
}

const EMPTY: u8 = 0;
const WRITING: u8 = 1;
const KEPT: u8 = 2;

/// The first stop recorded, written once.
pub(crate) struct FirstStop {
    state: AtomicU8,
    stop: UnsafeCell<MaybeUninit<Stop>>,
}

// SAFETY: only the one recorder that moved `state` from EMPTY writes `stop`,
// before its Release store of KEPT; readers read it only after an Acquire
// load of KEPT, and nothing writes it again.
unsafe impl Sync for FirstStop {}

impl FirstStop {
    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicU8::new(EMPTY),
            stop: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }

    /// Keep `stop` when it is the first; `false` when another was.
    pub(crate) fn record(&self, stop: Stop) -> bool {
        if self
            .state
            .compare_exchange(EMPTY, WRITING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        // SAFETY: this recorder alone moved the state from EMPTY; no reader
        // reads the cell before KEPT is stored below.
        unsafe { (*self.stop.get()).write(stop) };
        self.state.store(KEPT, Ordering::Release);
        true
    }

    pub(crate) fn get(&self) -> Option<Stop> {
        if self.state.load(Ordering::Acquire) != KEPT {
            return None;
        }
        // SAFETY: KEPT is stored only after the one write completed.
        Some(unsafe { (*self.stop.get()).assume_init() })
    }
}

static FIRST: FirstStop = FirstStop::new();

/// The boot's first task-layer stop, if a check stopped: the engine's report
/// of the `ud2` it stopped on names it.
pub fn first() -> Option<Stop> {
    FIRST.get()
}

/// Stop this processor for the failed check at the caller's line.
#[cfg(all(feature = "kernel", target_arch = "x86_64"))]
#[track_caller]
#[cold]
#[inline(never)]
pub(crate) fn fatal(reason: &'static str) -> ! {
    halt(Stop {
        reason,
        detail: Detail::None,
        location: Location::caller(),
    })
}

/// [`fatal`] naming what broke the check.
#[cfg(all(feature = "kernel", target_arch = "x86_64"))]
#[track_caller]
#[cold]
#[inline(never)]
pub(crate) fn fatal_with(reason: &'static str, detail: Detail) -> ! {
    halt(Stop {
        reason,
        detail,
        location: Location::caller(),
    })
}

#[cfg(all(feature = "kernel", target_arch = "x86_64"))]
fn halt(stop: Stop) -> ! {
    FIRST.record(stop);
    // SAFETY: a terminal stop: no unwind, heap access, owner drop or release
    // of an uncertain source/native graph follows the failed check.
    unsafe { core::arch::asm!("ud2", options(noreturn)) }
}

#[cfg(test)]
mod tests;

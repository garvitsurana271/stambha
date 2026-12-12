//! The `GUEST SESSION` line: once a minute after macOS starts, what the
//! guest's session does (`stela_boot_core::guest_session`), for a boot
//! whose screen stays black or shows only a pointer. The processes come from
//! the guest's console as the home PE writes it; the frames from the display
//! model's pacing reports; the input from what the guest's devices took.
use crate::output;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use stela_boot_core::{
    guest_session::{Console, Minute, Schedule},
    screen::Exclusive,
};

/// Whether the boot stops at the first crash (`--stop-on-crash`).
static STOP_ON_CRASH: AtomicBool = AtomicBool::new(false);
/// A crash seen since the last look.
static CRASHED: AtomicBool = AtomicBool::new(false);

/// Sets whether a crash stops the boot.
pub(super) fn stop_on_crash(stop: bool) {
    STOP_ON_CRASH.store(stop, Ordering::Relaxed);
}

/// Notes a crash: a guest process the session saw, or a lost GPU.
pub(super) fn note_crash() {
    if STOP_ON_CRASH.load(Ordering::Relaxed) {
        CRASHED.store(true, Ordering::Relaxed);
    }
}

/// Whether a crash stops the boot.
pub(super) fn stops_on_crash() -> bool {
    STOP_ON_CRASH.load(Ordering::Relaxed)
}

/// Whether a crash happened since the last look.
pub(super) fn crashed() -> bool {
    CRASHED.load(Ordering::Relaxed)
}

/// The console's processes and the lines' schedule, which the home PE
/// alone reaches.
static SESSION: Exclusive<(Console, Schedule)> = Exclusive::new((Console::new(), Schedule::new()));

/// The counter when macOS started; 0 before it.
static STARTED: AtomicU64 = AtomicU64::new(0);
/// The seconds since then at which the next minute ends.
static NEXT: AtomicU64 = AtomicU64::new(60);
/// Frames presented since the last minute ended.
static PRESENTED: AtomicU64 = AtomicU64::new(0);
/// The counter when input last reached the guest; 0 while none did.
static INPUT: AtomicU64 = AtomicU64::new(0);
/// The display's closes the console has yet to count.
static CLOSES: AtomicU64 = AtomicU64::new(0);

/// macOS starts: the minutes count from here.
pub(super) fn begin() {
    STARTED.store(output::now().max(1), Ordering::Relaxed);
}

/// A line of the guest's console.
pub(super) fn console_line(text: &str) {
    SESSION.try_with(|(console, _)| {
        console.line(text);
        if console.crashed_gpu_client() {
            note_crash();
        }
    });
}

/// The display's last client closed it: WindowServer exited. Counted here
/// and given to the console by the next minute, whichever processor logged
/// the close.
pub(super) fn display_closed() {
    CLOSES.fetch_add(1, Ordering::Relaxed);
}

/// A pacing window's presented frames.
pub(super) fn presented(frames: u32) {
    PRESENTED.fetch_add(u64::from(frames), Ordering::Relaxed);
}

/// An input event reached one of the guest's devices.
pub(super) fn input() {
    INPUT.store(output::now().max(1), Ordering::Relaxed);
}

/// Write the line of a minute that ended, on the home PE between slices.
pub(super) fn minute() {
    let (started, hz) = (STARTED.load(Ordering::Relaxed), output::counter_hz());
    if started == 0 || hz == 0 {
        return;
    }
    let now = output::now();
    let seconds = now.wrapping_sub(started) / hz;
    if seconds < NEXT.load(Ordering::Relaxed) {
        return;
    }
    SESSION.try_with(|(console, schedule)| {
        for _ in 0..CLOSES.swap(0, Ordering::Relaxed) {
            console.display_closed();
        }
        let Some(tick) = schedule.tick(seconds, console.changes()) else {
            return;
        };
        NEXT.store(schedule.next(), Ordering::Relaxed);
        let presented = PRESENTED.swap(0, Ordering::Relaxed);
        if !tick.line {
            return;
        }
        let last_input = match INPUT.load(Ordering::Relaxed) {
            0 => None,
            at => Some(now.wrapping_sub(at) / hz),
        };
        output::arguments(format_args!(
            "{}\n",
            Minute {
                console,
                open: open_connections(),
                presented,
                seconds: tick.seconds,
                last_input,
            }
        ));
    });
}

/// The accelerator connections open now on every GPU service, unless a
/// call holds one of them.
#[cfg(feature = "nvk")]
fn open_connections() -> Option<usize> {
    super::gpu::gate::open_connections()
}

#[cfg(not(feature = "nvk"))]
fn open_connections() -> Option<usize> {
    None
}

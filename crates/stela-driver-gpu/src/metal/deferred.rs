//! Compilations a call leaves to run outside the service's turn
//! (`service/shared.rs`).
//!
//! A call whose compilation no cache holds fails with
//! [`compiler::DEFERRED`](super::compiler::DEFERRED) and leaves a [`Job`]:
//! the compiler's AIR to NIR lowering, or the backend's pipeline creation,
//! which runs NIR to machine code. The job owns its inputs, so it runs on
//! any processor while other calls take turns. Its [`Done`] goes back to its
//! owner in a later turn, and the call, run again, finds what it made.
//!
//! A platform whose processors must return to their guests within a bound
//! runs a job in slices ([`Sliced`]): the job gives its processor back at
//! points the platform chooses and any processor resumes it later. It
//! computes the same; it holds the compile lock from its first slice to its
//! end, unless it is set aside.
//!
//! Jobs ran one at a time, oldest first, so one long job held every other:
//! on italiano's i7-8565U (UHD 620) the anv compile of WindowServer's
//! `glass_background_sdf_cr_lph` took 45 s of slices, and the compiles of
//! the pipelines WindowServer asked for next queued 83 s behind it. A
//! pipeline creation that has run [`ASIDE_AFTER_MILLIS`] while another job
//! waits is set aside ([`sets_aside`]): it keeps its compile stack and gives
//! up the compile lock, and the queue runs on a second stack, the job set
//! aside taking one slice in [`ASIDE_EVERY`] while others run and every
//! slice while none does ([`pick`]).
//!
//! A guest call waits for a render pipeline's creation, as a draw left out
//! of a texture that is kept stays missing there. Only once its process
//! waited [`BACKGROUND_AFTER_MILLIS`] for jobs, in this call and those just
//! before it ([`Waited`]), does it go on without it ([`COMPILING`]): the
//! pipeline is answered and its draws draw nothing until the job made it,
//! where WindowServer's `newRenderPipelineState` waited for the whole
//! compile, drew no frame meanwhile, and was ended 55 s later, the session
//! with it.
use super::{compiler::CompileLock, error::Error};
use alloc::{boxed::Box, sync::Arc};
use core::{
    any::Any,
    sync::atomic::{AtomicUsize, Ordering},
};

pub(crate) mod kept;

/// Which of the device's parts made a job, and adopts what it made.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Owner {
    Compiler,
    Backend,
}

/// What a deferred job made, for its owner.
pub type Made = Box<dyn Any + Send>;

/// A deferred compilation, keyed by what it makes: equal keys make the same.
pub struct Job {
    pub key: [u8; 32],
    pub owner: Owner,
    /// Its calls can go on without what it makes ([`COMPILING`]): a render
    /// pipeline's compile. Every other job is waited for to its end, so it
    /// runs beside long compiles.
    pub passable: bool,
    run: Box<dyn FnOnce() -> Made + Send>,
}

impl Job {
    pub fn new(key: [u8; 32], owner: Owner, run: impl FnOnce() -> Made + Send + 'static) -> Self {
        Self {
            key,
            owner,
            passable: false,
            run: Box::new(run),
        }
    }

    /// The job, [`Self::passable`] as given.
    pub fn with_passable(self, passable: bool) -> Self {
        Self { passable, ..self }
    }

    /// Runs the job. Jobs run one at a time, on the one compile stack,
    /// under the compile lock the caller holds.
    pub fn run(self, _held: &super::compiler::CompileGuard<'_>) -> Done {
        self.run_sliced()
    }

    /// [`Self::run`], for a job run in slices, whose runner holds the
    /// compile lock with a [`SharedHold`](super::compiler::SharedHold)
    /// from its first slice until it took what the job made.
    pub fn run_sliced(self) -> Done {
        Done {
            key: self.key,
            owner: self.owner,
            made: (self.run)(),
        }
    }
}

impl core::fmt::Debug for Job {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("Job")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

/// A job that ran.
pub struct Done {
    pub key: [u8; 32],
    pub owner: Owner,
    pub made: Made,
}

/// A job a platform runs in slices: started on the compile stack by its
/// [`Slicer`], it gives its processor back where the platform decides.
pub trait Sliced: Send {
    /// Runs the job on until it gives its processor back or ends: whether
    /// it ended.
    fn resume(&mut self) -> bool;
}

/// Starts a job's body on the compile stack whose top is the first
/// argument, to run in slices; nothing of it runs before its first
/// [`Sliced::resume`].
pub type Slicer = fn(u64, Box<dyn FnOnce() + Send>) -> Box<dyn Sliced>;

/// The lock jobs run under, and what a waiter for it runs: a backend holds
/// it while it destroys what its jobs use.
#[derive(Clone)]
pub struct JobLock {
    pub lock: Arc<CompileLock>,
    pub relax: fn(),
}

/// The platform's count of the spin locks the running code holds
/// ([`set_lock_hooks`]): enter, then leave.
static LOCK_HOOKS: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

/// Gives a platform that runs jobs in slices ([`Sliced`]) the count of the
/// spin locks its processors hold ([`hold_lock`]): `enter` as one is taken,
/// `leave` once it is let go. A slice never ends while its job holds one,
/// as the lock's other users spin without resuming the job, and the
/// platform resumes no job on a processor that holds one, as the job may
/// take that very lock. Set once, before any job runs.
pub fn set_lock_hooks(enter: fn(), leave: fn()) {
    LOCK_HOOKS[1].store(leave as usize, Ordering::Release);
    LOCK_HOOKS[0].store(enter as usize, Ordering::Release);
}

/// A spin lock held ([`hold_lock`]) until this drops.
#[must_use]
pub struct LockHeld(Option<fn()>);

impl Drop for LockHeld {
    fn drop(&mut self) {
        if let Some(leave) = self.0 {
            leave();
        }
    }
}

/// Counts a spin lock the caller is about to take, for as long as the
/// returned value lives: take it before the lock and drop it after the
/// lock's release. Without hooks it counts nothing.
pub fn hold_lock() -> LockHeld {
    let enter = LOCK_HOOKS[0].load(Ordering::Acquire);
    if enter == 0 {
        return LockHeld(None);
    }
    let leave = LOCK_HOOKS[1].load(Ordering::Acquire);
    // SAFETY: only `set_lock_hooks` stores nonzero values, `fn()`s, the
    // leave before the enter.
    let (enter, leave) = unsafe {
        (
            core::mem::transmute::<usize, fn()>(enter),
            core::mem::transmute::<usize, fn()>(leave),
        )
    };
    enter();
    LockHeld(Some(leave))
}

/// Which processor offers to run a deferred job, between two slices of its
/// guest and never inside a guest's call: the platform's policy, whose
/// numbers [`Taker::after_millis`] and [`busy_pause_millis`] give.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Taker {
    /// A processor other than the boot one whose guest waits for an
    /// interrupt: it takes any job at once.
    Waiting,
    /// The boot processor while its guest waits, whose Linux work a job
    /// holds up: it takes a job no other took within 100 ms.
    Boot,
    /// A processor other than the boot one between two slices of guest user
    /// code: it takes a job no other took within 20 ms, about a frame at
    /// 60 Hz. With every guest CPU busy, as in a benchmark, a call waiting
    /// for a job then waits about a frame, and no guest call or kernel code
    /// waits for one. The guest's priority of the thread it interrupts is
    /// not known there, so any user code is as good a place as another.
    Busy,
}

impl Taker {
    /// How long a job waits before this taker takes it, in milliseconds.
    pub const fn after_millis(self) -> u64 {
        match self {
            Self::Waiting => 0,
            Self::Boot => 100,
            Self::Busy => 20,
        }
    }

    /// How long a job that ran a slice waits before this taker resumes it,
    /// in milliseconds: at once, but for the boot processor, whose Linux
    /// work a slice holds up. Busy processors are spaced by
    /// [`busy_pause_after_slice`].
    pub const fn resume_after_millis(self) -> u64 {
        match self {
            Self::Waiting | Self::Busy => 0,
            Self::Boot => 100,
        }
    }
}

/// How long a queued job waits before [`Taker::Busy`] starts it, in
/// milliseconds. The 20 ms of [`Taker::after_millis`] leave it to a waiting
/// processor; with `prompt` (`--prompt-jobs on`) and none asleep
/// (`idle_asleep`) nobody else would take it, so it waits 1 ms: long enough
/// for a processor just called awake to come first.
///
/// On a Ryzen 5 5600G with every guest CPU busy, 520 jobs waited 29 ms in the
/// queue on average, 21-45 ms by 10 s interval; in the best interval with
/// some asleep, 0.24 ms. Part of the longer waits is behind other jobs, which
/// an earlier start of this one does not remove.
pub fn busy_after_millis(prompt: bool, idle_asleep: impl FnOnce() -> bool) -> u64 {
    if prompt && !idle_asleep() {
        1
    } else {
        Taker::Busy.after_millis()
    }
}

/// How long a guest call may wait for its job (`SharedService::
/// longest_parked_wait`) before busy processors give the job about one
/// processor rather than half of one, in milliseconds.
pub const URGENT_WAIT_MILLIS: u64 = 1000;

/// How long busy processors leave the queue after one of them ran a slice
/// of `slice` ticks, with `millis` ticks to a millisecond, while the guest
/// call that waited longest for a job still to run has waited `waited`
/// ticks: as long as the slice and at least a millisecond, so that a job in
/// slices costs busy guests about half of one processor at most; once that
/// call waited [`URGENT_WAIT_MILLIS`], a tenth of a millisecond, so that the
/// job and those queued behind it run on about one processor's time.
///
/// On italiano's i7-8565U, every guest CPU busy after the login, one 42 s
/// compile ran from 434 s to 538 s at half a processor while
/// WindowServer's next pipelines queued behind it: WindowServer stopped
/// drawing at 491 s and was gone at 522 s, the session with it.
pub const fn busy_pause_after_slice(slice: u64, millis: u64, waited: u64) -> u64 {
    if waited >= URGENT_WAIT_MILLIS * millis {
        millis / 10
    } else if slice > millis {
        slice
    } else {
        millis
    }
}

/// How long busy processors leave the queue after one of them looked, in
/// milliseconds: after a job, 10 ms, so that a queue costs busy guests about
/// half of one processor at most (jobs averaged 9.6 ms over 4374 in a
/// 50-minute run); with none due, 1 ms, so that the pause adds at most that
/// to a job's wait, and a busy slice pays a load and the queue a look a
/// millisecond.
pub const fn busy_pause_millis(ran: bool) -> u64 {
    if ran { 10 } else { 1 }
}

/// How long a job whose compiler (LLVM, Mesa) found no memory for `bytes`
/// of a heap of `total` waits and asks again before the allocation fails, in
/// milliseconds: with `others` between their slices, long enough for a long
/// compile set aside to end and give its memory back (45 s of slices was
/// the longest measured); alone, for the engine to give back code records.
/// Not at all for what no wait would find: more than half the heap.
///
/// LLVM has no way to fail an allocation, so the PC stopped, and Mesa reads
/// through the null pointer. An i5-9400F with 8 GB and an Arc B580 stopped
/// so 200 to 343 s into macOS on 0.6.7's betas while Mesa held 700 to 1100
/// MiB of other compiles; once with 229 MiB of the heap not carved, in
/// holes smaller than what was asked.
pub const fn memory_wait_millis(bytes: usize, total: usize, others: bool) -> u64 {
    if bytes > total / 2 {
        0
    } else if others {
        60_000
    } else {
        2_000
    }
}

/// The longest a job waits for a processor when every guest CPU is busy and
/// none runs another job, in milliseconds.
pub const fn busy_wait_millis() -> u64 {
    Taker::Busy.after_millis() + busy_pause_millis(false)
}

/// What a draw meets whose render pipeline, or the variant it binds, a job
/// still makes in the background: it draws nothing, and the call goes on.
pub const COMPILING: Error =
    Error::Unsupported("a render pipeline still compiles in the background");

/// A creation in the background whose job failed: the call goes on without
/// the pipeline, rather than compile it in its turn, and a later look leaves
/// a job for it again.
pub const FAILED_IN_BACKGROUND: Error =
    Error::Unsupported("a render pipeline whose compile in the background failed");

/// How long a process waits for jobs ([`Waited`]) before its calls go on
/// without the render pipelines jobs still make ([`COMPILING`]), in
/// milliseconds: well under the 40 s WindowServer's watchdog gives it, with
/// the AIR compiles and the work a slow PC adds to them, and over the 4 s
/// compiles of PCs that need no more than that. At 250 ms, as 0.6.5 test 6 had it, every first boot left draws out of
/// textures macOS keeps, and its glass was black.
pub const BACKGROUND_AFTER_MILLIS: u64 = 15_000;

/// How much faster a process's wait is forgotten while it waits for no job
/// than it grew: one that runs a third of the time never goes on without
/// a pipeline, and one that hardly runs between its waits does, however
/// many calls they are.
const FORGOTTEN: u64 = 2;

/// How long one process has waited for jobs of late, in the platform's
/// ticks: what its calls waited, less [`FORGOTTEN`] times what it ran
/// between them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Waited {
    ticks: u64,
    /// When a call of it last began to wait or was made again.
    last: u64,
}

impl Waited {
    /// A call begins to wait at `now`: the process ran until then.
    pub fn begin(&mut self, now: u64) {
        let ran = now.saturating_sub(self.last);
        self.ticks = self.ticks.saturating_sub(ran.saturating_mul(FORGOTTEN));
        self.last = now;
    }

    /// A call that waits is made again at `now`: whether the process has
    /// now waited `after`. A waiting call is made again every few
    /// milliseconds, so one step counts at most a twentieth of `after`: a
    /// record its thread gave up long ago counts for no more.
    pub fn again(&mut self, now: u64, after: u64) -> bool {
        let step = now.saturating_sub(self.last).min((after / 20).max(1));
        self.ticks = self.ticks.saturating_add(step);
        self.last = now;
        self.ticks >= after
    }
}

/// How long a pipeline creation runs, in its slices' time, before it is set
/// aside while another job waits ([`sets_aside`]), in milliseconds.
pub const ASIDE_AFTER_MILLIS: u64 = 250;

/// While other jobs run, the job set aside takes one slice after this many
/// of theirs ([`pick`]): it still ends, and a lock of the driver's it holds
/// between its slices, which they may wait for, is let go.
/// One: calls wait for it as for the others, so it takes at most twice as
/// long as alone.
pub const ASIDE_EVERY: u32 = 1;

/// The jobs a processor that offers to run one may take ([`pick`]).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Lanes {
    /// A job runs in slices and waits between them: whether it is due.
    pub foreground: Option<bool>,
    /// The oldest queued job waited long enough for this processor.
    pub queued: bool,
    /// A job set aside waits between its slices: whether it is due.
    pub aside: Option<bool>,
    /// Slices of other jobs since the job set aside last ran.
    pub since_aside: u32,
}

/// What a processor runs of [`Lanes`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pick {
    /// The next slice of the job in slices.
    Foreground,
    /// The oldest queued job, on the stack the job set aside leaves free.
    Start,
    /// The next slice of the job set aside.
    Aside,
    Nothing,
}

/// The job set aside runs one slice in [`ASIDE_EVERY`] while others are
/// due, and whenever nothing else is; otherwise the job in slices runs on,
/// and with none, the oldest queued job starts.
pub const fn pick(lanes: Lanes) -> Pick {
    let aside = matches!(lanes.aside, Some(true));
    if aside && lanes.since_aside >= ASIDE_EVERY {
        return Pick::Aside;
    }
    match lanes.foreground {
        Some(true) => Pick::Foreground,
        None if lanes.queued => Pick::Start,
        _ if aside => Pick::Aside,
        _ => Pick::Nothing,
    }
}

/// Whether a job of `owner` that ran `ran` ticks in its slices is set aside
/// for the queue: a pipeline creation (the driver's compile, which takes no
/// lock of the AIR compiler's), past `after` ticks (zero sets none aside),
/// while another job waits and no other job is set aside.
pub const fn sets_aside(
    owner: Owner,
    ran: u64,
    after: u64,
    queued: bool,
    aside_free: bool,
) -> bool {
    matches!(owner, Owner::Backend) && after != 0 && ran >= after && queued && aside_free
}

/// Whether a call that ran again in the background at `tried`, and waits
/// still, may at `now`: each run takes the service's turn, and what it
/// waits for is not one it can go on without. A quarter of a second, with
/// `after` [`BACKGROUND_AFTER_MILLIS`].
pub const fn runs_again(tried: Option<u64>, now: u64, after: u64) -> bool {
    match tried {
        Some(tried) => now.saturating_sub(tried) >= after / 60,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ASIDE_EVERY, BACKGROUND_AFTER_MILLIS, Lanes, Owner, Pick, Taker, URGENT_WAIT_MILLIS,
        Waited, busy_after_millis, busy_pause_after_slice, busy_pause_millis, busy_wait_millis,
        memory_wait_millis, pick, sets_aside,
    };

    /// A compile that finds no memory outlasts the longest one set aside,
    /// 45 s, whose memory it waits for; alone it does not wait long, and for
    /// what the heap could never give not at all.
    #[test]
    fn a_starved_compile_waits_for_the_others_memory() {
        let total = 3030 << 20;
        assert!(memory_wait_millis(84 << 20, total, true) > 45_000);
        assert!(memory_wait_millis(84 << 20, total, false) <= 2_000);
        assert_eq!(memory_wait_millis(total / 2 + 1, total, true), 0);
    }

    /// Runs calls that each wait `wait` ms for a job, polled every 4 ms,
    /// `run` ms apart: when each was answered, and whether it went on
    /// without its job.
    fn calls(wait: u64, run: u64, count: usize) -> alloc::vec::Vec<(u64, bool)> {
        let mut waited = Waited::default();
        let mut now = 1_000_000;
        (0..count)
            .map(|_| {
                now += run;
                waited.begin(now);
                let ends = now + wait;
                loop {
                    now += 4;
                    if waited.again(now, BACKGROUND_AFTER_MILLIS) {
                        break (now - 1_000_000, true);
                    }
                    if now >= ends {
                        break (now - 1_000_000, false);
                    }
                }
            })
            .collect()
    }

    /// WindowServer's watchdog gives it 40 s.
    #[test]
    fn a_compile_of_a_minute_lets_its_call_return_in_time() {
        assert_eq!(calls(60_000, 10, 1), [(15_010, true)]);
        // The calls right after it wait no more than they ran, twice.
        let ended = calls(60_000, 10, 100).last().unwrap().0;
        assert!(ended < 19_000, "{ended}");
        // Waits in a row count together, with a little work between them.
        let ended = calls(12_000, 300, 3);
        assert_eq!(ended.iter().filter(|call| call.1).count(), 2);
        assert!(ended[2].0 < 18_000, "{ended:?}");
        // A slow PC that works 4 s between its calls, and waits 5 s for AIR
        // compiles, which are always waited for.
        let ended = calls(60_000, 400, 10).last().unwrap().0;
        assert!(ended + 5_000 < 32_000, "{ended}");
    }

    /// No draw is left out below the limit: one long compile, and a login's
    /// many, by a process that runs a third of the time.
    #[test]
    fn compiles_below_the_limit_are_waited_for() {
        assert!(!calls(14_000, 10, 1)[0].1);
        assert!(calls(3_000, 1_510, 1_000).iter().all(|call| !call.1));
        assert!(calls(100, 55, 10_000).iter().all(|call| !call.1));
        // A record given up an hour ago counts one step.
        let mut waited = Waited::default();
        waited.begin(1);
        assert!(!waited.again(3_600_000, BACKGROUND_AFTER_MILLIS));
    }

    /// One processor's offers, each running what [`pick`] picks, of a job
    /// in slices that ends after `foreground` slices, a queue of `queued`
    /// one-slice jobs and a job set aside that ends after `aside` slices:
    /// the order slices ran in, `F`, `S` (a queued job) and `A`.
    fn schedule(mut foreground: u32, mut queued: u32, mut aside: u32) -> alloc::string::String {
        let mut ran = alloc::string::String::new();
        let mut since_aside = 0;
        loop {
            let lanes = Lanes {
                foreground: (foreground != 0).then_some(true),
                queued: queued != 0,
                aside: (aside != 0).then_some(true),
                since_aside,
            };
            match pick(lanes) {
                Pick::Foreground => {
                    foreground -= 1;
                    since_aside += 1;
                    ran.push('F');
                }
                Pick::Start => {
                    queued -= 1;
                    since_aside += 1;
                    ran.push('S');
                }
                Pick::Aside => {
                    aside -= 1;
                    since_aside = 0;
                    ran.push('A');
                }
                Pick::Nothing => return ran,
            }
        }
    }

    /// italiano's login: the 45 s compile is set aside, and the jobs queued
    /// behind it run at once, the compile taking every other slice, then
    /// every slice once they are done. Before, the queue waited for its end.
    #[test]
    fn a_job_set_aside_leaves_the_queue_to_run_and_still_ends() {
        assert_eq!(ASIDE_EVERY, 1);
        assert_eq!(schedule(0, 6, 3), "SASASASSS");
        assert_eq!(schedule(0, 2, 4), "SASAAA");
        assert_eq!(schedule(0, 0, 3), "AAA");
        // A job in slices runs before the queue, and the aside one still
        // has its share.
        assert_eq!(schedule(5, 2, 2), "FAFAFFFSS");
        // Not due, it waits; nothing else due, a due one set aside runs.
        let lanes = Lanes {
            foreground: Some(false),
            queued: true,
            aside: Some(true),
            since_aside: 0,
        };
        assert_eq!(pick(lanes), Pick::Aside);
        let none_due = Lanes {
            aside: Some(false),
            ..lanes
        };
        assert_eq!(pick(none_due), Pick::Nothing);
    }

    #[test]
    fn only_a_long_pipeline_creation_with_others_waiting_is_set_aside() {
        let after = 250;
        assert!(sets_aside(Owner::Backend, after, after, true, true));
        assert!(!sets_aside(Owner::Backend, after - 1, after, true, true));
        // The AIR compiler's jobs hold its lock: never set aside.
        assert!(!sets_aside(Owner::Compiler, 10 * after, after, true, true));
        assert!(!sets_aside(Owner::Backend, 10 * after, after, false, true));
        assert!(!sets_aside(Owner::Backend, 10 * after, after, true, false));
        assert!(!sets_aside(Owner::Backend, u64::MAX, 0, true, true));
    }

    #[test]
    fn a_job_waits_about_a_frame_with_every_processor_busy() {
        assert_eq!(Taker::Waiting.after_millis(), 0);
        assert!(Taker::Busy.after_millis() < Taker::Boot.after_millis());
        // A 125 ms wait (100 ms and a 25 ms look gap) was seen; the bound is
        // now a frame and a look.
        assert_eq!(busy_wait_millis(), 21);
        assert!(busy_pause_millis(false) < busy_pause_millis(true));
    }

    #[test]
    fn a_busy_processor_starts_a_fresh_job_when_no_other_sleeps() {
        assert_eq!(busy_after_millis(true, || false), 1);
    }

    #[test]
    fn a_busy_processor_leaves_a_fresh_job_to_a_sleeping_one() {
        assert_eq!(busy_after_millis(true, || true), Taker::Busy.after_millis());
    }

    #[test]
    fn a_busy_processor_waits_as_before_and_looks_for_no_sleeper_without_prompt_jobs() {
        let after = busy_after_millis(false, || panic!("looked for a sleeper"));
        assert_eq!(after, Taker::Busy.after_millis());
    }

    #[test]
    fn a_job_in_slices_takes_half_a_busy_processor_and_the_boot_one_last() {
        assert_eq!(Taker::Waiting.resume_after_millis(), 0);
        assert_eq!(Taker::Busy.resume_after_millis(), 0);
        assert_eq!(
            Taker::Boot.resume_after_millis(),
            Taker::Boot.after_millis()
        );
        assert_eq!(busy_pause_after_slice(2_000, 1_000, 0), 2_000);
        assert_eq!(busy_pause_after_slice(10, 1_000, 0), 1_000);
    }

    /// A slice of `slice` ticks, then the pause before the next: the
    /// share of wall time the job runs, in percent.
    fn share(slice: u64, millis: u64, waited: u64) -> u64 {
        slice * 100 / (slice + busy_pause_after_slice(slice, millis, waited))
    }

    #[test]
    fn a_job_a_guest_call_waited_a_second_for_takes_about_a_whole_processor() {
        let millis = 1_000;
        let urgent = URGENT_WAIT_MILLIS * millis;
        // Under a second's wait, half a processor, slices of 2 ms or 200.
        assert_eq!(share(2 * millis, millis, urgent - 1), 50);
        assert_eq!(share(200 * millis, millis, urgent - 1), 50);
        // From a second on, the job runs nearly whole: italiano's 42 s
        // compile takes about 44 s, not 84 s and more.
        assert_eq!(busy_pause_after_slice(2 * millis, millis, urgent), 100);
        assert!(share(2 * millis, millis, urgent) >= 95);
        assert!(share(200 * millis, millis, urgent) >= 99);
        assert!(42_000 * 100 / share(2 * millis, millis, urgent) < 45_000);
        // A slice as short as the pause still leaves the guests half.
        assert_eq!(share(millis / 10, millis, urgent), 50);
    }
}

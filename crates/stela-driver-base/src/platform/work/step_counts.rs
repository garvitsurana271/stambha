//! Where the dispatcher's steps spend their time: relaxed counters a report
//! swaps out. Four counter reads and a few relaxed adds per step.
//!
//! The step running now ([`RUNNING`]) and the step watchdog's re-arm point
//! ([`WATCH`]) cost three relaxed stores and one compare per step: a
//! watchdog that sees no step return past its limit names the stuck one.
//!
//! What the step ran ([`RAN`]) names the longest one ([`Longest`]): relaxed
//! stores as it begins, and a counter read with a few loads and stores as a
//! work item, a timer callback or the step ends.
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering, fence};

/// Time-stamp counter ticks and event counts since the last [`take`].
pub struct StepCounts {
    /// Entry to the context switch of steps that ran a task.
    pub select: AtomicU64,
    /// The task's run, from the switch to its return.
    pub body: AtomicU64,
    /// From the task's return to the step's exit.
    pub after: AtomicU64,
    /// Entry to exit of steps that found nothing to run.
    pub empty: AtomicU64,
    /// Steps that found nothing to run.
    pub empty_steps: AtomicU64,
    /// Job-slot scans for idle tasks.
    pub scans: AtomicU64,
    /// Queue lock acquisitions.
    pub locks: AtomicU64,
}

/// The process-wide counters.
pub static STEP_COUNTS: StepCounts = StepCounts {
    select: AtomicU64::new(0),
    body: AtomicU64::new(0),
    after: AtomicU64::new(0),
    empty: AtomicU64::new(0),
    empty_steps: AtomicU64::new(0),
    scans: AtomicU64::new(0),
    locks: AtomicU64::new(0),
};

/// One snapshot of [`StepCounts`], reset by [`take`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepSnapshot {
    pub select: u64,
    pub body: u64,
    pub after: u64,
    pub empty: u64,
    pub empty_steps: u64,
    pub scans: u64,
    pub locks: u64,
}

/// Swap every counter to zero and return what it held.
pub fn take() -> StepSnapshot {
    let take = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
    let counts = &STEP_COUNTS;
    StepSnapshot {
        select: take(&counts.select),
        body: take(&counts.body),
        after: take(&counts.after),
        empty: take(&counts.empty),
        empty_steps: take(&counts.empty_steps),
        scans: take(&counts.scans),
        locks: take(&counts.locks),
    }
}

pub(super) fn add(counter: &AtomicU64, value: u64) {
    counter.fetch_add(value, Ordering::Relaxed);
}

/// The time-stamp counter.
pub fn now() -> u64 {
    // SAFETY: RDTSC has no memory effects; x86-64 always has it.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// The task step the dispatcher runs now: the time-stamp counter when its
/// switch began, 0 between steps, and its task and job sequence.
pub struct Running {
    pub began: AtomicU64,
    pub task: AtomicU64,
    pub sequence: AtomicU64,
}

/// The process-wide running step.
pub static RUNNING: Running = Running {
    began: AtomicU64::new(0),
    task: AtomicU64::new(0),
    sequence: AtomicU64::new(0),
};

/// A step watchdog's re-arm point: once a step returns at or past `due`,
/// a time-stamp counter value, the dispatcher calls `hook` with that time,
/// which sets the next. `u64::MAX` while no watchdog is armed.
pub struct Watch {
    due: AtomicU64,
    hook: AtomicPtr<()>,
}

/// The process-wide step watchdog's re-arm point.
pub static WATCH: Watch = Watch {
    due: AtomicU64::new(u64::MAX),
    hook: AtomicPtr::new(core::ptr::null_mut()),
};

impl Watch {
    /// Call `hook` once a step returns at or past `due`.
    pub fn arm(&self, hook: fn(u64), due: u64) {
        self.hook.store(hook as *mut (), Ordering::Relaxed);
        self.due.store(due, Ordering::Relaxed);
    }

    /// Move the re-arm point to `due`; the hook stays.
    pub fn due_at(&self, due: u64) {
        self.due.store(due, Ordering::Relaxed);
    }

    /// No more calls.
    pub fn disarm(&self) {
        self.due.store(u64::MAX, Ordering::Relaxed);
    }

    /// A step returned at `now`: the hook runs once `now` reached the
    /// re-arm point.
    pub fn returned(&self, now: u64) {
        if now < self.due.load(Ordering::Relaxed) {
            return;
        }
        let hook = self.hook.load(Ordering::Relaxed);
        if !hook.is_null() {
            // SAFETY: only `arm` stores this pointer, from a `fn(u64)`.
            let hook: fn(u64) = unsafe { core::mem::transmute::<*mut (), fn(u64)>(hook) };
            hook(now);
        }
    }
}

/// What the running step ran so far. A step runs one task until it leaves
/// the processor, and a worker task may finish several work items in it, so
/// the step's name is its longest item and how many there were. Only the
/// processor running the step writes it, so plain loads and stores do.
pub struct Ran {
    /// When the stretch now running began.
    mark: AtomicU64,
    /// The work item of the last stretch (its address, 0 for none) and the
    /// ticks it has run in this step.
    item: AtomicU64,
    item_ticks: AtomicU64,
    works: AtomicU64,
    longest_work: AtomicBool,
    longest_function: AtomicU64,
    longest_ticks: AtomicU64,
    timers: AtomicU64,
    timer_function: AtomicU64,
    timer_ticks: AtomicU64,
}

/// What the process-wide running step ran.
pub static RAN: Ran = Ran::new();

/// One step's [`Ran`], with its task and job sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepRan {
    pub task: u64,
    pub sequence: u64,
    /// Work items that ran in the step, whole or in part. A work struct that
    /// ran twice in a row counts once.
    pub works: u64,
    /// Whether the longest stretch was a work item, not a task's own code.
    pub work: bool,
    /// The function of the longest stretch: the work item's, or the
    /// thread's; 0 for neither.
    pub function: u64,
    pub ticks: u64,
    /// Timer callbacks that ran in the step, and the longest. Their time is
    /// also in the stretch they interrupted, the timer service's own.
    pub timers: u64,
    pub timer_function: u64,
    pub timer_ticks: u64,
}

impl Ran {
    const fn new() -> Self {
        Self {
            mark: AtomicU64::new(0),
            item: AtomicU64::new(0),
            item_ticks: AtomicU64::new(0),
            works: AtomicU64::new(0),
            longest_work: AtomicBool::new(false),
            longest_function: AtomicU64::new(0),
            longest_ticks: AtomicU64::new(0),
            timers: AtomicU64::new(0),
            timer_function: AtomicU64::new(0),
            timer_ticks: AtomicU64::new(0),
        }
    }

    fn begin(&self, now: u64) {
        self.mark.store(now, Ordering::Relaxed);
        for field in [
            &self.item,
            &self.item_ticks,
            &self.works,
            &self.longest_function,
            &self.longest_ticks,
            &self.timers,
            &self.timer_function,
            &self.timer_ticks,
        ] {
            field.store(0, Ordering::Relaxed);
        }
        self.longest_work.store(false, Ordering::Relaxed);
    }

    /// The stretch since the last one ended at `now`: `function` ran, for
    /// the work struct at `item` or, with 0, as the task's own code. An item
    /// that offers the processor midway ends several stretches, which add up.
    pub fn stretch(&self, item: u64, function: u64, now: u64) {
        let mut ticks = now.saturating_sub(self.mark.swap_relaxed(now));
        if item != 0 && item == self.item.load(Ordering::Relaxed) {
            ticks += self.item_ticks.load(Ordering::Relaxed);
        } else {
            self.item.store(item, Ordering::Relaxed);
            if item != 0 {
                self.works.add_relaxed(1);
            }
        }
        self.item_ticks.store(ticks, Ordering::Relaxed);
        if ticks > self.longest_ticks.load(Ordering::Relaxed) {
            self.longest_ticks.store(ticks, Ordering::Relaxed);
            self.longest_function.store(function, Ordering::Relaxed);
            self.longest_work.store(item != 0, Ordering::Relaxed);
        }
    }

    /// The timer callback `function` ran from `began` to `now`.
    pub fn timer(&self, function: u64, began: u64, now: u64) {
        self.timers.add_relaxed(1);
        let ticks = now.saturating_sub(began);
        if ticks > self.timer_ticks.load(Ordering::Relaxed) {
            self.timer_ticks.store(ticks, Ordering::Relaxed);
            self.timer_function.store(function, Ordering::Relaxed);
        }
    }

    fn snapshot(&self, task: u64, sequence: u64) -> StepRan {
        let load = |field: &AtomicU64| field.load(Ordering::Relaxed);
        StepRan {
            task,
            sequence,
            works: load(&self.works),
            work: self.longest_work.load(Ordering::Relaxed),
            function: load(&self.longest_function),
            ticks: load(&self.longest_ticks),
            timers: load(&self.timers),
            timer_function: load(&self.timer_function),
            timer_ticks: load(&self.timer_ticks),
        }
    }
}

/// A single writer's updates, which need no locked instruction.
trait SingleWriter {
    fn swap_relaxed(&self, value: u64) -> u64;
    fn add_relaxed(&self, value: u64);
}

impl SingleWriter for AtomicU64 {
    fn swap_relaxed(&self, value: u64) -> u64 {
        let old = self.load(Ordering::Relaxed);
        self.store(value, Ordering::Relaxed);
        old
    }

    fn add_relaxed(&self, value: u64) {
        self.store(self.load(Ordering::Relaxed) + value, Ordering::Relaxed);
    }
}

/// What the last step ran, for the processor that ran it, before another.
pub fn last_ran() -> StepRan {
    RAN.snapshot(
        RUNNING.task.load(Ordering::Relaxed),
        RUNNING.sequence.load(Ordering::Relaxed),
    )
}

/// The longest step since the last [`Self::take`] and what it ran. Steps
/// are noted one at a time, under the host drivers' lock; a report may take
/// on another processor meanwhile and then finds no name, never a wrong one.
pub struct Longest {
    ticks: AtomicU64,
    /// The ticks of the step the fields describe, 0 while they change.
    named: AtomicU64,
    fields: [AtomicU64; 9],
}

impl Longest {
    #[expect(clippy::new_without_default, reason = "only statics hold one")]
    pub const fn new() -> Self {
        Self {
            ticks: AtomicU64::new(0),
            named: AtomicU64::new(0),
            fields: [const { AtomicU64::new(0) }; 9],
        }
    }

    /// Notes a step of `ticks` that ran `ran()`, read only when the step is
    /// the longest so far: whether it is.
    pub fn note(&self, ticks: u64, ran: impl FnOnce() -> StepRan) -> bool {
        if self.ticks.fetch_max(ticks, Ordering::Relaxed) >= ticks {
            return false;
        }
        let ran = ran();
        self.named.store(0, Ordering::Relaxed);
        fence(Ordering::Release);
        for (field, value) in self.fields.iter().zip([
            ran.task,
            ran.sequence,
            ran.works,
            u64::from(ran.work),
            ran.function,
            ran.ticks,
            ran.timers,
            ran.timer_function,
            ran.timer_ticks,
        ]) {
            field.store(value, Ordering::Relaxed);
        }
        self.named.store(ticks, Ordering::Release);
        true
    }

    /// The longest step's ticks, 0 for no step, and what it ran; forgets it.
    pub fn take(&self) -> (u64, Option<StepRan>) {
        let ticks = self.ticks.swap(0, Ordering::Relaxed);
        let named = self.named.load(Ordering::Acquire);
        let [
            task,
            sequence,
            works,
            work,
            function,
            stretch,
            timers,
            timer_function,
            timer_ticks,
        ] = self
            .fields
            .each_ref()
            .map(|field| field.load(Ordering::Relaxed));
        fence(Ordering::Acquire);
        let whole = ticks != 0 && named == ticks && self.named.load(Ordering::Relaxed) == ticks;
        let ran = whole.then_some(StepRan {
            task,
            sequence,
            works,
            work: work != 0,
            function,
            ticks: stretch,
            timers,
            timer_function,
            timer_ticks,
        });
        (ticks, ran)
    }
}

/// A step of `task`'s job `sequence` begins at `now`.
pub(super) fn begin(task: u64, sequence: u64, now: u64) {
    RAN.begin(now);
    RUNNING.task.store(task, Ordering::Relaxed);
    RUNNING.sequence.store(sequence, Ordering::Relaxed);
    RUNNING.began.store(now, Ordering::Relaxed);
}

/// The running step returned at `now`.
pub(super) fn end(now: u64) {
    RUNNING.began.store(0, Ordering::Relaxed);
    WATCH.returned(now);
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicUsize;

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static SEEN: AtomicU64 = AtomicU64::new(0);

    fn hook(now: u64) {
        CALLS.fetch_add(1, Ordering::Relaxed);
        SEEN.store(now, Ordering::Relaxed);
    }

    #[test]
    fn the_watch_hook_runs_only_once_a_return_reaches_its_point() {
        let watch = Watch {
            due: AtomicU64::new(u64::MAX),
            hook: AtomicPtr::new(core::ptr::null_mut()),
        };
        watch.returned(5);
        watch.arm(hook, 100);
        watch.returned(99);
        assert_eq!(CALLS.load(Ordering::Relaxed), 0);
        watch.returned(100);
        assert_eq!(
            (CALLS.load(Ordering::Relaxed), SEEN.load(Ordering::Relaxed)),
            (1, 100)
        );
        watch.due_at(200);
        watch.returned(150);
        watch.disarm();
        watch.returned(u64::MAX - 1);
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    }

    fn named(function: u64) -> StepRan {
        StepRan {
            function,
            ..StepRan::default()
        }
    }

    #[test]
    fn a_shorter_later_step_keeps_the_longest_steps_name() {
        let longest = Longest::new();
        assert!(longest.note(50, || named(1)));
        assert!(!longest.note(49, || panic!("a shorter step's name was read")));
        assert!(!longest.note(50, || panic!("an equal step's name was read")));
        assert_eq!(longest.take(), (50, Some(named(1))));
    }

    #[test]
    fn a_longer_step_replaces_the_name() {
        let longest = Longest::new();
        assert!(longest.note(50, || named(1)));
        let ran = StepRan {
            task: 2,
            sequence: 3,
            works: 4,
            work: true,
            function: 5,
            ticks: 6,
            timers: 7,
            timer_function: 8,
            timer_ticks: 9,
        };
        assert!(longest.note(51, || ran));
        assert_eq!(longest.take(), (51, Some(ran)));
    }

    #[test]
    fn a_report_clears_the_longest_step() {
        let longest = Longest::new();
        longest.note(50, || named(1));
        longest.take();
        assert_eq!(longest.take(), (0, None));
        assert!(longest.note(5, || named(2)));
        assert_eq!(longest.take(), (5, Some(named(2))));
    }

    #[test]
    fn a_report_during_a_note_finds_no_name() {
        let longest = Longest::new();
        longest.note(50, || named(1));
        longest.note(60, || {
            assert_eq!(longest.take(), (60, None));
            named(2)
        });
        assert_eq!(longest.take(), (0, None));
    }

    #[test]
    fn a_step_of_several_items_names_its_longest_and_their_count() {
        let ran = Ran::new();
        ran.begin(100);
        ran.stretch(0x10, 1, 110);
        ran.stretch(0x20, 2, 150);
        ran.stretch(0x30, 3, 170);
        // The worker's own code until it sleeps.
        ran.stretch(0, 0, 175);
        let step = ran.snapshot(7, 8);
        assert_eq!((step.task, step.sequence), (7, 8));
        assert_eq!(
            (step.works, step.work, step.function, step.ticks),
            (3, true, 2, 40)
        );
        ran.begin(200);
        assert_eq!(ran.snapshot(0, 0), StepRan::default());
    }

    #[test]
    fn an_item_that_offers_the_processor_midway_is_one_item() {
        let ran = Ran::new();
        ran.begin(0);
        ran.stretch(0x10, 1, 30);
        ran.stretch(0x20, 2, 50);
        ran.stretch(0x20, 2, 70);
        let step = ran.snapshot(0, 0);
        assert_eq!((step.works, step.function, step.ticks), (2, 2, 40));
    }

    #[test]
    fn a_thread_that_leaves_the_processor_is_named_without_a_work_item() {
        let ran = Ran::new();
        ran.begin(10);
        ran.stretch(0, 9, 25);
        let step = ran.snapshot(0, 0);
        assert_eq!(
            (step.works, step.work, step.function, step.ticks),
            (0, false, 9, 15)
        );
    }

    #[test]
    fn the_longest_timer_callback_is_named_apart_from_the_task_it_ran_on() {
        let ran = Ran::new();
        ran.begin(0);
        ran.timer(1, 5, 10);
        ran.timer(2, 10, 30);
        ran.timer(3, 30, 40);
        ran.stretch(0, 0, 45);
        let step = ran.snapshot(0, 0);
        assert_eq!(
            (step.timers, step.timer_function, step.timer_ticks),
            (3, 2, 20)
        );
        assert_eq!((step.function, step.ticks), (0, 45));
    }
}

//! Whom the dispatcher's steps ran for, by time, for `--profile`: the parts of
//! `STEP_COUNTS.body`, which alone is one total that hides what a GPU job
//! costs.
//!
//! A step begins a stretch at its switch ([`StepTimes::begin`]). A Linux
//! worker ends one after each work item, while its function is still set, and
//! starts the next ([`StepTimes::charge`]): read after the switch, a worker
//! parked past its last item would name none. The step's return charges the
//! rest ([`StepTimes::end`]) to the function the task ran as it left
//! ([`StepTimes::leave`]), or else to the task's own row. A task is charged
//! only between a switch to it and its return, so an item that sleeps costs
//! what it ran, not how long it slept. Interrupts taken during a step are in
//! its time.
//!
//! Off, a step costs two loads and two untaken branches. One step runs at a
//! time, under the host drivers' lock, as `step_counts::RUNNING` relies on
//! too; the report swaps the rows out from any processor.
use super::queue_state::{self, LANES};
use super::step_counts::{RUNNING, Running};
use alloc::{format, string::String, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Functions with a row of their own; the rest share one.
const FUNCTIONS: usize = 64;
/// Functions a report lists.
const LISTED: usize = 4;
/// Contexts that can carry a name. Ids count up from one and a runtime keeps
/// its own for good, so those of its at most 128 never share a slot.
const NAMES: usize = 256;
const ROWS: usize = LANES + 2;
/// The task rows, a lane's at its [`queue_state::lane_index`].
const ROW_NAMES: [&str; ROWS] = [
    "foreground",
    "notify",
    "general",
    "service",
    "firmware",
    "portal",
    "gpe",
    "posted_calls",
    "mesa_threads",
];

/// What a task that Linux knows only as a thread of the host's is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    /// Performs the DRM calls other processors post.
    PostedCalls,
    /// Runs a thread Mesa started.
    MesaThread,
}

impl Role {
    const fn row(self) -> usize {
        match self {
            Self::PostedCalls => LANES,
            Self::MesaThread => LANES + 1,
        }
    }
}

/// A context's job and its row plus one, zero for none.
struct Name {
    task: AtomicU64,
    sequence: AtomicU64,
    row: AtomicU64,
}

/// Time-stamp counter ticks by whom the steps ran for since the last
/// [`StepTimes::take`].
pub struct StepTimes {
    on: AtomicBool,
    /// Where the uncharged stretch began; 0 while no measured step runs.
    mark: AtomicU64,
    /// Whose the step's rest is: a row's index, or a function's address.
    owner: AtomicU64,
    rows: [AtomicU64; ROWS],
    /// Function and ticks, in slots that fill in order and stay claimed.
    functions: [[AtomicU64; 2]; FUNCTIONS],
    other: AtomicU64,
    names: [Name; NAMES],
}

/// The process-wide times.
pub static STEP_TIMES: StepTimes = StepTimes::new();

impl StepTimes {
    const fn new() -> Self {
        Self {
            on: AtomicBool::new(false),
            mark: AtomicU64::new(0),
            owner: AtomicU64::new(0),
            rows: [const { AtomicU64::new(0) }; ROWS],
            functions: [const { [const { AtomicU64::new(0) }; 2] }; FUNCTIONS],
            other: AtomicU64::new(0),
            names: [const {
                Name {
                    task: AtomicU64::new(0),
                    sequence: AtomicU64::new(0),
                    row: AtomicU64::new(0),
                }
            }; NAMES],
        }
    }

    /// Measure from the next step on.
    pub fn turn_on(&self) {
        self.on.store(true, Relaxed);
    }

    /// The running task's job is for `role` until it ends. Kept while off
    /// too, for tasks that start before [`Self::turn_on`].
    pub fn name_running(&self, role: Role) {
        self.name(&RUNNING, role);
    }

    fn name(&self, running: &Running, role: Role) {
        let task = running.task.load(Relaxed);
        let name = &self.names[task as usize % NAMES];
        name.task.store(task, Relaxed);
        name.sequence.store(running.sequence.load(Relaxed), Relaxed);
        name.row.store(role.row() as u64 + 1, Relaxed);
        self.owner.store(role.row() as u64, Relaxed);
    }

    /// A step of `task`'s job `sequence` in lane `lane` begins at `now`.
    pub(super) fn begin(&self, task: u64, sequence: u64, lane: super::Lane, now: u64) {
        if !self.on.load(Relaxed) {
            return;
        }
        let name = &self.names[task as usize % NAMES];
        let row = name.row.load(Relaxed);
        let named =
            row != 0 && name.task.load(Relaxed) == task && name.sequence.load(Relaxed) == sequence;
        let owner = if named {
            row - 1
        } else {
            queue_state::lane_index(lane) as u64
        };
        self.owner.store(owner, Relaxed);
        self.mark.store(now, Relaxed);
    }

    /// The running task did `function` since the last charge, or since its
    /// step began.
    pub fn charge(&self, function: u64, now: u64) {
        let mark = self.mark.load(Relaxed);
        if mark == 0 || function < ROWS as u64 {
            return;
        }
        self.mark.store(now, Relaxed);
        self.add(function, now.saturating_sub(mark));
    }

    /// The running task leaves, doing `function` (zero for none known): the
    /// step's rest is that function's, unless the task has a [`Role`] or a
    /// lane of its own, which says more.
    pub fn leave(&self, function: u64) {
        const GENERAL: u64 = queue_state::lane_index(super::Lane::General) as u64;
        if function >= ROWS as u64 && self.owner.load(Relaxed) == GENERAL {
            self.owner.store(function, Relaxed);
        }
    }

    /// The running step returned at `now`.
    pub(super) fn end(&self, now: u64) {
        let mark = self.mark.load(Relaxed);
        if mark == 0 {
            return;
        }
        self.mark.store(0, Relaxed);
        self.add(self.owner.load(Relaxed), now.saturating_sub(mark));
    }

    fn add(&self, owner: u64, ticks: u64) {
        let row = match self.rows.get(owner as usize) {
            Some(row) => row,
            None => self
                .functions
                .iter()
                .find(
                    |[function, _]| match function.compare_exchange(0, owner, Relaxed, Relaxed) {
                        Ok(_) => true,
                        Err(claimed) => claimed == owner,
                    },
                )
                .map_or(&self.other, |[_, ticks]| ticks),
        };
        row.fetch_add(ticks, Relaxed);
    }

    /// Swap every row to zero and return what it held, or `None` while off.
    pub fn take(&self) -> Option<Taken> {
        if !self.on.load(Relaxed) {
            return None;
        }
        let mut functions: Vec<(u64, u64)> = self
            .functions
            .iter()
            .map(|[function, ticks]| (function.load(Relaxed), ticks.swap(0, Relaxed)))
            .filter(|&(_, ticks)| ticks != 0)
            .collect();
        functions.sort_unstable_by_key(|&(_, ticks)| core::cmp::Reverse(ticks));
        Some(Taken {
            rows: core::array::from_fn(|row| self.rows[row].swap(0, Relaxed)),
            functions,
            other: self.other.swap(0, Relaxed),
        })
    }
}

/// One snapshot of [`StepTimes`], which [`StepTimes::take`] reset. Its ticks
/// add up to `StepSnapshot::body`'s of the same steps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Taken {
    rows: [u64; ROWS],
    /// Function and ticks, most ticks first.
    functions: Vec<(u64, u64)>,
    /// Functions past the table's last slot.
    other: u64,
}

impl Taken {
    /// `tasks_us=posted_calls:N,service:N,… functions_us=+0x…:N,…,other:N`:
    /// microseconds, most first, of every task row that ran, then of the
    /// functions that took most, as offsets from `base`, and of the rest;
    /// `-` for none.
    pub fn line(&self, base: u64, tsc_hz: u64) -> String {
        let micros =
            |ticks: u64| (u128::from(ticks) * 1_000_000 / u128::from(tsc_hz.max(1))) as u64;
        let mut rows: Vec<(&str, u64)> = ROW_NAMES
            .into_iter()
            .zip(self.rows)
            .filter(|&(_, ticks)| ticks != 0)
            .collect();
        rows.sort_by_key(|&(_, ticks)| core::cmp::Reverse(ticks));
        let tasks: Vec<String> = rows
            .iter()
            .map(|&(name, ticks)| format!("{name}:{}", micros(ticks)))
            .collect();
        let mut functions: Vec<String> = self
            .functions
            .iter()
            .take(LISTED)
            .map(|&(function, ticks)| {
                format!("+{:#x}:{}", function.wrapping_sub(base), micros(ticks))
            })
            .collect();
        let rest = self
            .functions
            .iter()
            .skip(LISTED)
            .fold(self.other, |sum, &(_, ticks)| sum + ticks);
        if rest != 0 {
            functions.push(format!("other:{}", micros(rest)));
        }
        let list = |entries: Vec<String>| match entries.is_empty() {
            true => String::from("-"),
            false => entries.join(","),
        };
        format!("tasks_us={} functions_us={}", list(tasks), list(functions))
    }
}

#[cfg(test)]
mod tests {
    use super::super::Lane;
    use super::*;
    use alloc::boxed::Box;

    const ITEM: u64 = 0x10_0000;
    const WORKER: u64 = 0x20_0000;

    fn on() -> Box<StepTimes> {
        let times = Box::new(StepTimes::new());
        times.turn_on();
        times
    }

    fn row(taken: &Taken, name: &str) -> u64 {
        taken.rows[ROW_NAMES.iter().position(|&row| row == name).unwrap()]
    }

    fn function(taken: &Taken, function: u64) -> u64 {
        let found = taken.functions.iter().find(|&&(key, _)| key == function);
        found.map_or(0, |&(_, ticks)| ticks)
    }

    fn sum(taken: &Taken) -> u64 {
        taken.rows.iter().sum::<u64>()
            + taken.functions.iter().map(|&(_, ticks)| ticks).sum::<u64>()
            + taken.other
    }

    #[test]
    fn a_worker_steps_items_and_rest_add_up_to_its_body() {
        let times = on();
        times.begin(1, 1, Lane::General, 1000);
        times.charge(ITEM, 1300);
        times.charge(ITEM + 16, 1350);
        // Parked after its last item: only the thread function is left.
        times.leave(WORKER);
        times.end(1360);
        times.begin(2, 1, Lane::Service, 2000);
        times.leave(0);
        times.end(2007);
        let taken = times.take().unwrap();
        assert_eq!(function(&taken, ITEM), 300);
        assert_eq!(function(&taken, ITEM + 16), 50);
        assert_eq!(function(&taken, WORKER), 10);
        assert_eq!(row(&taken, "service"), 7);
        assert_eq!(row(&taken, "general"), 0);
        assert_eq!(sum(&taken), 360 + 7);
        assert_eq!(sum(&times.take().unwrap()), 0);
    }

    #[test]
    fn an_item_that_sleeps_is_charged_only_while_it_runs() {
        let times = on();
        times.begin(1, 1, Lane::General, 100);
        times.leave(ITEM);
        times.end(140);
        times.begin(1, 1, Lane::General, 90_000);
        times.charge(ITEM, 90_005);
        times.leave(WORKER);
        times.end(90_006);
        let taken = times.take().unwrap();
        assert_eq!(function(&taken, ITEM), 45);
        assert_eq!(sum(&taken), 46);
    }

    #[test]
    fn functions_past_a_full_table_share_the_last_row_and_none_is_lost() {
        let times = on();
        let ran = FUNCTIONS as u64 + 5;
        times.begin(1, 1, Lane::General, 1);
        for item in 0..ran {
            times.charge(ITEM + item, 1 + (item + 1) * 10);
        }
        times.end(1 + ran * 10);
        let taken = times.take().unwrap();
        assert_eq!(taken.functions.len(), FUNCTIONS);
        assert_eq!(taken.other, 50);
        assert_eq!(sum(&taken), ran * 10);
    }

    #[test]
    fn a_named_job_keeps_its_row_across_steps_and_the_contexts_next_job_does_not() {
        let times = on();
        let running = Running {
            began: AtomicU64::new(0),
            task: AtomicU64::new(7),
            sequence: AtomicU64::new(3),
        };
        times.begin(7, 3, Lane::General, 10);
        times.name(&running, Role::MesaThread);
        // The thread function both kinds of host thread share.
        times.leave(WORKER);
        times.end(20);
        times.begin(7, 3, Lane::General, 100);
        times.leave(WORKER);
        times.end(101);
        times.begin(7, 4, Lane::General, 200);
        times.leave(WORKER);
        times.end(204);
        let taken = times.take().unwrap();
        assert_eq!(row(&taken, "mesa_threads"), 11);
        assert_eq!(function(&taken, WORKER), 4);
    }

    #[test]
    fn nothing_is_measured_while_off_nor_for_a_step_under_way_as_it_turns_on() {
        let times = Box::new(StepTimes::new());
        times.begin(1, 1, Lane::General, 100);
        assert_eq!(times.take(), None);
        times.turn_on();
        times.charge(ITEM, 150);
        times.end(200);
        assert_eq!(sum(&times.take().unwrap()), 0);
    }

    #[test]
    fn the_line_lists_tasks_then_the_top_functions_and_the_rest() {
        let times = on();
        assert_eq!(
            times.take().unwrap().line(0, 1_000_000),
            "tasks_us=- functions_us=-"
        );
        times.begin(1, 1, Lane::Service, 1);
        times.end(6);
        times.begin(1, 2, Lane::Foreground, 1);
        for item in 1..=6 {
            times.charge(ITEM + item, 1 + item * (item + 1) / 2);
        }
        times.end(22 + 9);
        assert_eq!(
            times.take().unwrap().line(ITEM, 1_000_000),
            "tasks_us=foreground:9,service:5 functions_us=+0x6:6,+0x5:5,+0x4:4,+0x3:3,other:3"
        );
    }
}

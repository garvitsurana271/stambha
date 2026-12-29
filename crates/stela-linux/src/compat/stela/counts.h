/* SPDX-License-Identifier: GPL-2.0-or-later */
#ifndef STELA_COUNTS_H
#define STELA_COUNTS_H
#include <linux/stddef.h>
#include <linux/types.h>

struct task_struct;

/* Slots per kind. A slot keeps the function that first claimed it; calls of
 * functions past the last slot count in `other`. Function 1 stands for none. */
#define STELA_LINUX_COUNT_SLOTS 32

struct stela_linux_count {
	unsigned long function;
	unsigned long count;
};

struct stela_linux_count_kind {
	struct stela_linux_count slots[STELA_LINUX_COUNT_SLOTS];
	unsigned long other;
};

/* One accessor's checks of the current task. Never cleared: a plain load and
 * store counts each call, as Linux runs on one processor at a time, and one
 * that raced a clear would bring back all it cleared. An interrupt between
 * the two can lose its own calls. */
struct stela_linux_check {
	unsigned long calls;
	/* The calls timed, their time-stamp counter ticks, and those of as many
	 * empty stretches, which the timing itself adds. */
	unsigned long samples;
	unsigned long ticks;
	unsigned long empty_ticks;
};

/* What ran in the environment, for the host's heartbeat, which reads and
 * clears the counts. Updated with atomics only; nothing here reads them. */
struct stela_linux_counts {
	/* Timer-list and high-resolution timer callbacks, by function. */
	struct stela_linux_count_kind timers;
	/* A worker's cond_resched calls, by its work item's function: one after
	 * each item and any the item makes, so at least the items that ran. */
	struct stela_linux_count_kind works;
	/* Tasks a timeout woke, by the work item or thread function the task
	 * was running (zero for neither). */
	struct stela_linux_count_kind sleepers;
	/* Tasks a timeout woke. */
	unsigned long timeouts;
	/* Set by the host once, with --profile only: the running task did
	 * `function` until now, or leaves its processor doing it (zero for
	 * neither a work item nor a thread function). It neither sleeps nor
	 * reads current. The checks below count only once it is set. */
	void (*step_ran)(unsigned long function, unsigned int leaving);
	/* stela_linux_current and stela_linux_thread_info. */
	struct stela_linux_check current_checks;
	struct stela_linux_check thread_info_checks;
};

extern struct stela_linux_counts stela_linux_counts;

void stela_linux_count(struct stela_linux_count_kind *kind, unsigned long function);
/* Count a timeout's wake of `task`; `woke` is wake_up_process's result. */
void stela_linux_count_timeout(struct task_struct *task, bool woke);
/* Count the work item current's worker is running, if it is a worker. */
void stela_linux_count_work(void);
/* `task`, still current in all but name, leaves its processor. */
void stela_linux_count_leave(struct task_struct *task);

/* Whether the host profiles: one load and an untaken branch when not. */
static inline bool stela_linux_profiled(void)
{
	return __builtin_expect(
		__atomic_load_n(&stela_linux_counts.step_ran, __ATOMIC_RELAXED) != NULL, 0);
}

/* What the running step runs, which names the longest step on the host's
 * heartbeat (step_counts.rs in stela-driver-base). `task`, the running one,
 * is about to leave the processor: its work item or thread function ran
 * until now. */
void stela_linux_step_leave(struct task_struct *task);
/* From the host: the stretch since the last one ran `function`, of the work
 * struct at `item` (zero for a task's own code). */
void stela_linux_step_ran(unsigned long item, unsigned long function);
/* From the host: the time before a timer callback, and the callback's end. */
u64 stela_linux_step_timer_begin(void);
void stela_linux_step_timer_ran(unsigned long function, u64 began);

#endif

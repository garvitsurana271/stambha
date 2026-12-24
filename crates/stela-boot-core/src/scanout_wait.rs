//! The shared deadline for admitting another GPU composition and drawing on
//! the CPU, and whether a new frame waits for the one before it at all
//! ([`admits`]).

/// Maximum time a new frame waits for the GPU to finish the previous one.
pub const SETTLE_MS: u64 = 50;

#[derive(Clone, Copy)]
pub struct PendingComposition {
    pub serial: u64,
    pub committed: u64,
    wait_ticks: u64,
}

impl PendingComposition {
    pub fn new(serial: u64, committed: u64, tsc_hz: u64) -> Self {
        Self {
            serial,
            committed,
            wait_ticks: tsc_hz / 1000 * SETTLE_MS,
        }
    }

    /// Whether this frame still has time to finish before the next present.
    /// Any processor may ask, and one whose counter reads slightly behind
    /// the committing one's sees no time passed: a difference that wrapped
    /// would read as past the deadline, and the CPU would draw over a
    /// composition only just committed.
    pub fn waiting(self, now: u64) -> bool {
        now.saturating_sub(self.committed) < self.wait_ticks
    }
}

/// Whether the display takes another frame at `now` while `pending` may still
/// be composed. Without `hold` (`--hold-swaps on`) it always does: the newer
/// frame is composed over the older one, which is then never shown. With it
/// the older frame is shown first and the newer one waits, for
/// [`SETTLE_MS`] from the older one's commit at most, so a stalled GPU still
/// reaches the CPU fallback.
pub fn admits(hold: bool, pending: Option<PendingComposition>, now: u64) -> bool {
    !hold || pending.is_none_or(|frame| !frame.waiting(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_admission_checks_share_the_original_cpu_fallback_deadline() {
        let start = 30_000;
        let frame = PendingComposition::new(1, start, 1_000_000);
        for elapsed in [0, 8_333, 16_666, 33_333, 49_999] {
            assert!(frame.waiting(start + elapsed));
        }
        assert!(!frame.waiting(start + 50_000));
        assert!(!frame.waiting(start + 75_000));
        assert!(!PendingComposition::new(2, 10, 0).waiting(10));
    }

    #[test]
    fn a_counter_slightly_behind_the_commit_still_waits() {
        let frame = PendingComposition::new(1, 1_000, 1_000_000);
        for now in [0, 998, 999] {
            assert!(frame.waiting(now), "{now}");
            assert!(!admits(true, Some(frame), now), "{now}");
        }
        // Without a counter rate there is no deadline to wait for.
        assert!(!PendingComposition::new(2, 1_000, 0).waiting(999));
    }

    #[test]
    fn a_frame_waits_for_the_one_before_it_only_when_swaps_are_held() {
        let pending = Some(PendingComposition::new(1, 1_000, 1_000_000));
        assert!(admits(false, pending, 1_000));
        assert!(!admits(true, pending, 1_000));
        assert!(!admits(true, pending, 50_999));
        assert!(admits(true, pending, 51_000));
        assert!(admits(true, None, 1_000));
    }
}

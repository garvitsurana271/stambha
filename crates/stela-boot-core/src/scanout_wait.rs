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

/// Whether the display takes another frame at `now` while the one before it
/// may still be in `composing`, or be `unflipped`: seen complete, but its
/// flip not taken by the driver. Without `hold` (`--hold-swaps on`) it always
/// does: the newer frame is composed over the older one, which is then never
/// shown. With it the older frame's flip goes first and the newer one waits.
///
/// Seeing the composition complete is not enough to end that wait: any
/// processor may, but only the boot CPU asks for flips, and the newer frame
/// would replace one nobody had asked to show. Both waits end [`SETTLE_MS`]
/// from the older frame's commit, so a stalled GPU still reaches the CPU
/// fallback and a flip never taken stops no swap.
pub fn admits(
    hold: bool,
    composing: Option<PendingComposition>,
    unflipped: Option<PendingComposition>,
    now: u64,
) -> bool {
    let waits = |frame: Option<PendingComposition>| frame.is_some_and(|frame| frame.waiting(now));
    !hold || !(waits(composing) || waits(unflipped))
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
            assert!(!admits(true, Some(frame), None, now), "{now}");
        }
        // Without a counter rate there is no deadline to wait for.
        assert!(!PendingComposition::new(2, 1_000, 0).waiting(999));
    }

    #[test]
    fn a_frame_waits_for_the_one_before_it_only_when_swaps_are_held() {
        let pending = Some(PendingComposition::new(1, 1_000, 1_000_000));
        // Composed or waiting for its flip, until one deadline.
        for (composing, unflipped) in [(pending, None), (None, pending)] {
            assert!(admits(false, composing, unflipped, 1_000));
            assert!(!admits(true, composing, unflipped, 1_000));
            assert!(!admits(true, composing, unflipped, 50_999));
            assert!(admits(true, composing, unflipped, 51_000));
        }
        assert!(admits(true, None, None, 1_000));
    }
}

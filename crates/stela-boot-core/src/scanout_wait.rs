//! The shared deadline for admitting another GPU composition and drawing on the CPU.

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
    pub fn waiting(self, now: u64) -> bool {
        now.wrapping_sub(self.committed) < self.wait_ticks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_admission_checks_share_the_original_cpu_fallback_deadline() {
        let start = u64::MAX - 30_000;
        let frame = PendingComposition::new(1, start, 1_000_000);
        for elapsed in [0, 8_333, 16_666, 33_333, 49_999] {
            assert!(frame.waiting(start.wrapping_add(elapsed)));
        }
        assert!(!frame.waiting(start.wrapping_add(50_000)));
        assert!(!frame.waiting(start.wrapping_add(75_000)));
        assert!(!PendingComposition::new(2, 10, 0).waiting(10));
    }
}

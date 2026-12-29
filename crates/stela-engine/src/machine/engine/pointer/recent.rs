//! The most recently used values of a kind, each with its generation, in
//! slots that stay where they are.
//!
//! The PAC service looks its inputs up at every change of a key, which is
//! every thread switch, so a use costs one stamp and moves no other entry.
use alloc::vec::Vec;

/// Up to [`Recent::KEPT`] values and their generations; a new one takes the
/// place of the least recently used.
///
/// A value is found by scanning 64-bit marks and comparing the whole value
/// where one matches: the values are PAC keys, so no slot is chosen by
/// their bits, and equal marks alone never make two values equal.
pub(super) struct Recent<T> {
    /// Each slot's mark, use stamp and value: arrays of their own, so that a
    /// scan reads nothing else.
    marks: Vec<u64>,
    used: Vec<u64>,
    values: Vec<(T, u64)>,
    /// The stamp of the last use: each has its own, so one slot is oldest.
    uses: u64,
}

impl<T: Copy + PartialEq> Recent<T> {
    pub(super) const KEPT: usize = super::POINTER_INPUTS_SEEN;

    pub(super) const fn new() -> Self {
        Self {
            marks: Vec::new(),
            used: Vec::new(),
            values: Vec::new(),
            uses: 0,
        }
    }

    /// Use `value` if it is kept: its slot and generation.
    pub(super) fn find(&mut self, mark: u64, value: &T) -> Option<(usize, u64)> {
        let slot = self
            .marks
            .iter()
            .zip(&self.values)
            .position(|(&known, (kept, _))| known == mark && kept == value)?;
        self.touch(slot);
        Some((slot, self.values[slot].1))
    }

    /// Use the value in `slot` again.
    pub(super) fn touch(&mut self, slot: usize) {
        self.uses += 1;
        self.used[slot] = self.uses;
    }

    /// Keep `value`, which [`Self::find`] did not find, with its
    /// `generation`, and use it. Returns its slot.
    pub(super) fn insert(&mut self, mark: u64, value: T, generation: u64) -> usize {
        let slot = if self.values.len() < Self::KEPT {
            if self.values.is_empty() {
                self.marks.reserve_exact(Self::KEPT);
                self.used.reserve_exact(Self::KEPT);
                self.values.reserve_exact(Self::KEPT);
            }
            self.marks.push(mark);
            self.used.push(0);
            self.values.push((value, generation));
            self.values.len() - 1
        } else {
            let oldest = self.oldest();
            self.marks[oldest] = mark;
            self.values[oldest] = (value, generation);
            oldest
        };
        self.touch(slot);
        slot
    }

    fn oldest(&self) -> usize {
        let mut oldest = (0, u64::MAX);
        for (slot, &used) in self.used.iter().enumerate() {
            if used < oldest.1 {
                oldest = (slot, used);
            }
        }
        oldest.0
    }
}

/// A mark of `words`: equal words have equal marks, and others rarely do.
pub(super) fn mark(words: &[u64]) -> u64 {
    words.iter().fold(0, |mark: u64, &word| {
        let mixed = (mark ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        mixed ^ mixed >> 32
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list this replaces: most recent first, shifted at every use.
    #[derive(Default)]
    struct Shifted(Vec<(u64, u64)>);

    impl Shifted {
        fn find(&mut self, value: u64) -> Option<u64> {
            let index = self.0.iter().position(|&(known, _)| known == value)?;
            let entry = self.0.remove(index);
            self.0.insert(0, entry);
            Some(entry.1)
        }

        fn insert(&mut self, value: u64, generation: u64) {
            self.0.insert(0, (value, generation));
            self.0.truncate(Recent::<u64>::KEPT);
        }
    }

    /// Over ranges of values that fit, just fit and do not, and with marks
    /// that are all different or often the same.
    #[test]
    fn values_are_kept_and_forgotten_as_in_a_list_shifted_at_every_use() {
        let kept = Recent::<u64>::KEPT as u64;
        for range in [3, kept - 1, kept, kept + 1, 2 * kept] {
            for marks in [u64::MAX, 3, 0] {
                let mut recent = Recent::new();
                let mut shifted = Shifted::default();
                let mut random = 0x1234_5678_9abc_def1u64;
                let mut evicted = 0;
                for generation in 1..=20 * kept {
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    let value = random % range;
                    let found = recent.find(mark(&[value]) & marks, &value);
                    assert_eq!(found.map(|(_, generation)| generation), shifted.find(value));
                    let slot = found.map_or_else(
                        || {
                            evicted += u64::from(recent.values.len() as u64 == kept);
                            shifted.insert(value, generation);
                            recent.insert(mark(&[value]) & marks, value, generation)
                        },
                        |(slot, _)| slot,
                    );
                    assert_eq!(recent.values[slot].0, value);
                    assert_eq!(recent.values.len(), shifted.0.len());
                }
                assert_eq!(evicted > 0, range > kept);
            }
        }
    }
}

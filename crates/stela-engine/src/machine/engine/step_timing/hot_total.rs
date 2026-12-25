//! The hot blocks of many beats (`PES HOT TOTAL`, `PES HOT SHARE`): each
//! beat's samples ([`HotBlocks`]) added up on the boot PE.
//!
//! A boot runs far more blocks than a report needs. A table of a fixed size
//! that takes blocks until it is full holds those a boot ran first, and what
//! runs hot later is missing from the total. So a total takes every block of
//! a beat and then folds the least sampled, as [`super::PcSamples::trim`]
//! does, and says how many samples it folded.
use super::{AsidBlock, AsidSpaces, HotBlock, HotBlocks, Level, hottest, most_sampled};
use alloc::vec::Vec;

/// The blocks a total holds apart at most after a beat's were added.
pub const TOTAL_BLOCKS: usize = 1 << 15;

/// Samples by `K`, those with the most samples of at most [`TOTAL_BLOCKS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TotalCounts<K> {
    /// By key, each once.
    counts: Vec<(K, u64)>,
    /// Samples of keys folded for having the fewest. One that is sampled
    /// again later counts from zero, so a count is a lower bound where this
    /// is not 0.
    pub folded: u64,
}

impl<K> Default for TotalCounts<K> {
    fn default() -> Self {
        Self {
            counts: Vec::new(),
            folded: 0,
        }
    }
}

impl<K: Copy + Ord> TotalCounts<K> {
    /// Add one beat's counts, then fold down to three quarters of
    /// [`TOTAL_BLOCKS`] if there are more than that many, which leaves room
    /// for some beats before the next fold.
    fn add(&mut self, beat: impl Iterator<Item = (K, u64)>) {
        self.counts.extend(beat);
        // The stable sort takes the total, sorted already, as one run: a
        // beat costs its own sort and a merge, not a search per block.
        self.counts.sort_by_key(|&(key, _)| key);
        self.counts.dedup_by(|next, kept| {
            let same = next.0 == kept.0;
            if same {
                kept.1 += next.1;
            }
            same
        });
        if self.counts.len() <= TOTAL_BLOCKS {
            return;
        }
        let keep = TOTAL_BLOCKS * 3 / 4;
        // Most samples first, then by key: a total order.
        self.counts
            .select_nth_unstable_by(keep, |a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        self.folded += self
            .counts
            .drain(keep..)
            .map(|(_, count)| count)
            .sum::<u64>();
        self.counts.sort_unstable_by_key(|&(key, _)| key);
    }
}

/// [`HotBlocks`] of many beats.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotTotal {
    /// Samples by level and PC ([`HotBlock`]).
    pub blocks: TotalCounts<(u8, u64)>,
    /// Samples by [`Level`], those in no block of the total included.
    pub samples: [u64; Level::COUNT],
    /// Samples that found a beat's table full ([`HotBlocks::other`]).
    pub other: u64,
    pub asids: AsidTotal,
}

impl HotTotal {
    /// Add every sample `beat` holds, but its dynamic transfers, which
    /// [`super::DynamicSites`] adds up.
    pub fn merge(&mut self, beat: &HotBlocks) {
        self.blocks
            .add(beat.counted().map(|b| ((b.level, b.pc), b.count)));
        for (total, samples) in self.samples.iter_mut().zip(beat.samples) {
            *total += samples;
        }
        self.other += beat.other;
        let asids = &mut self.asids;
        asids.spaces.merge(&beat.asids.spaces);
        asids
            .blocks
            .add(beat.asids.counted().map(|b| ((b.asid, b.pc), b.count)));
        asids.no_block += beat.asids.no_block;
    }

    /// The `shown` blocks of `level` with the most samples, most first.
    pub fn top(&self, level: Level, shown: usize) -> Vec<HotBlock> {
        let blocks = self.blocks.counts.iter();
        let blocks = blocks
            .filter(|((of, _), _)| *of == level as u8)
            .map(|&((level, pc), count)| HotBlock { pc, level, count });
        hottest(blocks.collect(), shown)
    }
}

/// [`super::AsidSamples`] of many beats.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AsidTotal {
    pub spaces: AsidSpaces,
    /// EL0 samples by ASID and PC ([`AsidBlock`]).
    pub blocks: TotalCounts<(u16, u64)>,
    /// As [`super::AsidSamples::no_block`].
    pub no_block: u64,
}

impl AsidTotal {
    /// The `shown` EL0 blocks of `asid` with the most samples, most first.
    pub fn top_blocks(&self, asid: u16, shown: usize) -> Vec<AsidBlock> {
        let blocks = self.blocks.counts.iter();
        let blocks = blocks
            .filter(|((of, _), _)| *of == asid)
            .map(|&((asid, pc), count)| AsidBlock { asid, pc, count });
        most_sampled(blocks.collect(), shown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A beat of `blocks` EL0 blocks from `first` on, sampled once each.
    fn beat(first: u64, blocks: u64) -> HotBlocks {
        let mut hot = HotBlocks::default();
        for index in first..first + blocks {
            hot.add(index * 4, Level::User, 1);
            hot.asids.add(3, index * 4, Level::User, 1);
        }
        hot
    }

    /// Far more blocks than a total holds, a few thousand a beat: one that
    /// runs hot only at the end is the first of both totals, and one hot
    /// from the start keeps its count.
    #[test]
    fn a_block_that_becomes_hot_after_the_total_filled_is_in_it() {
        let mut total = HotTotal::default();
        let (early, late) = (0xaaaa_0000, 0xbbbb_0000);
        for index in 0..12 {
            let mut hot = beat(index * 8000, 8000);
            hot.add(early, Level::User, 2);
            hot.asids.add(3, early, Level::User, 2);
            total.merge(&hot);
        }
        assert!(total.blocks.folded != 0 && total.asids.blocks.folded != 0);
        let mut hot = beat(12 * 8000, 8000);
        hot.add(late, Level::User, 500);
        hot.asids.add(3, late, Level::User, 500);
        total.merge(&hot);
        let top = total.top(Level::User, 2);
        let top: Vec<_> = top.iter().map(|b| (b.pc, b.count)).collect();
        assert_eq!(top, [(late, 500), (early, 24)]);
        let top = total.asids.top_blocks(3, 2);
        let top: Vec<_> = top.iter().map(|b| (b.pc, b.count)).collect();
        assert_eq!(top, [(late, 500), (early, 24)]);
    }

    /// Every sample is in a block of the total, folded, or was without room
    /// in its beat, and each level's sum is what the beats added.
    #[test]
    fn samples_stay_exact_across_merges_and_folds() {
        let mut total = HotTotal::default();
        let (mut user, mut kernel) = (0, 0);
        for index in 0..6 {
            // The last beats hold more blocks than a beat's tables.
            let blocks = 7000 << (index / 2);
            let mut hot = beat(index * 5000, blocks);
            for pc in 0..3000 {
                hot.add(index * 1000 + pc, Level::Kernel, 1 + pc % 3);
                kernel += 1 + pc % 3;
            }
            hot.add(8, Level::Guarded, 1);
            user += blocks;
            total.merge(&hot);
            assert!(total.blocks.counts.len() <= TOTAL_BLOCKS);
            assert!(total.asids.blocks.counts.len() <= TOTAL_BLOCKS);
        }
        assert_eq!(total.samples, [user, kernel, 6]);
        assert!(total.blocks.folded != 0 && total.asids.no_block != 0);
        let held: u64 = total.blocks.counts.iter().map(|(_, count)| count).sum();
        assert_eq!(held + total.blocks.folded + total.other, user + kernel + 6);
        let asids = &total.asids;
        let held: u64 = asids.blocks.counts.iter().map(|(_, count)| count).sum();
        assert_eq!(held + asids.blocks.folded + asids.no_block, user);
        assert_eq!(asids.spaces.top(1)[0].samples, [user, 0, 0]);
    }
}

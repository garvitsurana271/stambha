//! The ITLB entries refills took that no fetch has reached since
//! (`Machine::refill_marks`), each with the refills in a row that none
//! reached.
//!
//! A refill after a TLBI of everything marks about a thousand pages one
//! after another, the fetches that follow take some of the marks off one at
//! a time, and the next TLBI of everything ends the rest. A B-tree paid a
//! search and its nodes' allocations for each of them: 12% of the refill in
//! `tests/tlbi_keep_cost.rs` on a Ryzen 5 5600G went to its inserts alone.
//! Here a mark is appended to a log that keeps its room, and a hash index
//! of 2-byte positions finds it again.

use super::FETCH_PAGE;
use alloc::{vec, vec::Vec};

/// The low bits of a mark's page, which hold its refills in a row.
const AGE: u64 = FETCH_PAGE - 1;
const _: () = assert!(AGE >= u8::MAX as u64);

/// No mark, in the index.
const EMPTY: u16 = u16::MAX;

/// The fewest index slots, once there is a mark.
const MIN_INDEX: usize = 1 << 10;

/// A marked entry. One whose mark was taken off keeps its place, with
/// context 0, which no context has, until the log runs out of room.
#[derive(Debug, Clone, Copy)]
struct Mark {
    context: u64,
    /// The page, and the refills in a row in its low bits ([`AGE`]).
    page: u64,
}

/// Marks by context and page.
#[derive(Debug, Default)]
pub(super) struct RefillMarks {
    log: Vec<Mark>,
    /// Positions in `log`, open addressed from a hash of the context and
    /// the page: a power of two, and at least twice what the log holds.
    index: Vec<u16>,
    live: usize,
}

impl RefillMarks {
    /// The marks there are.
    pub(super) fn len(&self) -> usize {
        self.live
    }

    pub(super) fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Mark `page` in `context` after `refills` in a row, in place of the
    /// mark it has.
    pub(super) fn insert(&mut self, context: u64, page: u64, refills: u8) {
        debug_assert!(context != 0 && page & AGE == 0);
        let mark = Mark {
            context,
            page: page | u64::from(refills),
        };
        if 2 * self.log.len() >= self.index.len() {
            self.make_room();
        }
        let mut at = self.home(context, page);
        while self.index[at] != EMPTY {
            let held = &mut self.log[usize::from(self.index[at])];
            if held.context == context && held.page & !AGE == page {
                *held = mark;
                return;
            }
            at = (at + 1) & (self.index.len() - 1);
        }
        self.index[at] = u16::try_from(self.log.len()).expect("a bounded log");
        self.log.push(mark);
        self.live += 1;
    }

    /// Take the mark of `page` in `context` off: whether it had one.
    pub(super) fn remove(&mut self, context: u64, page: u64) -> bool {
        if self.live == 0 {
            return false;
        }
        let mut at = self.home(context, page);
        while self.index[at] != EMPTY {
            let held = &mut self.log[usize::from(self.index[at])];
            if held.context == context && held.page & !AGE == page {
                // Its place in the index stays taken, for the marks past it.
                held.context = 0;
                self.live -= 1;
                return true;
            }
            at = (at + 1) & (self.index.len() - 1);
        }
        false
    }

    /// [`Self::retain`], the marks in the order of their context, then
    /// their page.
    pub(super) fn sort_and_retain(&mut self, keep: impl FnMut(u64, u64, u8) -> bool) {
        self.log
            .sort_unstable_by_key(|mark| (mark.context, mark.page));
        self.retain(keep);
    }

    /// Keep the marks `keep` answers for, given the context, the page and
    /// the refills in a row of each, in the order they were marked.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(u64, u64, u8) -> bool) {
        self.log.retain(|mark| {
            mark.context != 0 && keep(mark.context, mark.page & !AGE, (mark.page & AGE) as u8)
        });
        self.live = self.log.len();
        self.reindex();
    }

    /// The context and page of each mark.
    pub(super) fn iter(&self) -> impl Iterator<Item = (u64, u64)> {
        self.log
            .iter()
            .filter(|mark| mark.context != 0)
            .map(|mark| (mark.context, mark.page & !AGE))
    }

    /// Drop the places of marks taken off, and double the index where the
    /// rest would soon fill the log again.
    #[cold]
    fn make_room(&mut self) {
        if 4 * self.live >= self.index.len() {
            let slots = (2 * self.index.len()).max(MIN_INDEX);
            self.index = vec![EMPTY; slots];
        }
        self.retain(|_, _, _| true);
    }

    /// Index the log, which holds no mark taken off.
    fn reindex(&mut self) {
        self.index.fill(EMPTY);
        for position in 0..self.log.len() {
            let mark = self.log[position];
            let mut at = self.home(mark.context, mark.page & !AGE);
            while self.index[at] != EMPTY {
                at = (at + 1) & (self.index.len() - 1);
            }
            self.index[at] = position as u16;
        }
    }

    /// The first index slot of `page` in `context`.
    fn home(&self, context: u64, page: u64) -> usize {
        let mixed =
            ((page / FETCH_PAGE) ^ context.rotate_left(40)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (mixed >> (64 - self.index.len().trailing_zeros())) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;

    /// Whatever is marked, taken off and kept, the marks are those of the
    /// map they stand for: their number, each with its last count of
    /// refills, and in the map's order once sorted. Pages of both halves,
    /// few enough that marks come back after they were taken off, and
    /// enough at once that the index doubles.
    #[test]
    fn marks_are_those_of_an_ordered_map() {
        let mut draws = 0x9e37_79b9_7f4a_7c15u64;
        let mut draw = |below: u64| {
            draws ^= draws << 13;
            draws ^= draws >> 7;
            draws ^= draws << 17;
            draws % below
        };
        for pages in [3, 40, 3000] {
            let mut marks = RefillMarks::default();
            let mut model = BTreeMap::new();
            assert!(!marks.remove(1, 0));
            for step in 0..60_000 {
                let context = 1 + draw(4) * 0x1_0001;
                let half = [0, 0xffff_fe00_0000_0000][draw(2) as usize];
                let page = half + draw(pages) * FETCH_PAGE;
                match draw(8) {
                    0..5 => {
                        let refills = draw(256) as u8;
                        marks.insert(context, page, refills);
                        model.insert((context, page), refills);
                    }
                    _ => assert_eq!(
                        marks.remove(context, page),
                        model.remove(&(context, page)).is_some()
                    ),
                }
                assert_eq!(marks.len(), model.len());
                assert_eq!(marks.is_empty(), model.is_empty());
                if step % 7000 == 6999 {
                    let mut seen = Vec::new();
                    let gone = 1 + draw(4) * 0x1_0001;
                    marks.sort_and_retain(|context, page, refills| {
                        seen.push(((context, page), refills));
                        context != gone
                    });
                    assert!(seen.iter().copied().eq(model.clone()), "in order");
                    model.retain(|&(context, _), _| context != gone);
                    assert!(marks.iter().eq(model.keys().copied()));
                }
            }
            let mut left = BTreeMap::new();
            marks.retain(|context, page, refills| {
                assert_eq!(left.insert((context, page), refills), None);
                false
            });
            assert_eq!(left, model);
            assert!(marks.is_empty() && marks.iter().next().is_none());
        }
    }

    /// The most marks a PE keeps (`REFILL_MARKS`) have positions in the
    /// index, with as many taken off since the log last ran out of room.
    #[test]
    fn a_full_log_of_marks_keeps_its_positions() {
        const MOST: u64 = super::super::FILL_LOG as u64;
        let mut marks = RefillMarks::default();
        for page in 0..8 * MOST {
            marks.insert(1, page * FETCH_PAGE, 1);
            if page >= MOST {
                assert!(marks.remove(1, (page - MOST) * FETCH_PAGE));
            }
        }
        assert_eq!(marks.len() as u64, MOST);
        assert!((7 * MOST..8 * MOST).all(|page| marks.remove(1, page * FETCH_PAGE)));
        assert!(marks.is_empty());
    }
}

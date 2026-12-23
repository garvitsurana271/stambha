//! Which slot of the loader's table catalog holds a page table. Every check
//! of the host's root walks tables the catalog must hold, and Linux's queue
//! locks and clock reads each check it, dozens of times per task switch.

use core::sync::atomic::{AtomicU32, Ordering};
use stela_contracts::bytes::HOST_PAGE_BYTES as PAGE;

const HINTS: usize = 256;

/// The slot each table was last found in, by the table's address. A hint
/// proves nothing: its slot is read again at every look, so a stale one, or
/// one two tables share, only costs the search it saves.
pub struct TableSlots([AtomicU32; HINTS]);

impl TableSlots {
    pub const fn new() -> Self {
        Self([const { AtomicU32::new(0) }; HINTS])
    }

    /// The slot below `count` in which `read` finds `table`.
    pub fn find(
        &self,
        table: u64,
        count: usize,
        read: impl Fn(usize) -> Option<u64>,
    ) -> Option<usize> {
        let hint = &self.0[(table / PAGE) as usize % HINTS];
        let last = hint.load(Ordering::Relaxed) as usize;
        if last < count && read(last) == Some(table) {
            return Some(last);
        }
        let slot = (0..count).find(|&slot| read(slot) == Some(table))?;
        if let Ok(slot) = u32::try_from(slot) {
            hint.store(slot, Ordering::Relaxed);
        }
        Some(slot)
    }
}

impl Default for TableSlots {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    /// `find` over `catalog`, with the slots it read.
    fn look(slots: &TableSlots, catalog: &[u64], table: u64) -> (Option<usize>, usize) {
        let reads = Cell::new(0);
        let found = slots.find(table, catalog.len(), |slot| {
            reads.set(reads.get() + 1);
            catalog.get(slot).copied()
        });
        (found, reads.get())
    }

    #[test]
    fn a_table_found_once_is_found_again_in_one_read() {
        let slots = TableSlots::new();
        let catalog: Vec<u64> = (1..=200).map(|page| page * PAGE).collect();
        for (slot, &table) in catalog.iter().enumerate() {
            assert_eq!(look(&slots, &catalog, table).0, Some(slot));
        }
        for (slot, &table) in catalog.iter().enumerate() {
            assert_eq!(look(&slots, &catalog, table), (Some(slot), 1));
        }
    }

    #[test]
    fn a_table_outside_the_catalog_is_never_found() {
        let slots = TableSlots::new();
        let catalog = [PAGE, 2 * PAGE, 3 * PAGE];
        // The same hint as the second slot's table, which was just found.
        let foreign = (2 + HINTS as u64) * PAGE;
        assert_eq!(look(&slots, &catalog, 2 * PAGE).0, Some(1));
        assert_eq!(look(&slots, &catalog, foreign).0, None);
        assert_eq!(look(&slots, &catalog, 0).0, None);
        assert_eq!(look(&slots, &[], 2 * PAGE).0, None);
    }

    #[test]
    fn two_tables_that_share_a_hint_are_each_found_in_their_own_slot() {
        let slots = TableSlots::new();
        let catalog = [PAGE, 7 * PAGE, (7 + HINTS as u64) * PAGE];
        for _ in 0..3 {
            assert_eq!(look(&slots, &catalog, catalog[1]).0, Some(1));
            assert_eq!(look(&slots, &catalog, catalog[2]).0, Some(2));
        }
    }

    #[test]
    fn a_hint_past_a_shorter_catalog_is_not_read() {
        let slots = TableSlots::new();
        let long = [PAGE, 2 * PAGE, 3 * PAGE, 4 * PAGE];
        assert_eq!(look(&slots, &long, 4 * PAGE).0, Some(3));
        assert_eq!(look(&slots, &long[..3], 4 * PAGE), (None, 3));
        assert_eq!(look(&slots, &[4 * PAGE], 4 * PAGE), (Some(0), 1));
    }
}

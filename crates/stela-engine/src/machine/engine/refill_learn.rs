//! Which pages a refill keeps on trust (`--refill-learn on`).
//!
//! A refill gives the ITLB the pages the last context of a key took, and
//! native code then reaches them without the engine, which cannot tell a
//! page guest code runs all the time from one it left. By default a page no
//! engine fetch reached is refilled once more at most
//! (`RefillLimits::unhit`), so a page guest code runs in every context is
//! walked by a refill in one and missed in the next, by turns, and each
//! such miss is an exit.
//!
//! With learning on, the page's own misses set how often it is refilled
//! unreached: one missed in the very context that first went without it,
//! the next made of its context's key ([`contexts::Key`]),
//! was in use, and its limit about doubles, up to [`MOST`]; one missed
//! later, or not again, was not, and its limit halves. A page used in most
//! contexts so misses once in [`MOST`] of them, and one used now and then
//! stays at the default.
//!
//! The limits choose only which pages a refill walks. Each is still walked
//! in the tables as they are then and taken as its fetch would take it, so
//! no limit, however wrong, changes what guest code finds.

use super::contexts::{self, LOWER_CONTEXTS, UPPER_CONTEXTS};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// The most refills in a row a page no fetch reached takes.
pub(super) const MOST: u8 = 15;

/// The pages remembered, one a place by a hash of the page and its
/// context's key: a kernel's and a few processes' working sets.
const PLACES: usize = 1 << 12;

/// The context keys remembered; past them all are forgotten, and with them
/// what their pages learnt.
const KEYS: usize = 1 << 12;

/// A page of one context key.
#[derive(Debug, Clone, Copy, Default)]
struct Page {
    page: u64,
    /// Its key's number ([`Key::id`]); 0 for none.
    id: u32,
    limit: u8,
    /// The context whose refills it took to its limit, so that the next of
    /// its key went without it; 0 once it was missed.
    left: u64,
}

/// A context key, all of it ([`contexts::Key`]): the contexts one TLBI
/// makes under one table, of the kernel's level and the guarded one or of
/// two SPRR permission values, share a lookup salt but no page.
#[derive(Debug, Clone, Copy)]
struct Key {
    /// Never used again for another key.
    id: u32,
    /// The last context made of it.
    last: u64,
}

/// A context, by its half and slot.
#[derive(Debug, Clone, Copy, Default)]
struct Context {
    number: u64,
    /// Its key's number ([`Key::id`]).
    id: u32,
    /// The context made of its key before it; 0 for none known.
    before: u64,
}

/// The learnt limits of a PE: off, and empty, unless set.
#[derive(Debug, Default)]
pub(super) struct Learned {
    pages: Vec<Page>,
    keys: BTreeMap<(usize, contexts::Key), Key>,
    ids: u32,
    contexts: Vec<Context>,
}

impl Learned {
    pub(super) fn new(on: bool) -> Self {
        if !on {
            return Self::default();
        }
        Self {
            pages: alloc::vec![Page::default(); PLACES],
            contexts: alloc::vec![Context::default(); LOWER_CONTEXTS + UPPER_CONTEXTS],
            ..Self::default()
        }
    }

    fn on(&self) -> bool {
        !self.pages.is_empty()
    }

    fn place(page: u64, id: u32) -> usize {
        let hash = (page ^ u64::from(id)).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32;
        hash as usize % PLACES
    }

    /// The context numbered `number`, of either half, if it was made since
    /// learning was set on.
    fn context(&self, number: u64) -> Option<Context> {
        let slot = contexts::number_slot(number);
        [slot, LOWER_CONTEXTS + slot]
            .into_iter()
            .filter_map(|at| self.contexts.get(at))
            .find(|context| context.id != 0 && context.number == number)
            .copied()
    }

    /// The context `number` of `half` was made for `key`.
    pub(super) fn context_made(&mut self, half: usize, key: contexts::Key, number: u64) {
        if !self.on() {
            return;
        }
        if self.keys.len() >= KEYS && !self.keys.contains_key(&(half, key)) {
            self.keys.clear();
        }
        let ids = &mut self.ids;
        let known = self.keys.entry((half, key)).or_insert_with(|| {
            *ids += 1;
            Key { id: *ids, last: 0 }
        });
        let before = core::mem::replace(&mut known.last, number);
        self.contexts[half * LOWER_CONTEXTS + contexts::number_slot(number)] = Context {
            number,
            id: known.id,
            before,
        };
    }

    /// The keys seen name nothing any more: the frames they number went
    /// ([`Machine::context_frame`](super::Machine::context_frame)).
    pub(super) fn forget_keys(&mut self) {
        self.keys.clear();
    }

    /// The refills in a row the page `page` of `context` takes unreached,
    /// `least` where nothing is known of it.
    pub(super) fn limit(&self, page: u64, context: u64, least: u8) -> u8 {
        let Some(Context { id, .. }) = self.context(context) else {
            return least;
        };
        match self.pages[Self::place(page, id)] {
            known if (known.page, known.id) == (page, id) => known.limit.max(least),
            _ => least,
        }
    }

    /// The next context of `context`'s key goes without `page`, which took
    /// its limit of refills unreached.
    pub(super) fn left_out(&mut self, page: u64, context: u64) {
        let Some(Context { id, .. }) = self.context(context) else {
            return;
        };
        let known = &mut self.pages[Self::place(page, id)];
        if (known.page, known.id) != (page, id) {
            *known = Page {
                page,
                id,
                limit: 1,
                left: 0,
            };
        }
        known.left = context;
    }

    /// A fetch in `context` missed `page`.
    pub(super) fn missed(&mut self, page: u64, context: u64) {
        let Some(Context { id, before, .. }) = self.context(context) else {
            return;
        };
        let known = &mut self.pages[Self::place(page, id)];
        if (known.page, known.id) != (page, id) || known.left == 0 {
            return;
        }
        known.limit = match known.left == before {
            true => (known.limit * 2 + 1).min(MOST),
            false => (known.limit / 2).max(1),
        };
        known.left = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: u64 = 0xffff_fe00_1234_5000;

    fn key(el: u8, permissions: u64) -> contexts::Key {
        contexts::Key {
            ttbr0: 0,
            permissions,
            frame: 0,
            el,
            variant: super::super::tests::machine(&[]).current_variant(false, false),
        }
    }

    /// Make the `made`-th context, of `key` in the upper half, in `slot`;
    /// all share a salt.
    fn make(learned: &mut Learned, key: contexts::Key, made: u64, slot: usize) -> u64 {
        let number = contexts::context_number(made, slot, 7);
        learned.context_made(1, key, number);
        number
    }

    #[test]
    fn a_page_missed_at_once_is_kept_longer_and_one_missed_later_less() {
        let mut learned = Learned::new(true);
        let key = key(2, 0);
        let mut made = 1;
        let mut context = make(&mut learned, key, made, 0);
        assert_eq!(learned.limit(PAGE, context, 1), 1);
        for (contexts, limits) in [(1, [3, 7, 15, 15]), (2, [7, 3, 1, 1])] {
            for limit in limits {
                learned.left_out(PAGE, context);
                for _ in 0..contexts {
                    made += 1;
                    context = make(&mut learned, key, made, 0);
                }
                learned.missed(PAGE, context);
                assert_eq!(learned.limit(PAGE, context, 1), limit);
            }
        }
    }

    #[test]
    fn contexts_of_another_level_or_permission_do_not_make_a_miss_a_late_one() {
        let mut learned = Learned::new(true);
        let keys = [key(0x12, 0), key(2, 0x10), key(2, 0)];
        let all = |learned: &mut Learned, turn: u64| {
            let mut own = 0;
            for (slot, &key) in keys.iter().enumerate() {
                own = make(learned, key, turn * 3 + slot as u64 + 1, slot);
            }
            own
        };
        let mut context = all(&mut learned, 0);
        for (turn, limit) in [(1, 3), (2, 7), (3, 15)] {
            learned.left_out(PAGE, context);
            context = all(&mut learned, turn);
            learned.missed(PAGE, context);
            assert_eq!(learned.limit(PAGE, context, 1), limit);
        }
        let guarded = contexts::context_number(10, 0, 7);
        assert_eq!(learned.limit(PAGE, guarded, 1), 1, "its own page");
    }

    #[test]
    fn a_miss_no_refill_led_to_teaches_nothing() {
        let mut learned = Learned::new(true);
        let first = make(&mut learned, key(2, 0), 1, 0);
        learned.missed(PAGE, first);
        learned.left_out(PAGE, first);
        let second = make(&mut learned, key(2, 0), 2, 0);
        learned.missed(PAGE, second);
        // Dropped by a TLBI by VA and missed again in the same context.
        learned.missed(PAGE, second);
        assert_eq!(learned.limit(PAGE, second, 1), 3);
        assert_eq!(learned.limit(PAGE + 0x1000, second, 1), 1);
        // A key's number names another frame once the frames went.
        learned.forget_keys();
        let anew = make(&mut learned, key(2, 0), 3, 0);
        assert_eq!(learned.limit(PAGE, anew, 1), 1);
    }

    #[test]
    fn nothing_is_learnt_unless_asked_for() {
        let mut learned = Learned::new(false);
        let first = make(&mut learned, key(2, 0), 1, 0);
        learned.left_out(PAGE, first);
        let second = make(&mut learned, key(2, 0), 2, 0);
        learned.missed(PAGE, second);
        assert_eq!(learned.limit(PAGE, second, 1), 1);
    }
}

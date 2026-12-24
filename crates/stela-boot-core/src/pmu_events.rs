//! The AMD core events `--profile`'s `PES PMU` line counts (`stela-boot`'s
//! `engine::host::pmu`), by processor generation.
//!
//! Family 19h holds both Zen 3 and Zen 4, whose dispatch events differ:
//! Zen 4's slot events (PMCx1A0) and PMCx0AA are accepted on Zen 3 and stay
//! 0 there, which the line would show as a processor that never waits for
//! its front end nor its back end. Zen 3 counts the cycles its op queue is
//! empty and the cycles dispatch waits for a back-end token instead.

use alloc::vec::Vec;

/// A core event: its PMCx number and unit mask, and its name in the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub name: &'static str,
    pub code: u16,
    pub umask: u8,
}

pub const fn event(name: &'static str, code: u16, umask: u8) -> Event {
    Event { name, code, umask }
}

/// Sets of events that take turns at most: `stela-boot` keeps this many per
/// core, and shows none of a list's events past them.
pub const MAX_SETS: usize = 5;

/// The events every generation from Zen 3 on counts, checked on a Ryzen 5
/// 5600G against loads that miss in one structure each.
const COMMON: [Event; 8] = [
    event("brmisp", 0x0c3, 0),
    event("icmiss", 0x18e, 0x18),
    event("itlbh", 0x084, 0),
    event("itlbw", 0x085, 0x0f),
    event("dtlbh", 0x045, 0x0f),
    event("dtlbw", 0x045, 0xf0),
    event("l2miss", 0x064, 0x09),
    event("dram", 0x044, 0x48),
];

/// Zen 4 and 5: the top-down split, 6 or 8 slots per cycle.
const ZEN4: [Event; 4] = [
    event("feslot", 0x1a0, 0x01),
    event("beslot", 0x1a0, 0x1e),
    event("disp", 0x0aa, 0x07),
    event("retops", 0x0c1, 0),
];

/// Zen 3: cycles with nothing to dispatch (`fecyc`), then the cycles dispatch
/// waits for room in the back end, by what is full: a resource of PMCx0AE's
/// group (`becyc1`: the integer registers or the load queue, among others),
/// an integer scheduler (`becyc2`) or the retire queue (`robcyc`). They may
/// overlap, and none names the cause: behind a load that misses to DRAM, the
/// ops that follow decide which fills. More loads or independent results fill
/// `becyc1`'s, ops that need the loaded value `becyc2`'s, ops that need
/// neither the retire queue, while a long chain of ALU ops fills `becyc2`'s
/// with no miss at all. A wait is one for data only where `dram`, `ccx` or
/// `dtlbw` is high too, and little is high: a Ryzen 5 5600G that does nothing
/// but wait for one DRAM miss after another counts 2 `dram` per 1000 cycles.
///
/// Then ops retired, and what splits a slow guest's data side from its code
/// side: L2 misses of code alone (`l2code`, the rest of `l2miss` being data),
/// data fills from the L3 or another core's cache (`ccx`), and the page walks
/// that ended in a coalesced 16 KiB entry (`walk16`, the rest of `dtlbw`
/// being mostly lone 4 KiB pages).
///
/// Last, what `brmisp` is made of, each kind asking for its own remedy:
/// conditional branches (`dirmis`), indirect jumps and calls (`indmis`) and
/// returns (`retmis`), all retired, and beside them the front end's restarts
/// from the decoder (`deredir`), a branch the predictor did not know was
/// there, which is no retired mispredict. The kinds run a beat apart from
/// `brmisp`, so compare them per instruction, not as counts. Their numbers
/// are Zen 3's in Linux (`tools/perf/pmu-events/arch/x86/amdzen3`:
/// `ex_ret_msprd_brnch_instr_dir_msmtch`, `ex_ret_brn_ind_misp`,
/// `ex_ret_near_ret_mispred`, `bp_de_redirect`).
const ZEN3: [Event; 12] = [
    event("fecyc", 0x0a9, 0),
    event("becyc1", 0x0ae, 0xff),
    event("becyc2", 0x0af, 0x0f),
    event("robcyc", 0x0af, 0x20),
    event("retops", 0x0c1, 0),
    event("l2code", 0x064, 0x01),
    event("ccx", 0x044, 0x02),
    event("walk16", 0x045, 0x20),
    event("dirmis", 0x1c7, 0),
    event("indmis", 0x0ca, 0),
    event("retmis", 0x0c9, 0),
    event("deredir", 0x091, 0),
];

/// Whether the display family and model are Zen 3's, as Linux tells the
/// family 19h generations apart (`arch/x86/kernel/cpu/amd.c`,
/// `bsp_init_amd`: models 00h-0Fh and 20h-5Fh).
pub const fn zen3(family: u32, model: u32) -> bool {
    family == 0x19 && matches!(model, 0x00..=0x0f | 0x20..=0x5f)
}

/// The events that take turns on the counters cycles and instructions leave,
/// for an AMD processor: its generation's from Zen 3 on, mispredicted
/// branches alone (PMCx0C3, the same everywhere) before it.
pub fn rotating(family: u32, model: u32) -> Vec<Event> {
    let own: &[Event] = match family {
        0x19 if zen3(family, model) => &ZEN3,
        0x19 | 0x1a => &ZEN4,
        _ => return COMMON[..1].to_vec(),
    };
    COMMON.iter().chain(own).copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(family: u32, model: u32) -> Vec<&'static str> {
        rotating(family, model)
            .iter()
            .map(|event| event.name)
            .collect()
    }

    #[test]
    fn a_zen_3_processor_is_told_from_a_zen_4_one_of_the_same_family() {
        // Milan, Vermeer, Rembrandt (Zen 3+) and Cezanne.
        for model in [0x01, 0x21, 0x44, 0x50] {
            assert!(zen3(0x19, model), "{model:#x}");
        }
        // Genoa, Raphael, Phoenix and Bergamo; Zen 2 and Zen 5.
        for (family, model) in [
            (0x19, 0x11),
            (0x19, 0x61),
            (0x19, 0x74),
            (0x19, 0xa0),
            (0x17, 0x21),
            (0x1a, 0x44),
        ] {
            assert!(!zen3(family, model), "{family:#x} {model:#x}");
        }
    }

    #[test]
    fn a_zen_3_processor_counts_no_event_that_stays_zero_on_it() {
        let events = rotating(0x19, 0x50);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event.code, 0x1a0 | 0x0aa))
        );
        // Five sets of the four counters that cycles and instructions leave.
        assert_eq!(events.len(), 20);
    }

    /// A list longer than the sets loses its last events from the line
    /// without a word.
    #[test]
    fn every_processors_events_fit_the_sets_the_line_shows() {
        // Six counters since Zen, two of them for cycles and instructions.
        const PER_SET: usize = 6 - 2;
        for family in 0x17..=0x1a {
            for model in 0..=0xff {
                let sets = rotating(family, model).len().div_ceil(PER_SET);
                assert!(sets <= MAX_SETS, "{family:#x} {model:#x}: {sets} sets");
            }
        }
    }

    /// The three kinds share one set, so a beat shows them side by side.
    #[test]
    fn a_zen_3_processor_counts_mispredicts_by_kind_in_one_beat() {
        let names = names(0x19, 0x50);
        assert_eq!(names[16..], ["dirmis", "indmis", "retmis", "deredir"]);
    }

    /// PMCx0AF counts both, so one event of all its bits read a DRAM miss
    /// that fills the retire queue as a full scheduler.
    #[test]
    fn a_zen_3_processor_counts_a_full_retire_queue_apart_from_a_full_scheduler() {
        let events = rotating(0x19, 0x50);
        let umask = |name| {
            let event = events.iter().find(|event| event.name == name).unwrap();
            assert_eq!(event.code, 0x0af);
            event.umask
        };
        assert_eq!(umask("becyc2") & umask("robcyc"), 0);
    }

    #[test]
    fn a_zen_4_or_5_processor_keeps_its_slot_events() {
        for (family, model) in [(0x19, 0x61), (0x1a, 0x44)] {
            let names = names(family, model);
            assert_eq!(names.len(), 12);
            assert_eq!(names[8..], ["feslot", "beslot", "disp", "retops"]);
        }
        assert_eq!(names(0x17, 0x71), ["brmisp"]);
    }
}

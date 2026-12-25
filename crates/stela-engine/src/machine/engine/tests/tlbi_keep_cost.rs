//! Host timing of a TLBI of everything with the contexts kept
//! (`--tlbi-keep on`, `tlbi_keep.rs`) against forgetting them, on a PE
//! shaped like boot 27's: about 1300 lower-half contexts (a few dozen busy
//! address spaces with large working sets, the rest small), the upper
//! context holding the shared region's global pages, which each address
//! space walks through its own tables, and a full ITLB. Each round is a
//! TLBI of everything followed by every busy address space fetching its
//! working set, as XNU runs them between flushes; a few of its descriptors
//! change each round. Prints, per TLBI, the wall time of the TLBI and of
//! the fetches after it, the ITLB misses (pages walked at a fetch), and
//! for the keep its verification's share. Manual:
//! `cargo test -p stela-engine --features test-support,std --release --lib
//! tlbi_keep_cost -- --ignored --nocapture` (`KEEP_ROUNDS`, default 200;
//! `KEEP_BUSY`, default 27; `KEEP_IDLE`, default 1270; `KEEP_CHANGES`,
//! the descriptors moved each round, default 4).

use super::reinstall_cost::number;
use super::*;
use std::time::Instant;

type M = Machine<FakeHost, NoDevices>;

const RET: u32 = 0xd65f_03c0;
const NG: u64 = 1 << 11;
const MSR_TTBR0_EL1_X0: u32 = 0xd518_2000;
/// RAM of the frames code runs from: private ones, then the shared
/// region's.
const FRAMES_AT: u64 = 0x100_0000;
const PRIVATE_FRAMES: u64 = 1024;
const SHARED_FRAMES: u64 = 256;
/// RAM of each address space's tables: a level 1, 2 and 3 table.
const TABLES_AT: u64 = 0x200_0000;
const TABLES_BYTES: u64 = 0x3000;
/// The first shared page's index in an address space's level 3 table.
const SHARED_PAGE: u64 = 256;
/// Pages a busy address space maps privately, of which it runs `BUSY_RUNS`
/// each round; pages an idle one maps (and ran once).
const BUSY_PAGES: u64 = 200;
const BUSY_RUNS: u64 = 60;
const IDLE_PAGES: u64 = 6;
/// Shared pages each address space maps, of which a busy one runs
/// `SHARED_RUNS` each round.
const SHARED_PAGES: u64 = 128;
const SHARED_RUNS: u64 = 24;

fn tables(space: u64) -> [u64; 3] {
    let at = TABLES_AT + space * TABLES_BYTES;
    [at, at + 0x1000, at + 0x2000]
}

fn pc(page: u64) -> u64 {
    BASE + page * 0x1000
}

fn private_frame(space: u64, page: u64) -> u64 {
    BASE + FRAMES_AT + ((space * 37 + page) % PRIVATE_FRAMES) * 0x1000
}

fn shared_frame(page: u64) -> u64 {
    BASE + FRAMES_AT + (PRIVATE_FRAMES + page % SHARED_FRAMES) * 0x1000
}

/// Address space `space`: `pages` private pages and the shared region.
fn build(machine: &mut M, space: u64, pages: u64) {
    let [l1, l2, l3] = tables(space);
    write_entry(machine, l1 + (BASE >> 30) * 8, (BASE + l2) | 0b11);
    write_entry(machine, l2, (BASE + l3) | 0b11);
    for page in 0..pages {
        let descriptor = page_descriptor(private_frame(space, page), false) | NG;
        write_entry(machine, l3 + page * 8, descriptor);
    }
    for page in 0..SHARED_PAGES {
        let descriptor = page_descriptor(shared_frame(page), false);
        write_entry(machine, l3 + (SHARED_PAGE + page) * 8, descriptor);
    }
}

fn select(machine: &mut M, space: u64) {
    let [l1, _, _] = tables(space);
    let asid = space % 255 + 1;
    machine.cpu.state.x[0] = (BASE + l1) | asid << 48;
    machine.system_instruction(MSR_TTBR0_EL1_X0).unwrap();
}

fn run(machine: &mut M, page: u64) {
    match machine.fetch_block(pc(page), false) {
        Ok(Fetched::Block(_)) => {}
        _ => panic!("{page}: not a block"),
    }
}

fn all(machine: &mut M) {
    use mmu::tlbi::{Everywhere, Reach};
    machine.tlb_maintained(Reach::All, Everywhere::All, None);
}

/// One mode's totals over the measured rounds.
#[derive(Debug, Default)]
struct Totals {
    tlbi_ns: u128,
    fetch_ns: u128,
    misses: u64,
    reads: usize,
    refill_ticks: u64,
    keep: TlbiKeepCounts,
}

fn measure(keep: bool, busy: u64, idle: u64, rounds: u64, changes: u64) -> Totals {
    let bytes = (TABLES_AT + (busy + idle) * TABLES_BYTES) as usize;
    let mut machine = machine(&[]);
    machine.host.ram.resize(bytes, 0);
    for frame in 0..PRIVATE_FRAMES + SHARED_FRAMES {
        let at = (FRAMES_AT + frame * 0x1000) as usize;
        machine.host.ram[at..at + 4].copy_from_slice(&RET.to_le_bytes());
    }
    machine.host.real_counter = true;
    machine.set_tlbi_keep(keep, false);
    normal_memory(&mut machine, false);
    for space in 0..busy + idle {
        let pages = if space < busy { BUSY_PAGES } else { IDLE_PAGES };
        build(&mut machine, space, pages);
    }
    // Every space runs its pages once: the ITLB fills, the idle spaces'
    // contexts stay behind.
    for space in (0..busy + idle).rev() {
        select(&mut machine, space);
        let pages = if space < busy { BUSY_PAGES } else { IDLE_PAGES };
        for page in 0..pages {
            run(&mut machine, page);
        }
        for page in 0..SHARED_PAGES.min(if space < busy { SHARED_PAGES } else { 4 }) {
            run(&mut machine, SHARED_PAGE + page);
        }
    }
    let mut draws = 0x9e37_79b9_7f4a_7c15u64;
    let mut draw = |below: u64| {
        draws ^= draws << 13;
        draws ^= draws >> 7;
        draws ^= draws << 17;
        draws % below
    };
    let mut totals = Totals::default();
    let before = (
        machine.statistics.itlb[0],
        machine.host.descriptor_reads,
        machine.statistics.refill_ticks,
        machine.statistics.tlbi_keep,
    );
    for round in 0..rounds {
        // A few descriptors of the busy spaces move to another frame.
        for _ in 0..changes {
            let space = draw(busy);
            let page = draw(BUSY_PAGES);
            let [_, _, l3] = tables(space);
            let frame = private_frame(space, page + 1 + draw(8));
            write_entry(
                &mut machine,
                l3 + page * 8,
                page_descriptor(frame, false) | NG,
            );
        }
        let started = Instant::now();
        all(&mut machine);
        let flushed = Instant::now();
        for space in 0..busy {
            select(&mut machine, (space + round) % busy);
            let first = draw(BUSY_PAGES - BUSY_RUNS);
            for page in first..first + BUSY_RUNS {
                run(&mut machine, page);
            }
            let first = draw(SHARED_PAGES - SHARED_RUNS);
            for page in first..first + SHARED_RUNS {
                run(&mut machine, SHARED_PAGE + page);
            }
        }
        let done = Instant::now();
        totals.tlbi_ns += (flushed - started).as_nanos();
        totals.fetch_ns += (done - flushed).as_nanos();
    }
    totals.misses = machine.statistics.itlb[0] - before.0;
    totals.reads = machine.host.descriptor_reads - before.1;
    totals.refill_ticks = machine.statistics.refill_ticks - before.2;
    let mut keep = machine.statistics.tlbi_keep;
    let earlier = before.3;
    keep.tlbis -= earlier.tlbis;
    keep.contexts -= earlier.contexts;
    keep.verified -= earlier.verified;
    keep.forgotten -= earlier.forgotten;
    keep.kept -= earlier.kept;
    keep.dropped -= earlier.dropped;
    keep.ticks -= earlier.ticks;
    totals.keep = keep;
    totals
}

/// The TSC's ticks per nanosecond, from a short wall-clock sample.
fn tsc_per_ns() -> f64 {
    let (wall, tsc) = (Instant::now(), super::super::board::timestamp());
    while wall.elapsed().as_millis() < 50 {}
    let ticks = super::super::board::timestamp() - tsc;
    ticks as f64 / wall.elapsed().as_nanos() as f64
}

#[test]
#[ignore = "manual: opt-in"]
fn tlbi_keep_cost() {
    let rounds = number("KEEP_ROUNDS", 200) as u64;
    let busy = number("KEEP_BUSY", 27) as u64;
    let idle = number("KEEP_IDLE", 1270) as u64;
    let changes = number("KEEP_CHANGES", 4) as u64;
    let per_ns = tsc_per_ns();
    for keep in [false, true] {
        let totals = measure(keep, busy, idle, rounds, changes);
        let each = |ns: u128| ns as f64 / rounds as f64 / 1000.0;
        let counts = &totals.keep;
        println!(
            "bench keep={keep} rounds={rounds} busy={busy} idle={idle} changes={changes}: per TLBI \
             tlbi_us={:.1} fetch_us={:.1} total_us={:.1} misses={:.1} reads={:.1} \
             refill_us={:.1} verify_us={:.1} contexts={:.1} verified={:.1} kept={:.1} \
             dropped={:.1}",
            each(totals.tlbi_ns),
            each(totals.fetch_ns),
            each(totals.tlbi_ns + totals.fetch_ns),
            totals.misses as f64 / rounds as f64,
            totals.reads as f64 / rounds as f64,
            totals.refill_ticks as f64 / per_ns / rounds as f64 / 1000.0,
            counts.ticks as f64 / per_ns / rounds as f64 / 1000.0,
            counts.contexts as f64 / rounds as f64,
            counts.verified as f64 / rounds as f64,
            counts.kept as f64 / rounds as f64,
            counts.dropped as f64 / rounds as f64,
        );
    }
}

/// Host timing of the engine's fetch of blocks the table holds, on the same
/// PE shape as [`tlbi_keep_cost`], in boot 35's steady state: the busy
/// address spaces take turns, each fetching a run of its working set and
/// of the shared region, with a TLBI of everything every `PATH_EVERY`
/// rounds (boot 35's Finder window: about one per 800 fetches a PE). Prints
/// nanoseconds per fetch and the fetch paths taken. Manual:
/// `cargo test -p stela-engine --features test-support,std --release --lib
/// fetch_path_cost -- --ignored --nocapture` (`PATH_ROUNDS`, default 4000;
/// `PATH_EVERY`, default 10, 0 for none; `PATH_KEEP`, 1 for `--tlbi-keep`;
/// `PATH_VARIANTS`, the variants numbered before the fetches', default 16).
#[test]
#[ignore = "manual: opt-in"]
fn fetch_path_cost() {
    let rounds = number("PATH_ROUNDS", 4000) as u64;
    let every = number("PATH_EVERY", 10) as u64;
    let keep = number("PATH_KEEP", 0) != 0;
    let (busy, idle) = (27, 1270);
    let bytes = (TABLES_AT + (busy + idle) * TABLES_BYTES) as usize;
    let mut machine = machine(&[]);
    machine.host.ram.resize(bytes, 0);
    for frame in 0..PRIVATE_FRAMES + SHARED_FRAMES {
        let at = (FRAMES_AT + frame * 0x1000) as usize;
        machine.host.ram[at..at + 4].copy_from_slice(&RET.to_le_bytes());
    }
    machine.set_tlbi_keep(keep, false);
    normal_memory(&mut machine, false);
    // A boot numbers its variants as it meets them, the busy processes'
    // after the kernel's: these come before the fetches' own.
    let variants = number("PATH_VARIANTS", 16) as u16;
    let base = machine.current_variant(false, false);
    for n in 0..variants {
        let system = stela_compiler::x86_64::NativeSystem {
            zero_block: Some(0x7000 + n),
            ..base.system
        };
        machine.variant_id(Variant { system, ..base });
    }
    for space in 0..busy + idle {
        let pages = if space < busy { BUSY_PAGES } else { IDLE_PAGES };
        build(&mut machine, space, pages);
    }
    for space in (0..busy + idle).rev() {
        select(&mut machine, space);
        let pages = if space < busy { BUSY_PAGES } else { IDLE_PAGES };
        for page in 0..pages {
            run(&mut machine, page);
        }
        for page in 0..SHARED_PAGES.min(if space < busy { SHARED_PAGES } else { 4 }) {
            run(&mut machine, SHARED_PAGE + page);
        }
    }
    let mut draws = 0x9e37_79b9_7f4a_7c15u64;
    let mut draw = |below: u64| {
        draws ^= draws << 13;
        draws ^= draws >> 7;
        draws ^= draws << 17;
        draws % below
    };
    let paths = machine.statistics.fetch_paths;
    let fetches: u64 = machine.statistics.fetches.iter().sum();
    let mut ns = 0u128;
    for round in 0..rounds {
        if every != 0 && round % every == 0 {
            all(&mut machine);
        }
        let space = draw(busy);
        let first = draw(BUSY_PAGES - BUSY_RUNS);
        let shared = draw(SHARED_PAGES - SHARED_RUNS);
        let started = Instant::now();
        select(&mut machine, space);
        for page in first..first + BUSY_RUNS {
            run(&mut machine, page);
        }
        for page in shared..shared + SHARED_RUNS {
            run(&mut machine, SHARED_PAGE + page);
        }
        ns += started.elapsed().as_nanos();
    }
    let fetched = machine.statistics.fetches.iter().sum::<u64>() - fetches;
    let taken: Vec<u64> = (0..paths.len())
        .map(|path| machine.statistics.fetch_paths[path] - paths[path])
        .collect();
    println!(
        "bench path keep={keep} rounds={rounds} every={every}: ns_per_fetch={:.1} fetches={fetched} \
         fast/fast_btype/itlb_miss/table_miss/btype_refused/single={taken:?}",
        ns as f64 / fetched.max(1) as f64,
    );
}

/// A monitor counting cycles and instructions at EL0 and in the kernel of
/// the host and the guarded levels, and of the EL1&0 regime where `alike`.
fn exit_monitor(alike: bool) -> crate::machine::pmu::Pmu {
    use crate::machine::pmu::{self, Context, Filter, Pmu};
    let at = Context {
        el: 2,
        filter: Filter::Host,
        waiting: false,
    };
    let mut monitor = Pmu::new(36_000_000, 24_000_000);
    monitor.write(pmu::PMCR1, 0x30300, 0, 0, at).unwrap();
    if alike {
        monitor.write(pmu::PMCR1_EL12, 0x30300, 0, 0, at).unwrap();
    }
    monitor.write(pmu::PMCR0, 0b11, 0, 0, at).unwrap();
    monitor.set_guarded_filter(0x30300, 0, 0, at);
    assert_eq!(monitor.alike(), alike);
    monitor
}

/// A record of each kind that holds, leading to the PE's own state.
fn record_transitions(machine: &mut M) {
    let state = machine.mirror_state();
    let table = &mut machine.mirrors.transitions;
    for slot in 0..3 {
        table.records[state][slot] = transition::Record {
            generation: table.generation,
            contexts_generation: table.contexts_generation,
            to: state as u64,
            ..transition::Record::default()
        };
    }
}

/// Host timing of an exit whose target's page the ITLB lacks, against one
/// it holds, on the same PE shape: a RET that ends each run at the next
/// page of an address space's working set, each run taking `EXIT_KIB` of
/// other data through the caches as guest code does ([`Away`]), with a TLBI
/// of everything before each address space's turn or none, and nothing
/// walked ahead, so that every page's first fetch misses. The time is
/// what `PES EXIT TIME` counts: from a run's return to the next entry.
/// Manual: `cargo test -p stela-engine --release --lib missed_exit_cost --
/// --ignored --nocapture` (`EXIT_ROUNDS`, default 400; `EXIT_MONITOR`, the
/// performance monitor: 0, the default, none; 1 counting in every state;
/// 2 not in the EL1&0 regime, which no record leads to, so that each entry
/// asks which states the run reaches).
#[test]
#[ignore = "manual: opt-in"]
fn missed_exit_cost() {
    use stela_compiler::block::ExitKind;
    let rounds = number("EXIT_ROUNDS", 400) as u64;
    let monitor = number("EXIT_MONITOR", 0);
    let busy = 27;
    let per_ns = tsc_per_ns();
    for kib in [0, 64, 256] {
        for missed in [false, true] {
            let bytes = (TABLES_AT + busy * TABLES_BYTES) as usize;
            let mut machine = machine(&[]);
            machine.host.ram.resize(bytes, 0);
            for frame in 0..PRIVATE_FRAMES + SHARED_FRAMES {
                let at = (FRAMES_AT + frame * 0x1000) as usize;
                machine.host.ram[at..at + 4].copy_from_slice(&RET.to_le_bytes());
            }
            machine.host.real_counter = true;
            machine.set_refill_limits(0, 0);
            normal_memory(&mut machine, false);
            for space in 0..busy {
                build(&mut machine, space, BUSY_PAGES);
            }
            for space in 0..busy {
                select(&mut machine, space);
                for page in (0..BUSY_PAGES).chain(SHARED_PAGE..SHARED_PAGE + SHARED_PAGES) {
                    run(&mut machine, page);
                }
            }
            // A working set's pages in no order a prefetcher follows.
            let pages: Vec<u64> = (0..BUSY_PAGES)
                .chain(SHARED_PAGE..SHARED_PAGE + SHARED_PAGES)
                .collect();
            let count = pages.len() as u64;
            let order: Vec<u64> = (0..count)
                .map(|n| pages[(n * 101 % count) as usize])
                .collect();
            machine.host.cycle = (0..order.len())
                .map(|n| NativeExit::Exit {
                    next_pc: pc(order[(n + 1) % order.len()]),
                    kind: ExitKind::Return as u64,
                })
                .collect();
            machine.host.away = Some(Away::new(64 << 20, kib << 10));
            // The fake host's code links nothing: each exit's dispatcher
            // would be made again at every run.
            for slot in 0.. {
                match machine.code.blocks.get(slot) {
                    Some(_) => machine.code.blocks.record(slot).close_dynamic(),
                    None => break,
                }
            }
            if monitor != 0 {
                machine.cpu.pmu = Some(exit_monitor(monitor == 1));
            }
            let misses = machine.statistics.itlb[0];
            for round in 0..rounds {
                machine.host.away.as_mut().unwrap().pause();
                select(&mut machine, round % busy);
                if missed {
                    all(&mut machine);
                }
                if monitor != 0 {
                    record_transitions(&mut machine);
                }
                machine.cpu.pc = pc(order[0]);
                let blocks = machine.statistics.blocks;
                assert_eq!(machine.run(blocks + count), Stop::Budget);
            }
            let misses = machine.statistics.itlb[0] - misses;
            let away = machine.host.away.as_ref().unwrap();
            println!(
                "bench exit monitor={monitor} kib={kib} missed={missed}: ns_per_exit={:.1} exits={} misses={misses}",
                away.ticks as f64 / per_ns / away.exits as f64,
                away.exits,
            );
        }
    }
}

/// Host timing of a TLBI of everything and the fetches after it with
/// `--refill-learn` off and on, where native code reaches the pages the
/// ITLB holds without the engine, as in a boot: between two TLBIs an
/// address space uses each page of its working set with a probability
/// (`often`, percent; `mixed`, half the pages 95 and half 5), and only a
/// page the ITLB lacks is fetched. Every use takes 64 KiB of other data
/// through the caches ([`Away`]), outside the time. Prints, per TLBI, the
/// time, the pages missed and those refilled. Manual: `cargo test -p
/// stela-engine --release --lib refill_learn_cost -- --ignored
/// --nocapture` (`LEARN_ROUNDS`, default 300).
#[test]
#[ignore = "manual: opt-in"]
fn refill_learn_cost() {
    let rounds = number("LEARN_ROUNDS", 300) as u64;
    let warm = 60;
    let per_ns = tsc_per_ns();
    for (name, often) in [
        ("5", [5, 5]),
        ("20", [20, 20]),
        ("35", [35, 35]),
        ("50", [50, 50]),
        ("80", [80, 80]),
        ("95", [95, 95]),
        ("mixed", [95, 5]),
    ] {
        for learn in [false, true] {
            let mut machine = machine(&[]);
            let bytes = (TABLES_AT + TABLES_BYTES) as usize;
            machine.host.ram.resize(bytes, 0);
            for frame in 0..PRIVATE_FRAMES + SHARED_FRAMES {
                let at = (FRAMES_AT + frame * 0x1000) as usize;
                machine.host.ram[at..at + 4].copy_from_slice(&RET.to_le_bytes());
            }
            machine.set_refill_learning(learn);
            normal_memory(&mut machine, false);
            build(&mut machine, 0, BUSY_PAGES);
            select(&mut machine, 0);
            for page in 0..BUSY_PAGES {
                run(&mut machine, page);
            }
            let mut draws = 0x9e37_79b9_7f4a_7c15u64;
            let mut draw = |below: u64| {
                draws ^= draws << 13;
                draws ^= draws >> 7;
                draws ^= draws << 17;
                draws % below
            };
            let mut away = Away::new(64 << 20, 64 << 10);
            let counts = |machine: &M| {
                let refilled = ItlbSource::Refilled as usize;
                [
                    machine.statistics.itlb[0],
                    machine.statistics.itlb_sources[refilled],
                ]
            };
            let mut before = counts(&machine);
            for round in 0..warm + rounds {
                if round == warm {
                    before = counts(&machine);
                    (away.ticks, away.exits) = (0, 0);
                }
                away.run();
                all(&mut machine);
                run(&mut machine, 0);
                away.run();
                away.pause();
                for n in 1..BUSY_PAGES {
                    let page = n * 101 % BUSY_PAGES;
                    if draw(100) >= often[(page % 2) as usize]
                        || machine.current_key(pc(page)).is_some()
                    {
                        continue;
                    }
                    away.run();
                    run(&mut machine, page);
                    away.run();
                    away.pause();
                }
            }
            let after = counts(&machine);
            let each = |n: usize| (after[n] - before[n]) as f64 / rounds as f64;
            println!(
                "bench learn={learn} often={name}: us_per_tlbi={:.1} missed={:.1} refilled={:.1}",
                away.ticks as f64 / per_ns / rounds as f64 / 1000.0,
                each(0),
                each(1),
            );
        }
    }
}

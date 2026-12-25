//! The end of a run on a board: every other PE parks for good, and the
//! stop's log says what the home PE's own discard and its wait for them
//! took. The manual test times the discard of a full index alone.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::super::PeState;
use super::super::board;
use super::super::parallel::END_WAIT;
use super::sharing::{Board, round};
use super::*;

/// The home PE's machine of `board`, whose PEs all run.
fn home(board: &Board) -> Machine<FakeHost, NoDevices> {
    for pe in 0..board.hub.pes() {
        board.hub.set_live(pe, true);
    }
    joined(board, 0)
}

/// PE `pe`'s machine of `board`, reading its mail from the hub, whose home
/// machine is PE 0's.
fn joined(board: &Board, pe: usize) -> Machine<FakeHost, NoDevices> {
    board.hub.set_home(0);
    let mut machine = board.machine(pe);
    machine.parallel = Some(Arc::clone(&board.hub));
    machine
}

/// Every other PE is out of guest code when the end of the run returns,
/// stays out of it, and is not named as late.
#[test]
fn a_boards_run_ends_with_every_pe_parked() {
    const PES: usize = 4;
    let mut memory = vec![0u8; 16 * 4096];
    let board = Board::new(PES, &mut memory);
    let mut first = home(&board);
    let base = first.cpu.pc;
    let rounds = [const { AtomicU64::new(0) }; PES];
    let let_go = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for pe in 1..PES {
            let (board, rounds, let_go) = (&board, &rounds, &let_go);
            scope.spawn(move || {
                let mut machine = joined(board, pe);
                while !let_go.load(Ordering::SeqCst) {
                    machine.read_mail().unwrap();
                    if !let_go.load(Ordering::SeqCst) {
                        round(&mut machine, base, false);
                        rounds[pe].fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
        while rounds[1..]
            .iter()
            .any(|count| count.load(Ordering::SeqCst) == 0)
        {
            std::thread::yield_now();
        }
        let end = first.discard_every_block();
        let count = || rounds.each_ref().map(|count| count.load(Ordering::SeqCst));
        let ended = count();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let later = count();
        // Let the threads end before anything here can fail.
        let_go.store(true, Ordering::SeqCst);
        board.hub.restart_others();
        assert_eq!(end.late, []);
        assert_eq!(later, ended);
    });
}

/// PEs that never park end the wait at its bound and are named with where
/// each is: one waiting in the engine for something else is not taken for
/// one that parked for good.
#[test]
fn a_pe_that_never_parks_ends_the_wait_at_its_bound_and_is_named() {
    let mut memory = vec![0u8; 16 * 4096];
    let board = Board::new(3, &mut memory);
    let mut first = home(&board);
    board.hub.set_parked(2, true);
    first.host.counter_step = END_WAIT / 8;
    let end = first.discard_every_block();
    assert_eq!(end.late, [(1, PeState::Running), (2, PeState::Parked)]);
    assert!((END_WAIT..2 * END_WAIT).contains(&end.wait), "{end:?}");
}

/// A machine alone waits for no PE, and what it reports as its discard is
/// not counted as a wait.
#[test]
fn a_machine_alone_ends_its_run_without_a_wait() {
    let mut machine = machine(&[0xd65f_03c0]); // ret
    machine.fetch_block(machine.cpu.pc, false).unwrap();
    machine.host.counter_step = 5;
    let end = machine.discard_every_block();
    assert!(end.discard >= 5, "{end:?}");
    assert_eq!((end.wait, end.late), (0, Vec::new()));
    assert_eq!(machine.code.blocks.capacity(), 0);
}

/// The time to take a long session\x27s blocks out of the shared index, as
/// the end of a run did on its home PE, and the heap bytes that frees. The
/// blocks lie at random among their pages, as compiles leave them.
/// `cargo test --release -p stela-engine --lib a_full_index_is_forgotten
/// -- --ignored --nocapture`
#[test]
#[ignore = "manual: opt-in, needs 1 GB"]
fn a_full_index_is_forgotten() {
    const BLOCKS: usize = 3_850_000;
    for (pages, run) in [(20_000u64, 4), (60_000, 4), (60_000, 1)] {
        let mut memory = vec![0u8; 16 * 4096];
        let mut board = Board::new(2, &mut memory);
        // The slots of the boot\x27s arena, whose code this needs none of.
        board.code = Arc::new(board::Code::new(
            board::slot_capacity(Some(1776 << 20)),
            chain::MIN_LOOKUP_ENTRIES,
            Some(CodeWindow {
                exec: memory.as_mut_ptr() as usize,
                write: memory.as_mut_ptr() as usize,
                bytes: memory.len(),
            }),
        ));
        let mut machine = board.machine(0);
        let mut random = 0x9e37_79b9_7f4a_7c15u64;
        let mut page = 0;
        let blocks: Vec<Block> = (0..BLOCKS)
            .map(|slot| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                if slot % run == 0 {
                    page = (random >> 20) % pages;
                }
                let physical = 0x8_0000_0000 + page * FETCH_PAGE + ((random % FETCH_PAGE) & !3);
                Block {
                    pc: 0xffff_fe00_0000_0000 + physical,
                    physical,
                    code: NativeCode(0),
                    instructions: 1,
                    variant: VariantId(0),
                    successors: Box::default(),
                    dynamic_site: None,
                    landing: super::super::fetch::Landing::None,
                    terminal: 0,
                    source_hash: 0,
                    installer: 0,
                    part: board::NO_PART,
                    marks: super::super::share_aliases::Marks::default(),
                    hle: None,
                    tier2: false,
                }
            })
            .collect();
        for turn in 0..3 {
            for slot in 0..BLOCKS {
                board
                    .code
                    .page_at(blocks[slot].physical, board::LockSite::Install)
                    .index
                    .insert(&blocks, slot);
            }
            let held = board.code.index().len();
            let bytes = board.code.index().heap_bytes();
            let started = std::time::Instant::now();
            machine.discard_blocks();
            let home = started.elapsed();
            let started = std::time::Instant::now();
            machine.discard_blocks();
            let next = started.elapsed();
            println!(
                "RUN END pages={pages} run={run} turn={turn} blocks={held} index_mb={} \
                 first_us={} next_us={}",
                bytes >> 20,
                home.as_micros(),
                next.as_micros()
            );
        }
    }
}

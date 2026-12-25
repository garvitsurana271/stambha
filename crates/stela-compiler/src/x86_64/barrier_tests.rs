//! DMB on two host threads, and what its locked OR to the host stack
//! ([`super::ordered`]) needs of RSP.
use super::{
    executed_paths::{options, stack_offsets_at},
    native,
};
use crate::{GuestAddress, GuestState};
use alloc::{boxed::Box, vec, vec::Vec};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const DMB_ISH: u32 = 0xd503_3bbf;
const DMB_NSH: u32 = 0xd503_37bf;
const DMB_SY: u32 = 0xd503_3fbf;
/// Orders stores alone, so leaves the store-to-load reordering in.
const DMB_ISHST: u32 = 0xd503_3abf;
const RET: u32 = 0xd65f_03c0;

/// One of the two locations, alone in the lines a prefetch may pair.
#[repr(align(128))]
struct Location(AtomicU64);

/// Stores of one run of the block, and runs in a round.
const STORES: usize = 16;
const RUNS: usize = 4000;

/// The store-buffering litmus test (SB) as two free-running guest threads:
/// each stores 1, 2, 3, ... to its own location, with `barrier` and a load
/// of the other's location after every store. Returns how often both loads
/// missed the other thread's store, which a full barrier forbids.
///
/// When the load after A's store of `i` reads `j`, it came before B's store
/// of `j + 1`. With both barriers full, A's store of `i` then precedes the
/// load after B's store of `j + 1`, which must read at least `i`. No two
/// threads need to meet at each iteration, which would hide the store
/// buffer behind the meeting's own accesses.
fn both_loads_missed(barrier: u32) -> usize {
    let mut words = Vec::new();
    for _ in 0..STORES {
        words.extend([
            0x9100_0421, // add x1,x1,#1
            0xf900_0041, // str x1,[x2]
            barrier,
            0xf940_0083, // ldr x3,[x4]
            0xf800_84a3, // str x3,[x5],#8
        ]);
    }
    words.push(RET);
    let source: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let block = crate::compile(&source, GuestAddress(0x1_0000), &options()).unwrap();
    let code = super::pinned::entered(&block.native.x86_64_code);
    let locations = [Location(AtomicU64::new(0)), Location(AtomicU64::new(0))];
    let ready = AtomicUsize::new(0);
    let thread = |own: usize| {
        let mut seen = vec![0_u64; STORES * RUNS];
        let mut state = Box::new(GuestState::default());
        state.lower_limit = crate::Limit(u64::MAX);
        state.x[1] = 0;
        state.x[2] = locations[own].0.as_ptr() as u64;
        state.x[4] = locations[1 - own].0.as_ptr() as u64;
        state.x[5] = seen.as_mut_ptr() as u64;
        native::run_mapped(&code, |page| {
            ready.fetch_add(1, Ordering::SeqCst);
            while ready.load(Ordering::SeqCst) != 2 {
                core::hint::spin_loop();
            }
            for _ in 0..RUNS {
                // SAFETY: the live RX mapping holds the wrapped block, whose
                // guest addresses are the locations and `seen`, in bounds
                // for every run.
                unsafe { native::call::<u64>(page.cast(), &raw mut *state, 0, 0) };
            }
            0
        });
        assert_eq!(state.x[1], (STORES * RUNS) as u64);
        seen
    };
    let [a, b] = std::thread::scope(|scope| {
        [0, 1]
            .map(|own| scope.spawn(move || thread(own)))
            .map(|thread| thread.join().unwrap())
    });
    a.iter()
        .enumerate()
        .filter(|&(at, &other)| {
            // `a[at]` follows A's store of `at + 1`, `b[other]` B's of
            // `other + 1`.
            b.get(other as usize)
                .is_some_and(|&own| own < at as u64 + 1)
        })
        .count()
}

#[test]
fn a_full_dmb_never_lets_both_threads_miss_the_others_store() {
    for barrier in [DMB_ISH, DMB_NSH, DMB_SY] {
        for round in 0..25 {
            assert_eq!(both_loads_missed(barrier), 0, "{barrier:#x} round {round}");
        }
    }
}

/// The test above can see the reordering: without a full barrier this host
/// shows it.
#[test]
fn a_store_only_dmb_lets_both_threads_miss_the_others_store() {
    if std::thread::available_parallelism().map_or(1, |cpus| cpus.get()) < 2 {
        return;
    }
    let seen = (0..400).any(|_| both_loads_missed(DMB_ISHST) != 0);
    assert!(seen, "400 rounds without one store-to-load reordering");
}

/// The locked OR writes to `[rsp]`, so RSP must be the host stack's there.
/// It is what the block was entered with, the slot of a return address,
/// whatever the instruction before the barrier did with the host stack:
/// these take scratch on it, call through it or realign it, and leave
/// through a slow path.
#[test]
fn every_dmb_runs_with_the_stack_pointer_its_block_was_entered_with() {
    const LOCKED_OR: [u8; 5] = [0xf0, 0x83, 0x0c, 0x24, 0x00];
    let mut wrong = vec![];
    for (name, words) in [
        ("nop", &[0xd503_201f][..]),
        ("cmp x1,x2; adcs x3,x4,x5", &[0xeb02_003f, 0xba05_0083]),
        ("ldp/stp", &[0xa940_0c22, 0xa900_0c22]),
        ("ldadd x1,x3,[x2]", &[0xf821_0043]),
        ("casp x4,x5,x6,x7,[x8]", &[0x4824_7d06]),
        ("ldar/stlr", &[0xc8df_fc41, 0xc89f_fc41]),
        ("pacia/autia x0,x1", &[0xdac1_0020, 0xdac1_1020]),
        ("pacibsp/autibsp", &[0xd503_237f, 0xd503_23ff]),
        // The FP sources are pointers' bits: subnormal doubles, and small
        // halves and singles.
        ("fmadd d0,d1,d2,d3", &[0x1f42_0c20]),
        ("fmadd s0,s1,s2,s3", &[0x1f02_0c20]),
        ("fmadd h0,h1,h2,h3", &[0x1fc2_0c20]),
        ("fdiv d0,d1,d2", &[0x1e62_1820]),
        ("fsqrt d0,d1", &[0x1e61_c020]),
        ("frecps d0,d1,d2", &[0x5e62_fc20]),
        ("frsqrts v0.4s,v1.4s,v2.4s", &[0x4ea2_fc20]),
        ("fmla v0.8h,v1.8h,v2.8h", &[0x4e42_0c20]),
        ("fmla v0.4s,v1.4s,v2.4s", &[0x4e22_cc20]),
        ("ld4/st4 {v0.16b-v3.16b},[x2]", &[0x4c40_0040, 0x4c00_0040]),
    ] {
        let mut program = vec![
            0x9e67_0021, // fmov d1,x1
            0x9e67_0042, // fmov d2,x2
            0x9e67_0063, // fmov d3,x3
            DMB_ISH,
        ];
        for word in words {
            program.extend([*word, DMB_ISH]);
        }
        program.push(RET);
        let offsets = stack_offsets_at(&program, &LOCKED_OR);
        if offsets != Some(vec![0; words.len() + 1]) {
            wrong.push((name, offsets));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

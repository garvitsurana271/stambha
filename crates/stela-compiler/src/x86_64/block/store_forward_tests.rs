//! Guest vectors written in parts and then read whole.
//!
//! A load takes its data from the youngest store that wrote any of it, if
//! that store wrote all of it. If not, it waits until the stores have
//! reached the cache, over ten cycles on a Zen 3. So an emitter that
//! changes one lane of a guest vector, or makes its halves one by one,
//! still ends with one store of the whole vector, which is what the next
//! instruction loads.
use super::host_cost::options;
use crate::{GuestAddress, GuestState, TargetCpu, block::CompilationPlan, x86_64::NativeSystem};
use alloc::vec::Vec;

/// A guest instruction that writes V0 and one that reads it whole.
struct Case {
    name: &'static str,
    words: &'static [u32],
}

const FADD_V2_V0_V3: u32 = 0x4e23_d402;
const ADD_V2_V2_V0: u32 = 0x4ee0_8442;

/// Each ends with a reader of V0 from the state block.
const CASES: &[Case] = &[
    Case {
        name: "ins b, fadd",
        words: &[0x4e05_1c40, FADD_V2_V0_V3], // ins v0.b[2],w2
    },
    Case {
        name: "ins h, fadd",
        words: &[0x4e0a_1c40, FADD_V2_V0_V3], // ins v0.h[2],w2
    },
    Case {
        name: "ins s, fadd",
        words: &[0x6e0c_0420, FADD_V2_V0_V3], // ins v0.s[1],v1.s[0]
    },
    Case {
        name: "fmov d[1], fadd",
        words: &[0x9eaf_0040, FADD_V2_V0_V3], // fmov v0.d[1],x2
    },
    Case {
        name: "ld1 b, fadd",
        words: &[0x0d40_0c00, FADD_V2_V0_V3], // ld1 {v0.b}[3],[x0]
    },
    Case {
        name: "ldr d, ld1 d, fadd",
        words: &[0xfd40_0000, 0x4d40_8480, FADD_V2_V0_V3], // ld1 {v0.d}[1],[x4]
    },
    Case {
        name: "ld1 s four times, fadd",
        words: &[
            0x0d40_8000, // ld1 {v0.s}[0],[x0]
            0x0d40_9080, // ld1 {v0.s}[1],[x4]
            0x4d40_80a0, // ld1 {v0.s}[2],[x5]
            0x4d40_90c0, // ld1 {v0.s}[3],[x6]
            FADD_V2_V0_V3,
        ],
    },
    Case {
        name: "ushl 8h, add",
        words: &[0x6e64_4420, ADD_V2_V2_V0], // ushl v0.8h,v1.8h,v4.8h
    },
    Case {
        name: "ushl 2d, add",
        words: &[0x6ee4_4420, ADD_V2_V2_V0], // ushl v0.2d,v1.2d,v4.2d
    },
    Case {
        name: "sshl d, add",
        words: &[0x5ee4_4420, ADD_V2_V2_V0], // sshl d0,d1,d4
    },
];

/// The case's words as a loop that X19 counts, compiled.
fn compile(case: &Case, target: TargetCpu) -> crate::block::CompiledBlock {
    let mut words = case.words.to_vec();
    words.push(0xd100_0673); // sub x19,x19,#1
    let back = -(words.len() as i32) as u32;
    words.push(0xb500_0000 | (back & 0x7_ffff) << 5 | 19); // cbnz x19
    let source: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let options = options(target).with_native_system(NativeSystem {
        exclusive: true,
        self_loops: true,
        ..NativeSystem::NONE
    });
    CompilationPlan::new(&source, GuestAddress(0x1000), &options)
        .and_then(|plan| plan.compile())
        .unwrap_or_else(|error| panic!("{}: {error:?}", case.name))
}

/// No case stores a general register's bytes to a V slot.
#[test]
fn a_vector_changed_in_part_is_stored_whole() {
    let vectors = core::mem::offset_of!(GuestState, v) as u32;
    for case in CASES {
        let compiled = compile(case, TargetCpu::X86_64_V3);
        let code: &[u8] = &compiled.native.x86_64_code;
        for (at, bytes) in code.windows(6).enumerate() {
            // MOV [rdi+disp32],r with any size and prefix.
            let stores = matches!(bytes[0], 0x88 | 0x89) && bytes[1] & 0xc7 == 0x87;
            let displacement = u32::from_le_bytes(bytes[2..].try_into().unwrap());
            assert!(
                !stores || !(vectors..vectors + 32 * 16).contains(&displacement),
                "{} stores part of a vector at {at:#x}",
                case.name
            );
        }
    }
}

/// The host time of each case: `cargo test --release -p stela-compiler --lib
/// time_partly_written_vectors -- --ignored --nocapture`.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
#[test]
#[ignore = "manual: opt-in"]
fn time_partly_written_vectors() {
    use super::flag_cost_tests::Mapped;
    use crate::{state::Limit, x86_64::pinned};
    const ITERATIONS: u64 = 1 << 14;
    let data = [0x3f8a_bcde_3f81_2345u64; 8];
    for case in CASES {
        let compiled = compile(case, TargetCpu::detect());
        assert!(compiled.self_loop, "{}", case.name);
        let entry = Mapped::new(&pinned::entered(&compiled.native.x86_64_code));
        let mut control = crate::x86_64::chain::ChainControl::default();
        let mut best = f64::MAX;
        for _ in 0..200 {
            let mut state = GuestState {
                lower_limit: Limit(u64::MAX),
                // Inexact is set already, as in any program that computes.
                fpsr: 0x10,
                v: [[0x3f8a_bcde_3f81_2345; 2]; 32],
                ..GuestState::default()
            };
            state.anchors[crate::Anchor::Control] = (&raw mut control) as u64;
            state.x[0] = data.as_ptr() as u64;
            state.x[2] = 0x3f8a_bcde_3f81_2345;
            for register in 4..7 {
                state.x[register] = state.x[0] + 8 * register as u64;
            }
            state.v[4] = [0x0001_0002_0003_0004; 2];
            state.x[19] = ITERATIONS;
            let start = std::time::Instant::now();
            while state.x[19] != 0 {
                entry.run(&mut state);
            }
            best = best.min(start.elapsed().as_nanos() as f64 / ITERATIONS as f64);
        }
        std::eprintln!("{}: {best:.3} ns", case.name);
    }
}

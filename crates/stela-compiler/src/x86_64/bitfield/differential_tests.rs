//! Every bitfield move against the Arm definition, run on the host: each
//! immediate pair of each kind and width, for every way source and
//! destination can live (a pinned host register, a run's local, the frame,
//! XZR) and alias, on each instruction set the lowering tells apart.
use super::*;
use crate::x86_64::asm::Gpr;
use crate::{
    GuestState, TargetCpu,
    x86_64::{asm::vector_extensions::execution::Native, pinned},
};
use alloc::vec::Vec;

/// The Arm ARM's SBFM, BFM and UBFM (`DecodeBitMasks` and the shared
/// pseudocode), not this lowering's own view of the fields.
fn arm(operand: &Operand, source: u64, old: u64) -> u64 {
    let bits = if operand.width == Width::X64 { 64 } else { 32 };
    let all = u64::MAX >> (64 - bits);
    let ones = |count: u32| u64::MAX >> (64 - count);
    let rotate = |value: u64| {
        let value = value & all;
        let amount = u32::from(operand.rotation);
        if amount == 0 {
            value
        } else {
            (value >> amount | value << (bits - amount)) & all
        }
    };
    let (rotation, last) = (u32::from(operand.rotation), u32::from(operand.mask_end));
    let bottom_mask = rotate(ones(last + 1));
    let top_mask = ones((last.wrapping_sub(rotation) & (bits - 1)) + 1);
    let old = if operand.kind == Kind::Insert {
        old & all
    } else {
        0
    };
    let bottom = old & !bottom_mask | rotate(source) & bottom_mask;
    let top = if operand.kind == Kind::Signed && source >> last & 1 != 0 {
        all
    } else {
        old
    };
    top & !top_mask | bottom & top_mask
}

/// The local run the tests map: X9 in R8 and X10 in R9.
const LOCALS: [(u8, Gpr); 2] = [(9, Gpr::R8), (10, Gpr::R9)];

/// Append a function that runs `operand`'s emission as a block does. The
/// pinned registers and locals are loaded before and stored after it, and
/// `held` has the source in RAX, as the instruction before may leave it.
fn append(blob: &mut Code, operand: &Operand, target: TargetCpu, pinned: bool, held: bool) {
    const SAVED: [Gpr; 6] = [Gpr::Rbx, Gpr::Rbp, Gpr::R12, Gpr::R13, Gpr::R14, Gpr::R15];
    // The frame is reached around the emission, as a block does it.
    blob.set_pinned(false);
    blob.set_constant_time(target.data_independent_timing());
    if pinned {
        for host in SAVED {
            blob.asm().push(host);
        }
        pinned::reload(blob);
        for (index, host) in LOCALS {
            let slot = blob.asm().guest(Register::X(index)).unwrap();
            blob.asm().mov_load(Size::Qword, host, slot);
        }
        blob.set_pinned(true);
        blob.set_local_registers(Some([
            Some(Register::X(9)),
            Some(Register::X(10)),
            None,
            None,
        ]));
    }
    if held {
        load(blob, operand.source);
    }
    let start = blob.len();
    emit_after(blob, operand, target, held);
    assert!(blob.len() > start, "a source map row needs bytes");
    if pinned {
        blob.set_local_registers(None);
        blob.set_pinned(false);
        for (index, host) in LOCALS {
            let slot = blob.asm().guest(Register::X(index)).unwrap();
            blob.asm().mov_store(Size::Qword, slot, host);
        }
        pinned::write_back(blob);
        for host in SAVED.into_iter().rev() {
            blob.asm().pop(host);
        }
    }
    blob.asm().ret();
}

fn check(target: TargetCpu) {
    const X: fn(u8) -> Register = Register::X;
    // Pinned: X0 in R15, X1 in RBP, X8 in RSI. Locals: X9 and X10. X2 and
    // X3 stay in the frame.
    let places = [X(0), X(1), X(8), X(9), X(10), X(2), X(3), Register::Zero];
    let mut random = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = || {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random
    };
    for pinned in [false, true] {
        for destination in places {
            for source in places {
                // Frame code treats every register alike.
                if !pinned
                    && ![destination, source]
                        .iter()
                        .all(|r| *r == X(2) || *r == X(3) || *r == Register::Zero)
                {
                    continue;
                }
                let mut blob = Code::new();
                let mut functions = Vec::new();
                for (width, bits) in [(Width::W32, 32), (Width::X64, 64)] {
                    for kind in [Kind::Signed, Kind::Insert, Kind::Unsigned] {
                        for rotation in 0..bits {
                            for mask_end in 0..bits {
                                let operand = Operand {
                                    width,
                                    kind,
                                    destination,
                                    source,
                                    rotation,
                                    mask_end,
                                };
                                for held in [false, true] {
                                    if held && source == Register::Zero {
                                        continue;
                                    }
                                    functions.push((operand, held, blob.len()));
                                    append(&mut blob, &operand, target, pinned, held);
                                }
                            }
                        }
                    }
                }
                let native = Native::new(&blob);
                for (operand, held, offset) in functions {
                    // Random registers, then a source and an old
                    // destination that differ in every bit, each way.
                    for pattern in 0..3 {
                        let mut state = GuestState::default();
                        for register in &mut state.x {
                            *register = next();
                        }
                        state.sp = next();
                        if pattern != 0 {
                            for (register, ones) in [(source, 1), (destination, 2)] {
                                if let Register::X(index) = register {
                                    state.x[usize::from(index)] =
                                        if pattern == ones { u64::MAX } else { 0 };
                                }
                            }
                        }
                        let read = |register, state: &GuestState| match register {
                            Register::X(index) => state.x[usize::from(index)],
                            _ => 0,
                        };
                        let (x, sp, nzcv) = (state.x, state.sp, state.nzcv);
                        let mut expected = x;
                        if let Register::X(index) = destination {
                            expected[usize::from(index)] =
                                arm(&operand, read(source, &state), read(destination, &state));
                        }
                        let rax = native.run_at(offset, &mut state);
                        assert_eq!(
                            (state.x, state.sp, state.nzcv),
                            (expected, sp, nzcv),
                            "{operand:?}, pinned {pinned}, held {held}, {target:?}, from {x:x?}"
                        );
                        // The next instruction may take from RAX what
                        // `rax_after` says it holds.
                        let mut claimed = Code::new();
                        claimed.set_constant_time(target.data_independent_timing());
                        let claim = crate::x86_64::rax_after(
                            &crate::aarch64::Operation::Bitfield(operand),
                            &claimed,
                            crate::x86_64::MemoryChecks::DEFAULT,
                        );
                        if !pinned && let crate::x86_64::Rax::Guest(register) = claim {
                            assert_eq!(register, destination);
                            assert_eq!(rax, read(register, &state), "{operand:?}, held {held}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn every_bitfield_move_matches_the_arm_definition_without_bmi2() {
    check(TargetCpu::Baseline);
}

#[test]
fn every_bitfield_move_matches_the_arm_definition_with_bmi2() {
    if TargetCpu::detect().supports(TargetCpu::Bmi2) {
        check(TargetCpu::Sse42.with_bmi2());
    }
}

#[test]
fn every_bitfield_move_matches_the_arm_definition_under_dit() {
    check(TargetCpu::Baseline.with_data_independent_timing());
}

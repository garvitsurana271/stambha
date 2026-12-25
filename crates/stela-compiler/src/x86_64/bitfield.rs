//! Bitfield moves using shifts and masks. Guest NZCV is untouched.
//!
//! An extraction (SBFM, UBFM) is computed in the destination's host register
//! when it has one, from wherever the source lives. An insertion (BFM) masks
//! with immediates where they can hold it ([`insert_masks`]). Under data independent timing every move keeps the recipe audited for it, staged in RAX
//! ([`emit_staged`]).
use super::{Register, Shift, Width, load, right_operand, store};
use crate::TargetCpu;
use crate::aarch64::bitfield::{Kind, Operand};
use crate::x86_64::asm::{
    Alu, Asm, Code, Gpr,
    Gpr::{Rax, Rcx, Rdx},
    Rm, ShiftOp, Size,
};

/// SXTB, UXTH, SXTW and the other extensions of a field at bit zero as one
/// MOVSX, MOVZX or MOV of (e/r)ax; false for any other field width.
fn extend_staged(code: &mut Code, width: Width, signed: bool, field_width: u8) -> bool {
    let wide = width == Width::X64;
    let narrow = if field_width == 8 {
        Size::Byte
    } else {
        Size::Word
    };
    let mut asm = code.asm();
    match (field_width, signed) {
        (8 | 16, false) => asm.movzx(Size::Dword, Rax, narrow, Rax),
        (8 | 16, true) => asm.movsx(Size::of(wide), Rax, narrow, Rax),
        (32, false) if wide => asm.mov(Size::Dword, Rax, Rax),
        (32, true) if wide => asm.movsxd(Rax, Rax),
        _ => return false,
    }
    true
}

/// `op (e/r)ax,amount`, or nothing for a zero amount.
fn shift(code: &mut Code, width: Width, op: ShiftOp, amount: u8) {
    if amount != 0 {
        code.asm()
            .shift_imm(op, Size::of(width == Width::X64), Rax, amount);
    }
}

/// BFXIL Xd, Xn, #0, #32 can write its low half directly.
pub(super) fn is_low_dword_insert(operand: &Operand) -> bool {
    operand.width == Width::X64
        && operand.kind == Kind::Insert
        && operand.rotation == 0
        && operand.mask_end == 31
}

fn insert_low_dword(code: &mut Code, destination: Register, source: Register) {
    let mut asm = code.asm();
    if destination == source {
        // Keep the source row even though the architectural value is unchanged.
        asm.nop();
        return;
    }
    let destination = asm
        .guest(destination)
        .expect("discarded destination handled");
    let source = asm.guest(source);
    match destination {
        Rm::Mem(destination) => match source {
            Some(Rm::Reg(source)) => asm.mov_store(Size::Dword, destination, source),
            Some(source) => {
                asm.mov_load(Size::Dword, Rax, source);
                asm.mov_store(Size::Dword, destination, Rax);
            }
            None => asm.mov_rm_imm32(Size::Dword, destination, 0),
        },
        Rm::Reg(destination) => {
            // XOR the low-half delta into the full destination. EAX
            // zero-extends, so the high half survives the final XOR.
            asm.mov_load(Size::Dword, Rax, destination);
            if let Some(source) = source {
                asm.alu_load(Alu::Xor, Size::Dword, Rax, source);
            }
            asm.alu(Alu::Xor, Size::Qword, destination, Rax);
        }
        Rm::Xmm(_) => unreachable!("guest integer storage"),
    }
}

/// Where the field lies: `width` bits from bit `low` of the source, which go
/// to bit `left` of the destination. One of `low` and `left` is zero.
#[derive(Clone, Copy)]
struct Field {
    bits: u8,
    low: u8,
    left: u8,
    width: u8,
}

impl Field {
    fn of(operand: &Operand) -> Self {
        let bits = match operand.width {
            Width::W32 => 32,
            Width::X64 => 64,
        };
        debug_assert!(operand.rotation < bits && operand.mask_end < bits);
        if operand.rotation <= operand.mask_end {
            Self {
                bits,
                low: operand.rotation,
                left: 0,
                width: operand.mask_end - operand.rotation + 1,
            }
        } else {
            Self {
                bits,
                low: 0,
                left: bits - operand.rotation,
                width: operand.mask_end + 1,
            }
        }
    }
}

pub(super) fn emit(code: &mut Code, operand: &Operand, target: TargetCpu) {
    emit_after(code, operand, target, false);
}

/// [`emit`] after an emission that left the source's value in RAX too
/// (`held`), which spares reading its frame slot.
pub(super) fn emit_after(code: &mut Code, operand: &Operand, target: TargetCpu, held: bool) {
    if operand.destination == Register::Zero {
        // Discarding a result must still own a nonempty source-map interval.
        code.asm().nop();
    } else if is_low_dword_insert(operand) {
        insert_low_dword(code, operand.destination, operand.source);
    } else if code.constant_time() {
        emit_staged(code, operand);
    } else if operand.kind != Kind::Insert {
        extract(code, operand, target, held);
    } else if let Some(masks) = insert_masks(operand) {
        insert(code, operand, masks, target, held);
    } else {
        emit_staged(code, operand);
    }
}

/// SBFM or UBFM in the destination's host register, or in RAX for a
/// destination in the frame, whose store then ends the emission as
/// [`super::rax_after`] says. Each recipe reads the source only in its first
/// instruction, so it may live in the register the result is computed in.
fn extract(code: &mut Code, operand: &Operand, target: TargetCpu, held: bool) {
    let mut asm = code.asm();
    let destination = asm.guest(operand.destination);
    let result = match destination {
        Some(Rm::Reg(host)) => host,
        _ => Rax,
    };
    match asm.guest(operand.source) {
        Some(Rm::Mem(_)) if held => {
            extract_field(&mut asm, operand, target, result, Rax.into());
        }
        Some(source) => extract_field(&mut asm, operand, target, result, source),
        None => asm.alu(Alu::Xor, Size::Dword, result, result),
    }
    if let Some(Rm::Mem(slot)) = destination {
        asm.mov_store(Size::Qword, slot, result);
    }
}

/// `result` = the field of `source` that `operand` names. Every emitted
/// shift amount is 1 through bits-1, as x86 masks a shift by bits to zero,
/// and the last instruction of a W form is a 32-bit one, which clears the
/// upper half.
fn extract_field(asm: &mut Asm, operand: &Operand, target: TargetCpu, result: Gpr, source: Rm) {
    let Field {
        bits,
        low,
        left,
        width,
    } = Field::of(operand);
    let signed = operand.kind == Kind::Signed;
    let size = Size::of(operand.width == Width::X64);
    let right = if signed { ShiftOp::Sar } else { ShiftOp::Shr };
    let copy = |asm: &mut Asm, size: Size| {
        if source != Rm::Reg(result) {
            asm.mov_load(size, result, source);
        }
    };
    if low + left + width == bits && width != bits {
        // LSR, ASR, LSL and the widest SBFIZ and UBFIZ: the bits beside the
        // field leave with the shift.
        copy(asm, size);
        if low != 0 {
            asm.shift_imm(right, size, result, low);
        } else {
            asm.shift_imm(ShiftOp::Shl, size, result, left);
        }
    } else if low == 0 && extend(asm, size, signed, width, result, source) {
        if left != 0 {
            asm.shift_imm(ShiftOp::Shl, size, result, left);
        }
    } else if low != 0
        && source != Rm::Reg(result)
        && target.supports(TargetCpu::Bmi2)
        && extends(size, signed, width)
    {
        // The rotation brings the field to bit zero in the instruction that
        // reads the source, where the shifts take a copy and two more.
        asm.rorx(size, result, source, low);
        extend(asm, size, signed, width, result, result);
    } else {
        // Move the field to the operand's top, then down to its place.
        // The arithmetic shift replicates its sign, and what the first
        // shift left below it is zero.
        copy(asm, size);
        asm.shift_imm(ShiftOp::Shl, size, result, bits - low - width);
        asm.shift_imm(right, size, result, bits - width - left);
    }
}

/// Whether [`extend`] has an instruction for a field of `width` bits.
fn extends(size: Size, signed: bool, width: u8) -> bool {
    matches!(width, 8 | 16 | 32) || !signed && width < 32 || width == 64 && size == Size::Qword
}

/// `result` = the low `width` bits of `source`, extended: SXTB, UXTH, SXTW
/// and the other extensions a MOVSX, MOVZX or MOV makes, and a mask for an
/// unsigned field of up to 31 bits. False, with nothing emitted, for any other.
fn extend(
    asm: &mut Asm,
    size: Size,
    signed: bool,
    width: u8,
    result: Gpr,
    source: impl Into<Rm>,
) -> bool {
    if !extends(size, signed, width) {
        return false;
    }
    let source = source.into();
    let narrow = if width == 8 { Size::Byte } else { Size::Word };
    match (width, signed) {
        (8 | 16, false) => asm.movzx(Size::Dword, result, narrow, source),
        (8 | 16, true) => asm.movsx(size, result, narrow, source),
        (32, true) if size == Size::Qword => asm.movsxd(result, source),
        // The 32-bit move is needed in place too, for the upper half.
        (32, _) => asm.mov_load(Size::Dword, result, source),
        (64, _) => asm.mov_load(Size::Qword, result, source),
        _ => {
            if source != Rm::Reg(result) {
                asm.mov_load(Size::Dword, result, source);
            }
            // At most 31 ones, which the sign extension keeps as they are.
            asm.alu_imm(Alu::And, Size::Dword, result, i32::MAX >> (31 - width));
        }
    }
    true
}

/// The masks [`insert`] takes for a field: its bits, and the immediate that
/// keeps the destination's others. None where the field reaches bit 32, or in
/// an X form bit 31: the second mask is sign-extended.
fn insert_masks(operand: &Operand) -> Option<(i32, i32)> {
    let Field {
        bits, left, width, ..
    } = Field::of(operand);
    if left + width > if bits == 64 { 31 } else { 32 } {
        return None;
    }
    let field = u32::MAX >> (32 - width) << left;
    Some((field as i32, !field as i32))
}

/// BFM with `field` and `keep` from [`insert_masks`]: the source rotated in
/// RAX so that its field lies at its place, and the destination, its old
/// field cleared, takes it. The old value passes the clearing AND and the OR
/// alone. Flipping the bits that differ with XOR, AND and XOR needs no second
/// mask but puts all three on it: a loop that packs words field by field then
/// ran 28% slower than with [`emit_staged`]. The destination is written after
/// the source is read, so they may be the same, and by a 32-bit instruction in
/// a W form, which clears its upper half.
fn insert(
    code: &mut Code,
    operand: &Operand,
    (field, keep): (i32, i32),
    target: TargetCpu,
    held: bool,
) {
    let mut asm = code.asm();
    let size = Size::of(operand.width == Width::X64);
    let destination = asm
        .guest(operand.destination)
        .expect("a discarded result emits no insertion");
    let source = match asm.guest(operand.source) {
        Some(Rm::Mem(_)) if held => Some(Rax.into()),
        source => source,
    };
    if let Some(source) = source {
        let Field {
            bits, low, left, ..
        } = Field::of(operand);
        // One of `low` and `left` is zero.
        let rotation = if left == 0 { low } else { bits - left };
        if rotation != 0 && target.supports(TargetCpu::Bmi2) {
            asm.rorx(size, Rax, source, rotation);
        } else {
            if source != Rm::Reg(Rax) {
                asm.mov_load(size, Rax, source);
            }
            if rotation != 0 {
                asm.shift_imm(ShiftOp::Ror, size, Rax, rotation);
            }
        }
        asm.alu_imm(Alu::And, Size::Dword, Rax, field);
    }
    let Rm::Reg(host) = destination else {
        // RAX ends as the stored result, as [`super::rax_after`] says.
        let old = if source.is_some() { Rcx } else { Rax };
        asm.mov_load(size, old, destination);
        asm.alu_imm(Alu::And, size, old, keep);
        if source.is_some() {
            asm.alu(Alu::Or, size, Rax, Rcx);
        }
        store(code, operand.destination);
        return;
    };
    // BFC, whose source is XZR, only clears.
    asm.alu_imm(Alu::And, size, host, keep);
    if source.is_some() {
        asm.alu(Alu::Or, size, host, Rax);
    }
}

/// Any bitfield move staged in RAX.
fn emit_staged(code: &mut Code, operand: &Operand) {
    let Field {
        bits,
        low: source_shift,
        left: destination_shift,
        width: field_width,
    } = Field::of(operand);

    load(code, operand.source);
    // A field from bit zero is either extended in place or, when it reaches
    // the top bit (LSL and the widest SBFIZ and UBFIZ), shifted there alone:
    // the bits above it leave either way.
    let from_bit_zero = operand.kind != Kind::Insert && source_shift == 0;
    if from_bit_zero
        && destination_shift == 0
        && extend_staged(
            code,
            operand.width,
            operand.kind == Kind::Signed,
            field_width,
        )
    {
        store(code, operand.destination);
        return;
    }
    if from_bit_zero && destination_shift != 0 && destination_shift + field_width == bits {
        shift(code, operand.width, ShiftOp::Shl, destination_shift);
        store(code, operand.destination);
        return;
    }
    if operand.width == Width::W32 && field_width == bits {
        // A 32-bit shift clears the upper half, so only the full-width MOV
        // alias, which emits no shift, needs the zero-extending move.
        code.asm().mov(Size::Dword, Rax, Rax);
    }
    // Move the source field to the operand's MSB, then extract it. Arithmetic
    // extraction replicates source[imms], including wrapping SBFIZ aliases.
    // Zero shifts are omitted; emitted amounts are 1 through bits-1 because
    // x86 masks a shift by bits to zero.
    shift(
        code,
        operand.width,
        ShiftOp::Shl,
        bits - source_shift - field_width,
    );
    shift(
        code,
        operand.width,
        if operand.kind == Kind::Signed {
            ShiftOp::Sar
        } else {
            ShiftOp::Shr
        },
        bits - field_width,
    );
    shift(code, operand.width, ShiftOp::Shl, destination_shift);

    if operand.kind == Kind::Insert {
        let field_mask = (u64::MAX >> (64 - field_width)) << destination_shift;
        // Nothing has been written yet, so source and destination may alias.
        // RCX receives the old destination after the source is staged.
        right_operand(code, operand.destination, Width::X64, Shift::Lsl, 0);
        let mut asm = code.asm();
        if operand.width == Width::X64 {
            asm.mov_imm64(Rdx, !field_mask);
            asm.alu(Alu::And, Size::Qword, Rcx, Rdx);
        } else {
            asm.alu_imm32(Alu::And, Size::Dword, Rcx, !(field_mask as u32) as i32);
        }
        asm.alu(Alu::Or, Size::of(operand.width == Width::X64), Rax, Rcx);
    }
    store(code, operand.destination);
}

#[cfg(all(
    test,
    target_arch = "x86_64",
    any(target_os = "macos", target_os = "linux")
))]
mod differential_tests;

#[cfg(test)]
mod tests {
    use super::*;

    use alloc::vec::Vec;

    fn code(width: Width, kind: Kind, rotation: u8, mask_end: u8) -> Vec<u8> {
        emitted(width, kind, rotation, mask_end, false)
    }

    /// The recipe audited for data independent timing.
    fn staged(width: Width, kind: Kind, rotation: u8, mask_end: u8) -> Vec<u8> {
        emitted(width, kind, rotation, mask_end, true)
    }

    fn emitted(width: Width, kind: Kind, rotation: u8, mask_end: u8, dit: bool) -> Vec<u8> {
        let mut result = Code::new();
        result.set_constant_time(dit);
        emit(
            &mut result,
            &Operand {
                width,
                kind,
                destination: Register::X(2),
                source: Register::X(1),
                rotation,
                mask_end,
            },
            TargetCpu::Baseline,
        );
        result.into_bytes()
    }

    #[test]
    fn low_dword_insert_updates_each_kind_of_destination_directly() {
        use crate::aarch64::Operation;
        use crate::x86_64::{MemoryChecks, Rax, rax_after};

        // A sampled macOS boot instruction: BFXIL X17, X1, #0, #32.
        let operand = crate::aarch64::bitfield::decode(0xb340_7c31).unwrap();
        for pinned in [false, true] {
            for dit in [false, true] {
                let mut code = Code::new();
                code.set_pinned(pinned);
                code.set_constant_time(dit);
                emit(&mut code, &operand, TargetCpu::Baseline);
                if pinned {
                    // X17's slot takes X1's low half: mov [rdi + 136], ebp.
                    assert_eq!(code, [0x89, 0xaf, 136, 0, 0, 0]);
                } else {
                    assert_eq!(code, [0x8b, 0x87, 8, 0, 0, 0, 0x89, 0x87, 136, 0, 0, 0]);
                }
                assert_eq!(
                    rax_after(&Operation::Bitfield(operand), &code, MemoryChecks::DEFAULT),
                    Rax::Unknown
                );
                for (destination, source) in [
                    (operand.destination, operand.destination),
                    (Register::Zero, operand.source),
                ] {
                    code.clear();
                    code.set_pinned(pinned);
                    emit(
                        &mut code,
                        &Operand {
                            destination,
                            source,
                            ..operand
                        },
                        TargetCpu::Baseline,
                    );
                    assert_eq!(code, [0x90]);
                }
                code.clear();
                code.set_pinned(pinned);
                emit(
                    &mut code,
                    &Operand {
                        source: Register::Zero,
                        ..operand
                    },
                    TargetCpu::Baseline,
                );
                // X17's slot, pinned code or not: mov dword [rdi + 136], 0.
                assert_eq!(code, [0xc7, 0x87, 136, 0, 0, 0, 0, 0, 0, 0]);
            }
        }
    }

    #[test]
    fn low_dword_insert_leaves_a_following_full_width_read() {
        use crate::{GuestAddress, Options, TargetCpu, block::BlockProfile};

        // BFXIL X17,X1,#0,#32; ADD X14,X17,#1.
        let source: Vec<_> = [0xb340_7c31u32, 0x9100_062e]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let pc = GuestAddress(0xffff_fe00_3a24_52bc);
        let options = Options::new(BlockProfile::ORDINARY, TargetCpu::Baseline);
        let block = crate::compile(&source, pc, &options).unwrap();
        assert_eq!(
            block.native.source_map,
            [(pc, 0), (GuestAddress(pc.0 + 4), 12)]
        );
        assert!(block.native.x86_64_code[12..].starts_with(&[0x48, 0x8b, 0x87, 136, 0, 0, 0]));
    }

    #[test]
    fn staged_full_width_extract_avoids_masked_x86_shifts_and_clears_w_upper_bits() {
        for kind in [Kind::Signed, Kind::Unsigned] {
            assert_eq!(
                staged(Width::X64, kind, 0, 63),
                [0x48, 0x8b, 0x87, 8, 0, 0, 0, 0x48, 0x89, 0x87, 16, 0, 0, 0]
            );
            assert_eq!(
                staged(Width::W32, kind, 0, 31),
                [
                    0x48, 0x8b, 0x87, 8, 0, 0, 0, 0x89, 0xc0, 0x48, 0x89, 0x87, 16, 0, 0, 0,
                ]
            );
        }
    }

    #[test]
    fn staged_wrapping_signed_field_extends_before_placing_the_low_zero_bits() {
        let signed = staged(Width::X64, Kind::Signed, 63, 0);
        assert_eq!(
            &signed[7..signed.len() - 7],
            [
                0x48, 0xc1, 0xe0, 63, 0x48, 0xc1, 0xf8, 63, 0x48, 0xc1, 0xe0, 1
            ]
        );
        let unsigned = staged(Width::W32, Kind::Unsigned, 31, 0);
        assert_eq!(
            &unsigned[7..unsigned.len() - 7],
            [0xc1, 0xe0, 31, 0xc1, 0xe8, 31, 0xc1, 0xe0, 1]
        );
        let extraction = staged(Width::X64, Kind::Unsigned, 8, 15);
        assert_eq!(
            &extraction[7..extraction.len() - 7],
            [0x48, 0xc1, 0xe0, 48, 0x48, 0xc1, 0xe8, 56]
        );
    }

    #[test]
    fn staged_extensions_and_top_reaching_fields_take_one_instruction() {
        // GNU as: MOVZX EAX, AL; MOVSX RAX, AX; MOVSXD RAX, EAX; MOV EAX,
        // EAX; MOVSX EAX, AL; SHL RAX, 3; SHL EAX, 5.
        for (width, kind, rotation, mask_end, expected) in [
            (Width::W32, Kind::Unsigned, 0, 7, &[0x0f, 0xb6, 0xc0][..]),
            (Width::X64, Kind::Signed, 0, 15, &[0x48, 0x0f, 0xbf, 0xc0]),
            (Width::X64, Kind::Signed, 0, 31, &[0x48, 0x63, 0xc0]),
            (Width::X64, Kind::Unsigned, 0, 31, &[0x89, 0xc0]),
            (Width::W32, Kind::Signed, 0, 7, &[0x0f, 0xbe, 0xc0]),
            (Width::X64, Kind::Unsigned, 61, 60, &[0x48, 0xc1, 0xe0, 3]),
            (Width::W32, Kind::Signed, 27, 26, &[0xc1, 0xe0, 5]),
        ] {
            let emitted = staged(width, kind, rotation, mask_end);
            assert_eq!(&emitted[7..emitted.len() - 7], expected);
        }
    }

    /// [`emit`] for pinned code, and the instructions it takes.
    fn pinned(operand: Operand, target: TargetCpu) -> (Vec<u8>, usize) {
        let mut result = Code::pinned();
        emit(&mut result, &operand, target);
        let instructions = result.instructions();
        (result.into_bytes(), instructions)
    }

    #[test]
    fn an_extraction_is_computed_in_the_pinned_destination() {
        let (x0, x1, x2) = (Register::X(0), Register::X(1), Register::X(2));
        // X0 is R15, X1 RBP and X2 in the frame. GNU as encodings.
        for (width, kind, destination, source, rotation, mask_end, expected, count) in [
            // lsr x0, x1, #9: mov r15,rbp; shr r15,9
            (
                Width::X64,
                Kind::Unsigned,
                x0,
                x1,
                9,
                63,
                &[0x4c, 0x8b, 0xfd, 0x49, 0xc1, 0xef, 9][..],
                2,
            ),
            // lsl x0, x0, #3: shl r15,3
            (
                Width::X64,
                Kind::Unsigned,
                x0,
                x0,
                61,
                60,
                &[0x49, 0xc1, 0xe7, 3],
                1,
            ),
            // uxtb w0, w1: movzx r15d,bpl
            (
                Width::W32,
                Kind::Unsigned,
                x0,
                x1,
                0,
                7,
                &[0x44, 0x0f, 0xb6, 0xfd],
                1,
            ),
            // sxtw x0, w2: movsxd r15,[rdi+16]
            (
                Width::X64,
                Kind::Signed,
                x0,
                x2,
                0,
                31,
                &[0x4c, 0x63, 0x7f, 16],
                1,
            ),
            // mov w0, w0 (ubfx w0, w0, #0, #32): mov r15d,r15d
            (
                Width::W32,
                Kind::Unsigned,
                x0,
                x0,
                0,
                31,
                &[0x45, 0x8b, 0xff],
                1,
            ),
            // ubfx x0, x1, #0, #12: mov r15d,ebp; and r15d,0xfff
            (
                Width::X64,
                Kind::Unsigned,
                x0,
                x1,
                0,
                11,
                &[0x44, 0x8b, 0xfd, 0x41, 0x81, 0xe7, 0xff, 0x0f, 0, 0],
                2,
            ),
            // sbfiz x0, x1, #2, #32: movsxd r15,ebp; shl r15,2
            (
                Width::X64,
                Kind::Signed,
                x0,
                x1,
                62,
                31,
                &[0x4c, 0x63, 0xfd, 0x49, 0xc1, 0xe7, 2],
                2,
            ),
        ] {
            let operand = Operand {
                width,
                kind,
                destination,
                source,
                rotation,
                mask_end,
            };
            assert_eq!(
                pinned(operand, TargetCpu::Baseline),
                (expected.to_vec(), count),
                "{operand:?}"
            );
        }
    }

    #[test]
    fn a_field_above_bit_zero_is_rotated_down_where_bmi2_can_and_shifted_elsewhere() {
        let ubfx = |destination, source| Operand {
            width: Width::X64,
            kind: Kind::Unsigned,
            destination,
            source,
            rotation: 3,
            mask_end: 11,
        };
        let (x0, x1, x2) = (Register::X(0), Register::X(1), Register::X(2));
        // ubfx x0, x1, #3, #9. GNU as: rorx r15,rbp,3; and r15d,0x1ff.
        assert_eq!(
            pinned(ubfx(x0, x1), TargetCpu::Bmi2),
            (
                [
                    &[0xc4, 0x63, 0xfb, 0xf0, 0xfd, 3][..],
                    &[0x41, 0x81, 0xe7, 0xff, 1, 0, 0]
                ]
                .concat(),
                2
            )
        );
        // The rotation reads a frame slot itself: rorx r15,[rdi+16],3.
        let (from_frame, instructions) = pinned(ubfx(x0, x2), TargetCpu::Bmi2);
        assert_eq!(from_frame[..7], [0xc4, 0x63, 0xfb, 0xf0, 0x7f, 16, 3]);
        assert_eq!(instructions, 2);
        // Without BMI2, and in place, where the shifts need no copy:
        // mov r15,rbp; shl r15,52; shr r15,55.
        let shifts = [0x49, 0xc1, 0xe7, 52, 0x49, 0xc1, 0xef, 55];
        let (copied, instructions) = pinned(ubfx(x0, x1), TargetCpu::Baseline);
        assert_eq!(copied, [&[0x4c, 0x8b, 0xfd][..], &shifts].concat());
        assert_eq!(instructions, 3);
        assert_eq!(pinned(ubfx(x0, x0), TargetCpu::Bmi2), (shifts.to_vec(), 2));
    }

    #[cfg(all(target_arch = "x86_64", any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn every_extract_field_matches_the_arm_definition() {
        use crate::x86_64::asm::vector_extensions::execution::Native;
        use crate::{GuestState, context::ExecutionContext};
        let mut random = 0x2545_f491_4f6c_dd1d_u64;
        for (width, bits) in [(Width::W32, 32u8), (Width::X64, 64)] {
            for kind in [Kind::Signed, Kind::Unsigned] {
                for rotation in 0..bits {
                    for mask_end in 0..bits {
                        let mut function = code(width, kind, rotation, mask_end);
                        function.push(0xc3); // RET
                        let native = Native::new(&function);
                        for _ in 0..4 {
                            random ^= random << 13;
                            random ^= random >> 7;
                            random ^= random << 17;
                            let source = if bits == 32 {
                                random & u64::from(u32::MAX)
                            } else {
                                random
                            };
                            // UBFM/SBFM: the source field ends at bit mask_end;
                            // it moves right by rotation, or left by
                            // bits - rotation when it starts below rotation.
                            let (low, high, left) = if rotation <= mask_end {
                                (rotation, mask_end, 0)
                            } else {
                                (0, mask_end, bits - rotation)
                            };
                            let field_bits = u32::from(high - low + 1);
                            let field = source >> low & (u64::MAX >> (64 - field_bits));
                            let extended = if kind == Kind::Signed {
                                ((field << (64 - field_bits)) as i64 >> (64 - field_bits)) as u64
                            } else {
                                field
                            };
                            let mut expected = extended << left;
                            if bits == 32 {
                                expected &= u64::from(u32::MAX);
                            }
                            let mut state = GuestState::default();
                            state.x[1] = random;
                            native.run(&mut state, &mut ExecutionContext::default());
                            assert_eq!(
                                state.x[2], expected,
                                "{width:?} {kind:?} {rotation} {mask_end} {source:#x}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn staged_insert_masks_preserve_only_bits_outside_the_selected_destination_field() {
        for (rotation, mask_end, keep_mask) in [
            (8, 15, 0xffffffffffffff00u64),
            (60, 7, 0xfffffffffffff00f),
            (0, 63, 0),
            (1, 0, 0x7fffffffffffffff),
        ] {
            let emitted = staged(Width::X64, Kind::Insert, rotation, mask_end);
            let mask_offset = emitted
                .windows(2)
                .position(|bytes| bytes == [0x48, 0xba])
                .unwrap()
                + 2;
            assert_eq!(
                &emitted[mask_offset..mask_offset + 8],
                keep_mask.to_le_bytes()
            );
        }
        let emitted = staged(Width::W32, Kind::Insert, 28, 7);
        let mask_offset = emitted
            .windows(2)
            .position(|bytes| bytes == [0x81, 0xe1])
            .unwrap()
            + 2;
        assert_eq!(
            &emitted[mask_offset..mask_offset + 4],
            0xfffff00fu32.to_le_bytes()
        );
        assert_eq!(&emitted[mask_offset + 4..mask_offset + 6], [0x09, 0xc8]);
    }

    #[test]
    fn staged_aliased_insert_stages_both_original_operands_before_the_only_state_store() {
        let mut emitted = Code::new();
        emitted.set_constant_time(true);
        emit(
            &mut emitted,
            &Operand {
                width: Width::X64,
                kind: Kind::Insert,
                destination: Register::X(30),
                source: Register::X(30),
                rotation: 60,
                mask_end: 7,
            },
            TargetCpu::Baseline,
        );
        assert_eq!(&emitted[..7], [0x48, 0x8b, 0x87, 240, 0, 0, 0]);
        let destination_load = [0x48, 0x8b, 0x8f, 240, 0, 0, 0];
        assert!(emitted.windows(7).any(|bytes| bytes == destination_load));
        assert_eq!(
            &emitted[emitted.len() - 7..],
            [0x48, 0x89, 0x87, 240, 0, 0, 0]
        );
        assert_eq!(
            emitted
                .windows(3)
                .filter(|bytes| *bytes == [0x48, 0x89, 0x87])
                .count(),
            1
        );
    }

    #[test]
    fn an_insert_below_bit_31_masks_with_immediates_in_the_pinned_destination() {
        let bfm = |width, destination, source, rotation, mask_end| Operand {
            width,
            kind: Kind::Insert,
            destination,
            source,
            rotation,
            mask_end,
        };
        let (x0, x1, x2) = (Register::X(0), Register::X(1), Register::X(2));
        // bfi x0, x1, #4, #12. GNU as: rorx rax,rbp,60; and eax,0xfff0;
        // and r15,~0xfff0; or r15,rax.
        let bfi = bfm(Width::X64, x0, x1, 60, 11);
        let masked = [
            0x81, 0xe0, 0xf0, 0xff, 0, 0, 0x49, 0x81, 0xe7, 0x0f, 0, 0xff, 0xff, 0x49, 0x09, 0xc7,
        ];
        assert_eq!(
            pinned(bfi, TargetCpu::Bmi2),
            (
                [&[0xc4, 0xe3, 0xfb, 0xf0, 0xc5, 60][..], &masked].concat(),
                4
            )
        );
        // Without BMI2: mov rax,rbp; ror rax,60.
        assert_eq!(
            pinned(bfi, TargetCpu::Baseline),
            (
                [&[0x48, 0x8b, 0xc5, 0x48, 0xc1, 0xc8, 60][..], &masked].concat(),
                5
            )
        );
        for (operand, expected) in [
            // bfxil w0, w1, #0, #8 needs no rotation.
            (bfm(Width::W32, x0, x1, 0, 7), 4),
            // bfc x0, #4, #12, its source XZR: and r15,~0xfff0.
            (bfm(Width::X64, x0, Register::Zero, 60, 11), 1),
            // bfi x2, x1, #4, #12 in the frame: rorx, and, mov, and, or, mov.
            (bfm(Width::X64, x2, x1, 60, 11), 6),
        ] {
            let (_, instructions) = pinned(operand, TargetCpu::Bmi2);
            assert_eq!(instructions, expected, "{operand:?}");
        }
        // An X field that reaches bit 31 keeps the 64-bit mask, as the sign
        // of the other would clear bit 32 and up.
        for (rotation, mask_end, wide) in [(60, 26, false), (60, 27, true), (32, 0, true)] {
            let operand = bfm(Width::X64, x0, x1, rotation, mask_end);
            let (emitted, _) = pinned(operand, TargetCpu::Bmi2);
            let movabs = emitted.windows(2).any(|bytes| bytes == [0x48, 0xba]);
            assert_eq!(movabs, wide, "{operand:?}");
        }
    }

    #[test]
    fn zero_register_reads_zero_and_discarded_results_keep_source_map_intervals() {
        for kind in [Kind::Signed, Kind::Insert, Kind::Unsigned] {
            let mut operand = Operand {
                width: Width::X64,
                kind,
                destination: Register::X(2),
                source: Register::Zero,
                rotation: 0,
                mask_end: 63,
            };
            let mut emitted = Code::new();
            emit(&mut emitted, &operand, TargetCpu::Baseline);
            assert_eq!(&emitted[..2], [0x31, 0xc0]);
            operand.destination = Register::Zero;
            emitted.clear();
            emit(&mut emitted, &operand, TargetCpu::Baseline);
            assert_eq!(emitted, [0x90]);
        }
        let source: Vec<_> = [0xd340001fu32, 0xd65f03c0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let leaf = crate::testing::leaf(&source, crate::GuestAddress(0x100000)).unwrap();
        let block = crate::testing::block(&source, crate::GuestAddress(0x100000)).unwrap();
        for native in [&leaf, &block.native] {
            assert_eq!(
                native.source_map,
                [
                    (crate::GuestAddress(0x100000), 0),
                    (crate::GuestAddress(0x100004), 1)
                ]
            );
        }
    }
}

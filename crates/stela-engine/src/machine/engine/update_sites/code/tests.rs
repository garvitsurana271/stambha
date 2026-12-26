//! Only made-up code: no function here is Apple's.
use super::*;
use alloc::vec::Vec;

const NOP: u32 = 0xd503_201f;
/// `adrp x8, …`, `ldr x9, [x8, #…]`, `add x8, x8, #…` and `bl …`, each with
/// zero where the linker writes.
const ADRP_X8: u32 = 0x9000_0008;
const LDR_X9_X8: u32 = 0xf940_0109;
const ADD_X8_X8: u32 = 0x9100_0108;
const BL_NEXT: u32 = 0x9400_0000;

fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// A function's end: a GOT load, a string's address, a call and `retab`, with
/// what the linker wrote in each.
fn end(page: u32, offset: u32, call: u32) -> [u32; 8] {
    [
        ADRP_X8 | (page & 3) << 29 | (page >> 2 & 0x7_ffff) << 5,
        LDR_X9_X8 | (offset & 0xfff) << 10,
        ADRP_X8 | (page & 3) << 29,
        ADD_X8_X8 | (offset & 0xfff) << 10,
        BL_NEXT | call & 0x03ff_ffff,
        0xaa13_03e0, // mov x0, x19
        0x9100_83ff, // add sp, sp, #0x20
        RETAB,
    ]
}

#[test]
fn an_ending_is_the_same_wherever_the_linker_put_things() {
    let first = bytes(&end(0x12, 0x5a0, 0x1234));
    let moved = bytes(&end(0x7_0041, 0x018, 0x3f_ff00));
    assert_ne!(first, moved);
    let placed = Ending::of(&first, Fields::Placed);
    assert!(placed.ends(&first) && placed.ends(&moved));
    let exact = Ending::of(&first, Fields::Exact);
    assert!(exact.ends(&first) && !exact.ends(&moved));
}

#[test]
fn an_ending_is_no_other_code() {
    let first = end(0x12, 0x5a0, 0x1234);
    let ending = Ending::of(&bytes(&first), Fields::Placed);
    // Each word's opcode or a register changed, a `bl` a `b`, and the
    // addresses' registers.
    for (at, change) in [
        (0, 1),
        (1, 1),
        (1, 1 << 5),
        (2, 1),
        (3, 1),
        (3, 1 << 22),
        (4, 1 << 31),
        (5, 1 << 16),
        (6, 1 << 10),
        (7, 1 << 10),
    ] {
        let mut other = first;
        other[at] ^= change;
        assert!(!ending.ends(&bytes(&other)), "word {at} ^ {change:#x}");
    }
    // A page offset after an `adrp` of another register, or after no `adrp`,
    // is the function's own.
    assert_eq!(kept(Some(ADRP_X8), LDR_X9_X8), 0xffc0_03ff);
    assert_eq!(kept(Some(ADRP_X8 | 1), LDR_X9_X8), u32::MAX);
    assert_eq!(kept(Some(NOP), LDR_X9_X8), u32::MAX);
    assert_eq!(kept(None, LDR_X9_X8), u32::MAX);
}

#[test]
fn an_ending_is_found_at_the_end_only_and_never_past_the_start() {
    let code = bytes(&end(0x12, 0x5a0, 0x1234));
    let ending = Ending::of(&code, Fields::Placed);
    let mut longer = bytes(&[NOP; 6]);
    longer.extend_from_slice(&code);
    assert!(ending.ends(&longer));
    longer.extend_from_slice(&bytes(&[NOP]));
    assert!(!ending.ends(&longer));
    // The page's start, or no code at all, cuts it.
    assert!(!ending.ends(&code[4..]));
    assert!(!ending.ends(&[]));
}

/// The definition byte for byte, as a tool that finds a new build's functions
/// computes it.
#[test]
fn the_digest_is_its_definition() {
    let words = end(3, 0x5a, 7);
    let mut hashed = b"STELA-FP1".to_vec();
    hashed.extend_from_slice(&32u16.to_le_bytes());
    let masks = [
        0x9f00_001f,
        0xffc0_03ff,
        0x9f00_001f,
        0xffc0_03ff,
        0xfc00_0000,
        u32::MAX,
        u32::MAX,
        u32::MAX,
    ];
    for (word, kept) in words.into_iter().zip(masks) {
        hashed.extend_from_slice(&(word & kept).to_le_bytes());
        hashed.extend_from_slice(&kept.to_le_bytes());
    }
    let expected: [u8; 32] = Sha256::digest(&hashed).into();
    assert_eq!(digest(&bytes(&words), Fields::Placed), expected);
}

/// A guest of `code`: words from an address each.
fn guest<'a>(code: &'a [(u64, &'a [u32])]) -> impl FnMut(u64) -> Option<u32> + 'a {
    move |address| {
        code.iter().find_map(|(start, words)| {
            let at = address.checked_sub(*start)?;
            words.get((at / 4) as usize).copied()
        })
    }
}

/// `bl` at `from` to `to`.
fn bl(from: u64, to: u64) -> u32 {
    BL_NEXT | (to.wrapping_sub(from) / 4) as u32 & 0x03ff_ffff
}

#[test]
fn a_call_is_the_functions_when_it_reaches_its_pacibsp() {
    const FUNCTION: u64 = 0x4000;
    const RETURN: u64 = FUNCTION + 12;
    let function = [PACIBSP, NOP, NOP, RETAB];
    for caller in [0x1000, 0x9000] {
        let call = [bl(caller, FUNCTION)];
        assert_eq!(bl_target(caller, call[0]), Some(FUNCTION));
        let code: &[(u64, &[u32])] = &[(FUNCTION, &function), (caller, &call)];
        assert_eq!(
            calls_function_of(&mut guest(code), caller + 4, RETURN),
            Some(true)
        );
        // Not a return after the call.
        assert_ne!(
            calls_function_of(&mut guest(code), caller + 8, RETURN),
            Some(true)
        );
        assert_eq!(calls_function_of(&mut guest(code), 0, RETURN), Some(false));
        // The function cannot be read.
        assert_eq!(
            calls_function_of(&mut guest(&code[1..]), caller + 4, RETURN),
            None
        );
    }
    // A `b` is no call.
    assert_eq!(bl_target(0x1000, 0x1400_0000), None);
}

#[test]
fn a_call_of_another_function_is_not_recognized() {
    const RETURN: u64 = 0x4020;
    // Two functions: the `retab` ends the second.
    let functions = [PACIBSP, NOP, NOP, RETAB, PACIBSP, NOP, NOP, NOP, RETAB];
    let ask = |to: u64| {
        let call = [bl(0x1000, to)];
        let code: &[(u64, &[u32])] = &[(0x4000, &functions), (0x1000, &call)];
        calls_function_of(&mut guest(code), 0x1004, RETURN) == Some(true)
    };
    assert!(ask(0x4010));
    // The one before, which may tail-call it; past its `pacibsp`; past its
    // `retab`; and nowhere.
    for to in [0x4000, 0x4014, 0x4024, 0x8000] {
        assert!(!ask(to), "{to:#x}");
    }
}

#[test]
fn a_call_is_not_recognized_past_the_longest_function() {
    let caller = 0x1000;
    let entry = 0x4000;
    let mut read = |address: u64| match address {
        0x1000 => Some(bl(caller, entry)),
        0x4000 => Some(PACIBSP),
        _ => Some(NOP),
    };
    let mut ask = |bytes: u64| calls_function_of(&mut read, caller + 4, entry + bytes);
    assert_eq!(ask(FUNCTION_BYTES), Some(true));
    assert_eq!(ask(FUNCTION_BYTES + 4), Some(false));
}

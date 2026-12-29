use super::{COPY_LIMIT, FILL_LIMIT, memcpy, memmove, memset};
use core::{
    arch::asm,
    ffi::{c_int, c_long, c_void},
    ptr,
};

/// Bytes on both sides of a block that must stay as they were.
const GUARD: usize = 64;
const PAGE: usize = 4096;

/// Every length the register loop takes and well past it, then some that the
/// REP moves carry.
fn lengths() -> impl Iterator<Item = usize> {
    (0..=FILL_LIMIT + 76).chain([2047, 2048, 4095, 4096, 4099, 8191, 16384, 16391])
}

/// No byte equals its neighbours at any distance the routines move by.
fn pattern(len: usize, seed: usize) -> Vec<u8> {
    (0..len)
        .map(|at| ((at + seed).wrapping_mul(0x9e37_79b1) >> 13) as u8)
        .collect()
}

/// A buffer whose first byte is at a multiple of 16.
#[repr(align(16))]
struct Aligned([u8; 16384 + 256]);

impl Aligned {
    fn boxed() -> Box<Self> {
        Box::new(Self([0; 16384 + 256]))
    }
}

#[test]
fn a_copy_moves_every_length_between_every_alignment_and_nothing_beside_it() {
    let mut source = Aligned::boxed();
    let filled = pattern(source.0.len(), 7);
    source.0.copy_from_slice(&filled);
    let mut target = Aligned::boxed();
    for len in lengths() {
        for from in 0..16 {
            for to in 0..16 {
                let start = GUARD + to;
                let window = &mut target.0[..start + len + GUARD];
                window.fill(0xa5);
                // SAFETY: both blocks lie inside their own buffer.
                let returned = unsafe {
                    memcpy(
                        window.as_mut_ptr().add(start).cast(),
                        source.0.as_ptr().add(from).cast(),
                        len,
                    )
                };
                assert_eq!(returned.cast_const(), window[start..].as_ptr().cast());
                assert!(
                    window[start..start + len] == source.0[from..from + len],
                    "{len} bytes from {from} to {to}"
                );
                assert!(
                    window[..start]
                        .iter()
                        .chain(&window[start + len..])
                        .all(|byte| *byte == 0xa5),
                    "{len} bytes from {from} to {to} wrote beside the block"
                );
            }
        }
    }
    assert!(source.0[..] == filled[..], "a copy changed its source");
}

#[test]
fn a_move_keeps_an_overlapping_block_at_every_distance_in_both_directions() {
    let lengths = (0..=200)
        .chain([255, 256, 300, COPY_LIMIT - 1, COPY_LIMIT])
        .chain([COPY_LIMIT + 1, COPY_LIMIT + 9, 1100]);
    for len in lengths {
        let original = pattern(2 * GUARD + 2 * len + 8, len);
        for distance in 0..=len {
            for shift in [0, 3] {
                let low = GUARD + shift;
                let high = low + distance;
                for (from, to) in [(low, high), (high, low)] {
                    let mut moved = original.clone();
                    // SAFETY: both blocks lie inside `moved`.
                    let returned = unsafe {
                        let base = moved.as_mut_ptr();
                        memmove(base.add(to).cast(), base.add(from).cast(), len)
                    };
                    assert_eq!(returned.cast_const(), moved[to..].as_ptr().cast());
                    let mut expected = original.clone();
                    expected[to..to + len].copy_from_slice(&original[from..from + len]);
                    assert!(moved == expected, "{len} bytes from {from} to {to}");
                }
            }
        }
    }
}

#[test]
fn a_fill_takes_the_low_byte_of_its_value_and_writes_nothing_beside_the_block() {
    let mut target = Aligned::boxed();
    for len in lengths() {
        for to in 0..16 {
            for value in [0, 0x5a, 0xff, -1, 0x1234_5681, i32::MIN] {
                let start = GUARD + to;
                let window = &mut target.0[..start + len + GUARD];
                window.fill(0xa5);
                // SAFETY: the block lies inside `target`.
                let returned = unsafe { memset(window.as_mut_ptr().add(start).cast(), value, len) };
                assert_eq!(returned.cast_const(), window[start..].as_ptr().cast());
                assert!(
                    window[start..start + len]
                        .iter()
                        .all(|byte| *byte == value as u8),
                    "{len} bytes of {value:#x} at {to}"
                );
                assert!(
                    window[..start]
                        .iter()
                        .chain(&window[start + len..])
                        .all(|byte| *byte == 0xa5),
                    "{len} bytes at {to} wrote beside the block"
                );
            }
        }
    }
}

/// Pages with an unmapped one on both sides.
#[cfg(target_os = "linux")]
struct Island(*mut u8);

#[cfg(target_os = "linux")]
impl Island {
    const BYTES: usize = 5 * PAGE;

    fn new() -> Self {
        unsafe extern "C" {
            fn mmap(
                at: *mut c_void,
                len: usize,
                protection: c_int,
                flags: c_int,
                file: c_int,
                offset: c_long,
            ) -> *mut c_void;
            fn mprotect(at: *mut c_void, len: usize, protection: c_int) -> c_int;
        }
        // SAFETY: a fresh private anonymous mapping (0x22) without access,
        // whose inner pages then become readable and writable. It stays
        // mapped until the test process ends.
        unsafe {
            let base = mmap(ptr::null_mut(), Self::BYTES + 2 * PAGE, 0, 0x22, -1, 0);
            assert_ne!(base.addr(), usize::MAX, "mmap");
            let inner = base.byte_add(PAGE);
            assert_eq!(mprotect(inner, Self::BYTES, 3), 0, "mprotect");
            Self(inner.cast())
        }
    }

    /// The block's place at the island's first or last byte.
    fn block(&self, len: usize, last: bool) -> *mut c_void {
        let at = if last { Self::BYTES - len } else { 0 };
        // SAFETY: `len` is at most the island.
        unsafe { self.0.add(at).cast() }
    }
}

/// A touch outside a block faults here and ends the test process.
#[cfg(target_os = "linux")]
#[test]
fn a_block_beside_an_unmapped_page_is_reached_without_touching_that_page() {
    let (one, other) = (Island::new(), Island::new());
    for len in lengths() {
        for from_last in [false, true] {
            for to_last in [false, true] {
                let (from, to) = (one.block(len, from_last), other.block(len, to_last));
                // SAFETY: each block lies inside its island; the overlapping
                // moves stay in the one island they shift within.
                unsafe {
                    memset(from, len as i32, len);
                    memcpy(to, from, len);
                    memmove(from, to, len);
                    if len > 0 {
                        assert_eq!(*to.cast::<u8>().add(len - 1), len as u8);
                    }
                    let shorter = len.saturating_sub(5);
                    memmove(to.byte_add(len - shorter), to, shorter);
                    memmove(to, to.byte_add(len - shorter), shorter);
                }
            }
        }
    }
}

/// Call `routine` and return rsi, rdi and the flags as it leaves them, where
/// rsi held 0x51 and rdi 0xd1.
fn registers_after(routine: usize, to: *mut u8, second: usize, len: usize) -> (u64, u64, u64) {
    let (rsi, rdi, flags);
    // SAFETY: `routine` is one of the three, called by its convention with
    // its shadow space on an aligned stack and blocks the caller owns.
    unsafe {
        asm!(
            "push rbx",
            "mov rbx, rsp",
            "sub rsp, 48",
            "and rsp, -16",
            "call r11",
            "pushfq",
            "pop r9",
            "mov rsp, rbx",
            "pop rbx",
            inout("r11") routine => _,
            inout("rcx") to => _,
            inout("rdx") second => _,
            inout("r8") len => _,
            inout("rsi") 0x51_u64 => rsi,
            inout("rdi") 0xd1_u64 => rdi,
            out("r9") flags,
            out("rax") _,
            out("r10") _,
        );
    }
    (rsi, rdi, flags)
}

#[test]
fn a_caller_finds_its_registers_and_a_clear_direction_flag_on_return() {
    const DIRECTION: u64 = 1 << 10;
    let mut block = vec![0_u8; 4096];
    let base = block.as_mut_ptr();
    let forward = base.wrapping_add(1500);
    let backward = base.wrapping_add(3);
    for len in [
        0,
        1,
        8,
        31,
        32,
        200,
        COPY_LIMIT,
        COPY_LIMIT + 1,
        FILL_LIMIT,
        FILL_LIMIT + 1,
        1400,
    ] {
        for (routine, second) in [
            (memcpy as *const () as usize, forward.addr()),
            (memmove as *const () as usize, forward.addr()),
            (memmove as *const () as usize, base.addr()),
            (memset as *const () as usize, 0x5a),
        ] {
            let (rsi, rdi, flags) = registers_after(routine, backward, second, len);
            assert_eq!((rsi, rdi, flags & DIRECTION), (0x51, 0xd1, 0), "{len}");
        }
    }
}

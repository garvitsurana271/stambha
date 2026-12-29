//! The image's `memcpy`, `memmove` and `memset`, which every Rust, Linux and
//! Mesa caller in stela.efi reaches: rustc also turns a struct's copy into
//! such a call, as the soft-float target has no vector moves for it.
//!
//! `compiler_builtins` runs three REP string instructions on every call on
//! this target, about 50 cycles before the first byte on a Zen 3. These move
//! a short block through general registers and keep the REP quadword moves,
//! onto an aligned destination, for a long one.
//!
//! They hold what those did for memory another processor or a device reads:
//!
//! - each byte is loaded once and stored once, so a ring entry whose owner
//!   bit the other side already took back is never written again;
//! - a forward copy stores in ascending order;
//! - an aligned 2, 4 or 8 byte block moves in one access;
//! - nothing outside the block is touched.
//!
//! No vector register is used (the guest's may be live in them), no stack
//! and no direction flag, so they serve before the heap exists and in an
//! interrupt handler. They are assembly so that the compiler cannot
//! recognize a loop in them as the very call it implements.
//!
//! `extern "win64"` is the UEFI target's C convention, named so that the host
//! tests run these same bodies. Only the UEFI image exports the C names.

#![cfg_attr(
    target_os = "uefi",
    expect(
        invalid_runtime_symbol_definitions,
        reason = "win64 is this target's C convention"
    )
)]

use core::{arch::naked_asm, ffi::c_void};

/// The longest block [`memcpy`]'s register loop takes. The REP moves start
/// slower and run faster: on a Zen 3 they win from about 700 bytes.
const COPY_LIMIT: usize = 640;

/// As [`COPY_LIMIT`], for [`memset`], whose loop has nothing to load.
const FILL_LIMIT: usize = 1024;

/// Copy `len` bytes from `source` to `destination` and return `destination`.
///
/// # Safety
/// As C's `memcpy`. A `destination` below an overlapping `source` also works,
/// which [`memmove`] uses.
#[cfg_attr(target_os = "uefi", unsafe(no_mangle))]
#[unsafe(naked)]
pub unsafe extern "win64" fn memcpy(
    destination: *mut c_void,
    source: *const c_void,
    len: usize,
) -> *mut c_void {
    naked_asm!(
        "mov rax, rcx",
        "cmp r8, 32",
        "jb 3f",
        "cmp r8, {limit}",
        "ja 9f",
        ".p2align 4",
        // 32 bytes a turn; r8 keeps the rest.
        "2:",
        "mov r9, [rdx]",
        "mov r10, [rdx + 8]",
        "mov [rcx], r9",
        "mov [rcx + 8], r10",
        "mov r9, [rdx + 16]",
        "mov r10, [rdx + 24]",
        "mov [rcx + 16], r9",
        "mov [rcx + 24], r10",
        "add rdx, 32",
        "add rcx, 32",
        "sub r8, 32",
        "cmp r8, 32",
        "jae 2b",
        // Under 32 bytes: one move for each bit of the length.
        "3:",
        "test r8b, 16",
        "jz 4f",
        "mov r9, [rdx]",
        "mov r10, [rdx + 8]",
        "mov [rcx], r9",
        "mov [rcx + 8], r10",
        "add rdx, 16",
        "add rcx, 16",
        "4:",
        "test r8b, 8",
        "jz 5f",
        "mov r9, [rdx]",
        "mov [rcx], r9",
        "add rdx, 8",
        "add rcx, 8",
        "5:",
        "test r8b, 7",
        "jnz 6f",
        "ret",
        "6:",
        "test r8b, 4",
        "jz 7f",
        "mov r9d, [rdx]",
        "mov [rcx], r9d",
        "add rdx, 4",
        "add rcx, 4",
        "7:",
        "test r8b, 2",
        "jz 8f",
        "movzx r9d, word ptr [rdx]",
        "mov [rcx], r9w",
        "add rdx, 2",
        "add rcx, 2",
        "8:",
        "test r8b, 1",
        "jz 20f",
        "movzx r9d, byte ptr [rdx]",
        "mov [rcx], r9b",
        "20:",
        "ret",
        // A long block: bytes up to an aligned destination, then quadwords.
        "9:",
        "test cl, 7",
        "jz 21f",
        "movzx r9d, byte ptr [rdx]",
        "mov [rcx], r9b",
        "inc rdx",
        "inc rcx",
        "dec r8",
        "jmp 9b",
        // rsi and rdi are the caller's: r10 and r11 keep them.
        "21:",
        "mov r10, rsi",
        "mov r11, rdi",
        "mov rsi, rdx",
        "mov rdi, rcx",
        "mov rcx, r8",
        "shr rcx, 3",
        "rep movsq",
        "mov rdx, rsi",
        "mov rcx, rdi",
        "mov rsi, r10",
        "mov rdi, r11",
        "jmp 5b",
        limit = const COPY_LIMIT,
    )
}

/// Copy `len` bytes from `source` to `destination`, which may overlap, and
/// return `destination`.
///
/// # Safety
/// As C's `memmove`.
#[cfg_attr(target_os = "uefi", unsafe(no_mangle))]
#[unsafe(naked)]
pub unsafe extern "win64" fn memmove(
    destination: *mut c_void,
    source: *const c_void,
    len: usize,
) -> *mut c_void {
    naked_asm!(
        // Only a destination inside the source has to go from the end.
        "mov rax, rcx",
        "sub rax, rdx",
        "cmp rax, r8",
        "jae {forward}",
        "mov rax, rcx",
        "add rdx, r8",
        "add rcx, r8",
        "cmp r8, 32",
        "jb 3f",
        ".p2align 4",
        "2:",
        "mov r9, [rdx - 8]",
        "mov r10, [rdx - 16]",
        "mov [rcx - 8], r9",
        "mov [rcx - 16], r10",
        "mov r9, [rdx - 24]",
        "mov r10, [rdx - 32]",
        "mov [rcx - 24], r9",
        "mov [rcx - 32], r10",
        "sub rdx, 32",
        "sub rcx, 32",
        "sub r8, 32",
        "cmp r8, 32",
        "jae 2b",
        "3:",
        "test r8b, 16",
        "jz 4f",
        "mov r9, [rdx - 8]",
        "mov r10, [rdx - 16]",
        "mov [rcx - 8], r9",
        "mov [rcx - 16], r10",
        "sub rdx, 16",
        "sub rcx, 16",
        "4:",
        "test r8b, 8",
        "jz 5f",
        "mov r9, [rdx - 8]",
        "mov [rcx - 8], r9",
        "sub rdx, 8",
        "sub rcx, 8",
        "5:",
        "test r8b, 7",
        "jnz 6f",
        "ret",
        "6:",
        "test r8b, 4",
        "jz 7f",
        "mov r9d, [rdx - 4]",
        "mov [rcx - 4], r9d",
        "sub rdx, 4",
        "sub rcx, 4",
        "7:",
        "test r8b, 2",
        "jz 8f",
        "movzx r9d, word ptr [rdx - 2]",
        "mov [rcx - 2], r9w",
        "sub rdx, 2",
        "sub rcx, 2",
        "8:",
        "test r8b, 1",
        "jz 9f",
        "movzx r9d, byte ptr [rdx - 1]",
        "mov [rcx - 1], r9b",
        "9:",
        "ret",
        forward = sym memcpy,
    )
}

/// Fill `len` bytes at `destination` with the low byte of `value` and return
/// `destination`.
///
/// # Safety
/// As C's `memset`.
#[cfg_attr(target_os = "uefi", unsafe(no_mangle))]
#[unsafe(naked)]
pub unsafe extern "win64" fn memset(
    destination: *mut c_void,
    value: i32,
    len: usize,
) -> *mut c_void {
    naked_asm!(
        "mov rax, rcx",
        "movzx edx, dl",
        "movabs r9, 0x0101010101010101",
        "imul rdx, r9",
        "cmp r8, 32",
        "jb 3f",
        "cmp r8, {limit}",
        "ja 9f",
        ".p2align 4",
        "2:",
        "mov [rcx], rdx",
        "mov [rcx + 8], rdx",
        "mov [rcx + 16], rdx",
        "mov [rcx + 24], rdx",
        "add rcx, 32",
        "sub r8, 32",
        "cmp r8, 32",
        "jae 2b",
        "3:",
        "test r8b, 16",
        "jz 4f",
        "mov [rcx], rdx",
        "mov [rcx + 8], rdx",
        "add rcx, 16",
        "4:",
        "test r8b, 8",
        "jz 5f",
        "mov [rcx], rdx",
        "add rcx, 8",
        "5:",
        "test r8b, 7",
        "jnz 6f",
        "ret",
        "6:",
        "test r8b, 4",
        "jz 7f",
        "mov [rcx], edx",
        "add rcx, 4",
        "7:",
        "test r8b, 2",
        "jz 8f",
        "mov [rcx], dx",
        "add rcx, 2",
        "8:",
        "test r8b, 1",
        "jz 20f",
        "mov [rcx], dl",
        "20:",
        "ret",
        "9:",
        "test cl, 7",
        "jz 21f",
        "mov [rcx], dl",
        "inc rcx",
        "dec r8",
        "jmp 9b",
        "21:",
        "mov r10, rax",
        "mov r11, rdi",
        "mov rax, rdx",
        "mov rdi, rcx",
        "mov rcx, r8",
        "shr rcx, 3",
        "rep stosq",
        "mov rcx, rdi",
        "mov rdi, r11",
        "mov rax, r10",
        "jmp 5b",
        limit = const FILL_LIMIT,
    )
}

#[cfg(test)]
mod tests;

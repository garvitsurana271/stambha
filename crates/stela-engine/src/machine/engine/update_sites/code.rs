//! Recognizing Apple's code without keeping any of it: digests of its words,
//! and the shape of a call.
//!
//! The linker places a few fields of an instruction, and they move with any
//! change elsewhere in the image: a `bl`'s target, an `adrp`'s page and the
//! page offset the instruction after it adds. A digest leaves those out
//! ([`Fields::Placed`]), so that it names the same function in another build,
//! or keeps every bit ([`Fields::Exact`]) and names one build's copy.
//!
//! ```text
//! digest = SHA-256("STELA-FP1" ‖ LE16(bytes) ‖ Σ LE32(wᵢ & mᵢ) ‖ LE32(mᵢ))
//! ```
//!
//! The mask is hashed with the word, so a word masked in one image and whole
//! in another cannot collide, and the length pins the extent.
use super::super::INSTRUCTION;
use stela_crypto::Sha256;
use stela_crypto::digest::Digest as _;

/// `retab`.
pub(super) const RETAB: u32 = 0xd65f_0fff;
/// `blraaz x8`.
pub(super) const BLRAAZ_X8: u32 = 0xd63f_091f;
/// `pacibsp`: a function that signs its return address starts with it.
pub(super) const PACIBSP: u32 = 0xd503_237f;

/// Whether a site may be at `word`.
pub(super) fn ends_in(word: u32) -> bool {
    word == RETAB || word == BLRAAZ_X8
}

/// The most bytes an [`Ending`] covers.
pub(super) const ENDING_BYTES: usize = 64;
/// The bytes at an ending's end its quick hash covers.
const QUICK_BYTES: usize = 16;
/// The most bytes from a function's entry to its site a caller's shape check
/// accepts: the sites with callers are in small functions.
pub(super) const FUNCTION_BYTES: u64 = 0x1000;

/// `bl`.
const BL: u32 = 0x9400_0000;
const BL_MASK: u32 = 0xfc00_0000;
/// `adrp`; and its opcode bits and destination register.
const ADRP: u32 = 0x9000_0000;
const ADRP_MASK: u32 = 0x9f00_0000;
const ADRP_KEPT: u32 = 0x9f00_001f;
/// `ldr Xt, [Xn, #imm]` (unsigned offset) and `add Xd, Xn, #imm`
/// (unshifted): the forms that add the page offset to an `adrp`'s page.
const LDR_X_IMMEDIATE: u32 = 0xf940_0000;
const ADD_X_IMMEDIATE: u32 = 0x9100_0000;
const PAGE_OFFSET_FORM: u32 = 0xffc0_0000;
/// Everything but the 12-bit immediate.
const PAGE_OFFSET_KEPT: u32 = 0xffc0_03ff;

/// Which bits of the code a digest keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fields {
    /// Every one.
    Exact,
    /// All but those the linker places ([`kept`]).
    Placed,
}

/// The bits of `word` the linker did not place, given the word before it: of
/// a `bl`, its opcode; of an `adrp`, its opcode and register; of an `ldr` or
/// `add` whose base is the register the `adrp` just before it set, all but
/// its immediate. Every other word whole.
fn kept(previous: Option<u32>, word: u32) -> u32 {
    if word & BL_MASK == BL {
        return BL_MASK;
    }
    if word & ADRP_MASK == ADRP {
        return ADRP_KEPT;
    }
    let base = (word >> 5) & 0x1f;
    match previous {
        Some(adrp)
            if adrp & ADRP_MASK == ADRP
                && adrp & 0x1f == base
                && matches!(word & PAGE_OFFSET_FORM, LDR_X_IMMEDIATE | ADD_X_IMMEDIATE) =>
        {
            PAGE_OFFSET_KEPT
        }
        _ => u32::MAX,
    }
}

/// A digest, fed one word at a time.
pub(super) struct Hasher {
    sha: Sha256,
    fields: Fields,
    previous: Option<u32>,
}

impl Hasher {
    pub(super) fn new(bytes: u16, fields: Fields) -> Self {
        let mut sha = Sha256::new();
        sha.update(b"STELA-FP1");
        sha.update(bytes.to_le_bytes());
        Self {
            sha,
            fields,
            previous: None,
        }
    }

    pub(super) fn word(&mut self, word: u32) {
        let kept = match self.fields {
            Fields::Exact => u32::MAX,
            Fields::Placed => kept(self.previous, word),
        };
        self.sha.update((word & kept).to_le_bytes());
        self.sha.update(kept.to_le_bytes());
        self.previous = Some(word);
    }

    pub(super) fn finish(self) -> [u8; 32] {
        self.sha.finalize().into()
    }
}

/// The digest of all of `code`.
pub(super) fn digest(code: &[u8], fields: Fields) -> [u8; 32] {
    let mut hasher = Hasher::new(code.len() as u16, fields);
    for word in code.as_chunks::<4>().0 {
        hasher.word(u32::from_le_bytes(*word));
    }
    hasher.finish()
}

/// 64 hex digits as 32 bytes, at compile time.
pub(super) const fn hex(text: &[u8; 64]) -> [u8; 32] {
    const fn nibble(digit: u8) -> u8 {
        match digit {
            b'0'..=b'9' => digit - b'0',
            b'a'..=b'f' => digit - b'a' + 10,
            _ => panic!("not a lower-case hex digit"),
        }
    }
    let mut bytes = [0; 32];
    let mut at = 0;
    while at < 32 {
        bytes[at] = nibble(text[2 * at]) << 4 | nibble(text[2 * at + 1]);
        at += 1;
    }
    bytes
}

/// The code that ends in a site's word: its length, the digest of it, and a
/// quick hash of its last words that turns almost all other code away before
/// anything is digested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ending {
    bytes: u8,
    fields: Fields,
    quick: u64,
    digest: [u8; 32],
}

impl Ending {
    /// An ending a table holds; a length no ending has stops the build.
    pub(super) const fn new(bytes: u8, fields: Fields, quick: u64, digest: &[u8; 64]) -> Self {
        assert!(
            bytes as usize >= QUICK_BYTES + 4
                && bytes as usize <= ENDING_BYTES
                && bytes.is_multiple_of(4),
            "an ending is whole words, longer than its quick hash"
        );
        Self {
            bytes,
            fields,
            quick,
            digest: hex(digest),
        }
    }

    /// The ending `code` is.
    #[cfg(test)]
    pub(super) fn of(code: &[u8], fields: Fields) -> Self {
        assert!(
            code.len() > QUICK_BYTES && code.len() <= ENDING_BYTES && code.len().is_multiple_of(4)
        );
        Self {
            bytes: code.len() as u8,
            fields,
            quick: quick(code, fields),
            digest: digest(code, fields),
        }
    }

    /// Whether `code` ends with it.
    pub(super) fn ends(&self, code: &[u8]) -> bool {
        code.len()
            .checked_sub(usize::from(self.bytes))
            .map(|start| &code[start..])
            .is_some_and(|code| {
                quick(code, self.fields) == self.quick && digest(code, self.fields) == self.digest
            })
    }
}

/// The FNV-1a hash of the last [`QUICK_BYTES`] of `code`, longer than them,
/// their kept bits only.
fn quick(code: &[u8], fields: Fields) -> u64 {
    let words = code[code.len() - QUICK_BYTES - 4..].as_chunks::<4>().0;
    let word = |at: usize| u32::from_le_bytes(words[at]);
    (1..words.len())
        .flat_map(|at| {
            let kept = match fields {
                Fields::Exact => u32::MAX,
                Fields::Placed => kept(Some(word(at - 1)), word(at)),
            };
            (word(at) & kept).to_le_bytes()
        })
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

/// Where the `bl` `word` at `address` branches.
pub(super) fn bl_target(address: u64, word: u32) -> Option<u64> {
    // imm26, bits 25:0, times four and sign-extended.
    (word & BL_MASK == BL).then(|| address.wrapping_add_signed((((word << 6) as i32) >> 4) as i64))
}

/// Whether the `bl` just before `returns` called the function whose `retab`
/// is at `retab`, `read` giving the guest's words: the `bl`'s target is a
/// `pacibsp` at most [`FUNCTION_BYTES`] before the `retab`, with no other
/// `pacibsp` between. A caller whose `bl` reached the function through
/// another one's tail call or a stub is not recognized, nor one of a
/// function whose entry is not its `pacibsp`. `None` when a word needed cannot
/// be read.
pub(super) fn calls_function_of(
    read: &mut impl FnMut(u64) -> Option<u32>,
    returns: u64,
    retab: u64,
) -> Option<bool> {
    let Some(call) = returns.checked_sub(INSTRUCTION) else {
        return Some(false);
    };
    let Some(target) = bl_target(call, read(call)?) else {
        return Some(false);
    };
    if target >= retab || retab - target > FUNCTION_BYTES || read(target)? != PACIBSP {
        return Some(false);
    }
    for address in (target + INSTRUCTION..retab).step_by(INSTRUCTION as usize) {
        if read(address)? == PACIBSP {
            return Some(false);
        }
    }
    Some(true)
}

#[cfg(test)]
mod tests;

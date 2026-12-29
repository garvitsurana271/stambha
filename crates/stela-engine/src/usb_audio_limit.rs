//! macOS's `usbaudiod` (the USB audio driver, a user process) pairs USB
//! frame numbers with host time, and drops every pair whose round trip into
//! the kernel took more than 80 us ("preemption limit exceeded"). Translated,
//! that round trip took 90-330 us on an i5-10210U, so every pair was dropped,
//! `start_io` failed with 'what' and no app played through Stela USB Audio.
//!
//! The limit is built inline as `mov wN, #0x3880; movk wN, #0x1, lsl #16`
//! (80000 ns), then converted by the cached timebase, which starts with a
//! 32-bit `ldp` and `cmp`. Reading code to translate, the engine takes the
//! pair as 5000000 ns where one fetch page holds it followed by any 32-bit
//! `ldp` (signed offset) and any 32-bit register `cmp`: their registers are
//! not checked, and neither is the program. Guest memory is never written, so
//! macOS's pages stay as signed.

const MOVZ_W: u32 = 0x5280_0000;
const MOVK_W_16: u32 = 0x72a0_0000;
const RD: u32 = 0x1f;
/// 80000 = 0x1_3880.
const OLD_LOW: u32 = 0x3880;
const OLD_HIGH: u32 = 0x0001;
/// 5000000 = 0x4C_4B40.
const NEW_LOW: u32 = 0x4b40;
const NEW_HIGH: u32 = 0x004c;
/// The page a block's code is read from and invalidated by.
const FETCH_PAGE: u64 = 4096;

fn mov(low: u32, rd: u32) -> u32 {
    MOVZ_W | (low << 5) | rd
}
fn movk(high: u32, rd: u32) -> u32 {
    MOVK_W_16 | (high << 5) | rd
}
/// LDP (32-bit, signed offset).
fn is_ldp_w(word: u32) -> bool {
    word & 0xffc0_0000 == 0x2940_0000
}
/// CMP wA, wB (SUBS WZR, shifted register).
fn is_cmp_w(word: u32) -> bool {
    word & 0xff20_001f == 0x6b00_001f
}

/// Whether `words` (at least four) start with the limit's pattern; the
/// register it builds.
fn matches(words: [u32; 4]) -> Option<u32> {
    let rd = words[0] & RD;
    (words[0] == mov(OLD_LOW, rd)
        && words[1] == movk(OLD_HIGH, rd)
        && is_ldp_w(words[2])
        && is_cmp_w(words[3]))
    .then_some(rd)
}

/// Raise every limit wholly in `source`, a run of little-endian instruction
/// words.
fn fix(source: &mut [u8]) {
    let count = source.len() / 4;
    if count < 4 {
        return;
    }
    let word = |source: &[u8], i: usize| {
        u32::from_le_bytes(source[i * 4..i * 4 + 4].try_into().expect("a word"))
    };
    for i in 0..=count - 4 {
        if word(source, i) & !RD != mov(OLD_LOW, 0) {
            continue;
        }
        let words = [
            word(source, i),
            word(source, i + 1),
            word(source, i + 2),
            word(source, i + 3),
        ];
        if let Some(rd) = matches(words) {
            source[i * 4..i * 4 + 4].copy_from_slice(&mov(NEW_LOW, rd).to_le_bytes());
            source[i * 4 + 4..i * 4 + 8].copy_from_slice(&movk(NEW_HIGH, rd).to_le_bytes());
        }
    }
}

/// Raise every limit in `source`, the guest's bytes at `physical`, with `read`
/// giving those around it: a limit across either end is raised as its whole
/// is, so a run's words do not depend on where the run was cut in its page.
pub fn fix_at(source: &mut [u8], physical: u64, read: &mut dyn FnMut(u64, &mut [u8]) -> bool) {
    fix(source);
    let count = source.len() / 4;
    // Only a limit's first two words change, and `fix` saw every limit whose
    // four words are here: what is left is the first word and the last three.
    for i in (0..count).filter(|&i| i == 0 || i + 3 >= count) {
        let at = i * 4;
        let word = u32::from_le_bytes(source[at..at + 4].try_into().expect("a word"));
        let fixed = fix_word(word, physical.wrapping_add(at as u64), read);
        source[at..at + 4].copy_from_slice(&fixed.to_le_bytes());
    }
}

/// The word one instruction executes as, read alone: `word` at `physical`,
/// with `read` giving the guest's bytes around it.
pub fn fix_word(word: u32, physical: u64, read: &mut dyn FnMut(u64, &mut [u8]) -> bool) -> u32 {
    let low = word & !RD == mov(OLD_LOW, 0);
    let high = word & !RD == movk(OLD_HIGH, 0);
    if !low && !high {
        return word;
    }
    let start = if low {
        physical
    } else {
        physical.wrapping_sub(4)
    };
    // A write to the next page would not discard this one's blocks.
    if start / FETCH_PAGE != start.wrapping_add(15) / FETCH_PAGE {
        return word;
    }
    let mut bytes = [0u8; 16];
    if !read(start, &mut bytes) {
        return word;
    }
    let before = bytes;
    fix(&mut bytes);
    if bytes == before {
        return word;
    }
    let at = if low { 0 } else { 4 };
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("a word"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(words: &[u32]) -> alloc::vec::Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn the_limit_before_its_timebase_conversion_is_raised() {
        // The words usbaudiod has here in 26B123 (27.2).
        let mut source = bytes(&[0x52871008, 0x72a00028, 0x29402ac9, 0x6b0a013f, 0x9ba87d4a]);
        fix(&mut source);
        assert_eq!(
            &source[..8],
            &bytes(&[mov(NEW_LOW, 8), movk(NEW_HIGH, 8)])[..]
        );
        assert_eq!(
            &source[8..],
            &bytes(&[0x29402ac9, 0x6b0a013f, 0x9ba87d4a])[..]
        );
    }

    #[test]
    fn another_use_of_80000_keeps_its_words() {
        let original = bytes(&[0x52871008, 0x72a00028, 0xd65f03c0, 0x6b0a013f]);
        let mut source = original.clone();
        fix(&mut source);
        assert_eq!(source, original);
    }
    #[test]
    fn a_word_read_alone_executes_as_it_does_in_its_run() {
        const BASE: u64 = 0x4048;
        let words = [0x52871008, 0x72a00028, 0x29402ac9, 0x6b0a013f];
        let memory = bytes(&words);
        let mut read = |at: u64, buffer: &mut [u8]| {
            let start = (at - BASE) as usize;
            buffer.copy_from_slice(&memory[start..start + buffer.len()]);
            true
        };
        assert_eq!(fix_word(words[0], BASE, &mut read), mov(NEW_LOW, 8));
        assert_eq!(fix_word(words[1], BASE + 4, &mut read), movk(NEW_HIGH, 8));
        assert_eq!(fix_word(words[2], BASE + 8, &mut read), words[2]);
    }

    #[test]
    fn a_limit_cut_by_the_end_of_its_run_is_raised_as_the_whole_is() {
        const BASE: u64 = 0x4048;
        let raw = bytes(&[
            0xd503201f, 0x52871008, 0x72a00028, 0x29402ac9, 0x6b0a013f, 0xd503201f,
        ]);
        let mut whole = raw.clone();
        fix(&mut whole);
        assert_ne!(whole, raw);
        // Every run of the words, single instructions included.
        for start in 0..6 {
            for end in start + 1..=6 {
                let mut run = raw[start * 4..end * 4].to_vec();
                fix_at(&mut run, BASE + start as u64 * 4, &mut |at, buffer| {
                    let from = (at - BASE) as usize;
                    buffer.copy_from_slice(&raw[from..from + buffer.len()]);
                    true
                });
                assert_eq!(run, whole[start * 4..end * 4], "words {start}..{end}");
            }
        }
    }

    #[test]
    fn a_limit_across_two_fetch_pages_keeps_its_words() {
        let mut run = bytes(&[0x52871008]);
        let original = run.clone();
        fix_at(&mut run, 0x6ffc, &mut |_, _| panic!("read past the page"));
        assert_eq!(run, original);
    }
}

//! The program's name at the start of its own lines in the boot log and on
//! the screen: each boot's marker line (`=== STAMBHA BOOT 12 === ...`) and
//! the lines a boot ends with (`STAMBHA FATAL ...`, `STAMBHA STOPPED
//! code=...`, `STAMBHA RESTART code=...`).
//!
//! Builds before the rename wrote `STELA` there. A stick's log keeps the
//! lines of every build that started from it, and a PC's firmware keeps the
//! stop record an older build left, so every reader of these lines takes
//! both names: a newer build finds the stop or the end an older boot wrote,
//! and `stambha log` reads an older stick's log as before.

use alloc::vec::Vec;

/// The name this build's lines start with.
pub const PROGRAM: &str = "STAMBHA";
/// The name the lines of builds before the rename start with.
pub const OLDER_PROGRAM: &str = "STELA";
/// Both names, this build's first.
pub const PROGRAMS: [&str; 2] = [PROGRAM, OLDER_PROGRAM];

/// What this build's marker line of each boot in the log starts with.
pub const BOOT_MARKER: &str = "=== STAMBHA BOOT ";
/// What the marker line of a boot of a build before the rename starts with.
pub const OLDER_BOOT_MARKER: &str = "=== STELA BOOT ";
/// Both markers, this build's first.
pub const BOOT_MARKERS: [&str; 2] = [BOOT_MARKER, OLDER_BOOT_MARKER];

/// `line` past the boot marker it starts with, of either name: the boot's
/// number and the rest of its marker line.
pub fn after_boot_marker(line: &str) -> Option<&str> {
    BOOT_MARKERS
        .iter()
        .find_map(|marker| line.strip_prefix(marker))
}

/// [`after_boot_marker`] for bytes.
pub fn after_boot_marker_bytes(line: &[u8]) -> Option<&[u8]> {
    BOOT_MARKERS
        .iter()
        .find_map(|marker| line.strip_prefix(marker.as_bytes()))
}

/// Where the last boot marker in `text`, of either name, starts.
pub fn last_boot_marker(text: &str) -> Option<usize> {
    BOOT_MARKERS
        .iter()
        .filter_map(|marker| text.rfind(marker))
        .max()
}

/// `text` cut at each boot marker of either name, as [`str::split`] cuts at
/// one: the text before the first marker, then each boot's text after its
/// marker.
pub fn split_boots(text: &str) -> Vec<&str> {
    let mut cuts: Vec<(usize, usize)> = BOOT_MARKERS
        .iter()
        .flat_map(|marker| text.match_indices(marker))
        .map(|(at, marker)| (at, at + marker.len()))
        .collect();
    cuts.sort_unstable();
    let mut parts = Vec::with_capacity(cuts.len() + 1);
    let mut from = 0;
    for (at, end) in cuts {
        parts.push(&text[from..at]);
        from = end;
    }
    parts.push(&text[from..]);
    parts
}

/// `line` past `<name> <words>` at its start, of either name: the reason
/// after `STAMBHA FATAL ` or `STELA FATAL ` for `words` `FATAL `.
pub fn after_own<'a>(line: &'a str, words: &str) -> Option<&'a str> {
    PROGRAMS.iter().find_map(|name| {
        line.strip_prefix(name)?
            .strip_prefix(' ')?
            .strip_prefix(words)
    })
}

/// The text after the first `<name> <words>` in `line`, of either name,
/// wherever it is in the line.
pub fn after_own_within<'a>(line: &'a str, words: &str) -> Option<&'a str> {
    if words.is_empty() {
        return None;
    }
    line.match_indices(words).find_map(|(at, _)| {
        let before = line[..at].strip_suffix(' ')?;
        PROGRAMS
            .iter()
            .any(|name| before.ends_with(name))
            .then(|| &line[at + words.len()..])
    })
}

/// Whether `line` holds `<name> <words>`, of either name.
pub fn holds_own(line: &str, words: &str) -> bool {
    after_own_within(line, words).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_of_either_name_gives_its_boot() {
        assert_eq!(
            after_boot_marker("=== STAMBHA BOOT 12 === version=0.6.5"),
            Some("12 === version=0.6.5")
        );
        assert_eq!(after_boot_marker("=== STELA BOOT 7 ==="), Some("7 ==="));
        assert_eq!(after_boot_marker("=== BOOT 7 ==="), None);
        assert_eq!(
            after_boot_marker_bytes(b"=== STELA BOOT 3 ===\n"),
            Some(&b"3 ===\n"[..])
        );
    }

    #[test]
    fn a_log_with_both_names_parts_at_every_marker() {
        let text = "cut\n=== STELA BOOT 1 ===\nold\n=== STAMBHA BOOT 2 ===\nnew\n\
                    === STELA BOOT 3 ===\nold again\n";
        assert_eq!(
            split_boots(text),
            [
                "cut\n",
                "1 ===\nold\n",
                "2 ===\nnew\n",
                "3 ===\nold again\n"
            ]
        );
        assert_eq!(split_boots("no marker"), ["no marker"]);
        assert_eq!(last_boot_marker(text), text.find("=== STELA BOOT 3"));
        let newer = "=== STELA BOOT 1 ===\nx\n=== STAMBHA BOOT 2 ===\ny\n";
        assert_eq!(last_boot_marker(newer), newer.find("=== STAMBHA"));
        assert_eq!(last_boot_marker("nothing"), None);
    }

    #[test]
    fn an_own_line_of_either_name_is_read() {
        assert_eq!(
            after_own("STAMBHA FATAL the GPU", "FATAL "),
            Some("the GPU")
        );
        assert_eq!(after_own("STELA FATAL the GPU", "FATAL "), Some("the GPU"));
        assert_eq!(after_own("XSTELA FATAL the GPU", "FATAL "), None);
        assert_eq!(
            after_own_within("[  1.0] STELA STOPPED code=0x11", "STOPPED code="),
            Some("0x11")
        );
        assert_eq!(
            after_own_within("[  1.0] STAMBHA RESTART code=0x5", "RESTART code="),
            Some("0x5")
        );
        assert!(holds_own(
            "GUEST| x STAMBHA POWER-OFF code=0x6",
            "POWER-OFF code="
        ));
        assert!(!holds_own("POWER-OFF code=0x6", "POWER-OFF code="));
        assert!(!holds_own("ANOTHER POWER-OFF code=0x6", "POWER-OFF code="));
        assert!(!holds_own("STELA RESTART", ""));
    }
}

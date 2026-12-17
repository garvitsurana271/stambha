//! Which file a boot's translator takes for its pack when the store holds
//! none of its own.
//!
//! `stela` preallocates `spare.bin` for the next translator's first boot,
//! which renames it to its pack's name and writes it. Setup prepares the
//! next spare whenever it publishes the store, so a boot between two
//! publishes — a new `stela.efi` written over the last one without
//! `stela repair` — finds no spare of its own. It can take another
//! translator's pack instead: the store keeps the running `stela.efi`'s
//! pack alone, so every other pack is one setup's next publish removes, and
//! its records are ones this translator cannot use. The boot never grows a
//! file, the firmware writing every byte of one for minutes over USB, so
//! taking a file that already holds the bound's bytes is the only way to
//! save that boot's translations.

use alloc::{string::String, vec::Vec};

/// The extension of a pack file, and the blank pack file `stela`
/// preallocates beside the packs.
///
/// A pack is named by the first four bytes of its translator id in hex and
/// the extension (`07070707.pak`), an 8.3 name `stela.efi`'s own FAT32
/// reader finds after boot services end.
pub const PACK_EXTENSION: &str = "pak";
pub const SPARE: &str = "spare.bin";
/// The hex digits a pack's name holds: four bytes of a translator id.
const NAME_DIGITS: usize = 8;

/// The file a translator with no pack of its own takes, as the store's
/// directory lists it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Adopted<'a> {
    /// The blank spare `stela` preallocated: taken first, as it holds
    /// nothing to lose.
    Spare(&'a str),
    /// Another translator's pack, whose records this translator cannot use
    /// and which setup's next publish removes.
    Other(&'a str),
}

impl<'a> Adopted<'a> {
    /// The name as the directory lists it.
    pub fn name(self) -> &'a str {
        match self {
            Self::Spare(name) | Self::Other(name) => name,
        }
    }
}

/// The name among `files` that a translator whose pack is `ours` takes:
/// the spare, else another translator's pack, else `None` when the store
/// holds neither. `files` holds the store's regular files' names; names
/// compare as FAT's do, without case.
pub fn adoption<'a>(ours: &str, files: &'a [String]) -> Option<Adopted<'a>> {
    adoptions(ours, files).into_iter().next()
}

/// Every file among `files` that a translator whose pack is `ours` may
/// take, in the order to try them: the spare first, then every other
/// translator's pack. If renaming the preferred file is refused, a later
/// one can still be taken while `ours` is absent.
pub fn adoptions<'a>(ours: &str, files: &'a [String]) -> Vec<Adopted<'a>> {
    let mut spare = None;
    let mut others = Vec::new();
    for file in files {
        if file.eq_ignore_ascii_case(SPARE) {
            spare = Some(file.as_str());
        } else if is_pack_of_another(file, ours) {
            others.push(file.as_str());
        }
    }
    spare
        .map(Adopted::Spare)
        .into_iter()
        .chain(others.into_iter().map(Adopted::Other))
        .collect()
}

/// Whether `name` is a pack file for a translator whose pack name is
/// `ours`: `NNNNNNNN.pak` of eight hex digits, and not `ours`.
fn is_pack_of_another(name: &str, ours: &str) -> bool {
    if name.eq_ignore_ascii_case(ours) {
        return false;
    }
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    stem.len() == NAME_DIGITS
        && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
        && extension.eq_ignore_ascii_case(PACK_EXTENSION)
}

/// The names of the store's regular files, as its directory lists them,
/// for [`adoption`].
pub fn names(files: impl IntoIterator<Item = (String, bool)>) -> Vec<String> {
    files
        .into_iter()
        .filter(|(_, directory)| !directory)
        .map(|(name, _)| name)
        .collect()
}

/// The names of the store's regular files that hold at least `bound` bytes,
/// as its directory lists them, for [`adoption`]. A shorter file cannot be
/// the writable pack it would be renamed to, so taking it would only block
/// the translator's own name.
pub fn names_for_bound(
    files: impl IntoIterator<Item = (String, bool, u64)>,
    bound: u64,
) -> Vec<String> {
    files
        .into_iter()
        .filter(|(_, directory, size)| !directory && *size >= bound)
        .map(|(name, _, _)| name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    /// The store's names, as the boot hands them to [`adoption`].
    fn store(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.to_string()).collect()
    }

    const OURS: &str = "dd524ee4.pak";

    #[test]
    fn the_spare_is_taken_before_any_pack() {
        let names = store(&["36e6e6e2.pak", SPARE, "store.cfg"]);
        assert_eq!(adoption(OURS, &names), Some(Adopted::Spare(SPARE)));
    }

    #[test]
    fn another_translators_pack_is_taken_when_the_spare_is_gone() {
        // The reported store: this translator's pack was never made, the
        // spare was taken by the last one, and two packs remain.
        let names = store(&["36e6e6e2.pak", "cc0c2dff.pak", "store.cfg", "pipeline.bin"]);
        assert_eq!(adoption(OURS, &names), Some(Adopted::Other("36e6e6e2.pak")));
    }

    #[test]
    fn a_store_that_holds_nothing_to_take_takes_nothing() {
        for names in [
            store(&[]),
            store(&[OURS]),
            store(&[OURS, "store.cfg", "pipeline.bin"]),
            // A `.pak` whose name is not a translator's is no pack.
            store(&["notes.pak", "0707070.pak", "070707070.pak", "zzzzzzzz.pak"]),
        ] {
            assert_eq!(adoption(OURS, &names), None, "{names:?}");
        }
    }

    #[test]
    fn adoptions_try_the_spare_then_every_foreign_pack() {
        let names = store(&["36e6e6e2.pak", SPARE, "cc0c2dff.pak", "store.cfg", OURS]);
        assert_eq!(
            adoptions(OURS, &names),
            [
                Adopted::Spare(SPARE),
                Adopted::Other("36e6e6e2.pak"),
                Adopted::Other("cc0c2dff.pak"),
            ]
        );
        assert_eq!(adoption(OURS, &names), Some(Adopted::Spare(SPARE)));
    }

    #[test]
    fn names_compare_without_case() {
        let names = store(&["DD524EE4.PAK", "SPARE.BIN"]);
        assert_eq!(adoption(OURS, &names), Some(Adopted::Spare("SPARE.BIN")));
        let names = store(&["DD524EE4.PAK", "CC0C2DFF.pak"]);
        assert_eq!(adoption(OURS, &names), Some(Adopted::Other("CC0C2DFF.pak")));
    }

    #[test]
    fn directories_are_not_files_to_take() {
        let listed = [
            (SPARE.to_string(), true),
            ("36e6e6e2.pak".to_string(), false),
        ];
        assert_eq!(names(listed), store(&["36e6e6e2.pak"]));
    }

    #[test]
    fn a_file_short_of_the_bound_is_not_taken() {
        let bound = 100;
        let listed = [
            ("36e6e6e2.pak".to_string(), false, 50),
            (SPARE.to_string(), false, bound - 1),
            ("cc0c2dff.pak".to_string(), false, bound),
        ];
        let names = names_for_bound(listed, bound);
        assert_eq!(names, store(&["cc0c2dff.pak"]));
        assert_eq!(adoption(OURS, &names), Some(Adopted::Other("cc0c2dff.pak")));
        let short_pack_and_spare = [
            ("36e6e6e2.pak".to_string(), false, bound - 1),
            (SPARE.to_string(), false, bound),
        ];
        let names = names_for_bound(short_pack_and_spare, bound);
        assert_eq!(names, store(&[SPARE]));
        assert_eq!(adoption(OURS, &names), Some(Adopted::Spare(SPARE)));
        let short = [("36e6e6e2.pak".to_string(), false, bound - 1)];
        assert_eq!(names_for_bound(short, bound), Vec::<String>::new());
    }
}

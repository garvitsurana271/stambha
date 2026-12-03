//! Pure helpers for setting up and updating an internal `STELA-SYS`
//! self-hosted FAT32 boot and translation-store partition from a Stambha USB
//! drive without wiping warm translation caches or `boot.log`.

use alloc::{string::String, vec::Vec};
use stela_loader::mount_interface::{ChoiceKind, Choices};

const MIB: u64 = 1024 * 1024;
/// FAT32 single-file ceiling rounded down to 1 MiB.
pub const MAX_PACK_BYTES: u64 = 4095 * MIB;
pub const MIN_PACK_BYTES: u64 = 64 * MIB;
pub const PIPELINE_MIN: u64 = 64 * MIB;
pub const PIPELINE_MAX: u64 = 128 * MIB;
/// Space reserved on `STELA-SYS` for `BOOTX64.EFI`, `stela.efi`, configs,
/// firmware bundle, and `boot.log`.
pub const RESERVED_HEADROOM: u64 = 512 * MIB;

/// Filter USB `choices.cfg` for the internal `STELA-SYS` partition, dropping
/// `Install macOS` / `Update macOS` restore entries while preserving the
/// `timeout` line and all macOS / host entries with LF line endings.
pub fn filter_choices_for_internal(text: &str) -> Option<String> {
    let parsed = Choices::parse(text).ok()?;
    let entries: Vec<_> = parsed
        .entries
        .into_iter()
        .filter(|entry| !matches!(entry.kind(), ChoiceKind::Setup | ChoiceKind::Update))
        .collect();
    if entries.is_empty() {
        return None;
    }
    Choices {
        timeout_seconds: parsed.timeout_seconds,
        entries,
    }
    .encode()
    .ok()
}

/// Compute `(pack_bytes, pipeline_bytes)` for an internal `STELA-SYS` FAT32
/// partition of total size `volume_bytes` (fitting one active `.pak`, one
/// `spare.bin`, `pipeline.bin`, and [`RESERVED_HEADROOM`]). Returns `None` if
/// the partition is too small for a [`MIN_PACK_BYTES`] store.
pub fn store_sizes_for_volume(volume_bytes: u64) -> Option<(u64, u64)> {
    let pipeline_bytes = (volume_bytes / 64).clamp(PIPELINE_MIN, PIPELINE_MAX) / MIB * MIB;
    let usable = volume_bytes.checked_sub(RESERVED_HEADROOM + pipeline_bytes)?;
    let pack_bytes = (usable / 2 / MIB * MIB).min(MAX_PACK_BYTES);
    if pack_bytes < MIN_PACK_BYTES {
        return None;
    }
    Some((pack_bytes, pipeline_bytes))
}

/// Return the `.pak` filenames in `\stela\store\` that should be deleted so at
/// most one `.pak` (the active translator's pack if present, otherwise the
/// highest-ranked newest `.pak`) remains beside `spare.bin`.
pub fn stale_packs_to_prune<'a>(
    packs: &'a [(&'a str, u64)],
    active_pack_name: Option<&str>,
) -> Vec<&'a str> {
    if packs.len() <= 1 {
        return Vec::new();
    }
    let keep_index = active_pack_name
        .and_then(|active| {
            packs
                .iter()
                .position(|(name, _)| name.eq_ignore_ascii_case(active))
        })
        .unwrap_or_else(|| {
            packs
                .iter()
                .enumerate()
                .max_by_key(|&(_, &(_, rank))| rank)
                .map_or(0, |(idx, _)| idx)
        });
    packs
        .iter()
        .enumerate()
        .filter_map(|(idx, (name, _))| (idx != keep_index).then_some(*name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * MIB;

    #[test]
    fn filter_choices_drops_install_entries_and_keeps_macos_and_timeout() {
        let usb = "timeout 5\r\n\
                   macOS\t--system --storage @disk --nor @disk --preboot @disk --ecid 0x1 --trackpad off\r\n\
                   Install macOS\t--system --storage @disk --nor @disk --install \\stela\\install\\26B123\\payload.json --install-source ABC\r\n";
        let internal = filter_choices_for_internal(usb).unwrap();
        assert_eq!(
            internal,
            "timeout 5\n\
             macOS\t--system --storage @disk --nor @disk --preboot @disk --ecid 0x1 --trackpad off\n"
        );
        assert!(!internal.contains('\r'));
        assert!(!internal.contains("Install macOS"));
    }

    #[test]
    fn store_sizes_scale_to_4095_mib_on_10_gib_volume_and_fit_smaller_volumes() {
        let (pack_10g, pipe_10g) = store_sizes_for_volume(10 * GIB).unwrap();
        assert_eq!(pack_10g, MAX_PACK_BYTES);
        assert_eq!(pipe_10g, PIPELINE_MAX);

        let (pack_2g, pipe_2g) = store_sizes_for_volume(2 * GIB).unwrap();
        assert!(pack_2g >= 700 * MIB && pack_2g < GIB);
        assert_eq!(pipe_2g, PIPELINE_MIN);

        assert!(store_sizes_for_volume(512 * MIB).is_none());
    }

    #[test]
    fn stale_packs_prunes_older_packs_keeping_active_or_newest() {
        let packs = [
            ("aaaa1111.pak", 10),
            ("bbbb2222.pak", 20),
            ("cccc3333.pak", 5),
        ];
        assert_eq!(
            stale_packs_to_prune(&packs, Some("BBBB2222.PAK")),
            vec!["aaaa1111.pak", "cccc3333.pak"]
        );
        assert_eq!(
            stale_packs_to_prune(&packs, Some("dddd4444.pak")),
            vec!["aaaa1111.pak", "cccc3333.pak"]
        );
        assert!(stale_packs_to_prune(&[("aaaa1111.pak", 10)], Some("dddd4444.pak")).is_empty());
    }
}

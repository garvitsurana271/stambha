// SPDX-License-Identifier: GPL-2.0-only
//! The directory-record name hash of case- and normalization-insensitive
//! volumes.
//!
//! Ported from linux-apfs-rw `key.c` (`apfs_init_drec_key`, commit
//! e9bd164b), Copyright (C) 2018 Ernesto A. Fernández
//! <ernesto.mnd.fernandez@gmail.com>: the name, normalized (NFD) and on a
//! case-insensitive volume case-folded, as UTF-32 little-endian code points,
//! through CRC-32C seeded with all ones and without the final inversion;
//! the record keeps the low 22 bits. Only ASCII names are hashed here: they
//! are their own canonical decomposition and fold by lowercasing, so no
//! Unicode tables are needed. Other names get `None`.

/// The 22-bit hash `j_drec_hashed_key_t` stores for `name`, or `None` for
/// a name that is not ASCII.
pub fn name_hash(name: &str, case_insensitive: bool) -> Option<u32> {
    let mut crc = 0xffff_ffffu32;
    for c in name.chars() {
        if !c.is_ascii() {
            return None;
        }
        let c = if case_insensitive {
            c.to_ascii_lowercase()
        } else {
            c
        };
        for byte in (c as u32).to_le_bytes() {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0x82f6_3b78
                } else {
                    crc >> 1
                };
            }
        }
    }
    Some(crc & 0x003f_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_case_folded_only_when_asked() {
        let lower = name_hash("current", true).unwrap();
        assert_eq!(name_hash("CURRENT", true), Some(lower));
        assert_ne!(name_hash("CURRENT", false), Some(lower));
        assert!(lower < 1 << 22);
        assert_eq!(name_hash("caf\u{e9}", true), None);
    }
}

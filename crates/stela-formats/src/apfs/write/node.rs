// SPDX-License-Identifier: GPL-2.0-only
//! B-tree nodes decoded into records and encoded back, and the order of the
//! keys of each tree.
//!
//! Ported from linux-apfs-rw `node.c` and `key.c` (commit e9bd164b),
//! Copyright (C) 2018 Ernesto A. Fernández <ernesto.mnd.fernandez@gmail.com>.
//! A modified node is always written out compacted, the layout
//! `apfs_copy_record_range` gives a node it defragments or splits: the
//! table of contents sized as `apfs_node_min_table_size` asks, keys packed
//! after it in record order, values packed back from the end of the node
//! (or from the info footer of a root), and empty free lists.
use super::{Result, le16, le32, le64, malformed, put16, put32, put64, refused};
use crate::apfs::object::{OBJECT_TYPE_BTREE, OBJECT_TYPE_BTREE_NODE, OBJECT_TYPE_MASK};
use alloc::vec::Vec;
use core::cmp::Ordering;

pub(super) const BTNODE_ROOT: u16 = 0x0001;
pub(super) const BTNODE_LEAF: u16 = 0x0002;
pub(super) const BTNODE_FIXED_KV_SIZE: u16 = 0x0004;
const BTNODE_KNOWN: u16 = BTNODE_ROOT | BTNODE_LEAF | BTNODE_FIXED_KV_SIZE;
/// `sizeof(btree_node_phys_t)`.
const NODE_HEADER: usize = 56;
/// `sizeof(btree_info_t)`, the footer of a root node.
pub(super) const INFO_BYTES: usize = 40;
/// `APFS_BTREE_TOC_ENTRY_INCREMENT`.
const TOC_ENTRY_INCREMENT: usize = 8;
const BTOFF_INVALID: u16 = 0xffff;

pub(super) const OBJECT_TYPE_SPACEMAN_FREE_QUEUE: u32 = 0x09;
pub(super) const OBJECT_TYPE_OMAP: u32 = 0x0b;
pub(super) const OBJECT_TYPE_FSTREE: u32 = 0x0e;
pub(super) const OBJECT_TYPE_BLOCKREFTREE: u32 = 0x0f;

const OBJ_ID_MASK: u64 = 0x0fff_ffff_ffff_ffff;
const OBJ_TYPE_SHIFT: u32 = 60;
pub(super) const APFS_TYPE_EXTENT: u8 = 2;
pub(super) const APFS_TYPE_INODE: u8 = 3;
pub(super) const APFS_TYPE_XATTR: u8 = 4;
pub(super) const APFS_TYPE_SIBLING_LINK: u8 = 5;
pub(super) const APFS_TYPE_DSTREAM_ID: u8 = 6;
pub(super) const APFS_TYPE_FILE_EXTENT: u8 = 8;
pub(super) const APFS_TYPE_DIR_REC: u8 = 9;
/// `APFS_DREC_HASH_MASK`: keys compare by the hash, not the name length.
const DREC_HASH_MASK: u32 = 0xffff_fc00;

/// Which tree a node belongs to: its object subtype, record sizes and key
/// order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Omap,
    FreeQueue,
    /// A file-system tree; `hashed` when directory records carry name
    /// hashes (case- or normalization-insensitive volumes).
    Fs {
        hashed: bool,
    },
    ExtentRef,
}

impl Kind {
    pub(super) fn subtype(self) -> u32 {
        match self {
            Self::Omap => OBJECT_TYPE_OMAP,
            Self::FreeQueue => OBJECT_TYPE_SPACEMAN_FREE_QUEUE,
            Self::Fs { .. } => OBJECT_TYPE_FSTREE,
            Self::ExtentRef => OBJECT_TYPE_BLOCKREFTREE,
        }
    }

    /// Key and leaf value sizes of the trees with fixed-size records.
    pub(super) fn fixed(self) -> Option<(usize, usize)> {
        match self {
            Self::Omap => Some((16, 16)),
            Self::FreeQueue => Some((16, 8)),
            Self::Fs { .. } | Self::ExtentRef => None,
        }
    }

    /// `apfs_node_min_table_size`: fixed-size trees preallocate the whole
    /// table of contents, the others room for a few records.
    fn min_toc(self, block_size: usize, leaf: bool) -> usize {
        let (key, value) = match self {
            Self::Omap => (16, if leaf { 16 } else { 8 }),
            // The free queue assumes no ghost records here.
            Self::FreeQueue => (16, 8),
            Self::Fs { .. } | Self::ExtentRef => return TOC_ENTRY_INCREMENT * 8,
        };
        // The footer of root nodes is ignored, as linux-apfs-rw does.
        let count = (block_size - NODE_HEADER) / (key + value + 4);
        count * 4
    }

    /// `apfs_keycmp` on two raw keys of this tree.
    pub(super) fn compare(self, a: &[u8], b: &[u8]) -> Result<Ordering> {
        match self {
            Self::Omap | Self::FreeQueue => {
                Ok((le64(a, 0)?, le64(a, 8)?).cmp(&(le64(b, 0)?, le64(b, 8)?)))
            }
            Self::ExtentRef => Ok(j_id_type(a)?.cmp(&j_id_type(b)?)),
            Self::Fs { hashed } => {
                let (ka, kb) = (FsKey::parse(a, hashed)?, FsKey::parse(b, hashed)?);
                Ok((ka.id, ka.kind, ka.number)
                    .cmp(&(kb.id, kb.kind, kb.number))
                    .then_with(|| match (ka.name, kb.name) {
                        (Some(x), Some(y)) => x.cmp(y),
                        _ => Ordering::Equal,
                    }))
            }
        }
    }
}

/// `(obj_id, type)` of a `j_key_t`.
pub(super) fn j_id_type(key: &[u8]) -> Result<(u64, u8)> {
    let value = le64(key, 0)?;
    Ok((value & OBJ_ID_MASK, (value >> OBJ_TYPE_SHIFT) as u8))
}

/// The `obj_id_and_type` field of a `j_key_t`.
pub(super) fn j_header(id: u64, kind: u8) -> u64 {
    (id & OBJ_ID_MASK) | (u64::from(kind) << OBJ_TYPE_SHIFT)
}

/// A file-system key in the shape `apfs_read_cat_key` reads it: the
/// number is the hash of a hashed directory record, the logical address of
/// a file extent or the sibling identifier of a sibling link; names compare
/// as C strings.
struct FsKey<'a> {
    id: u64,
    kind: u8,
    number: u64,
    name: Option<&'a [u8]>,
}

impl<'a> FsKey<'a> {
    fn parse(key: &'a [u8], hashed: bool) -> Result<Self> {
        let (id, kind) = j_id_type(key)?;
        let c_name = |start: usize| -> Result<&'a [u8]> {
            let rest = key.get(start..).filter(|rest| rest.last() == Some(&0));
            let Some(rest) = rest else {
                return malformed("a file-system key name is not NUL-terminated");
            };
            Ok(&rest[..rest.iter().position(|&b| b == 0).unwrap_or(rest.len())])
        };
        let (number, name) = match kind {
            APFS_TYPE_DIR_REC if hashed => {
                (u64::from(le32(key, 8)? & DREC_HASH_MASK), Some(c_name(12)?))
            }
            APFS_TYPE_DIR_REC | APFS_TYPE_XATTR => (0, Some(c_name(10)?)),
            APFS_TYPE_FILE_EXTENT | APFS_TYPE_SIBLING_LINK => (le64(key, 8)?, None),
            _ => (0, None),
        };
        Ok(Self {
            id,
            kind,
            number,
            name,
        })
    }
}

/// A key and its value; `None` is a ghost record, which only free queues
/// hold (a single-block range).
pub(super) type Record = (Vec<u8>, Option<Vec<u8>>);

/// A B-tree node as records.
#[derive(Debug, Clone)]
pub(super) struct Node {
    /// The `o_type` flags, kept from the node read (storage and the like).
    pub(super) type_flags: u32,
    pub(super) flags: u16,
    pub(super) level: u16,
    pub(super) records: Vec<Record>,
    /// The `btree_info_t` footer of a root node.
    pub(super) info: Option<[u8; INFO_BYTES]>,
}

impl Node {
    pub(super) fn is_root(&self) -> bool {
        self.flags & BTNODE_ROOT != 0
    }

    pub(super) fn is_leaf(&self) -> bool {
        self.flags & BTNODE_LEAF != 0
    }

    pub(super) fn parse(block: &[u8], kind: Kind) -> Result<Self> {
        let block_size = block.len();
        let o_type = le32(block, 24)?;
        let subtype = le32(block, 28)?;
        let flags = le16(block, 32)?;
        let level = le16(block, 34)?;
        let count = le32(block, 36)? as usize;
        let toc_start = NODE_HEADER + le16(block, 40)? as usize;
        let key_start = toc_start + le16(block, 42)? as usize;
        if flags & !BTNODE_KNOWN != 0 {
            return refused(alloc::format!("B-tree node flags {flags:#x}"));
        }
        let root = flags & BTNODE_ROOT != 0;
        let leaf = flags & BTNODE_LEAF != 0;
        let expected_type = if root {
            OBJECT_TYPE_BTREE
        } else {
            OBJECT_TYPE_BTREE_NODE
        };
        if o_type & OBJECT_TYPE_MASK != expected_type || subtype != kind.subtype() {
            return malformed("B-tree node type disagrees with its tree");
        }
        if leaf != (level == 0) {
            return malformed("B-tree node level disagrees with its leaf flag");
        }
        let fixed = flags & BTNODE_FIXED_KV_SIZE != 0;
        if fixed != kind.fixed().is_some() {
            return malformed("B-tree node record sizes disagree with its tree");
        }
        let value_end = block_size - if root { INFO_BYTES } else { 0 };
        let entry = if fixed { 4 } else { 8 };
        if key_start > value_end || toc_start + count * entry > key_start {
            return malformed("B-tree table of contents overflows");
        }
        let slice = |start: usize, length: usize, end: usize| -> Result<Vec<u8>> {
            match start.checked_add(length) {
                Some(stop) if stop <= end => Ok(block[start..stop].to_vec()),
                _ => malformed("B-tree record lies outside its node"),
            }
        };
        let mut records = Vec::with_capacity(count);
        // The bytes copied out so far. Valid records lie in disjoint parts
        // of the node, so they add up to less than its size; records of a
        // damaged node that name the same bytes again could otherwise copy
        // about a block per record.
        let mut copied = 0usize;
        for index in 0..count {
            let at = toc_start + index * entry;
            let record = if let Some((key_size, leaf_value)) = kind.fixed() {
                let key_off = le16(block, at)? as usize;
                let value_off = le16(block, at + 2)?;
                let key = slice(key_start + key_off, key_size, value_end)?;
                let value = if value_off == BTOFF_INVALID {
                    if kind != Kind::FreeQueue || !leaf {
                        return malformed("a ghost record outside a free queue leaf");
                    }
                    None
                } else {
                    let length = if leaf { leaf_value } else { 8 };
                    let Some(start) = value_end.checked_sub(value_off as usize) else {
                        return malformed("B-tree value offset overflows");
                    };
                    Some(slice(start, length, value_end)?)
                };
                (key, value)
            } else {
                let key_off = le16(block, at)? as usize;
                let key_len = le16(block, at + 2)? as usize;
                let value_off = le16(block, at + 4)? as usize;
                let value_len = le16(block, at + 6)? as usize;
                let key = slice(key_start + key_off, key_len, value_end)?;
                let Some(start) = value_end.checked_sub(value_off) else {
                    return malformed("B-tree value offset overflows");
                };
                (key, Some(slice(start, value_len, value_end)?))
            };
            if !leaf && record.1.as_ref().map(Vec::len) != Some(8) {
                return refused("B-tree index records that are not a child identifier");
            }
            copied += record.0.len() + record.1.as_ref().map_or(0, Vec::len);
            if copied > block_size {
                return malformed("B-tree records overlap in their node");
            }
            records.push(record);
        }
        let info = if root {
            let mut info = [0u8; INFO_BYTES];
            info.copy_from_slice(&block[block_size - INFO_BYTES..]);
            Some(info)
        } else {
            None
        };
        Ok(Self {
            type_flags: o_type & !OBJECT_TYPE_MASK,
            flags,
            level,
            records,
            info,
        })
    }

    /// The child identifier an index record names.
    pub(super) fn child(&self, index: usize) -> Result<u64> {
        match self.records.get(index) {
            Some((_, Some(value))) => le64(value, 0),
            _ => malformed("B-tree index record without a child"),
        }
    }

    fn layout(&self, block_size: usize, kind: Kind) -> (usize, usize) {
        let entry = if kind.fixed().is_some() { 4 } else { 8 };
        let count = self.records.len();
        let mut toc = kind.min_toc(block_size, self.is_leaf());
        if toc < entry * count {
            toc = entry * count.next_multiple_of(TOC_ENTRY_INCREMENT);
        }
        let value_end = block_size - if self.is_root() { INFO_BYTES } else { 0 };
        (NODE_HEADER + toc, value_end)
    }

    /// Whether the records fit the node once compacted.
    pub(super) fn fits(&self, block_size: usize, kind: Kind) -> bool {
        Self::records_fit(&self.records, self.flags, block_size, kind)
    }

    pub(super) fn records_fit(
        records: &[Record],
        flags: u16,
        block_size: usize,
        kind: Kind,
    ) -> bool {
        let node = Self {
            type_flags: 0,
            flags,
            level: 0,
            records: Vec::new(),
            info: None,
        };
        let entry = if kind.fixed().is_some() { 4 } else { 8 };
        let mut toc = kind.min_toc(block_size, node.is_leaf());
        if toc < entry * records.len() {
            toc = entry * records.len().next_multiple_of(TOC_ENTRY_INCREMENT);
        }
        let value_end = block_size - if node.is_root() { INFO_BYTES } else { 0 };
        let used: usize = records
            .iter()
            .map(|(key, value)| key.len() + value.as_ref().map_or(0, Vec::len))
            .sum();
        NODE_HEADER + toc + used <= value_end
    }

    /// The node as a block: object header (`o_oid`, `o_xid`, type and
    /// subtype; the checksum is set on commit), compacted records and the
    /// info footer of a root.
    pub(super) fn encode(
        &self,
        block_size: usize,
        kind: Kind,
        oid: u64,
        xid: u64,
    ) -> Result<Vec<u8>> {
        if !self.fits(block_size, kind) {
            return malformed("B-tree node overflows its block");
        }
        let (key_start, value_end) = self.layout(block_size, kind);
        let mut block = alloc::vec![0u8; block_size];
        let object_type = if self.is_root() {
            OBJECT_TYPE_BTREE
        } else {
            OBJECT_TYPE_BTREE_NODE
        };
        put64(&mut block, 8, oid);
        put64(&mut block, 16, xid);
        put32(&mut block, 24, self.type_flags | object_type);
        put32(&mut block, 28, kind.subtype());
        put16(&mut block, 32, self.flags);
        put16(&mut block, 34, self.level);
        put32(&mut block, 36, self.records.len() as u32);
        put16(&mut block, 40, 0);
        put16(&mut block, 42, (key_start - NODE_HEADER) as u16);
        let fixed = kind.fixed().is_some();
        let (mut key_at, mut value_back) = (0usize, 0usize);
        for (index, (key, value)) in self.records.iter().enumerate() {
            block[key_start + key_at..key_start + key_at + key.len()].copy_from_slice(key);
            let value_len = value.as_ref().map_or(0, Vec::len);
            if let Some(value) = value {
                value_back += value_len;
                block[value_end - value_back..value_end - value_back + value_len]
                    .copy_from_slice(value);
            }
            if fixed {
                let at = NODE_HEADER + index * 4;
                put16(&mut block, at, key_at as u16);
                let value_off = if value.is_some() {
                    value_back as u16
                } else {
                    BTOFF_INVALID
                };
                put16(&mut block, at + 2, value_off);
            } else {
                let at = NODE_HEADER + index * 8;
                put16(&mut block, at, key_at as u16);
                put16(&mut block, at + 2, key.len() as u16);
                put16(&mut block, at + 4, value_back as u16);
                put16(&mut block, at + 6, value_len as u16);
            }
            key_at += key.len();
        }
        // The free space between the keys and the values; no free lists.
        put16(&mut block, 44, key_at as u16);
        put16(
            &mut block,
            46,
            (value_end - value_back - key_start - key_at) as u16,
        );
        put16(&mut block, 48, BTOFF_INVALID);
        put16(&mut block, 50, 0);
        put16(&mut block, 52, BTOFF_INVALID);
        put16(&mut block, 54, 0);
        if let Some(info) = &self.info {
            block[block_size - INFO_BYTES..].copy_from_slice(info);
        }
        Ok(block)
    }
}

/// Fields of the `btree_info_t` footer.
pub(super) mod info {
    use super::super::{Result, le32, le64, malformed, put32, put64};
    use super::INFO_BYTES;

    /// Count `keys` more records and `nodes` more nodes, and note the
    /// longest key and value. A count that would go below zero or wrap is
    /// malformed (a tree whose footer counts fewer records than it holds),
    /// never published wrapped, as the volume counters are not.
    pub(in super::super) fn adjust(
        info: &mut [u8; INFO_BYTES],
        keys: i64,
        nodes: i64,
        key_len: usize,
        value_len: usize,
    ) -> Result<()> {
        let longest_key = le32(info, 16).unwrap_or(0);
        if key_len as u32 > longest_key {
            put32(info, 16, key_len as u32);
        }
        let longest_value = le32(info, 20).unwrap_or(0);
        if value_len as u32 > longest_value {
            put32(info, 20, value_len as u32);
        }
        for (at, delta) in [(24, keys), (32, nodes)] {
            let Some(count) = le64(info, at).unwrap_or(0).checked_add_signed(delta) else {
                return malformed("a B-tree info count out of range");
            };
            put64(info, at, count);
        }
        Ok(())
    }

    pub(in super::super) fn node_count(info: &[u8; INFO_BYTES]) -> u64 {
        le64(info, 32).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::super::WriteError;
    use super::*;
    use crate::apfs::ApfsError;

    #[test]
    fn info_counts_that_would_go_below_zero_or_wrap_are_malformed() {
        // Key and node counts of zero and of `u64::MAX`.
        for (count, delta) in [(0u64, -1i64), (u64::MAX, 1)] {
            for at in [24, 32] {
                let mut footer = [0u8; INFO_BYTES];
                put64(&mut footer, at, count);
                let (keys, nodes) = if at == 24 { (delta, 0) } else { (0, delta) };
                let result = info::adjust(&mut footer, keys, nodes, 8, 8);
                assert!(
                    matches!(result, Err(WriteError::Apfs(ApfsError::Malformed(_)))),
                    "{at:#x} {count:#x}{delta:+}: {result:?}"
                );
            }
        }
        let mut footer = [0u8; INFO_BYTES];
        put64(&mut footer, 24, 1);
        put64(&mut footer, 32, 1);
        info::adjust(&mut footer, -1, 1, 8, 8).unwrap();
        assert_eq!((le64(&footer, 24), le64(&footer, 32)), (Ok(0), Ok(2)));
    }

    #[test]
    fn records_that_name_the_same_bytes_again_are_malformed() {
        let kind = Kind::Fs { hashed: false };
        let node = Node {
            type_flags: 0,
            flags: BTNODE_LEAF,
            level: 0,
            records: alloc::vec![(alloc::vec![1; 8], Some(alloc::vec![2; 8]))],
            info: None,
        };
        let mut block = node.encode(4096, kind, 7, 1).unwrap();
        assert_eq!(Node::parse(&block, kind).unwrap().records, node.records);
        // Eight records, as many as the table of contents holds, each
        // naming the same 2000 bytes of keys and 2000 bytes of values.
        put32(&mut block, 36, 8);
        for index in 0..8 {
            let at = NODE_HEADER + index * 8;
            put16(&mut block, at, 0);
            put16(&mut block, at + 2, 2000);
            put16(&mut block, at + 4, 2000);
            put16(&mut block, at + 6, 2000);
        }
        let result = Node::parse(&block, kind);
        assert!(
            matches!(result, Err(WriteError::Apfs(ApfsError::Malformed(_)))),
            "{:?}",
            result.map(|node| node.records.len())
        );
    }
}

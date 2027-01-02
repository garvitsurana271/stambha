// SPDX-License-Identifier: GPL-2.0-only
//! Removal of a directory entry and, for a directory, everything under it:
//! records, extended attributes, data streams, and the physical extents
//! their blocks hold.
//!
//! Ported from linux-apfs-rw `dir.c` (`__apfs_unlink`), `inode.c`
//! (`apfs_delete_inode`, `apfs_dstream_adj_refcnt`), `xattr.c`
//! (`apfs_delete_xattr`) and `extents.c` (`apfs_dstream_delete_front`,
//! `apfs_range_put_reference`, `apfs_put_single_extent`,
//! `apfs_split_phys_ext`, `apfs_put_phys_extent`, `apfs_free_phys_ext`),
//! commit e9bd164b, Copyright (C) 2018-2019 Ernesto A. Fernández
//! <ernesto.mnd.fernandez@gmail.com>. The whole tree is checked before any
//! record changes, and what this writer does not implement is refused:
//! hard links, clones sharing a data stream, encrypted extents, directory
//! statistics, document identifiers and records of unexpected types; a
//! physical extent record of a kind other than new is refused when the
//! removal reaches it, before anything is written.
//! Physical extent records shared with clones lose one reference; the
//! blocks of those that drop to none go to the free queue.
use super::fs::{self, Entry};
use super::node::{
    APFS_TYPE_DIR_REC, APFS_TYPE_DSTREAM_ID, APFS_TYPE_EXTENT, APFS_TYPE_FILE_EXTENT,
    APFS_TYPE_INODE, APFS_TYPE_XATTR, j_header, j_id_type,
};
use super::{
    Result,
    btree::TreeId,
    le16, le32, le64, malformed, put32, put64, refused, spaceman,
    txn::{Txn, vsb},
};
use crate::apfs::volume::ROOT_DIR_INO_NUM;
use crate::payload::WriteAt;
use alloc::{collections::BTreeSet, format, vec::Vec};
use core::cmp::Ordering;

const S_IFMT: u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;
const INO_PRIVATE_ID: usize = 8;
const INO_INTERNAL_FLAGS: usize = 48;
const INO_NLINK: usize = 56;
const INO_MODE: usize = 80;
const INO_EXT_TYPE_DOCUMENT_ID: u8 = 3;
const INO_EXT_TYPE_DIR_STATS_KEY: u8 = 10;
const INODE_MAINTAIN_DIR_STATS: u64 = 0x0000_0002;
const XATTR_DATA_STREAM: u16 = 0x0001;
const XATTR_DATA_EMBEDDED: u16 = 0x0002;
const FILE_EXTENT_LEN_MASK: u64 = 0x00ff_ffff_ffff_ffff;
const PEXT_LEN_MASK: u64 = 0x0fff_ffff_ffff_ffff;
const PEXT_KIND_SHIFT: u32 = 60;
const KIND_NEW: u64 = 1;
/// Deeper trees are refused rather than followed.
const MAX_DEPTH: usize = 64;
/// Deeper directories are refused rather than walked up from.
const MAX_ANCESTORS: usize = 1024;
const NUM_SYMLINKS: usize = 0xc8;
const NUM_OTHER_FSOBJECTS: usize = 0xd0;

/// An object to delete, found and checked before anything changes.
struct Doomed {
    parent: u64,
    drec_key: Vec<u8>,
    ino: u64,
    private_id: u64,
    mode: u16,
}

/// Every record whose object identifier is `id`, in key order.
pub(super) fn records_of<D: WriteAt>(txn: &mut Txn<D>, id: u64) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut found = Vec::new();
    let target = |key: &[u8]| -> Result<Ordering> { Ok(j_id_type(key)?.0.cmp(&id)) };
    txn.tree_scan(TreeId::Fs, &target, &mut |key, value| {
        if j_id_type(key)?.0 != id {
            return Ok(false);
        }
        let Some(value) = value else {
            return malformed("a file-system record without a value");
        };
        found.push((key.to_vec(), value.to_vec()));
        Ok(true)
    })?;
    Ok(found)
}

/// A file extent: physical block, length in blocks (`None` for a hole).
fn file_extent<D: WriteAt>(txn: &Txn<D>, value: &[u8]) -> Result<Option<(u64, u64)>> {
    let length_and_flags = le64(value, 0)?;
    let physical = le64(value, 8)?;
    if value.len() != 24 || length_and_flags & !FILE_EXTENT_LEN_MASK != 0 {
        return refused("file extents with flags (preallocated or encrypted)");
    }
    if le64(value, 16)? != 0 {
        return refused("encrypted file extents");
    }
    let length = length_and_flags & FILE_EXTENT_LEN_MASK;
    let block_size = txn.block_size as u64;
    if length == 0 || !length.is_multiple_of(block_size) {
        return malformed("a file extent length");
    }
    Ok((physical != 0).then_some((physical, length / block_size)))
}

/// Check the records of data stream `id`: its file extents and its
/// reference count, which must be one.
fn check_stream<D: WriteAt>(
    txn: &mut Txn<D>,
    id: u64,
    records: &[(Vec<u8>, Vec<u8>)],
) -> Result<()> {
    for (key, value) in records {
        match j_id_type(key)?.1 {
            APFS_TYPE_FILE_EXTENT => {
                file_extent(txn, value)?;
            }
            APFS_TYPE_DSTREAM_ID => {
                if le32(value, 0)? != 1 {
                    return refused(format!("data stream {id:#x} shared by clones"));
                }
            }
            kind => return refused(format!("a record of type {kind} on data stream {id:#x}")),
        }
    }
    Ok(())
}

/// The data stream of an extended attribute, or `None` if it is embedded.
fn xattr_stream(value: &[u8]) -> Result<Option<u64>> {
    let flags = le16(value, 0)?;
    let length = le16(value, 2)? as usize;
    if flags & XATTR_DATA_STREAM != 0 {
        if length != 48 || value.len() != 52 {
            return malformed("a data-stream extended attribute");
        }
        return Ok(Some(le64(value, 4)?));
    }
    if flags & XATTR_DATA_EMBEDDED == 0 || value.len() != 4 + length {
        return malformed("an embedded extended attribute");
    }
    Ok(None)
}

/// Refuse an inode that maintains directory statistics: the flag, or the
/// extended field naming its `APFS_TYPE_DIR_STATS` record.
fn refuse_dir_stats(inode: &[u8]) -> Result<()> {
    let flagged = le64(inode, INO_INTERNAL_FLAGS)? & INODE_MAINTAIN_DIR_STATS != 0;
    let keyed = fs::xfields(inode)?
        .unwrap_or_default()
        .iter()
        .any(|(kind, _, _)| *kind == INO_EXT_TYPE_DIR_STATS_KEY);
    if flagged || keyed {
        return refused("directories that maintain statistics");
    }
    Ok(())
}

/// Check that neither the directory `dir` nor any ancestor up to the root
/// maintains directory statistics. Each statistics record sums the
/// directory's whole subtree, so a removal anywhere under it changes the
/// record, and this writer does not update one. linux-apfs-rw (commit
/// e9bd164b) has no directory-statistics code at all: its unlink neither
/// updates an ancestor's record nor refuses, leaving it stale. The flag is
/// inherited by subdirectories (`APFS_INODE_INHERITED_INTERNAL_FLAGS`), but
/// the whole chain is checked rather than trusting that.
fn check_ancestors<D: WriteAt>(txn: &mut Txn<D>, dir: u64) -> Result<()> {
    let mut ino = dir;
    for _ in 0..MAX_ANCESTORS {
        let inode = fs::read_inode(txn, ino)?;
        refuse_dir_stats(&inode)?;
        if ino == ROOT_DIR_INO_NUM {
            return Ok(());
        }
        let parent = le64(&inode, 0)?;
        if parent < ROOT_DIR_INO_NUM || parent == ino {
            return malformed("a directory outside the volume's root tree");
        }
        ino = parent;
    }
    refused("directories nested deeper than 1024 levels")
}

/// Find and check `entry` of directory `parent` and, for a directory,
/// everything under it; children come before their directory. `planned`
/// holds the inodes planned so far. One named by a second directory record
/// is malformed: a directory is never hard-linked, and a file reaches its
/// second record only after its link count was found to be one. Walking it
/// again would repeat its whole subtree, once per record at every level.
fn plan<D: WriteAt>(
    txn: &mut Txn<D>,
    parent: u64,
    entry: Entry,
    doomed: &mut Vec<Doomed>,
    planned: &mut BTreeSet<u64>,
    depth: usize,
) -> Result<()> {
    if depth > MAX_DEPTH {
        return refused("directory trees deeper than 64 levels");
    }
    if entry.value.len() != fs::DREC_VAL_BYTES {
        return refused("directory records with extended fields (hard links)");
    }
    let ino = entry.file_id()?;
    if !planned.insert(ino) {
        return malformed("an inode named by two directory records");
    }
    let inode = fs::read_inode(txn, ino)?;
    if le64(&inode, 0)? != parent {
        return refused("an entry whose inode names another parent (a hard link)");
    }
    let mode = le16(&inode, INO_MODE)?;
    let directory = mode & S_IFMT == S_IFDIR;
    if !directory && le32(&inode, INO_NLINK)? != 1 {
        return refused("hard-linked files");
    }
    refuse_dir_stats(&inode)?;
    for (kind, _, _) in fs::xfields(&inode)?.unwrap_or_default() {
        if kind == INO_EXT_TYPE_DOCUMENT_ID {
            return refused("inodes with a document identifier");
        }
    }
    let private_id = le64(&inode, INO_PRIVATE_ID)?;
    let records = records_of(txn, ino)?;
    let mut stream = Vec::new();
    for (key, value) in &records {
        match j_id_type(key)?.1 {
            APFS_TYPE_INODE => {}
            APFS_TYPE_DIR_REC if directory => {}
            APFS_TYPE_XATTR => {
                if let Some(id) = xattr_stream(value)? {
                    let records = records_of(txn, id)?;
                    check_stream(txn, id, &records)?;
                }
            }
            APFS_TYPE_FILE_EXTENT | APFS_TYPE_DSTREAM_ID if private_id == ino => {
                stream.push((key.clone(), value.clone()));
            }
            kind => return refused(format!("a record of type {kind} on inode {ino:#x}")),
        }
    }
    if private_id != ino {
        stream = records_of(txn, private_id)?;
    }
    check_stream(txn, private_id, &stream)?;
    if directory {
        for child in fs::entries(txn, ino)? {
            plan(txn, ino, child, doomed, planned, depth + 1)?;
        }
    }
    doomed.push(Doomed {
        parent,
        drec_key: entry.key,
        ino,
        private_id,
        mode,
    });
    Ok(())
}

/// A physical extent record: first block, block count, kind, owner and
/// reference count.
struct PhysExtent {
    start: u64,
    count: u64,
    /// `start + count`, checked.
    end: u64,
    kind: u64,
    value: Vec<u8>,
    refcnt: u32,
}

fn phys_extent(key: &[u8], value: &[u8]) -> Result<PhysExtent> {
    if key.len() != 8 || value.len() != 20 {
        return malformed("a physical extent record");
    }
    let length_and_kind = le64(value, 0)?;
    let start = j_id_type(key)?.0;
    let count = length_and_kind & PEXT_LEN_MASK;
    let Some(end) = start.checked_add(count) else {
        return malformed("a physical extent past the end of the address space");
    };
    Ok(PhysExtent {
        start,
        count,
        end,
        kind: length_and_kind >> PEXT_KIND_SHIFT,
        value: value.to_vec(),
        refcnt: le32(value, 16)?,
    })
}

fn phys_key(start: u64) -> Vec<u8> {
    j_header(start, APFS_TYPE_EXTENT).to_le_bytes().to_vec()
}

/// Split the physical extent record `extent` before block `at`
/// (`apfs_split_phys_ext`); both halves keep its kind and owner.
fn split_phys_extent<D: WriteAt>(txn: &mut Txn<D>, extent: &PhysExtent, at: u64) -> Result<()> {
    let kind = extent.kind << PEXT_KIND_SHIFT;
    let mut first = extent.value.clone();
    put64(&mut first, 0, kind | (at - extent.start));
    let mut second = extent.value.clone();
    put64(&mut second, 0, kind | (extent.end - at));
    let key = phys_key(extent.start);
    txn.tree_replace(TreeId::ExtentRef, &key, (key.clone(), Some(first)))?;
    txn.tree_insert(TreeId::ExtentRef, phys_key(at), Some(second))
}

/// Drop one reference to the blocks `start..start + count`
/// (`apfs_range_put_reference`), from the end: each physical extent record
/// over the range is split to fit it, loses a reference, and is removed
/// with its blocks freed when none remains.
fn put_range<D: WriteAt>(txn: &mut Txn<D>, start: u64, count: u64) -> Result<()> {
    let Some(mut end) = start
        .checked_add(count)
        .filter(|&end| end <= txn.block_count)
    else {
        return malformed("a file extent outside the container");
    };
    while end > start {
        let Some((key, Some(value))) = txn.tree_floor(TreeId::ExtentRef, &phys_key(end - 1))?
        else {
            return refused("data blocks without a physical extent record (snapshots?)");
        };
        let extent = phys_extent(&key, &value)?;
        let extent_end = extent.end;
        if extent_end > txn.block_count {
            return malformed("a physical extent outside the container");
        }
        // linux-apfs-rw removes a record of another kind (an update a
        // snapshot made) without freeing its blocks, which a snapshot still
        // owns. Volumes with snapshots are refused here, so such a record
        // is state this writer does not model, and removing it would leak
        // its blocks.
        if extent.kind != KIND_NEW {
            return refused(format!("physical extents of kind {}", extent.kind));
        }
        if extent_end < end {
            return refused("data blocks without a physical extent record (snapshots?)");
        }
        if extent_end > end {
            split_phys_extent(txn, &extent, end)?;
            continue;
        }
        if extent.start < start {
            split_phys_extent(txn, &extent, start)?;
            continue;
        }
        if extent.refcnt == 0 {
            return malformed("a physical extent without references");
        }
        if extent.refcnt == 1 {
            txn.tree_remove(TreeId::ExtentRef, &key)?;
            txn.vsb_add(vsb::ALLOC_COUNT, -(extent.count as i64))?;
            txn.vsb_add(vsb::TOTAL_BLOCKS_FREED, extent.count as i64)?;
            spaceman::free_blocks(txn, extent.start, extent.count)?;
        } else {
            let mut value = extent.value;
            put32(&mut value, 16, extent.refcnt - 1);
            txn.tree_replace(TreeId::ExtentRef, &key, (key.clone(), Some(value)))?;
        }
        end = extent.start;
    }
    Ok(())
}

/// Delete a data stream: its file extents and their blocks, and its
/// reference record.
fn delete_stream<D: WriteAt>(txn: &mut Txn<D>, id: u64) -> Result<()> {
    for (key, value) in records_of(txn, id)? {
        match j_id_type(&key)?.1 {
            APFS_TYPE_FILE_EXTENT => {
                txn.tree_remove(TreeId::Fs, &key)?;
                if let Some((physical, blocks)) = file_extent(txn, &value)? {
                    put_range(txn, physical, blocks)?;
                }
            }
            APFS_TYPE_DSTREAM_ID => txn.tree_remove(TreeId::Fs, &key)?,
            _ => {}
        }
    }
    Ok(())
}

fn delete<D: WriteAt>(txn: &mut Txn<D>, doomed: &Doomed) -> Result<()> {
    for (key, value) in records_of(txn, doomed.ino)? {
        if j_id_type(&key)?.1 != APFS_TYPE_XATTR {
            continue;
        }
        txn.tree_remove(TreeId::Fs, &key)?;
        if let Some(stream) = xattr_stream(&value)? {
            delete_stream(txn, stream)?;
        }
    }
    delete_stream(txn, doomed.private_id)?;
    txn.tree_remove(TreeId::Fs, &fs::inode_key(doomed.ino))?;
    txn.tree_remove(TreeId::Fs, &doomed.drec_key)?;
    let counter = match doomed.mode & S_IFMT {
        S_IFREG => vsb::NUM_FILES,
        S_IFDIR => vsb::NUM_DIRECTORIES,
        S_IFLNK => NUM_SYMLINKS,
        _ => NUM_OTHER_FSOBJECTS,
    };
    txn.vsb_add(counter, -1)?;
    Ok(())
}

/// Remove the entry `name` of the directory at `dir_path` and, if it is a
/// directory, everything under it.
pub(super) fn remove_tree<D: WriteAt>(
    txn: &mut Txn<D>,
    dir_path: &str,
    name: &str,
    now: u64,
) -> Result<()> {
    fs::check_name(name)?;
    let dir = fs::resolve_dir(txn, dir_path)?;
    check_ancestors(txn, dir)?;
    let Some(entry) = fs::find(txn, dir, name)? else {
        return Err(super::WriteError::NotFound(format!("{dir_path}/{name}")));
    };
    let mut doomed = Vec::new();
    // Every planned inode; each object's parent is the directory or one of
    // them, checked in a set so that a large tree is not searched once per
    // object.
    let mut planned = BTreeSet::new();
    plan(txn, dir, entry, &mut doomed, &mut planned, 0)?;
    for object in &doomed {
        if object.parent != dir && !planned.contains(&object.parent) {
            return malformed("a planned removal outside its tree");
        }
        delete(txn, object)?;
    }
    let mut parent = fs::read_inode(txn, dir)?;
    let Some(children) = le32(&parent, INO_NLINK)?.checked_sub(1) else {
        return malformed("a directory's child count");
    };
    put32(&mut parent, INO_NLINK, children);
    put64(&mut parent, fs::INO_MOD_TIME, now);
    put64(&mut parent, fs::INO_CHANGE_TIME, now);
    fs::write_inode(txn, dir, parent)?;
    txn.vsb_set(vsb::LAST_MOD_TIME, now);
    Ok(())
}

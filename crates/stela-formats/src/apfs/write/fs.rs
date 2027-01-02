// SPDX-License-Identifier: GPL-2.0-only
//! File-system records: directory entries, inodes and their extended
//! fields, and the operations on them.
//!
//! Ported from linux-apfs-rw `dir.c`, `inode.c`, `xfield.c` and
//! `extents.c` (commit e9bd164b), Copyright (C) 2018-2019 Ernesto A.
//! Fernández <ernesto.mnd.fernandez@gmail.com>. linux-apfs-rw renames
//! through a link and an unlink and does not implement `RENAME_EXCHANGE`;
//! the swap here changes the two directory records in place instead, with
//! the effects a rename has in that driver: the records' `date_added`, the
//! inodes' primary name and change time, and the directory's change and
//! modification times.
use super::node::{APFS_TYPE_DIR_REC, APFS_TYPE_INODE, j_header, j_id_type};
#[cfg(any(test, feature = "test-support"))]
use super::node::{APFS_TYPE_DSTREAM_ID, APFS_TYPE_EXTENT, APFS_TYPE_FILE_EXTENT};
use super::{
    Result, WriteError,
    btree::TreeId,
    le16, le32, le64, malformed, put64, refused,
    txn::{Txn, vsb},
};
#[cfg(any(test, feature = "test-support"))]
use super::{hash::name_hash, put16, put32, spaceman, txn::Block};
use crate::apfs::volume::ROOT_DIR_INO_NUM;
use crate::payload::WriteAt;
use alloc::{format, vec::Vec};
use core::cmp::Ordering;

const DT_DIR: u16 = 4;
const DT_LNK: u16 = 10;
const DREC_TYPE_MASK: u16 = 0x000f;
/// `sizeof(j_drec_val_t)` without extended fields.
pub(super) const DREC_VAL_BYTES: usize = 18;
const J_DREC_LEN_MASK: u32 = 0x0000_03ff;
/// `sizeof(j_inode_val_t)` up to its extended fields.
const INODE_VAL_BYTES: usize = 92;
const INO_PARENT_ID: usize = 0;
pub(super) const INO_MOD_TIME: usize = 24;
pub(super) const INO_CHANGE_TIME: usize = 32;
const INO_NLINK: usize = 56;
const INO_MODE: usize = 80;
const INO_EXT_TYPE_NAME: u8 = 4;
const S_IFMT: u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const NAME_MAX: usize = 255;

/// A directory record.
pub(super) struct Entry {
    pub(super) key: Vec<u8>,
    name: Vec<u8>,
    pub(super) value: Vec<u8>,
}

impl Entry {
    pub(super) fn file_id(&self) -> Result<u64> {
        le64(&self.value, 0)
    }

    fn flags(&self) -> Result<u16> {
        le16(&self.value, 16)
    }
}

fn hashed<D: WriteAt>(txn: &Txn<D>) -> bool {
    matches!(txn.fs_kind, super::node::Kind::Fs { hashed: true })
}

pub(super) fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\0'])
        || name.len() > NAME_MAX
    {
        return refused(format!("the name {name:?}"));
    }
    Ok(())
}

/// The records of directory `dir`, in key order.
pub(super) fn entries<D: WriteAt>(txn: &mut Txn<D>, dir: u64) -> Result<Vec<Entry>> {
    let hashed = hashed(txn);
    let wanted = (dir, APFS_TYPE_DIR_REC);
    let mut found = Vec::new();
    let target = |key: &[u8]| -> Result<Ordering> { Ok(j_id_type(key)?.cmp(&wanted)) };
    txn.tree_scan(TreeId::Fs, &target, &mut |key, value| {
        if j_id_type(key)? != wanted {
            return Ok(false);
        }
        let name_start = if hashed { 12 } else { 10 };
        let length = if hashed {
            (le32(key, 8)? & J_DREC_LEN_MASK) as usize
        } else {
            le16(key, 8)? as usize
        };
        let Some(name) = key.get(name_start..name_start + length) else {
            return malformed("directory record name");
        };
        let Some(value) = value.filter(|value| value.len() >= DREC_VAL_BYTES) else {
            return malformed("directory record value");
        };
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        found.push(Entry {
            key: key.to_vec(),
            name: name[..end].to_vec(),
            value: value.to_vec(),
        });
        Ok(true)
    })?;
    Ok(found)
}

/// The entry `name` of directory `dir`: its exact name, or on a
/// case-insensitive volume an ASCII name that differs in case only, as the
/// reader looks names up.
pub(super) fn find<D: WriteAt>(txn: &mut Txn<D>, dir: u64, name: &str) -> Result<Option<Entry>> {
    let case_insensitive = txn.case_insensitive;
    let mut entries = entries(txn, dir)?;
    if let Some(index) = entries
        .iter()
        .position(|entry| entry.name == name.as_bytes())
    {
        return Ok(Some(entries.swap_remove(index)));
    }
    if case_insensitive && name.is_ascii() {
        let mut matching = entries.into_iter().filter(|entry| {
            entry.name.is_ascii() && entry.name.eq_ignore_ascii_case(name.as_bytes())
        });
        let first = matching.next();
        if matching.next().is_some() {
            return malformed("two directory records differ only in case");
        }
        return Ok(first);
    }
    Ok(None)
}

/// The directory at `path` from the volume root. Symbolic links are refused
/// rather than followed.
pub(super) fn resolve_dir<D: WriteAt>(txn: &mut Txn<D>, path: &str) -> Result<u64> {
    let mut dir = ROOT_DIR_INO_NUM;
    for component in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
        if component == ".." {
            return refused("\"..\" in a path");
        }
        let Some(entry) = find(txn, dir, component)? else {
            return Err(WriteError::NotFound(format!("{path} ({component})")));
        };
        match entry.flags()? & DREC_TYPE_MASK {
            DT_DIR => dir = entry.file_id()?,
            DT_LNK => return refused(format!("the symbolic link {component} in {path}")),
            _ => {
                return Err(WriteError::NotFound(format!(
                    "{path}: {component} is not a directory"
                )));
            }
        }
    }
    Ok(dir)
}

pub(super) fn inode_key(ino: u64) -> Vec<u8> {
    j_header(ino, APFS_TYPE_INODE).to_le_bytes().to_vec()
}

pub(super) fn read_inode<D: WriteAt>(txn: &mut Txn<D>, ino: u64) -> Result<Vec<u8>> {
    match txn.tree_get(TreeId::Fs, &inode_key(ino))? {
        Some((_, Some(value))) if value.len() >= INODE_VAL_BYTES => Ok(value),
        Some(_) => malformed("inode record"),
        None => Err(WriteError::NotFound(format!("inode {ino}"))),
    }
}

pub(super) fn write_inode<D: WriteAt>(txn: &mut Txn<D>, ino: u64, value: Vec<u8>) -> Result<()> {
    let key = inode_key(ino);
    txn.tree_replace(TreeId::Fs, &key, (key.clone(), Some(value)))
}

/// An extended field: type, flags and value.
pub(super) type XField = (u8, u8, Vec<u8>);

/// The extended fields after the fixed part of an inode value
/// (`xf_blob_t`); `None` when it has no blob.
pub(super) fn xfields(value: &[u8]) -> Result<Option<Vec<XField>>> {
    let blob = &value[INODE_VAL_BYTES..];
    if blob.is_empty() {
        return Ok(None);
    }
    let count = le16(blob, 0)? as usize;
    let used = le16(blob, 2)? as usize;
    let mut data = 4 + count * 4;
    let mut fields = Vec::with_capacity(count);
    for index in 0..count {
        let header = 4 + index * 4;
        let size = le16(blob, header + 2)? as usize;
        let Some(field) = blob.get(data..data + size) else {
            return malformed("an extended field lies outside its inode");
        };
        fields.push((blob[header], blob[header + 1], field.to_vec()));
        data += size.next_multiple_of(8);
    }
    if data != blob.len() || data - (4 + count * 4) != used {
        return malformed("inode extended-field sizes");
    }
    Ok(Some(fields))
}

/// The blob for `fields`, values padded to eight bytes
/// (`apfs_insert_xfield`).
fn encode_xfields(fields: &[XField]) -> Vec<u8> {
    let used: usize = fields
        .iter()
        .map(|(_, _, data)| data.len().next_multiple_of(8))
        .sum();
    let mut blob = Vec::with_capacity(4 + 4 * fields.len() + used);
    blob.extend_from_slice(&(fields.len() as u16).to_le_bytes());
    blob.extend_from_slice(&(used as u16).to_le_bytes());
    for (kind, flags, data) in fields {
        blob.extend_from_slice(&[*kind, *flags]);
        blob.extend_from_slice(&(data.len() as u16).to_le_bytes());
    }
    for (_, _, data) in fields {
        blob.extend_from_slice(data);
        let padding = data.len().next_multiple_of(8) - data.len();
        blob.resize(blob.len() + padding, 0);
    }
    blob
}

/// An inode value whose name field, if it has one, says `name`
/// (`apfs_inode_rename`).
fn renamed_inode(value: &[u8], name: &[u8]) -> Result<Vec<u8>> {
    let Some(mut fields) = xfields(value)? else {
        return Ok(value.to_vec());
    };
    let Some(field) = fields
        .iter_mut()
        .find(|(kind, _, _)| *kind == INO_EXT_TYPE_NAME)
    else {
        return Ok(value.to_vec());
    };
    field.2 = name.to_vec();
    field.2.push(0);
    let mut renamed = value[..INODE_VAL_BYTES].to_vec();
    renamed.extend_from_slice(&encode_xfields(&fields));
    Ok(renamed)
}

pub(super) fn swap_entries<D: WriteAt>(
    txn: &mut Txn<D>,
    dir_path: &str,
    name_a: &str,
    name_b: &str,
    now: u64,
) -> Result<()> {
    check_name(name_a)?;
    check_name(name_b)?;
    let dir = resolve_dir(txn, dir_path)?;
    let missing = |name: &str| WriteError::NotFound(format!("{dir_path}/{name}"));
    let a = find(txn, dir, name_a)?.ok_or_else(|| missing(name_a))?;
    let b = find(txn, dir, name_b)?.ok_or_else(|| missing(name_b))?;
    if a.key == b.key {
        return refused("the two names are the same entry");
    }
    let (ino_a, ino_b) = (a.file_id()?, b.file_id()?);
    if ino_a == ino_b {
        return refused("both names link the same inode");
    }
    if a.value.len() != DREC_VAL_BYTES || b.value.len() != DREC_VAL_BYTES {
        return refused("directory records with extended fields (hard links)");
    }
    let inode_a = read_inode(txn, ino_a)?;
    let inode_b = read_inode(txn, ino_b)?;
    for inode in [&inode_a, &inode_b] {
        if le64(inode, INO_PARENT_ID)? != dir {
            return refused("an entry whose inode names another parent (a hard link)");
        }
        let directory = le16(inode, INO_MODE)? & S_IFMT == S_IFDIR;
        if !directory && le32(inode, INO_NLINK)? != 1 {
            return refused("a hard-linked file");
        }
    }
    let parent = read_inode(txn, dir)?;

    // Each record takes the other's inode and type; both are added now.
    let swapped = |entry: &Entry, other: &Entry| -> Result<Vec<u8>> {
        let mut value = entry.value.clone();
        put64(&mut value, 0, other.file_id()?);
        put64(&mut value, 8, now);
        value[16..18].copy_from_slice(&other.flags()?.to_le_bytes());
        Ok(value)
    };
    let value_a = swapped(&a, &b)?;
    let value_b = swapped(&b, &a)?;
    txn.tree_replace(TreeId::Fs, &a.key, (a.key.clone(), Some(value_a)))?;
    txn.tree_replace(TreeId::Fs, &b.key, (b.key.clone(), Some(value_b)))?;

    // The inode that was `a` is now named `b`, and the other way round.
    for (ino, inode, name) in [(ino_a, &inode_a, &b.name), (ino_b, &inode_b, &a.name)] {
        let mut value = renamed_inode(inode, name)?;
        put64(&mut value, INO_CHANGE_TIME, now);
        write_inode(txn, ino, value)?;
    }
    let mut parent = parent;
    put64(&mut parent, INO_MOD_TIME, now);
    put64(&mut parent, INO_CHANGE_TIME, now);
    write_inode(txn, dir, parent)?;
    txn.vsb_set(vsb::LAST_MOD_TIME, now);
    Ok(())
}

/// What [`create`] makes.
#[cfg(any(test, feature = "test-support"))]
pub(super) enum NewKind<'a> {
    Directory,
    File(&'a [u8]),
}

/// Create a directory or a regular file (`apfs_mkany`,
/// `apfs_create_inode_rec` and `apfs_create_dentry`), with its data in
/// extents of newly allocated blocks (`apfs_dstream_get_new_block` and
/// `apfs_insert_phys_extent`). For building test images.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn create<D: WriteAt>(
    txn: &mut Txn<D>,
    parent_path: &str,
    name: &str,
    kind: NewKind<'_>,
    now: u64,
) -> Result<u64> {
    const DT_REG: u16 = 8;
    const S_IFREG: u16 = 0o100000;
    const INO_EXT_TYPE_DSTREAM: u8 = 8;
    const XF_DO_NOT_COPY: u8 = 0x02;
    const XF_SYSTEM_FIELD: u8 = 0x20;
    const INODE_NO_RSRC_FORK: u64 = 0x8000;
    const KIND_NEW: u64 = 1;

    check_name(name)?;
    let parent = resolve_dir(txn, parent_path)?;
    if find(txn, parent, name)?.is_some() {
        return refused(format!("{parent_path}/{name} exists"));
    }
    // The parent counts one more child, checked before anything is staged.
    let Some(children) = le32(&read_inode(txn, parent)?, INO_NLINK)?.checked_add(1) else {
        return malformed("a directory with too many children");
    };
    let ino = le64(txn.vsb(), vsb::NEXT_OBJ_ID)?;
    txn.vsb_add(vsb::NEXT_OBJ_ID, 1)?;
    let bs = txn.block_size;
    let (mode, dtype) = match kind {
        NewKind::Directory => {
            txn.vsb_add(vsb::NUM_DIRECTORIES, 1)?;
            (S_IFDIR | 0o755, DT_DIR)
        }
        NewKind::File(_) => {
            txn.vsb_add(vsb::NUM_FILES, 1)?;
            (S_IFREG | 0o644, DT_REG)
        }
    };
    txn.vsb_set(vsb::LAST_MOD_TIME, now);

    let mut fields: Vec<XField> = Vec::new();
    let mut name_field = name.as_bytes().to_vec();
    name_field.push(0);
    fields.push((INO_EXT_TYPE_NAME, XF_DO_NOT_COPY, name_field));
    if let NewKind::File(data) = kind
        && !data.is_empty()
    {
        // Data blocks one at a time from the front of the device, in
        // extents of consecutive blocks.
        let blocks = data.len().div_ceil(bs);
        let mut extents: Vec<(u64, u64, u64)> = Vec::new();
        for (index, chunk) in data.chunks(bs).enumerate() {
            let paddr = spaceman::allocate(txn, false)?;
            let mut block = chunk.to_vec();
            block.resize(bs, 0);
            txn.dirty.insert(
                paddr,
                Block {
                    data: block,
                    object: false,
                },
            );
            txn.file_data.insert(paddr);
            match extents.last_mut() {
                Some((_, start, count)) if *start + *count == paddr => *count += 1,
                _ => extents.push(((index * bs) as u64, paddr, 1)),
            }
        }
        txn.vsb_add(vsb::ALLOC_COUNT, blocks as i64)?;
        txn.vsb_add(vsb::TOTAL_BLOCKS_ALLOCED, blocks as i64)?;
        for (logical, paddr, count) in extents {
            let mut key = j_header(ino, APFS_TYPE_FILE_EXTENT).to_le_bytes().to_vec();
            key.extend_from_slice(&logical.to_le_bytes());
            let mut value = alloc::vec![0u8; 24];
            put64(&mut value, 0, count * bs as u64);
            put64(&mut value, 8, paddr);
            txn.tree_insert(TreeId::Fs, key, Some(value))?;
            let key = j_header(paddr, APFS_TYPE_EXTENT).to_le_bytes().to_vec();
            let mut value = alloc::vec![0u8; 20];
            put64(&mut value, 0, count | KIND_NEW << 60);
            put64(&mut value, 8, ino);
            put32(&mut value, 16, 1);
            txn.tree_insert(TreeId::ExtentRef, key, Some(value))?;
        }
        let key = j_header(ino, APFS_TYPE_DSTREAM_ID).to_le_bytes().to_vec();
        txn.tree_insert(TreeId::Fs, key, Some(1u32.to_le_bytes().to_vec()))?;
        let mut dstream = alloc::vec![0u8; 40];
        put64(&mut dstream, 0, data.len() as u64);
        put64(&mut dstream, 8, (blocks * bs) as u64);
        fields.push((INO_EXT_TYPE_DSTREAM, XF_SYSTEM_FIELD, dstream));
    }

    let mut inode = alloc::vec![0u8; INODE_VAL_BYTES];
    put64(&mut inode, INO_PARENT_ID, parent);
    put64(&mut inode, 8, ino);
    for at in [16, INO_MOD_TIME, INO_CHANGE_TIME, 40] {
        put64(&mut inode, at, now);
    }
    put64(&mut inode, 48, INODE_NO_RSRC_FORK);
    let links = if dtype == DT_DIR { 0 } else { 1 };
    put32(&mut inode, INO_NLINK, links);
    put16(&mut inode, INO_MODE, mode);
    inode.extend_from_slice(&encode_xfields(&fields));
    txn.tree_insert(TreeId::Fs, inode_key(ino), Some(inode))?;

    let mut key = j_header(parent, APFS_TYPE_DIR_REC).to_le_bytes().to_vec();
    let length = name.len() + 1;
    if hashed(txn) {
        let Some(hash) = name_hash(name, txn.case_insensitive) else {
            return refused("non-ASCII names on a normalization-insensitive volume");
        };
        key.extend_from_slice(&(length as u32 | hash << 10).to_le_bytes());
    } else {
        key.extend_from_slice(&(length as u16).to_le_bytes());
    }
    key.extend_from_slice(name.as_bytes());
    key.push(0);
    let mut value = alloc::vec![0u8; DREC_VAL_BYTES];
    put64(&mut value, 0, ino);
    put64(&mut value, 8, now);
    value[16..18].copy_from_slice(&dtype.to_le_bytes());
    txn.tree_insert(TreeId::Fs, key, Some(value))?;

    let mut parent_inode = read_inode(txn, parent)?;
    put32(&mut parent_inode, INO_NLINK, children);
    put64(&mut parent_inode, INO_MOD_TIME, now);
    put64(&mut parent_inode, INO_CHANGE_TIME, now);
    write_inode(txn, parent, parent_inode)?;
    Ok(ino)
}

// SPDX-License-Identifier: GPL-2.0-only
//! One transaction: the container superblock, ephemeral objects and new
//! blocks in memory, object copy-on-write, and the checkpoint commit.
//!
//! Ported from linux-apfs-rw `transaction.c`, `object.c` and `super.c`
//! (commit e9bd164b), Copyright (C) 2018-2019 Ernesto A. Fernández
//! <ernesto.mnd.fernandez@gmail.com>.
use super::{
    Result, WriteError, btree::TreeId, le32, le64, malformed, node::Kind, put64, refused, spaceman,
};
use crate::apfs::{
    ApfsError, Container, Volume,
    object::{self, OBJ_EPHEMERAL, OBJ_PHYSICAL, OBJ_STORAGETYPE_MASK, OBJECT_TYPE_MASK},
};
use crate::payload::WriteAt;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    format, vec,
    vec::Vec,
};

const NX_MAGIC: &[u8; 4] = b"NXSB";
const APFS_MAGIC: &[u8; 4] = b"APSB";
const OBJECT_TYPE_NX_SUPERBLOCK: u32 = 0x01;
const OBJECT_TYPE_CHECKPOINT_MAP: u32 = 0x0c;
const OBJECT_TYPE_FS: u32 = 0x0d;
const OBJECT_TYPE_OMAP: u32 = 0x0b;
const OBJECT_TYPE_BTREE: u32 = 0x02;
const OBJECT_TYPE_NX_REAPER: u32 = 0x11;
const CHECKPOINT_MAP_LAST: u32 = 0x0000_0001;
/// The top bit of `nx_xp_*_blocks` marks an area stored as a B-tree.
const XP_NONCONTIGUOUS: u32 = 0x8000_0000;
/// `sizeof(checkpoint_mapping_t)` and the header before the first one.
const CPM_ENTRY: usize = 40;
const CPM_HEADER: usize = 40;
/// Ephemeral objects larger than this are refused (linux-apfs-rw stops at
/// two blocks; a big container's space manager can be larger).
const EPHEMERAL_MAX_BLOCKS: usize = 64;
/// Object identifiers below this are reserved (`OID_RESERVED_COUNT`).
const OID_RESERVED_COUNT: u64 = 1024;

const NX_INCOMPAT_VERSION2: u64 = 0x0000_0002;
const NX_INCOMPAT_FUSION: u64 = 0x0000_0100;

const APFS_INCOMPAT_CASE_INSENSITIVE: u64 = 0x0000_0001;
const APFS_INCOMPAT_NORMALIZATION_INSENSITIVE: u64 = 0x0000_0008;
const APFS_INCOMPAT_EXTENT_PREALLOC_FLAG: u64 = 0x0000_0080;
const APFS_FS_UNENCRYPTED: u64 = 0x0000_0001;
const APFS_FS_SPILLEDOVER: u64 = 0x0000_0010;
const APFS_FS_RUN_SPILLOVER_CLEANER: u64 = 0x0000_0020;
const OMAP_MANUALLY_MANAGED: u32 = 0x01;
const OMAP_ENCRYPTING: u32 = 0x02;
const OMAP_DECRYPTING: u32 = 0x04;
const OMAP_KEYROLLING: u32 = 0x08;
const MODIFIED_NAMELEN: usize = 32;
const MAX_HIST: usize = 8;
/// What this writer records in `apfs_modified_by`.
const MODIFIED_BY_ID: &[u8] = b"stela (linux-apfs-rw port)";

/// Offsets in `nx_superblock_t`.
pub(super) mod nx {
    pub(in super::super) const NEXT_OID: usize = 0x58;
    pub(in super::super) const NEXT_XID: usize = 0x60;
    pub(in super::super) const DESC_BLOCKS: usize = 0x68;
    pub(in super::super) const DATA_BLOCKS: usize = 0x6c;
    pub(in super::super) const DESC_BASE: usize = 0x70;
    pub(in super::super) const DATA_BASE: usize = 0x78;
    pub(in super::super) const DESC_NEXT: usize = 0x80;
    pub(in super::super) const DATA_NEXT: usize = 0x84;
    pub(in super::super) const DESC_INDEX: usize = 0x88;
    pub(in super::super) const DESC_LEN: usize = 0x8c;
    pub(in super::super) const DATA_INDEX: usize = 0x90;
    pub(in super::super) const DATA_LEN: usize = 0x94;
    pub(in super::super) const SPACEMAN_OID: usize = 0x98;
    pub(in super::super) const OMAP_OID: usize = 0xa0;
    pub(in super::super) const REAPER_OID: usize = 0xa8;
    pub(in super::super) const MAX_FILE_SYSTEMS: usize = 0xb4;
    pub(in super::super) const FS_OID: usize = 0xb8;
    pub(in super::super) const BLOCKED_OUT_COUNT: usize = 0x4e0;
    pub(in super::super) const EVICT_MAPPING_TREE_OID: usize = 0x4e8;
    pub(in super::super) const FUSION_MT_OID: usize = 0x548;
    pub(in super::super) const FUSION_WBC_OID: usize = 0x550;
}

/// Offsets in `apfs_superblock_t`.
pub(super) mod vsb {
    pub(in super::super) const INCOMPAT: usize = 0x38;
    pub(in super::super) const UNMOUNT_TIME: usize = 0x40;
    pub(in super::super) const RESERVE_BLOCK_COUNT: usize = 0x48;
    pub(in super::super) const QUOTA_BLOCK_COUNT: usize = 0x50;
    pub(in super::super) const ALLOC_COUNT: usize = 0x58;
    pub(in super::super) const ROOT_TREE_TYPE: usize = 0x74;
    pub(in super::super) const EXTENTREF_TREE_TYPE: usize = 0x78;
    pub(in super::super) const OMAP_OID: usize = 0x80;
    pub(in super::super) const ROOT_TREE_OID: usize = 0x88;
    pub(in super::super) const EXTENTREF_TREE_OID: usize = 0x90;
    pub(in super::super) const SNAP_META_TREE_OID: usize = 0x98;
    pub(in super::super) const REVERT_TO_XID: usize = 0xa0;
    pub(in super::super) const REVERT_TO_SBLOCK_OID: usize = 0xa8;
    #[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]
    pub(in super::super) const NEXT_OBJ_ID: usize = 0xb0;
    pub(in super::super) const NUM_FILES: usize = 0xb8;
    pub(in super::super) const NUM_DIRECTORIES: usize = 0xc0;
    pub(in super::super) const NUM_SNAPSHOTS: usize = 0xd8;
    pub(in super::super) const TOTAL_BLOCKS_ALLOCED: usize = 0xe0;
    pub(in super::super) const TOTAL_BLOCKS_FREED: usize = 0xe8;
    pub(in super::super) const LAST_MOD_TIME: usize = 0x100;
    pub(in super::super) const FS_FLAGS: usize = 0x108;
    pub(in super::super) const MODIFIED_BY: usize = 0x140;
    pub(in super::super) const ROOT_TO_XID: usize = 0x3c8;
    pub(in super::super) const ER_STATE_OID: usize = 0x3d0;
    pub(in super::super) const INTEGRITY_META_OID: usize = 0x400;
    pub(in super::super) const FEXT_TREE_OID: usize = 0x408;
    pub(in super::super) const SEC_ROOT_TREE_OID: usize = 0x448;
}

/// An ephemeral object, kept in memory and written to the checkpoint data
/// area on commit.
pub(super) struct Ephemeral {
    pub(super) object_type: u32,
    pub(super) subtype: u32,
    pub(super) fs_oid: u64,
    pub(super) oid: u64,
    pub(super) data: Vec<u8>,
}

/// A block allocated in this transaction and its current contents.
pub(super) struct Block {
    pub(super) data: Vec<u8>,
    /// An object, whose checksum is set on commit; bitmaps and file data
    /// are not.
    pub(super) object: bool,
}

pub(super) struct Txn<D> {
    device: D,
    base: u64,
    pub(super) block_size: usize,
    pub(super) block_count: u64,
    /// The new transaction identifier.
    pub(super) xid: u64,
    /// The transaction identifier of the checkpoint the transaction
    /// follows: no record that checkpoint's object maps reach is newer.
    pub(super) checkpoint_xid: u64,
    /// The container superblock of the newest checkpoint, being updated.
    pub(super) nx: Vec<u8>,
    pub(super) ephemeral: Vec<Ephemeral>,
    /// Every block this transaction allocated and will write.
    pub(super) dirty: BTreeMap<u64, Block>,
    /// The blocks of `dirty` that hold file data of a file this transaction
    /// created (test-support `create_file`): removing that file frees them
    /// (`spaceman::free_blocks`). Every other block of `dirty` stays out of
    /// a freed range.
    pub(super) file_data: BTreeSet<u64>,
    pub(super) sm: spaceman::State,
    pub(super) vol_oid: u64,
    /// Where the volume superblock now is: a block of `dirty`.
    pub(super) vsb_paddr: u64,
    /// The volume's `apfs_fs_alloc_count` when the transaction began.
    initial_alloc: u64,
    pub(super) fs_kind: Kind,
    pub(super) case_insensitive: bool,
    /// Block zero was older than the newest valid checkpoint, which the
    /// transaction started from, or failed its checksum.
    pub(super) recovered: bool,
}

fn io<E: core::fmt::Debug>(error: E) -> WriteError {
    WriteError::Io(format!("{error:?}"))
}

impl<D: WriteAt> Txn<D> {
    /// Read the newest checkpoint and check that the container and the
    /// volume are within scope; changes nothing.
    pub(super) fn open(mut device: D, base: u64, volume: &Volume) -> Result<Self> {
        let superblock = Container::open(&mut device, base)?.superblock;
        let block_size = superblock.block_size as usize;
        let mut txn = Self {
            device,
            base,
            block_size,
            block_count: superblock.block_count,
            xid: 0,
            checkpoint_xid: superblock.xid,
            nx: Vec::new(),
            ephemeral: Vec::new(),
            dirty: BTreeMap::new(),
            file_data: BTreeSet::new(),
            sm: spaceman::State::default(),
            vol_oid: 0,
            vsb_paddr: 0,
            initial_alloc: 0,
            fs_kind: Kind::Fs { hashed: false },
            case_insensitive: false,
            recovered: false,
        };
        let end = base
            .checked_add(superblock.block_count.saturating_mul(block_size as u64))
            .ok_or(ApfsError::Malformed("container size overflows"))?;
        if txn.device.len() < end {
            return refused("the device is smaller than the container");
        }
        let zero = txn.read_raw(0)?;
        // A block zero that fails its checksum (a torn or garbled copy) was
        // read by the reader only to find the ring, from which it took a
        // checkpoint that confirms the ring's geometry; the commit writes
        // block zero again.
        let zero_xid = if object::checksum_valid(&zero) {
            Some(le64(&zero, 16)?)
        } else {
            None
        };
        let nx_paddr = if superblock.paddr != 0 {
            // The reader found a valid checkpoint newer than block zero: the
            // container was not cleanly unmounted (a crash or a hard stop),
            // and it is mounted from that checkpoint, as Apple's driver
            // does. Its own descriptor fields locate it; its map and
            // ephemeral objects are verified below.
            if zero_xid.is_some_and(|zero_xid| superblock.xid <= zero_xid) {
                return malformed("the reader chose a checkpoint older than block zero");
            }
            txn.recovered = true;
            txn.nx = txn.read_object(superblock.paddr)?;
            superblock.paddr
        } else {
            // Block zero is the newest valid superblock; it must be a copy of
            // the last block of its checkpoint in the descriptor ring.
            let Some(zero_xid) = zero_xid else {
                return malformed("the reader chose a block zero that fails its checksum");
            };
            let desc_base = le64(&zero, nx::DESC_BASE)?;
            let desc_blocks = le32(&zero, nx::DESC_BLOCKS)?;
            let desc_index = le32(&zero, nx::DESC_INDEX)?;
            let desc_len = le32(&zero, nx::DESC_LEN)?;
            if desc_blocks == 0 || desc_blocks & XP_NONCONTIGUOUS != 0 || desc_len == 0 {
                return refused("this checkpoint descriptor area");
            }
            let last = (u64::from(desc_index) + u64::from(desc_len) - 1) % u64::from(desc_blocks);
            let Some(nx_paddr) = desc_base.checked_add(last) else {
                return malformed("block zero's checkpoint descriptor area");
            };
            let slot = txn.read_raw(nx_paddr)?;
            if !object::checksum_valid(&slot) || le64(&slot, 16)? != zero_xid {
                return refused(
                    "block zero is newer than every valid checkpoint in the descriptor area",
                );
            }
            txn.nx = slot;
            // As apfsck compares them: the counters and flags may differ.
            let same = |range: core::ops::Range<usize>| txn.nx[range.clone()] == zero[range];
            if !same(0x08..0x3d8) || !same(0x4d8..0x4f0) || !same(0x4f8..block_size) {
                return refused("block zero differs from the newest checkpoint superblock");
            }
            nx_paddr
        };
        if le64(&txn.nx, 16)? != superblock.xid {
            return malformed("the checkpoint superblock changed while it was read");
        }
        txn.check_container(nx_paddr)?;
        txn.read_ephemeral()?;
        // The commit records `xid + 1` as the next one.
        let xid = superblock.xid.saturating_add(1);
        txn.xid = xid.max(le64(&txn.nx, nx::NEXT_XID)?);
        if txn.xid == u64::MAX {
            return malformed("the container's transaction identifiers are exhausted");
        }
        spaceman::open(&mut txn)?;
        spaceman::flush_queues(&mut txn)?;
        txn.open_volume(volume)?;
        Ok(txn)
    }

    fn check_container(&self, nx_paddr: u64) -> Result<()> {
        let nx = &self.nx;
        if nx.get(32..36) != Some(NX_MAGIC)
            || le32(nx, 24)? & OBJECT_TYPE_MASK != OBJECT_TYPE_NX_SUPERBLOCK
        {
            return malformed("not a container superblock");
        }
        let incompat = le64(nx, 64)?;
        if incompat & NX_INCOMPAT_FUSION != 0 {
            return refused("Fusion containers");
        }
        if incompat & !NX_INCOMPAT_VERSION2 != 0 {
            return refused(format!("incompatible container features {incompat:#x}"));
        }
        let rocompat = le64(nx, 56)?;
        if rocompat != 0 {
            return refused(format!(
                "read-only compatible container features {rocompat:#x}"
            ));
        }
        if le64(nx, nx::BLOCKED_OUT_COUNT)? != 0 {
            return refused("a container whose resize is in progress (blocked-out range)");
        }
        if le64(nx, nx::EVICT_MAPPING_TREE_OID)? != 0 {
            return refused("a container with an eviction mapping tree");
        }
        if le64(nx, nx::FUSION_MT_OID)? != 0 || le64(nx, nx::FUSION_WBC_OID)? != 0 {
            return refused("Fusion structures");
        }
        let desc_blocks = le32(nx, nx::DESC_BLOCKS)?;
        let data_blocks = le32(nx, nx::DATA_BLOCKS)?;
        if desc_blocks & XP_NONCONTIGUOUS != 0 || data_blocks & XP_NONCONTIGUOUS != 0 {
            return refused("checkpoint areas stored as B-trees");
        }
        if desc_blocks < 2 || data_blocks == 0 {
            return malformed("checkpoint areas are too small");
        }
        for (index, len, next, blocks) in [
            (nx::DESC_INDEX, nx::DESC_LEN, nx::DESC_NEXT, desc_blocks),
            (nx::DATA_INDEX, nx::DATA_LEN, nx::DATA_NEXT, data_blocks),
        ] {
            let (index, len, next) = (le32(nx, index)?, le32(nx, len)?, le32(nx, next)?);
            if index >= blocks || len > blocks || next != (index + len) % blocks {
                return malformed("checkpoint ring indices are inconsistent");
            }
        }
        // Both rings lie inside the container, so a block of either is
        // `base + index` without overflow.
        for (base, blocks) in [
            (le64(nx, nx::DESC_BASE)?, desc_blocks),
            (le64(nx, nx::DATA_BASE)?, data_blocks),
        ] {
            if base == 0
                || base
                    .checked_add(u64::from(blocks))
                    .is_none_or(|end| end > self.block_count)
            {
                return malformed("a checkpoint area lies outside the container");
            }
        }
        // The commit writes into one ring while the other holds the
        // checkpoint it follows, so the two must not share a block.
        let (desc_start, data_start) = (le64(nx, nx::DESC_BASE)?, le64(nx, nx::DATA_BASE)?);
        if desc_start < data_start + u64::from(data_blocks)
            && data_start < desc_start + u64::from(desc_blocks)
        {
            return malformed("the checkpoint descriptor and data areas overlap");
        }
        let desc_base = le64(nx, nx::DESC_BASE)?;
        let desc_len = le32(nx, nx::DESC_LEN)?;
        if desc_len == 0 {
            return malformed("a checkpoint without descriptor blocks");
        }
        let last = (le32(nx, nx::DESC_INDEX)? + desc_len - 1) % desc_blocks;
        if desc_base + u64::from(last) != nx_paddr {
            return malformed(
                "the newest checkpoint superblock is not the last block of its checkpoint",
            );
        }
        Ok(())
    }

    /// The ephemeral objects of the newest checkpoint, through its
    /// checkpoint-mapping blocks (`apfs_read_ephemeral_objects`).
    fn read_ephemeral(&mut self) -> Result<()> {
        let bs = self.block_size;
        let desc_base = le64(&self.nx, nx::DESC_BASE)?;
        let desc_blocks = le32(&self.nx, nx::DESC_BLOCKS)?;
        let desc_index = le32(&self.nx, nx::DESC_INDEX)?;
        let desc_len = le32(&self.nx, nx::DESC_LEN)?;
        let data_base = le64(&self.nx, nx::DATA_BASE)?;
        let data_blocks = le32(&self.nx, nx::DATA_BLOCKS)?;
        let data_index = le32(&self.nx, nx::DATA_INDEX)?;
        let data_len = le32(&self.nx, nx::DATA_LEN)?;
        let max_maps = (bs - CPM_HEADER) / CPM_ENTRY;
        // The blocks of the data window claimed so far, as ranges counted
        // from `nx_xp_data_index`: two mappings never share a block.
        let mut claimed = alloc::collections::BTreeMap::<u64, u64>::new();
        // The identifiers mapped so far: an ephemeral object is found by its
        // identifier alone, so a second object with one would never be.
        let mut oids = BTreeSet::<u64>::new();
        // Every block of the checkpoint carries its checksum and its
        // transaction, as Apple's driver and apfsck require of the
        // checkpoint they mount; one that does not is never trusted.
        let xid = le64(&self.nx, 16)?;
        let unverified = |what: &str| -> Result<()> {
            refused(format!(
                "the newest checkpoint's {what} fails its checksum or transaction (xid {xid:#x})"
            ))
        };
        for i in 0..desc_len - 1 {
            let paddr = desc_base + u64::from((desc_index + i) % desc_blocks);
            let cpm = self.read_raw(paddr)?;
            if !object::checksum_valid(&cpm) || le64(&cpm, 16)? != xid {
                return unverified("checkpoint-map block");
            }
            if le32(&cpm, 24)? != OBJ_PHYSICAL | OBJECT_TYPE_CHECKPOINT_MAP {
                return malformed("expected a checkpoint-mapping block");
            }
            let flags = le32(&cpm, 32)?;
            let count = le32(&cpm, 36)? as usize;
            if count > max_maps || (flags & CHECKPOINT_MAP_LAST != 0) != (i == desc_len - 2) {
                return malformed("checkpoint-mapping block");
            }
            for entry in 0..count {
                let at = CPM_HEADER + entry * CPM_ENTRY;
                let object_type = le32(&cpm, at)?;
                let subtype = le32(&cpm, at + 4)?;
                let size = le32(&cpm, at + 8)? as usize;
                let fs_oid = le64(&cpm, at + 16)?;
                let oid = le64(&cpm, at + 24)?;
                let mapped = le64(&cpm, at + 32)?;
                if size == 0 || !size.is_multiple_of(bs) || size / bs > EPHEMERAL_MAX_BLOCKS {
                    return refused(format!("an ephemeral object of {size} bytes"));
                }
                if mapped < data_base || mapped - data_base >= u64::from(data_blocks) {
                    return malformed("an ephemeral object outside the checkpoint data area");
                }
                // The whole object lies in the checkpoint's own part of the
                // data ring, `nx_xp_data_len` blocks from `nx_xp_data_index`,
                // counted from there so that a part that wraps round the end
                // of the ring is one range. The commit writes only outside
                // that part, so it never overwrites an object of the
                // checkpoint it follows.
                let from_index = (mapped - data_base + u64::from(data_blocks)
                    - u64::from(data_index))
                    % u64::from(data_blocks);
                if from_index + (size / bs) as u64 > u64::from(data_len) {
                    return malformed("an ephemeral object outside its checkpoint's data blocks");
                }
                let end = from_index + (size / bs) as u64;
                let after_previous = claimed
                    .range(..end)
                    .next_back()
                    .is_none_or(|(_, &previous_end)| previous_end <= from_index);
                if !after_previous {
                    return malformed("two ephemeral objects share a block");
                }
                claimed.insert(from_index, end);
                if !oids.insert(oid) {
                    return malformed("two ephemeral objects share an identifier");
                }
                let mut data = vec![0u8; size];
                let mut index = (mapped - data_base) as u32;
                for chunk in data.chunks_exact_mut(bs) {
                    chunk.copy_from_slice(&self.read_raw(data_base + u64::from(index))?);
                    index = (index + 1) % data_blocks;
                }
                if !object::checksum_valid(&data) || le64(&data, 16)? != xid {
                    return unverified("ephemeral object");
                }
                if le64(&data, 8)? != oid
                    || le32(&data, 24)? != object_type
                    || object_type & OBJ_STORAGETYPE_MASK != OBJ_EPHEMERAL
                {
                    return malformed("an ephemeral object disagrees with its mapping");
                }
                self.ephemeral.push(Ephemeral {
                    object_type,
                    subtype,
                    fs_oid,
                    oid,
                    data,
                });
            }
        }
        let reaper = le64(&self.nx, nx::REAPER_OID)?;
        match self.ephemeral.iter().find(|object| object.oid == reaper) {
            Some(object) if object.object_type & OBJECT_TYPE_MASK == OBJECT_TYPE_NX_REAPER => {
                Ok(())
            }
            _ => malformed("the container has no reaper"),
        }
    }

    /// Find the volume, check it, and copy its superblock and object map
    /// for writing (`apfs_map_volume_super` and `apfs_read_omap` with
    /// write access).
    fn open_volume(&mut self, volume: &Volume) -> Result<()> {
        let max = (le32(&self.nx, nx::MAX_FILE_SYSTEMS)? as usize).min(100);
        let mut found = None;
        // Where every volume's superblock is: the copy-on-write frees the
        // block of this one, which no other volume may still map.
        let mut paddrs = Vec::new();
        for index in 0..max {
            let oid = le64(&self.nx, nx::FS_OID + index * 8)?;
            if oid == 0 {
                continue;
            }
            let Some(mapping) = self.omap_lookup(TreeId::NxOmap, oid)? else {
                return malformed("a volume missing from the container object map");
            };
            paddrs.push(mapping.paddr);
            if found.is_some() {
                continue;
            }
            let block = self.read_object(mapping.paddr)?;
            if block.get(0xf0..0x100) == Some(&volume.uuid[..]) {
                found = Some((oid, mapping.paddr));
            }
        }
        let Some((oid, paddr)) = found else {
            return Err(WriteError::NotFound(format!("volume {}", volume.name)));
        };
        if paddrs.iter().filter(|&&other| other == paddr).count() > 1 {
            return malformed("two volumes share a superblock");
        }
        if paddr != volume.paddr {
            return refused("the volume was read from an older state of the container");
        }
        let vsb = self.read_object(paddr)?;
        self.check_volume(&vsb)?;
        // The transaction also frees this volume's object map and, as they
        // change, the roots of its object map tree and extent-reference
        // tree; no other volume may use one of those blocks. Nodes below
        // the roots are not compared: that would mean walking every
        // volume's trees.
        let own = self.volume_roots(&vsb)?;
        for &other in paddrs.iter().filter(|&&other| other != paddr) {
            let other = self.read_object(other)?;
            if other.get(32..36) != Some(APFS_MAGIC)
                || le32(&other, 24)? & OBJECT_TYPE_MASK != OBJECT_TYPE_FS
            {
                return malformed("not a volume superblock");
            }
            let theirs = self.volume_roots(&other)?;
            if theirs
                .iter()
                .any(|&block| block != 0 && own.contains(&block))
            {
                return malformed("two volumes share an object map or tree root");
            }
        }
        let incompat = le64(&vsb, vsb::INCOMPAT)?;
        self.case_insensitive = incompat & APFS_INCOMPAT_CASE_INSENSITIVE != 0;
        self.fs_kind = Kind::Fs {
            hashed: incompat
                & (APFS_INCOMPAT_CASE_INSENSITIVE | APFS_INCOMPAT_NORMALIZATION_INSENSITIVE)
                != 0,
        };
        self.vol_oid = oid;
        // Copy the volume superblock and its object map, as every
        // linux-apfs-rw transaction does when it starts.
        self.vsb_paddr = self.cow_virtual(TreeId::NxOmap, oid)?;
        self.initial_alloc = le64(self.vsb(), vsb::ALLOC_COUNT)?;
        self.omap_phys_writable(TreeId::VolOmap)?;
        Ok(())
    }

    /// The physical blocks besides its superblock that a transaction on a
    /// volume copies and frees: its object map, the root of that map's
    /// tree and the root of its extent-reference tree (`0` where a volume
    /// has none, or its tree is not a physical one).
    fn volume_roots(&mut self, vsb: &[u8]) -> Result<[u64; 3]> {
        let omap = le64(vsb, vsb::OMAP_OID)?;
        let map = self.read_object(omap)?;
        if le32(&map, 24)? != OBJ_PHYSICAL | OBJECT_TYPE_OMAP {
            return malformed("expected a volume object map");
        }
        let omap_tree = le64(&map, super::btree::OMAP_TREE_OID)?;
        let physical = OBJ_PHYSICAL | OBJECT_TYPE_BTREE;
        let extentref = if le32(vsb, vsb::EXTENTREF_TREE_TYPE)? == physical {
            le64(vsb, vsb::EXTENTREF_TREE_OID)?
        } else {
            0
        };
        Ok([omap, omap_tree, extentref])
    }

    fn check_volume(&mut self, vsb: &[u8]) -> Result<()> {
        if vsb.get(32..36) != Some(APFS_MAGIC)
            || le32(vsb, 24)? & OBJECT_TYPE_MASK != OBJECT_TYPE_FS
        {
            return malformed("not a volume superblock");
        }
        let incompat = le64(vsb, vsb::INCOMPAT)?;
        // `APFS_INCOMPAT_EXTENT_PREALLOC_FLAG` only lets file extents carry
        // a preallocated flag, as linux-apfs-rw reads it; removal refuses
        // such extents.
        let known = APFS_INCOMPAT_CASE_INSENSITIVE
            | APFS_INCOMPAT_NORMALIZATION_INSENSITIVE
            | APFS_INCOMPAT_EXTENT_PREALLOC_FLAG;
        if incompat & 0x20 != 0 {
            return refused("sealed volumes");
        }
        if incompat & 0x02 != 0 {
            return refused("volumes with dataless snapshots");
        }
        if incompat & 0x04 != 0 {
            return refused("volumes whose encryption is being rolled");
        }
        if incompat & 0x10 != 0 {
            return refused("volumes with an incomplete restore");
        }
        if incompat & !known != 0 {
            return refused(format!("incompatible volume features {incompat:#x}"));
        }
        let rocompat = le64(vsb, 0x30)?;
        if rocompat != 0 {
            return refused(format!(
                "read-only compatible volume features {rocompat:#x}"
            ));
        }
        let fs_flags = le64(vsb, vsb::FS_FLAGS)?;
        if fs_flags & APFS_FS_UNENCRYPTED == 0 {
            return refused("encrypted volumes");
        }
        if fs_flags & (APFS_FS_SPILLEDOVER | APFS_FS_RUN_SPILLOVER_CLEANER) != 0 {
            return refused("volumes spilled over to a Fusion tier");
        }
        if le64(vsb, vsb::NUM_SNAPSHOTS)? != 0 {
            return refused("volumes with snapshots");
        }
        for (at, what) in [
            (vsb::REVERT_TO_XID, "a pending revert to a snapshot"),
            (vsb::REVERT_TO_SBLOCK_OID, "a pending revert to a snapshot"),
            (vsb::ROOT_TO_XID, "a volume rooted in a snapshot"),
            (vsb::ER_STATE_OID, "encryption rolling in progress"),
            (vsb::INTEGRITY_META_OID, "sealed volumes"),
            (vsb::FEXT_TREE_OID, "sealed volumes"),
            (vsb::SEC_ROOT_TREE_OID, "a secondary file-system root"),
        ] {
            if le64(vsb, at)? != 0 {
                return refused(what);
            }
        }
        if le32(vsb, vsb::ROOT_TREE_TYPE)? != OBJECT_TYPE_BTREE {
            return refused("a file-system tree that is not a virtual B-tree");
        }
        if le32(vsb, vsb::EXTENTREF_TREE_TYPE)? != OBJ_PHYSICAL | OBJECT_TYPE_BTREE {
            return refused("an extent-reference tree that is not a physical B-tree");
        }
        let snapshots = le64(vsb, vsb::SNAP_META_TREE_OID)?;
        if snapshots != 0 {
            let root = self.read_object(snapshots)?;
            if root.len() < 40 || le64(&root, root.len() - 16)? != 0 {
                return refused("volumes with snapshot metadata");
            }
        }
        let omap = self.read_object(le64(vsb, vsb::OMAP_OID)?)?;
        if le32(&omap, 24)? != OBJ_PHYSICAL | OBJECT_TYPE_OMAP {
            return malformed("expected a volume object map");
        }
        let omap_flags = le32(&omap, 32)?;
        if omap_flags & (OMAP_ENCRYPTING | OMAP_DECRYPTING | OMAP_KEYROLLING) != 0 {
            return refused("an object map being encrypted or rekeyed");
        }
        if omap_flags & OMAP_MANUALLY_MANAGED != 0 {
            return malformed("a manually managed volume object map");
        }
        if le32(&omap, 36)? != 0 || le64(&omap, 0x40)? != 0 {
            return refused("volumes with snapshots");
        }
        if le64(&omap, 0x48)? != 0 || le64(&omap, 0x50)? != 0 {
            return refused("an object map with a pending revert");
        }
        if le32(&omap, 40)? != OBJ_PHYSICAL | OBJECT_TYPE_BTREE {
            return refused("an object map tree that is not a physical B-tree");
        }
        Ok(())
    }

    fn read_raw(&mut self, paddr: u64) -> Result<Vec<u8>> {
        if paddr >= self.block_count {
            return malformed("block address past the end of the container");
        }
        let mut block = vec![0u8; self.block_size];
        let offset = self.base + paddr * self.block_size as u64;
        self.device
            .read_at(offset, &mut block)
            .map_err(|e| ApfsError::Io(format!("{e:?}")))?;
        Ok(block)
    }

    /// A block's current contents: this transaction's copy if it has one.
    pub(super) fn read_block(&mut self, paddr: u64) -> Result<Vec<u8>> {
        match self.dirty.get(&paddr) {
            Some(block) => Ok(block.data.clone()),
            None => self.read_raw(paddr),
        }
    }

    /// An object, its checksum verified unless this transaction wrote it.
    pub(super) fn read_object(&mut self, paddr: u64) -> Result<Vec<u8>> {
        if let Some(block) = self.dirty.get(&paddr) {
            return Ok(block.data.clone());
        }
        let block = self.read_raw(paddr)?;
        if !object::checksum_valid(&block) {
            return Err(ApfsError::Checksum { paddr }.into());
        }
        Ok(block)
    }

    pub(super) fn is_new(&self, paddr: u64) -> bool {
        self.dirty.contains_key(&paddr)
    }

    /// Replace the contents of a block this transaction allocated.
    pub(super) fn put_block(&mut self, paddr: u64, data: Vec<u8>, object: bool) -> Result<()> {
        match self.dirty.get_mut(&paddr) {
            Some(block) => {
                *block = Block { data, object };
                Ok(())
            }
            None => malformed("a write to a block outside the transaction"),
        }
    }

    /// Copy a physical object to a new block (`apfs_read_object_block` with
    /// write access); the old block goes to the free queue.
    pub(super) fn cow_physical(&mut self, paddr: u64) -> Result<u64> {
        if self.is_new(paddr) {
            return Ok(paddr);
        }
        let mut block = self.read_object(paddr)?;
        if le32(&block, 24)? & OBJ_STORAGETYPE_MASK != OBJ_PHYSICAL || le64(&block, 8)? != paddr {
            return malformed("a physical object disagrees with its address");
        }
        let new = spaceman::allocate(self, true)?;
        put64(&mut block, 8, new);
        put64(&mut block, 16, self.xid);
        self.dirty.insert(
            new,
            Block {
                data: block,
                object: true,
            },
        );
        spaceman::free_blocks(self, paddr, 1)?;
        Ok(new)
    }

    /// Copy a virtual object to a new block and map it there under the new
    /// transaction (`apfs_omap_lookup_block_with_xid` with write access).
    pub(super) fn cow_virtual(&mut self, omap: TreeId, oid: u64) -> Result<u64> {
        let Some(mapping) = self.omap_lookup(omap, oid)? else {
            return malformed("a virtual object missing from its object map");
        };
        if self.is_new(mapping.paddr) {
            return Ok(mapping.paddr);
        }
        let mut block = self.read_object(mapping.paddr)?;
        if le64(&block, 8)? != oid || le32(&block, 24)? & OBJ_STORAGETYPE_MASK != 0 {
            return malformed("a virtual object disagrees with its mapping");
        }
        let new = spaceman::allocate(self, true)?;
        put64(&mut block, 16, self.xid);
        self.dirty.insert(
            new,
            Block {
                data: block,
                object: true,
            },
        );
        spaceman::free_blocks(self, mapping.paddr, 1)?;
        self.omap_move(omap, oid, mapping.xid, mapping.flags, new)?;
        Ok(new)
    }

    pub(super) fn vsb(&self) -> &[u8] {
        &self.dirty[&self.vsb_paddr].data
    }

    pub(super) fn vsb_mut(&mut self) -> &mut Vec<u8> {
        &mut self
            .dirty
            .get_mut(&self.vsb_paddr)
            .expect("the volume superblock is copied on open")
            .data
    }

    /// Add `delta` to a 64-bit counter of the volume superblock. A counter
    /// that would go below zero or wrap is malformed (a file removed from a
    /// volume that counts none), never published wrapped.
    pub(super) fn vsb_add(&mut self, at: usize, delta: i64) -> Result<()> {
        let Some(value) = le64(self.vsb(), at)?.checked_add_signed(delta) else {
            return malformed("a volume counter out of range");
        };
        put64(self.vsb_mut(), at, value);
        Ok(())
    }

    pub(super) fn vsb_set(&mut self, at: usize, value: u64) {
        put64(self.vsb_mut(), at, value);
    }

    /// Where an object map's `omap_phys_t` is.
    pub(super) fn omap_phys(&self, omap: TreeId) -> Result<u64> {
        match omap {
            TreeId::NxOmap => le64(&self.nx, nx::OMAP_OID),
            TreeId::VolOmap => le64(self.vsb(), vsb::OMAP_OID),
            _ => malformed("not an object map"),
        }
    }

    /// Copy an object map's `omap_phys_t` for writing and point its owner
    /// (the container or volume superblock) at the copy.
    pub(super) fn omap_phys_writable(&mut self, omap: TreeId) -> Result<u64> {
        let old = self.omap_phys(omap)?;
        let new = self.cow_physical(old)?;
        if new != old {
            match omap {
                TreeId::NxOmap => put64(&mut self.nx, nx::OMAP_OID, new),
                _ => self.vsb_set(vsb::OMAP_OID, new),
            }
        }
        Ok(new)
    }

    /// A new object identifier from the container (`nx_next_oid`). The
    /// identifiers below `OID_RESERVED_COUNT` are reserved for objects at
    /// fixed identifiers, and apfsck reports a virtual or ephemeral object
    /// among them, so a counter that would hand one out is malformed.
    pub(super) fn next_oid(&mut self) -> Result<u64> {
        let oid = le64(&self.nx, nx::NEXT_OID)?;
        if oid < OID_RESERVED_COUNT {
            return malformed("the container's next object identifier is a reserved one");
        }
        let Some(next) = oid.checked_add(1) else {
            return malformed("the container's object identifiers are exhausted");
        };
        put64(&mut self.nx, nx::NEXT_OID, next);
        Ok(oid)
    }

    /// Record this writer in the volume's modification history
    /// (`apfs_update_software_info`) and set its unmount time.
    fn finish_volume(&mut self, now_ns: u64) -> Result<()> {
        // The space manager counts each volume's allocations up to its
        // reserve (apfsck checks it; linux-apfs-rw leaves it alone).
        let alloc = le64(self.vsb(), vsb::ALLOC_COUNT)?;
        let quota = le64(self.vsb(), vsb::QUOTA_BLOCK_COUNT)?;
        if quota != 0 && alloc > quota && alloc > self.initial_alloc {
            return refused("the volume's block quota");
        }
        let reserve = le64(self.vsb(), vsb::RESERVE_BLOCK_COUNT)?;
        if reserve != 0 {
            // Both counts are 64-bit; their difference is taken exactly and
            // must fit the signed change, never wrap.
            let delta =
                i128::from(alloc.min(reserve)) - i128::from(self.initial_alloc.min(reserve));
            let Ok(delta) = i64::try_from(delta) else {
                return malformed("the volume's allocation count");
            };
            spaceman::add_reserved(self, delta)?;
        }
        let xid = self.xid;
        let vsb = self.vsb_mut();
        let entry = MODIFIED_NAMELEN + 16;
        let history = vsb::MODIFIED_BY;
        vsb.copy_within(history..history + (MAX_HIST - 1) * entry, history + entry);
        vsb[history..history + MODIFIED_NAMELEN].fill(0);
        vsb[history..history + MODIFIED_BY_ID.len()].copy_from_slice(MODIFIED_BY_ID);
        put64(vsb, history + MODIFIED_NAMELEN, now_ns);
        put64(vsb, history + MODIFIED_NAMELEN + 8, xid);
        put64(vsb, vsb::UNMOUNT_TIME, now_ns);
        Ok(())
    }

    /// Write the transaction as a new checkpoint (`apfs_transaction_commit_nx`
    /// and `apfs_checkpoint_end`), then copy its superblock to block zero
    /// (`apfs_make_super_copy`).
    pub(super) fn commit(mut self, now_ns: u64) -> Result<super::Committed<D>> {
        self.finish_volume(now_ns)?;
        spaceman::queue_freed(&mut self)?;
        spaceman::write_ip_bitmaps(&mut self)?;
        let bs = self.block_size;
        let xid = self.xid;

        // Lay the checkpoint out after the newest one in both rings.
        let desc_base = le64(&self.nx, nx::DESC_BASE)?;
        let desc_blocks = le32(&self.nx, nx::DESC_BLOCKS)?;
        let data_base = le64(&self.nx, nx::DATA_BASE)?;
        let data_blocks = le32(&self.nx, nx::DATA_BLOCKS)?;
        let desc_index = le32(&self.nx, nx::DESC_NEXT)?;
        let data_index = le32(&self.nx, nx::DATA_NEXT)?;
        let old_desc_len = le32(&self.nx, nx::DESC_LEN)?;
        let old_data_len = le32(&self.nx, nx::DATA_LEN)?;
        let max_maps = (bs - CPM_HEADER) / CPM_ENTRY;
        let cpm_count = self.ephemeral.len().div_ceil(max_maps).max(1);
        let desc_len = cpm_count as u32 + 1;
        let data_len: u32 = self
            .ephemeral
            .iter()
            .map(|o| (o.data.len() / bs) as u32)
            .sum();
        // linux-apfs-rw keeps a checkpoint within a quarter of each ring;
        // it also must not reach the checkpoint it supersedes.
        if desc_len > desc_blocks / 4 || desc_len + old_desc_len > desc_blocks {
            return refused("too many checkpoint descriptor blocks");
        }
        if data_len > data_blocks / 4 || data_len + old_data_len > data_blocks {
            return refused("too many checkpoint data blocks");
        }

        let mut cpm_blocks: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut data_writes: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut data_at = 0u32;
        for (index, object) in self.ephemeral.iter_mut().enumerate() {
            if index % max_maps == 0 {
                let slot = (desc_index + cpm_blocks.len() as u32) % desc_blocks;
                let paddr = desc_base + u64::from(slot);
                let mut cpm = vec![0u8; bs];
                put64(&mut cpm, 8, paddr);
                put64(&mut cpm, 16, xid);
                cpm[24..28]
                    .copy_from_slice(&(OBJ_PHYSICAL | OBJECT_TYPE_CHECKPOINT_MAP).to_le_bytes());
                cpm_blocks.push((paddr, cpm));
            }
            let paddr = data_base + u64::from((data_index + data_at) % data_blocks);
            let cpm = &mut cpm_blocks.last_mut().expect("a mapping block").1;
            let at = CPM_HEADER + (index % max_maps) * CPM_ENTRY;
            cpm[at..at + 4].copy_from_slice(&object.object_type.to_le_bytes());
            cpm[at + 4..at + 8].copy_from_slice(&object.subtype.to_le_bytes());
            cpm[at + 8..at + 12].copy_from_slice(&(object.data.len() as u32).to_le_bytes());
            put64(cpm, at + 16, object.fs_oid);
            put64(cpm, at + 24, object.oid);
            put64(cpm, at + 32, paddr);
            cpm[36..40].copy_from_slice(&((index % max_maps + 1) as u32).to_le_bytes());

            put64(&mut object.data, 16, xid);
            let checksum = object::fletcher64(&object.data);
            put64(&mut object.data, 0, checksum);
            for chunk in object.data.chunks_exact(bs) {
                let paddr = data_base + u64::from((data_index + data_at) % data_blocks);
                data_writes.push((paddr, chunk.to_vec()));
                data_at += 1;
            }
        }
        if cpm_blocks.is_empty() {
            return malformed("a checkpoint without ephemeral objects");
        }
        let last = cpm_blocks.len() - 1;
        for (index, (_, cpm)) in cpm_blocks.iter_mut().enumerate() {
            let flags = if index == last {
                CHECKPOINT_MAP_LAST
            } else {
                0
            };
            cpm[32..36].copy_from_slice(&flags.to_le_bytes());
            let checksum = object::fletcher64(cpm);
            put64(cpm, 0, checksum);
        }

        let nx_slot = (desc_index + cpm_blocks.len() as u32) % desc_blocks;
        let nx_paddr = desc_base + u64::from(nx_slot);
        put64(&mut self.nx, 16, xid);
        put64(&mut self.nx, nx::NEXT_XID, xid + 1);
        self.nx[nx::DESC_INDEX..nx::DESC_INDEX + 4].copy_from_slice(&desc_index.to_le_bytes());
        self.nx[nx::DESC_LEN..nx::DESC_LEN + 4].copy_from_slice(&desc_len.to_le_bytes());
        let desc_next = (desc_index + desc_len) % desc_blocks;
        self.nx[nx::DESC_NEXT..nx::DESC_NEXT + 4].copy_from_slice(&desc_next.to_le_bytes());
        self.nx[nx::DATA_INDEX..nx::DATA_INDEX + 4].copy_from_slice(&data_index.to_le_bytes());
        self.nx[nx::DATA_LEN..nx::DATA_LEN + 4].copy_from_slice(&data_len.to_le_bytes());
        let data_next = (data_index + data_len) % data_blocks;
        self.nx[nx::DATA_NEXT..nx::DATA_NEXT + 4].copy_from_slice(&data_next.to_le_bytes());
        let checksum = object::fletcher64(&self.nx);
        put64(&mut self.nx, 0, checksum);

        // Every block written below is new to this transaction or lies in the
        // free part of a checkpoint ring. The rings take only the checkpoint
        // laid out above: a block of the transaction there could overwrite
        // the checkpoint this one follows before the new superblock exists,
        // or be overwritten by the new checkpoint after it was counted
        // written.
        for (&paddr, block) in self.dirty.iter_mut() {
            if paddr == 0 || paddr >= self.block_count {
                return malformed("a new block outside the container");
            }
            if spaceman::in_checkpoint_ring(&self.sm, paddr) {
                return malformed("a new block inside a checkpoint area");
            }
            if block.object {
                if le64(&block.data, 16)? != xid {
                    return malformed("a new object without the new transaction identifier");
                }
                let checksum = object::fletcher64(&block.data);
                put64(&mut block.data, 0, checksum);
            }
        }
        let writes: Vec<(u64, Vec<u8>)> = core::mem::take(&mut self.dirty)
            .into_iter()
            .map(|(paddr, block)| (paddr, block.data))
            .chain(data_writes)
            .chain(cpm_blocks)
            .collect();
        for (paddr, data) in &writes {
            self.write_block(*paddr, data)?;
        }
        self.device.flush().map_err(io)?;
        // From here the new checkpoint may be on the device: a mount takes
        // the newest valid superblock of the descriptor ring.
        let nx = core::mem::take(&mut self.nx);
        let uncertain = |error: WriteError| match error {
            WriteError::Io(what) => WriteError::Uncertain(format!(
                "the new checkpoint superblock at block {nx_paddr:#x}: {what}"
            )),
            other => other,
        };
        self.write_block(nx_paddr, &nx).map_err(uncertain)?;
        self.device.flush().map_err(io).map_err(uncertain)?;
        // The commit has taken effect; block zero only catches up with it.
        let block_zero_error = self.write_block_zero(&nx).err().map(|error| match error {
            WriteError::Io(what) => what,
            other => format!("{other}"),
        });
        // A block zero left behind still opens the container from the new
        // checkpoint as long as it locates the ring; whether it does is
        // what the reader makes of the device now.
        let opens = block_zero_error.is_none()
            || Container::open(&mut self.device, self.base)
                .is_ok_and(|container| container.superblock.xid == xid);
        Ok(super::Committed {
            device: self.device,
            block_zero_error,
            opens,
            superblock: nx,
        })
    }

    /// Copy the new checkpoint's superblock to block zero
    /// (`apfs_make_super_copy`), trying again when the write fails or reads
    /// back different: a torn or garbled block zero is repaired at once
    /// where the device allows it.
    fn write_block_zero(&mut self, nx: &[u8]) -> Result<()> {
        const ATTEMPTS: usize = 3;
        let mut result = Ok(());
        for _ in 0..ATTEMPTS {
            result = self.write_block(0, nx);
            if result.is_ok() {
                break;
            }
        }
        result?;
        self.device.flush().map_err(io)
    }

    /// Write one block and read it back before the next write, as every
    /// Stambha disk write is: a device that drops or garbles a write fails
    /// the commit at that block instead of leaving it for the next open.
    fn write_block(&mut self, paddr: u64, data: &[u8]) -> Result<()> {
        let offset = self.base + paddr * self.block_size as u64;
        self.device.write_at(offset, data).map_err(io)?;
        let mut written = vec![0; data.len()];
        self.device.read_at(offset, &mut written).map_err(io)?;
        if written != data {
            return Err(WriteError::Io(format!(
                "block {paddr:#x} reads back different from what was written"
            )));
        }
        Ok(())
    }
}

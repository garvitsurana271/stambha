// SPDX-License-Identifier: GPL-2.0-only
//! The space manager: block allocation from the chunk bitmaps, the
//! internal pool that holds those bitmaps, and the free queues.
//!
//! Ported from linux-apfs-rw `spaceman.c` (commit e9bd164b), Copyright (C)
//! 2019 Ernesto A. Fernández <ernesto.mnd.fernandez@gmail.com>. Allocating a
//! block copies its chunk's bitmap and chunk-info block into the internal
//! pool unless this transaction already did; freed blocks, those old copies
//! included, go to the free queue of their device under the new
//! transaction, which keeps them allocated until a later transaction
//! flushes the queue. As in linux-apfs-rw, each transaction starts by
//! flushing what earlier transactions queued: no block the checkpoint it
//! follows names is among them, so a crash before the commit loses nothing.
use super::{
    Result,
    btree::TreeId,
    le16, le32, le64, malformed, put16, put32, put64, refused,
    txn::{Block, Txn, nx},
};
use crate::apfs::ApfsError;
use crate::apfs::object::{OBJECT_TYPE_BTREE_NODE, OBJECT_TYPE_MASK};
use crate::payload::WriteAt;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    format, vec,
    vec::Vec,
};

const OBJECT_TYPE_SPACEMAN: u32 = 0x05;
const OBJECT_TYPE_SPACEMAN_CIB: u32 = 0x07;
const SM_FLAG_VERSIONED: u32 = 0x01;
const IP_BM_INDEX_INVALID: u16 = 0xffff;
/// `sizeof(chunk_info_block_t)` and `sizeof(chunk_info_t)`.
const CIB_HEADER: usize = 40;
const CHUNK_INFO: usize = 32;

/// Offsets in `spaceman_phys_t`.
const SM_BLOCK_SIZE: usize = 0x20;
const SM_BLOCKS_PER_CHUNK: usize = 0x24;
const SM_CHUNKS_PER_CIB: usize = 0x28;
const SM_DEV_MAIN: usize = 0x30;
const SM_DEV_TIER2: usize = 0x60;
const SM_FLAGS: usize = 0x90;
const SM_IP_BLOCK_COUNT: usize = 0x98;
const SM_IP_BM_SIZE_IN_BLOCKS: usize = 0xa0;
const SM_IP_BM_BLOCK_COUNT: usize = 0xa4;
const SM_IP_BM_BASE: usize = 0xa8;
const SM_IP_BASE: usize = 0xb0;
const SM_FS_RESERVE_ALLOC_COUNT: usize = 0xc0;
const SM_FQ: usize = 0xc8;
const SFQ_BYTES: usize = 0x28;
const SM_IP_BM_FREE_HEAD: usize = 0x140;
const SM_IP_BM_FREE_TAIL: usize = 0x142;
const SM_IP_BM_XID_OFFSET: usize = 0x144;
const SM_IP_BITMAP_OFFSET: usize = 0x148;
const SM_IP_BM_FREE_NEXT_OFFSET: usize = 0x14c;
/// Offsets in `spaceman_device_t`.
const DEV_BLOCK_COUNT: usize = 0x00;
const DEV_CHUNK_COUNT: usize = 0x08;
const DEV_CIB_COUNT: usize = 0x10;
const DEV_CAB_COUNT: usize = 0x14;
const DEV_FREE_COUNT: usize = 0x18;
const DEV_ADDR_OFFSET: usize = 0x20;
/// Offsets in `spaceman_free_queue_t`.
const SFQ_COUNT: usize = 0x00;
const SFQ_TREE_OID: usize = 0x08;
const SFQ_OLDEST_XID: usize = 0x10;
const SFQ_NODE_LIMIT: usize = 0x18;

pub(super) const SFQ_IP: usize = 0;
pub(super) const SFQ_MAIN: usize = 1;

/// The checkpoint rings, the internal pool and its bitmap ring, as
/// `(base, blocks)`.
type Areas = [(u64, u64); 4];

/// The space manager's state beside its ephemeral object.
#[derive(Default)]
pub(super) struct State {
    /// The space manager's ephemeral object identifier. It is looked up by
    /// identifier each time, not by position: deleting an ephemeral
    /// free-queue node shifts the objects after it, and the checkpoint map
    /// may list the space manager after such nodes.
    oid: u64,
    blocks_per_chunk: u64,
    chunks_per_cib: usize,
    cib_count: usize,
    addr_offset: usize,
    ip_base: u64,
    ip_blocks: u64,
    /// The checkpoint descriptor and data rings, the internal pool and its
    /// bitmap ring, as `(base, blocks)`. The main device's bitmaps mark
    /// them all allocated; a block of one is never handed out.
    reserved: Areas,
    /// The internal pool's allocation bitmap, one block per entry.
    ip_bitmaps: Vec<Vec<u8>>,
    ip_dirty: Vec<bool>,
    /// The chunk bitmaps this transaction copied into the internal pool,
    /// each with the address of its chunk.
    chunk_bitmaps: BTreeMap<u64, u64>,
    /// The ranges this transaction freed, queued on commit.
    freed: Vec<(u64, u64)>,
    /// The node count of each free queue before this transaction flushed it.
    pub(super) queue_nodes: [u64; 2],
}

fn sm<D>(txn: &Txn<D>) -> Result<&[u8]> {
    match txn.ephemeral.iter().find(|object| object.oid == txn.sm.oid) {
        Some(object) => Ok(&object.data),
        None => malformed("the space manager is missing from the checkpoint"),
    }
}

fn sm_mut<D>(txn: &mut Txn<D>) -> Result<&mut Vec<u8>> {
    let oid = txn.sm.oid;
    match txn.ephemeral.iter_mut().find(|object| object.oid == oid) {
        Some(object) => Ok(&mut object.data),
        None => malformed("the space manager is missing from the checkpoint"),
    }
}

/// The ephemeral object identifier of a free queue's tree.
pub(super) fn free_queue_tree<D>(txn: &Txn<D>, queue: usize) -> Result<u64> {
    le64(sm(txn)?, SM_FQ + queue * SFQ_BYTES + SFQ_TREE_OID)
}

/// Find and check the space manager, and read the internal pool's bitmaps
/// (`apfs_read_spaceman` and `apfs_allocate_spaceman`).
pub(super) fn open<D: WriteAt>(txn: &mut Txn<D>) -> Result<()> {
    let oid = le64(&txn.nx, nx::SPACEMAN_OID)?;
    txn.sm.oid = oid;
    let bs = txn.block_size;
    let raw = sm(txn)?.to_vec();
    let size = raw.len();
    if le32(&raw, 24)? & 0xffff != OBJECT_TYPE_SPACEMAN {
        return malformed("expected the space manager");
    }
    if le32(&raw, SM_BLOCK_SIZE)? as usize != bs {
        return malformed("space manager block size");
    }
    let flags = le32(&raw, SM_FLAGS)?;
    if flags & !SM_FLAG_VERSIONED != 0 {
        return refused(format!("space manager flags {flags:#x}"));
    }
    let blocks_per_chunk = le32(&raw, SM_BLOCKS_PER_CHUNK)? as u64;
    let chunks_per_cib = le32(&raw, SM_CHUNKS_PER_CIB)? as usize;
    if blocks_per_chunk != 8 * bs as u64
        || chunks_per_cib == 0
        || chunks_per_cib > (bs - CIB_HEADER) / CHUNK_INFO
    {
        return malformed("space manager chunk geometry");
    }
    if le32(&raw, SM_DEV_MAIN + DEV_CAB_COUNT)? != 0 {
        return refused("containers large enough to need chunk-info address blocks");
    }
    if le64(&raw, SM_DEV_TIER2 + DEV_BLOCK_COUNT)? != 0
        || le64(&raw, SM_DEV_TIER2 + DEV_CHUNK_COUNT)? != 0
    {
        return refused("Fusion containers");
    }
    for queue in [SFQ_IP, SFQ_MAIN] {
        let tree = free_queue_tree(txn, queue)?;
        if !txn.ephemeral.iter().any(|object| object.oid == tree) {
            return malformed("a free queue tree is missing from the checkpoint");
        }
    }
    // Each queue is a tree of its own (apfsck parses them apart): a shared
    // one would mix the pool's records with the main device's, and a tree
    // at the space manager's identifier would be the space manager itself.
    let trees = [
        free_queue_tree(txn, SFQ_IP)?,
        free_queue_tree(txn, SFQ_MAIN)?,
    ];
    if trees[0] == trees[1] || trees.contains(&oid) {
        return malformed("the free queue trees share an object");
    }
    if le64(&raw, SM_FQ + 2 * SFQ_BYTES + SFQ_TREE_OID)? != 0 {
        return refused("a tier-2 free queue");
    }
    let cib_count = le32(&raw, SM_DEV_MAIN + DEV_CIB_COUNT)? as usize;
    let addr_offset = le32(&raw, SM_DEV_MAIN + DEV_ADDR_OFFSET)? as usize;
    if addr_offset + cib_count * 8 > size {
        return malformed("too many chunk-info blocks for the space manager");
    }
    let chunk_count = le64(&raw, SM_DEV_MAIN + DEV_CHUNK_COUNT)?;
    if chunk_count.div_ceil(chunks_per_cib as u64) != cib_count as u64 {
        return malformed("space manager chunk-info block count");
    }
    let ip_base = le64(&raw, SM_IP_BASE)?;
    let ip_blocks = le64(&raw, SM_IP_BLOCK_COUNT)?;
    let bitmap_count = le32(&raw, SM_IP_BM_SIZE_IN_BLOCKS)? as usize;
    let ring = le32(&raw, SM_IP_BM_BLOCK_COUNT)? as usize;
    if bitmap_count == 0
        || bitmap_count > 200
        || ip_blocks.div_ceil(8 * bs as u64) != bitmap_count as u64
    {
        return malformed("internal pool bitmap count");
    }
    if ring < 2 * bitmap_count || ring > 0xfffe {
        return malformed("internal pool bitmap ring");
    }
    for (offset, entry, count) in [
        (le32(&raw, SM_IP_BM_XID_OFFSET)? as usize, 8, bitmap_count),
        (le32(&raw, SM_IP_BITMAP_OFFSET)? as usize, 2, bitmap_count),
        (le32(&raw, SM_IP_BM_FREE_NEXT_OFFSET)? as usize, 2, ring),
    ] {
        if offset < SM_IP_BM_FREE_NEXT_OFFSET + 4 || offset + entry * count > size {
            return malformed("space manager array offsets");
        }
    }
    if le16(&raw, SM_IP_BM_FREE_HEAD)? as usize >= ring
        || le16(&raw, SM_IP_BM_FREE_TAIL)? as usize >= ring
    {
        return malformed("internal pool free list");
    }
    let bm_base = le64(&raw, SM_IP_BM_BASE)?;
    // The internal pool and its bitmap ring lie inside the container, so a
    // block of either is `base + offset` without overflow.
    for (base, blocks) in [(ip_base, ip_blocks), (bm_base, ring as u64)] {
        if base == 0
            || base
                .checked_add(blocks)
                .is_none_or(|end| end > txn.block_count)
        {
            return malformed("the internal pool lies outside the container");
        }
    }
    // The commit writes bitmaps into their ring, copied chunk bitmaps into
    // the pool and the checkpoint into its rings while the previous
    // checkpoint still uses blocks of each, so no two of them share a block
    // (`check_container` already keeps the two checkpoint rings apart, so
    // that pair is not compared again). All four lie inside the container,
    // so their ends do not overflow.
    let reserved = [
        (
            le64(&txn.nx, nx::DESC_BASE)?,
            u64::from(le32(&txn.nx, nx::DESC_BLOCKS)?),
        ),
        (
            le64(&txn.nx, nx::DATA_BASE)?,
            u64::from(le32(&txn.nx, nx::DATA_BLOCKS)?),
        ),
        (ip_base, ip_blocks),
        (bm_base, ring as u64),
    ];
    for (i, &(base, blocks)) in reserved.iter().enumerate() {
        for &(other, other_blocks) in &reserved[(i + 1).max(2)..] {
            if base < other + other_blocks && other < base + blocks {
                return malformed(
                    "the internal pool, its bitmap ring and the checkpoint areas overlap",
                );
            }
        }
    }
    let mut ip_bitmaps = Vec::with_capacity(bitmap_count);
    let mut slots = BTreeSet::new();
    for i in 0..bitmap_count {
        let offset = le16(&raw, le32(&raw, SM_IP_BITMAP_OFFSET)? as usize + 2 * i)?;
        if offset as usize >= ring {
            return malformed("internal pool bitmap offset");
        }
        slots.insert(offset);
        ip_bitmaps.push(txn.read_block(bm_base + u64::from(offset))?);
    }
    // Two bitmaps in one slot (apfsck: "same bitmap used twice") would both
    // return it to the free list on commit, which then loops.
    if slots.len() != bitmap_count {
        return malformed("two internal pool bitmaps share a slot");
    }
    txn.sm = State {
        oid,
        blocks_per_chunk,
        chunks_per_cib,
        cib_count,
        addr_offset,
        ip_base,
        ip_blocks,
        reserved,
        ip_dirty: vec![false; bitmap_count],
        ip_bitmaps,
        chunk_bitmaps: BTreeMap::new(),
        freed: Vec::new(),
        queue_nodes: [0; 2],
    };
    check_chunk_blocks(txn)
}

/// Every chunk-info block and committed chunk bitmap belongs to one chunk
/// alone: `store_chunk` copies what it changes and frees the old block, so
/// a block that two chunks (or a chunk and a chunk-info block) name would
/// be freed while the new checkpoint still uses it. Those in the internal
/// pool are also marked used there, or `ip_take` could hand one out and
/// the commit write over it before the new checkpoint exists. This reads
/// every chunk-info block, of which there are few (chunk-info address
/// blocks are refused).
fn check_chunk_blocks<D: WriteAt>(txn: &mut Txn<D>) -> Result<()> {
    let mut owned = BTreeSet::new();
    for index in 0..txn.sm.cib_count {
        let (paddr, cib, count) = load_cib(txn, index)?;
        let mut blocks = vec![paddr];
        for chunk in 0..count {
            blocks.push(le64(&cib, CIB_HEADER + chunk * CHUNK_INFO + 24)?);
        }
        for block in blocks {
            if block != 0 && !owned.insert(block) {
                return malformed("two chunks share a chunk-info block or bitmap");
            }
            if block != 0 && in_ip(txn, block) && !ip_used(txn, block) {
                return malformed("the internal pool marks a chunk-info block or bitmap free");
            }
        }
    }
    Ok(())
}

/// Whether the internal pool's bitmap marks its block `paddr` used.
fn ip_used<D>(txn: &Txn<D>, paddr: u64) -> bool {
    let bits = 8 * txn.block_size as u64;
    let offset = paddr - txn.sm.ip_base;
    let bit = offset % bits;
    txn.sm.ip_bitmaps[(offset / bits) as usize][(bit / 8) as usize] & (1 << (bit % 8)) != 0
}

fn in_ip<D>(txn: &Txn<D>, paddr: u64) -> bool {
    paddr >= txn.sm.ip_base && paddr < txn.sm.ip_base + txn.sm.ip_blocks
}

/// Whether the blocks `paddr..end` lie all before, all inside or all after
/// the internal pool. Comparing only the first and last block would pass a
/// range that starts before the pool and ends after it.
fn one_side_of_ip<D>(txn: &Txn<D>, paddr: u64, end: u64) -> bool {
    let (base, limit) = (txn.sm.ip_base, txn.sm.ip_base + txn.sm.ip_blocks);
    end <= base || paddr >= limit || (paddr >= base && end <= limit)
}

/// Take a free block of the internal pool (`apfs_ip_find_free` and
/// `apfs_ip_mark_used`). A block this transaction already writes is never
/// free: a pool bitmap that says so (a queued block flushed back while its
/// copy is still pending) is malformed, where the caller would silently
/// replace that copy.
fn ip_take<D>(txn: &mut Txn<D>) -> Result<u64> {
    let bits = 8 * txn.block_size as u64;
    for (i, bitmap) in txn.sm.ip_bitmaps.iter_mut().enumerate() {
        let Some(bit) = first_zero(bitmap, bits) else {
            continue;
        };
        let offset = i as u64 * bits + bit;
        if offset >= txn.sm.ip_blocks {
            break;
        }
        let paddr = txn.sm.ip_base + offset;
        if txn.dirty.contains_key(&paddr) {
            return malformed("the internal pool hands out a block the transaction already uses");
        }
        bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
        txn.sm.ip_dirty[i] = true;
        return Ok(paddr);
    }
    refused("the space manager's internal pool is full")
}

/// Whether `paddr` is a block of the checkpoint rings, the internal pool or
/// its bitmap ring, none of which the main device's bitmaps hand out.
fn reserved<D>(txn: &Txn<D>, paddr: u64) -> bool {
    txn.sm
        .reserved
        .iter()
        .any(|&(base, blocks)| paddr >= base && paddr - base < blocks)
}

/// Whether `paddr` is a block of either checkpoint ring, which the commit
/// writes only as the new checkpoint, never as a block of the transaction.
pub(super) fn in_checkpoint_ring(sm: &State, paddr: u64) -> bool {
    sm.reserved[..2]
        .iter()
        .any(|&(base, blocks)| paddr >= base && paddr - base < blocks)
}

fn first_zero(bitmap: &[u8], bits: u64) -> Option<u64> {
    (0..bits).find(|&bit| bitmap[(bit / 8) as usize] & (1 << (bit % 8)) == 0)
}

fn cib_addr<D>(txn: &Txn<D>, index: usize) -> Result<u64> {
    le64(sm(txn)?, txn.sm.addr_offset + index * 8)
}

/// One chunk's allocation state, loaded for a change.
struct Chunk {
    cib_index: usize,
    cib_paddr: u64,
    cib: Vec<u8>,
    /// Offset of the chunk's `chunk_info_t` in the chunk-info block.
    at: usize,
    address: u64,
    block_count: u64,
    free: u32,
    bitmap_paddr: u64,
    bitmap: Vec<u8>,
}

fn load_cib<D: WriteAt>(txn: &mut Txn<D>, index: usize) -> Result<(u64, Vec<u8>, usize)> {
    let paddr = cib_addr(txn, index)?;
    let cib = txn.read_object(paddr)?;
    if le32(&cib, 24)? & 0xffff != OBJECT_TYPE_SPACEMAN_CIB || le32(&cib, 32)? as usize != index {
        return malformed("expected a chunk-info block");
    }
    let count = le32(&cib, 36)? as usize;
    if count > txn.sm.chunks_per_cib {
        return malformed("too many chunks in a chunk-info block");
    }
    Ok((paddr, cib, count))
}

fn load_chunk<D: WriteAt>(
    txn: &mut Txn<D>,
    cib_index: usize,
    cib_paddr: u64,
    cib: Vec<u8>,
    chunk: usize,
) -> Result<Chunk> {
    let at = CIB_HEADER + chunk * CHUNK_INFO;
    let address = le64(&cib, at + 8)?;
    let block_count = u64::from(le32(&cib, at + 16)?);
    let free = le32(&cib, at + 20)?;
    let bitmap_paddr = le64(&cib, at + 24)?;
    let expected = (cib_index * txn.sm.chunks_per_cib + chunk) as u64 * txn.sm.blocks_per_chunk;
    if address != expected || block_count > txn.sm.blocks_per_chunk || u64::from(free) > block_count
    {
        return malformed("chunk-info fields");
    }
    // Chunk bitmaps live in the internal pool, as apfsck requires.
    if bitmap_paddr != 0 && !in_ip(txn, bitmap_paddr) {
        return malformed("a chunk bitmap outside the internal pool");
    }
    let bitmap = if bitmap_paddr == 0 {
        vec![0u8; txn.block_size]
    } else {
        txn.read_block(bitmap_paddr)?
    };
    Ok(Chunk {
        cib_index,
        cib_paddr,
        cib,
        at,
        address,
        block_count,
        free,
        bitmap_paddr,
        bitmap,
    })
}

/// Store a changed chunk (`apfs_chunk_alloc_free`): its bitmap and its
/// chunk-info block are copied into the internal pool unless this
/// transaction already did, and the free counts follow.
///
/// A bitmap block the transaction already writes is reused only if it is
/// this chunk's own copy: one that names another chunk's copy, a node or
/// any other block of the transaction would have this bitmap written over
/// it.
fn store_chunk<D: WriteAt>(txn: &mut Txn<D>, mut chunk: Chunk, free: u32) -> Result<()> {
    let bitmap_paddr = if chunk.bitmap_paddr != 0 && txn.is_new(chunk.bitmap_paddr) {
        if txn.sm.chunk_bitmaps.get(&chunk.bitmap_paddr) != Some(&chunk.address) {
            return malformed("a chunk bitmap names another block of the transaction");
        }
        chunk.bitmap_paddr
    } else {
        let new = ip_take(txn)?;
        if chunk.bitmap_paddr != 0 {
            free_blocks(txn, chunk.bitmap_paddr, 1)?;
        }
        txn.sm.chunk_bitmaps.insert(new, chunk.address);
        new
    };
    txn.dirty.insert(
        bitmap_paddr,
        Block {
            data: chunk.bitmap,
            object: false,
        },
    );
    let cib = &mut chunk.cib;
    if !txn.is_new(chunk.cib_paddr) {
        let new = ip_take(txn)?;
        free_blocks(txn, chunk.cib_paddr, 1)?;
        chunk.cib_paddr = new;
        put64(cib, 8, new);
        put64(cib, 16, txn.xid);
        let at = txn.sm.addr_offset + chunk.cib_index * 8;
        put64(sm_mut(txn)?, at, new);
    }
    put64(cib, chunk.at, txn.xid);
    put32(cib, chunk.at + 20, free);
    put64(cib, chunk.at + 24, bitmap_paddr);
    txn.dirty.insert(
        chunk.cib_paddr,
        Block {
            data: chunk.cib,
            object: true,
        },
    );
    let free_at = SM_DEV_MAIN + DEV_FREE_COUNT;
    let total = le64(sm(txn)?, free_at)?;
    let Some(total) = total.checked_add_signed(i64::from(free) - i64::from(chunk.free)) else {
        return malformed("the space manager's free count");
    };
    put64(sm_mut(txn)?, free_at, total);
    Ok(())
}

/// Allocate one block of the main device (`apfs_spaceman_allocate_block`):
/// from the last chunk with free space when `backwards`, as metadata is,
/// else from the first. The block is not yet part of the transaction.
pub(super) fn allocate<D: WriteAt>(txn: &mut Txn<D>, backwards: bool) -> Result<u64> {
    let cib_count = txn.sm.cib_count;
    for n in 0..cib_count {
        let index = if backwards { cib_count - 1 - n } else { n };
        let (cib_paddr, cib, count) = load_cib(txn, index)?;
        for m in 0..count {
            let chunk = if backwards { count - 1 - m } else { m };
            if le32(&cib, CIB_HEADER + chunk * CHUNK_INFO + 20)? == 0 {
                continue;
            }
            let mut loaded = load_chunk(txn, index, cib_paddr, cib, chunk)?;
            let Some(bit) = first_zero(&loaded.bitmap, loaded.block_count) else {
                return malformed("a chunk's free count disagrees with its bitmap");
            };
            loaded.bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
            let paddr = loaded.address + bit;
            // A bitmap that marks one of these blocks free would have the
            // commit write a node over the checkpoint it follows, or a
            // block the commit then overwrites with a checkpoint or a pool
            // bitmap, and still succeed.
            if reserved(txn, paddr) {
                return malformed("a chunk bitmap marks a checkpoint or internal pool block free");
            }
            let free = loaded.free - 1;
            store_chunk(txn, loaded, free)?;
            if txn.is_new(paddr) {
                return malformed("allocated a block the transaction already uses");
            }
            return Ok(paddr);
        }
    }
    refused("the container is full")
}

/// Mark blocks of the main device free in their chunks' bitmaps
/// (`apfs_main_free`), a chunk at a time.
fn release_main<D: WriteAt>(txn: &mut Txn<D>, paddr: u64, count: u64) -> Result<()> {
    let per_chunk = txn.sm.blocks_per_chunk;
    let end = paddr
        .checked_add(count)
        .ok_or(ApfsError::Malformed("free range overflows"))?;
    let mut block = paddr;
    while block < end {
        let chunk_index = block / per_chunk;
        let cib_index = (chunk_index / txn.sm.chunks_per_cib as u64) as usize;
        let chunk = (chunk_index % txn.sm.chunks_per_cib as u64) as usize;
        if cib_index >= txn.sm.cib_count {
            return malformed("a freed block lies past the space manager's chunks");
        }
        let (cib_paddr, cib, count) = load_cib(txn, cib_index)?;
        if chunk >= count {
            return malformed("a freed block lies past the space manager's chunks");
        }
        let mut loaded = load_chunk(txn, cib_index, cib_paddr, cib, chunk)?;
        if loaded.bitmap_paddr == 0 {
            return malformed("freeing a block of an all-free chunk");
        }
        let stop = end.min(loaded.address + loaded.block_count);
        if stop <= block {
            return malformed("a freed block lies past its chunk");
        }
        for freed in block..stop {
            let bit = freed - loaded.address;
            let byte = &mut loaded.bitmap[(bit / 8) as usize];
            if *byte & (1 << (bit % 8)) == 0 {
                return malformed("freeing a block that is already free");
            }
            *byte &= !(1 << (bit % 8));
        }
        // A chunk whose bitmap marks more blocks used than its free count
        // leaves room for would count more free blocks than it holds.
        let free = u64::from(loaded.free) + (stop - block);
        if free > loaded.block_count {
            return malformed("a chunk's free count disagrees with its bitmap");
        }
        store_chunk(txn, loaded, free as u32)?;
        block = stop;
    }
    Ok(())
}

/// Mark blocks of the internal pool free (`apfs_ip_mark_free`).
fn release_ip<D>(txn: &mut Txn<D>, paddr: u64, count: u64) -> Result<()> {
    let bits = 8 * txn.block_size as u64;
    for block in paddr..paddr + count {
        let offset = block - txn.sm.ip_base;
        let (index, bit) = ((offset / bits) as usize, offset % bits);
        let byte = &mut txn.sm.ip_bitmaps[index][(bit / 8) as usize];
        if *byte & (1 << (bit % 8)) == 0 {
            return malformed("freeing an internal pool block that is already free");
        }
        *byte &= !(1 << (bit % 8));
        txn.sm.ip_dirty[index] = true;
    }
    Ok(())
}

/// Free the blocks earlier transactions queued, the internal pool's queue
/// first (`apfs_flush_free_queue`, which every linux-apfs-rw transaction
/// runs as it starts). Those blocks belong to no checkpoint since the one
/// this transaction follows.
pub(super) fn flush_queues<D: WriteAt>(txn: &mut Txn<D>) -> Result<()> {
    for queue in [SFQ_IP, SFQ_MAIN] {
        let tree = TreeId::FreeQueue(queue);
        let at = SM_FQ + queue * SFQ_BYTES;
        txn.sm.queue_nodes[queue] = txn.tree_node_count(tree)?;
        let mut oldest = 0;
        while let Some((key, value)) = txn.tree_first(tree)? {
            let xid = le64(&key, 0)?;
            let paddr = le64(&key, 8)?;
            if xid >= txn.xid {
                oldest = xid;
                break;
            }
            let count = match value {
                None => 1,
                Some(value) => le64(&value, 0)?,
            };
            checked_range(txn, paddr, count)?;
            if in_ip(txn, paddr) != (queue == SFQ_IP) {
                return malformed("a free queue record");
            }
            if queue == SFQ_IP {
                release_ip(txn, paddr, count)?;
            } else {
                release_main(txn, paddr, count)?;
            }
            txn.tree_remove(tree, &key)?;
            let raw = sm_mut(txn)?;
            let Some(queued) = le64(raw, at + SFQ_COUNT)?.checked_sub(count) else {
                return malformed("a free queue's block count");
            };
            put64(raw, at + SFQ_COUNT, queued);
        }
        put64(sm_mut(txn)?, at + SFQ_OLDEST_XID, oldest);
    }
    Ok(())
}

/// Check a range of `count` blocks from `paddr` that an on-disk record or
/// this transaction names: not empty, past block zero, inside the
/// container and on one side of the internal pool's boundary. Returns its
/// end. A range that is not is malformed, never an overflow or a loop over
/// a crafted count.
fn checked_range<D>(txn: &Txn<D>, paddr: u64, count: u64) -> Result<u64> {
    let Some(end) = paddr
        .checked_add(count)
        .filter(|&end| count != 0 && paddr != 0 && end <= txn.block_count)
    else {
        return malformed("a block range outside the container");
    };
    if !one_side_of_ip(txn, paddr, end) {
        return malformed("a block range crosses the internal pool's boundary");
    }
    Ok(end)
}

/// Free `count` blocks from `paddr` (`apfs_free_queue_insert`): they join
/// the free queue of their device under this transaction, and stay
/// allocated in the bitmaps until a later transaction flushes the queue.
///
/// The range must not cover a block this transaction writes. Its callers
/// free blocks of the checkpoint the transaction follows: an object's old
/// copy, or the blocks of a physical extent record. A transaction's own
/// block in such a range means an on-disk record names a block the space
/// manager handed out as free, and dropping it would lose the volume
/// superblock copy, a copied node or a bitmap the commit must write; the
/// range is refused as malformed instead. B-tree nodes this transaction
/// copied and then deletes go through [`free_node`].
///
/// The one exception is file data this transaction staged
/// ([`Txn::file_data`], only the test-support `create_file` stages any)
/// and now frees with its file: those blocks are dropped unwritten and
/// still join the free queue, as a deleted node's copy does.
pub(super) fn free_blocks<D: WriteAt>(txn: &mut Txn<D>, paddr: u64, count: u64) -> Result<()> {
    let end = checked_range(txn, paddr, count)?;
    if txn
        .dirty
        .range(paddr..end)
        .any(|(block, _)| !txn.file_data.contains(block))
    {
        return malformed("a freed range covers blocks this transaction writes");
    }
    let staged: Vec<u64> = txn.file_data.range(paddr..end).copied().collect();
    for block in staged {
        txn.dirty.remove(&block);
        txn.file_data.remove(&block);
    }
    txn.sm.freed.push((paddr, count));
    Ok(())
}

/// Free the block of a B-tree node being deleted (`apfs_delete_node`).
/// The change that empties a node copies it first, so its block is
/// normally this transaction's copy: that copy is dropped unwritten, and
/// the block still joins the free queue, as linux-apfs-rw queues it, since
/// its allocation is in the bitmaps. Any other block of the transaction at
/// that address is refused.
pub(super) fn free_node<D: WriteAt>(txn: &mut Txn<D>, paddr: u64) -> Result<()> {
    checked_range(txn, paddr, 1)?;
    if let Some(block) = txn.dirty.get(&paddr) {
        let node = block.object
            && paddr != txn.vsb_paddr
            && le32(&block.data, 24)? & OBJECT_TYPE_MASK == OBJECT_TYPE_BTREE_NODE;
        if !node {
            return malformed("a deleted B-tree node is another block of the transaction");
        }
        txn.dirty.remove(&paddr);
    }
    txn.sm.freed.push((paddr, 1));
    Ok(())
}

/// Queue the ranges this transaction freed. linux-apfs-rw merges each range
/// with the one freed just before it; merging them all in block order
/// instead keeps a large removal within the queue's node limit. A block
/// freed twice is refused.
pub(super) fn queue_freed<D: WriteAt>(txn: &mut Txn<D>) -> Result<()> {
    let mut freed = core::mem::take(&mut txn.sm.freed);
    freed.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (paddr, count) in freed {
        match merged.last_mut() {
            Some((base, length)) if paddr < *base + *length => {
                return malformed("a block freed twice in one transaction");
            }
            Some((base, length))
                if paddr == *base + *length && in_ip(txn, paddr) == in_ip(txn, *base) =>
            {
                *length += count;
            }
            _ => merged.push((paddr, count)),
        }
    }
    for (paddr, count) in merged {
        queue_insert(txn, paddr, count)?;
    }
    Ok(())
}

/// Add a range to its free queue (`apfs_free_queue_try_insert`).
fn queue_insert<D: WriteAt>(txn: &mut Txn<D>, paddr: u64, count: u64) -> Result<()> {
    let ip = in_ip(txn, paddr);
    if !one_side_of_ip(txn, paddr, paddr + count) {
        return malformed("a freed range crosses the internal pool's boundary");
    }
    let queue = if ip { SFQ_IP } else { SFQ_MAIN };
    let at = SM_FQ + queue * SFQ_BYTES;
    // The count is checked before anything is staged.
    let Some(queued) = le64(sm(txn)?, at + SFQ_COUNT)?.checked_add(count) else {
        return malformed("a free queue's block count");
    };
    let mut key = vec![0u8; 16];
    put64(&mut key, 0, txn.xid);
    put64(&mut key, 8, paddr);
    // A single block is a ghost record, without a value.
    let value = (count != 1).then(|| count.to_le_bytes().to_vec());
    txn.tree_insert(TreeId::FreeQueue(queue), key, value)?;
    let xid = txn.xid;
    let raw = sm_mut(txn)?;
    if le64(raw, at + SFQ_OLDEST_XID)? == 0 {
        put64(raw, at + SFQ_OLDEST_XID, xid);
    }
    put64(raw, at + SFQ_COUNT, queued);
    let limit = u64::from(le16(raw, at + SFQ_NODE_LIMIT)?);
    if txn.tree_node_count(TreeId::FreeQueue(queue))? > limit {
        return refused("a free queue would exceed its node limit");
    }
    Ok(())
}

/// Write each internal-pool bitmap this transaction changed to a free
/// block of the bitmap ring (`apfs_write_ip_bitmaps`).
pub(super) fn write_ip_bitmaps<D: WriteAt>(txn: &mut Txn<D>) -> Result<()> {
    let xid = txn.xid;
    let raw = sm(txn)?.to_vec();
    let bm_base = le64(&raw, SM_IP_BM_BASE)?;
    let ring = le32(&raw, SM_IP_BM_BLOCK_COUNT)? as usize;
    let xid_offset = le32(&raw, SM_IP_BM_XID_OFFSET)? as usize;
    let bitmap_offset = le32(&raw, SM_IP_BITMAP_OFFSET)? as usize;
    let next_offset = le32(&raw, SM_IP_BM_FREE_NEXT_OFFSET)? as usize;
    // The slots of the bitmaps the previous checkpoint uses, all of them,
    // taken before any moves: a free list that names one, damaged or once a
    // moved bitmap's old slot comes round, must not have it overwritten
    // before the new checkpoint is durable.
    let live = (0..txn.sm.ip_bitmaps.len())
        .map(|i| le16(&raw, bitmap_offset + 2 * i))
        .collect::<Result<BTreeSet<u16>>>()?;
    for i in 0..txn.sm.ip_bitmaps.len() {
        if !txn.sm.ip_dirty[i] {
            continue;
        }
        let sm = sm_mut(txn)?;
        put64(sm, xid_offset + 8 * i, xid);
        // Free the old block at the tail of the list, then take the head.
        let old = le16(sm, bitmap_offset + 2 * i)?;
        let tail = le16(sm, SM_IP_BM_FREE_TAIL)?;
        put16(sm, next_offset + 2 * tail as usize, old);
        put16(sm, SM_IP_BM_FREE_TAIL, old);
        let head = le16(sm, SM_IP_BM_FREE_HEAD)?;
        let next = le16(sm, next_offset + 2 * head as usize)?;
        if head as usize >= ring || next as usize >= ring || live.contains(&head) {
            return malformed("the internal pool's free bitmap list is empty or corrupt");
        }
        put16(sm, SM_IP_BM_FREE_HEAD, next);
        put16(sm, next_offset + 2 * head as usize, IP_BM_INDEX_INVALID);
        put16(sm, bitmap_offset + 2 * i, head);
        let paddr = bm_base + u64::from(head);
        if txn.is_new(paddr) {
            return malformed("an internal pool bitmap block is already in use");
        }
        let bitmap = txn.sm.ip_bitmaps[i].clone();
        txn.dirty.insert(
            paddr,
            Block {
                data: bitmap,
                object: false,
            },
        );
        txn.sm.ip_dirty[i] = false;
    }
    Ok(())
}

/// Add `delta` to the blocks volumes allocated within their reserves
/// (`sm_fs_reserve_alloc_count`).
pub(super) fn add_reserved<D>(txn: &mut Txn<D>, delta: i64) -> Result<()> {
    let raw = sm_mut(txn)?;
    let Some(count) = le64(raw, SM_FS_RESERVE_ALLOC_COUNT)?.checked_add_signed(delta) else {
        return malformed("the space manager's reserved allocation count");
    };
    put64(raw, SM_FS_RESERVE_ALLOC_COUNT, count);
    Ok(())
}

/// The blocks volumes reserve and the blocks allocated within those
/// reserves; tests set them up.
#[cfg(test)]
pub(super) fn reserves<D>(txn: &mut Txn<D>) -> &mut [u8] {
    &mut sm_mut(txn).expect("the space manager")
        [SM_FS_RESERVE_ALLOC_COUNT - 8..SM_FS_RESERVE_ALLOC_COUNT + 8]
}

#[cfg(test)]
mod tests {
    use super::super::{
        WriteError,
        tests::{Memory, fixture_txn},
    };
    use super::*;
    use crate::apfs::tests::fixture;

    #[test]
    fn a_block_range_over_the_whole_internal_pool_crosses_its_boundary() {
        let mut device = Memory(fixture());
        let txn = fixture_txn(&mut device);
        let (base, blocks) = (txn.sm.ip_base, txn.sm.ip_blocks);
        assert!(base > 2 && base + blocks + 2 <= txn.block_count);
        for (paddr, count) in [
            (base - 1, blocks + 2),
            (base - 1, 2),
            (base + blocks - 1, 2),
        ] {
            let result = checked_range(&txn, paddr, count);
            assert!(
                matches!(result, Err(WriteError::Apfs(ApfsError::Malformed(_)))),
                "{paddr:#x}+{count}: {result:?}"
            );
        }
        // Before, inside and after the pool.
        for (paddr, count) in [(base - 2, 2), (base, blocks), (base + blocks, 2)] {
            assert_eq!(checked_range(&txn, paddr, count), Ok(paddr + count));
        }
    }

    #[test]
    fn bitmaps_never_move_onto_a_slot_the_previous_checkpoint_uses() {
        // Two changed bitmaps in slots 0 and 1. The free list names slot 1,
        // or comes round to slot 0 once bitmap 0 has moved.
        for list in [&[1u16, 2][..], &[2][..]] {
            let mut device = Memory(fixture());
            let mut txn = fixture_txn(&mut device);
            let raw = sm(&txn).unwrap().to_vec();
            let ring = le32(&raw, SM_IP_BM_BLOCK_COUNT).unwrap() as usize;
            assert!(ring >= 4, "{ring}");
            // Two entries of the transaction and slot arrays, past all
            // the space manager holds.
            let count = txn.sm.ip_bitmaps.len();
            let used = [
                (SM_IP_BM_XID_OFFSET, 8 * count),
                (SM_IP_BITMAP_OFFSET, 2 * count),
                (SM_IP_BM_FREE_NEXT_OFFSET, 2 * ring),
            ]
            .into_iter()
            .map(|(at, bytes)| le32(&raw, at).unwrap() as usize + bytes)
            .chain([txn.sm.addr_offset + 8 * txn.sm.cib_count])
            .max()
            .unwrap();
            let (xids, slots) = (raw.len() - 24, raw.len() - 8);
            assert!(used <= xids, "{used:#x} {xids:#x}");
            let next = le32(&raw, SM_IP_BM_FREE_NEXT_OFFSET).unwrap() as usize;
            let block_size = txn.block_size;
            let sm = sm_mut(&mut txn).unwrap();
            put32(sm, SM_IP_BM_XID_OFFSET, xids as u32);
            put32(sm, SM_IP_BITMAP_OFFSET, slots as u32);
            put16(sm, slots, 0);
            put16(sm, slots + 2, 1);
            put16(sm, SM_IP_BM_FREE_HEAD, list[0]);
            put16(sm, SM_IP_BM_FREE_TAIL, list[list.len() - 1]);
            for (k, &slot) in list.iter().enumerate() {
                let after = list.get(k + 1).copied().unwrap_or(IP_BM_INDEX_INVALID);
                put16(sm, next + 2 * slot as usize, after);
            }
            txn.sm.ip_bitmaps = vec![vec![0; block_size]; 2];
            txn.sm.ip_dirty = vec![true; 2];
            let result = write_ip_bitmaps(&mut txn);
            assert!(
                matches!(result, Err(WriteError::Apfs(ApfsError::Malformed(_)))),
                "{list:?}: {result:?}"
            );
        }
    }

    /// Whether `result` is malformed for a reason that mentions `what`.
    fn malformed_for<T: core::fmt::Debug>(result: &Result<T>, what: &str) -> bool {
        matches!(result, Err(WriteError::Apfs(ApfsError::Malformed(why))) if why.contains(what))
    }

    /// Open the fixture's space manager again after `change` to its object,
    /// which gets the reserved areas and the space manager's identifier.
    fn reopened(change: impl FnOnce(&mut Vec<u8>, Areas, u64)) -> Result<()> {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let (reserved, oid) = (txn.sm.reserved, txn.sm.oid);
        change(sm_mut(&mut txn).unwrap(), reserved, oid);
        open(&mut txn)
    }

    #[test]
    fn the_internal_pool_never_hands_out_a_block_the_transaction_writes() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let bits = 8 * txn.block_size as u64;
        let free = first_zero(&txn.sm.ip_bitmaps[0], bits).expect("a free pool block");
        let paddr = txn.sm.ip_base + free;
        assert!(free < txn.sm.ip_blocks && !txn.is_new(paddr));
        // As a queued pool block flushed back while its copy is pending.
        let data = vec![0; txn.block_size];
        txn.dirty.insert(
            paddr,
            Block {
                data,
                object: false,
            },
        );
        let result = ip_take(&mut txn);
        assert!(malformed_for(&result, "already uses"), "{result:?}");
    }

    #[test]
    fn a_pool_or_bitmap_ring_laid_over_another_reserved_area_is_malformed() {
        assert_eq!(reopened(|_, _, _| {}), Ok(()));
        // The bitmap ring from the pool's last block, the pool on the data
        // ring, the bitmap ring on the descriptor ring.
        let cases: [fn(&mut Vec<u8>, Areas); 3] = [
            |sm, [_, _, (ip, blocks), _]| put64(sm, SM_IP_BM_BASE, ip + blocks - 1),
            |sm, [_, (data, _), _, _]| put64(sm, SM_IP_BASE, data),
            |sm, [(desc, _), _, _, _]| put64(sm, SM_IP_BM_BASE, desc),
        ];
        for (i, case) in cases.into_iter().enumerate() {
            let result = reopened(|sm, reserved, _| case(sm, reserved));
            assert!(malformed_for(&result, "overlap"), "{i}: {result:?}");
        }
    }

    #[test]
    fn free_queues_that_share_a_tree_are_malformed() {
        let tree = |queue: usize| SM_FQ + queue * SFQ_BYTES + SFQ_TREE_OID;
        // The main queue on the pool queue's tree.
        let result = reopened(|sm, _, _| {
            let ip = le64(sm, tree(SFQ_IP)).unwrap();
            put64(sm, tree(SFQ_MAIN), ip);
        });
        assert!(malformed_for(&result, "share an object"), "{result:?}");
        // The pool's queue on the space manager itself.
        let result = reopened(|sm, _, oid| put64(sm, tree(SFQ_IP), oid));
        assert!(malformed_for(&result, "share an object"), "{result:?}");
    }

    #[test]
    fn a_free_queue_count_that_would_wrap_is_malformed() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let count = SM_FQ + SFQ_MAIN * SFQ_BYTES + SFQ_COUNT;
        put64(sm_mut(&mut txn).unwrap(), count, u64::MAX);
        let last = txn.block_count - 1;
        assert!(!in_ip(&txn, last));
        let result = queue_insert(&mut txn, last, 1);
        assert!(malformed_for(&result, "block count"), "{result:?}");
    }

    #[test]
    fn freeing_a_block_of_a_chunk_counted_all_free_is_malformed() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        // The chunk-info block, copied on open, now counts every block of
        // the chunk free; its bitmap still marks the volume's blocks used.
        let (paddr, mut cib, count) = load_cib(&mut txn, 0).unwrap();
        assert!(count > 0 && txn.is_new(paddr));
        let blocks = le32(&cib, CIB_HEADER + 16).unwrap();
        put32(&mut cib, CIB_HEADER + 20, blocks);
        txn.put_block(paddr, cib, true).unwrap();
        let used = txn.vsb_paddr;
        assert!(used < u64::from(blocks));
        let result = release_main(&mut txn, used, 1);
        assert!(malformed_for(&result, "free count"), "{result:?}");
    }

    #[test]
    fn a_chunk_bitmap_at_another_block_of_the_transaction_is_malformed() {
        for outside in [false, true] {
            let mut device = Memory(fixture());
            let mut txn = fixture_txn(&mut device);
            // Chunk 0's bitmap and chunk-info block, both copied on open.
            let (cib_paddr, mut cib, _) = load_cib(&mut txn, 0).unwrap();
            let bitmap_paddr = le64(&cib, CIB_HEADER + 24).unwrap();
            assert!(txn.is_new(cib_paddr) && txn.is_new(bitmap_paddr));
            let (other, what) = if outside {
                // The volume superblock copy, outside the pool.
                (txn.vsb_paddr, "outside the internal pool")
            } else {
                // A pool block of the transaction that holds the same
                // bitmap but is not this chunk's copy.
                let other = ip_take(&mut txn).unwrap();
                let data = txn.read_block(bitmap_paddr).unwrap();
                txn.dirty.insert(
                    other,
                    Block {
                        data,
                        object: false,
                    },
                );
                (other, "another block of the transaction")
            };
            put64(&mut cib, CIB_HEADER + 24, other);
            txn.put_block(cib_paddr, cib, true).unwrap();
            let result = allocate(&mut txn, true);
            assert!(malformed_for(&result, what), "{other:#x}: {result:?}");
        }
    }
}

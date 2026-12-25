// SPDX-License-Identifier: GPL-2.0-only
//! Contained, copy-on-write writes to an APFS container.
//!
//! The write paths are ported from linux-apfs-rw (commit e9bd164b,
//! <https://github.com/linux-apfs/linux-apfs-rw>), Copyright (C) 2018-2019
//! Ernesto A. Fernández <ernesto.mnd.fernandez@gmail.com>, GPL-2.0-only:
//! transactions and checkpoints (`transaction.c`), object copy-on-write
//! (`object.c`), B-tree insert, replace and remove with node splits
//! (`btree.c`, `node.c`), object maps, the space manager's chunk bitmaps,
//! internal pool and free queues (`spaceman.c`), directory records and
//! inodes (`dir.c`, `inode.c`, `xfield.c`, `key.c`), and the removal of
//! extended attributes, data streams and physical extents (`xattr.c`,
//! `extents.c`). The operations are [`Writer::swap_entries`] and
//! [`Writer::remove_tree`].
//!
//! Every change happens in memory first: modified nodes and objects are
//! copied to newly allocated blocks under a new transaction identifier, the
//! object maps, volume superblock and space manager follow, and only
//! [`Writer::commit`] writes anything. It writes the new blocks, the
//! ephemeral objects and checkpoint map into the free part of the checkpoint
//! rings, flushes, writes the new checkpoint's container superblock, flushes,
//! and finally copies it to block zero, as linux-apfs-rw does on unmount.
//! Block zero is the one block the previous checkpoint uses that is written
//! in place, and only once the new checkpoint is durable: a mount takes the
//! newest valid checkpoint of the descriptor ring, so the commit has taken
//! effect by then whatever happens to block zero. A commit interrupted
//! before the new checkpoint's superblock is written leaves the previous
//! checkpoint intact; one interrupted while that superblock is in flight
//! leaves either checkpoint, both complete ([`WriteError::Uncertain`]); one
//! whose block zero fails has still committed
//! ([`Committed::block_zero_error`]).
//!
//! A container that was not cleanly unmounted (block zero older than the
//! newest valid checkpoint), or whose block zero fails only its checksum,
//! is opened from the newest valid checkpoint of the descriptor ring, as
//! Apple's driver mounts it, once its checkpoint map and ephemeral objects
//! are verified; the commit writes block zero again
//! ([`Writer::recovered_from_unclean_unmount`]). Block zero is still where
//! every reader finds the ring, its block size and its location: one whose
//! magic or geometry is damaged does not open at all, here or in Apple's
//! driver, linux-apfs-rw or apfsck. A commit that leaves block zero so says
//! so ([`Committed::opens`]), and [`restore_block_zero`] puts the new
//! checkpoint's superblock back there.
//!
//! What is outside this writer's scope is refused before anything is
//! written: Fusion containers, encrypted or sealed volumes, snapshots,
//! unknown incompatible features and structures it does not implement
//! ([`WriteError::Refused`]).
use super::{ApfsError, Container, Volume, u16_at, u32_at, u64_at};
use crate::payload::WriteAt;
use alloc::string::String;
use core::fmt;

mod btree;
mod fs;
mod hash;
mod node;
mod remove;
mod spaceman;
mod txn;

pub use hash::name_hash;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// The container could not be read or is malformed.
    Apfs(ApfsError),
    /// The device failed a write or a flush, or a block read back different
    /// from what was written. From [`Writer::commit`], this happened before
    /// the new checkpoint's superblock was written: the commit did not take
    /// effect, and the checkpoint that was current before it is intact.
    /// From [`restore_block_zero`], block zero may be partly written.
    Io(String),
    /// The new checkpoint's superblock was sent to the device, but its
    /// write, its read-back or the flush after it failed: the container
    /// holds either the previous checkpoint or the new one, each complete.
    /// Open it again to see which before retrying anything.
    Uncertain(String),
    /// The container, volume or request is outside what this writer
    /// implements, or its state makes writing unsafe. Nothing was written.
    Refused(String),
    /// A path or entry the request names does not exist.
    NotFound(String),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Apfs(error) => write!(f, "{error}"),
            Self::Io(what) => write!(f, "write failed: {what}"),
            Self::Uncertain(what) => write!(f, "write may or may not have taken effect: {what}"),
            Self::Refused(why) => write!(f, "APFS write refused: {why}"),
            Self::NotFound(what) => write!(f, "{what} not found"),
        }
    }
}

impl core::error::Error for WriteError {}

impl From<ApfsError> for WriteError {
    fn from(error: ApfsError) -> Self {
        Self::Apfs(error)
    }
}

pub type Result<T> = core::result::Result<T, WriteError>;

/// A commit that took effect: its checkpoint's superblock is durable in the
/// descriptor ring, which is where a mount looks for the newest checkpoint
/// once block zero has located the ring.
pub struct Committed<D> {
    /// The device, for the next transaction.
    pub device: D,
    /// Why block zero could not be brought up to date, after retries: a
    /// write, read-back or flush error. `None` when block zero is current.
    pub block_zero_error: Option<String>,
    /// Whether the container opens from the new checkpoint. Always so when
    /// block zero is current. When it is not, the reader was run on the
    /// device after the last attempt: a block zero that still names the
    /// previous checkpoint, or that fails only its checksum, leads it to
    /// the new checkpoint as after an unclean unmount, and the next commit
    /// writes block zero again.
    ///
    /// `false` means that check did not confirm the new checkpoint: block
    /// zero may no longer locate the descriptor ring (its magic, block size
    /// or ring geometry damaged), in which case no reader opens the
    /// container until it does, not Stela's, Apple's driver, linux-apfs-rw
    /// or apfsck, which all start from block zero; or the check itself met
    /// a read error, or the reader settled on another transaction. In
    /// every case the commit has taken effect and must not be repeated. Restoring
    /// block zero with [`restore_block_zero`] and [`Committed::superblock`]
    /// is always right, so the caller does that before anything
    /// opens the container again, or, if the device keeps failing that
    /// write, leaves the container to repair elsewhere.
    pub opens: bool,
    /// The new checkpoint's container superblock: what block zero holds
    /// when it is current.
    pub superblock: alloc::vec::Vec<u8>,
}

/// The device and the superblock's bytes are left out: devices need not be
/// `Debug`.
impl<D> fmt::Debug for Committed<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Committed")
            .field("block_zero_error", &self.block_zero_error)
            .field("opens", &self.opens)
            .finish_non_exhaustive()
    }
}

/// Write `superblock`, the container superblock of a commit
/// ([`Committed::superblock`]), to block zero of the container that starts
/// `offset` bytes into `device`, read it back and flush, then check that
/// the container opens. This is the repair for a commit whose block zero
/// was left unreadable ([`Committed::opens`] false); writing block zero is
/// what `apfs_make_super_copy` does on unmount. Anything but a container
/// superblock (its object type and magic) of a valid block size that
/// passes its checksum is refused before anything is written.
///
/// # Errors
///
/// [`WriteError::Refused`] means nothing was written. [`WriteError::Io`]
/// (the write, its read-back or the flush failed) and [`WriteError::Apfs`]
/// (the container still does not open from what was written) both come
/// after the write was sent: block zero may be partly or fully written.
/// Either way the commit stands; retry, or leave the container to repair
/// elsewhere.
pub fn restore_block_zero<D: WriteAt>(mut device: D, offset: u64, superblock: &[u8]) -> Result<()> {
    let valid = superblock.len().is_power_of_two()
        && (4096..=65536).contains(&superblock.len())
        && superblock.get(32..36) == Some(b"NXSB")
        && u32_at(superblock, 24).is_ok_and(|kind| {
            kind & super::object::OBJECT_TYPE_MASK == super::object::OBJECT_TYPE_NX_SUPERBLOCK
        })
        && u32_at(superblock, 36).is_ok_and(|size| size as usize == superblock.len())
        && super::object::checksum_valid(superblock);
    if !valid {
        return refused("not a container superblock to restore block zero from");
    }
    let io = |error| WriteError::Io(alloc::format!("block zero: {error:?}"));
    device.write_at(offset, superblock).map_err(io)?;
    let mut written = alloc::vec![0; superblock.len()];
    device.read_at(offset, &mut written).map_err(io)?;
    if written != superblock {
        return Err(WriteError::Io(String::from(
            "block zero reads back different from what was written",
        )));
    }
    device.flush().map_err(io)?;
    Container::open(&mut device, offset)?;
    Ok(())
}

fn refused<T>(why: impl Into<String>) -> Result<T> {
    Err(WriteError::Refused(why.into()))
}

/// The on-disk structure contradicts what the writer expects of it.
fn malformed<T>(what: &'static str) -> Result<T> {
    Err(WriteError::Apfs(ApfsError::Malformed(what)))
}

fn le16(bytes: &[u8], at: usize) -> Result<u16> {
    Ok(u16_at(bytes, at)?)
}

fn le32(bytes: &[u8], at: usize) -> Result<u32> {
    Ok(u32_at(bytes, at)?)
}

fn le64(bytes: &[u8], at: usize) -> Result<u64> {
    Ok(u64_at(bytes, at)?)
}

fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// One transaction on one volume of a container. Changes stay in memory
/// until [`Writer::commit`]; dropping the writer discards them. After any
/// failed operation the writer refuses to commit.
pub struct Writer<D> {
    txn: txn::Txn<D>,
    failed: bool,
}

impl<D: WriteAt> Writer<D> {
    /// Start a transaction on `volume` of the container that starts
    /// `offset` bytes into `device`. `volume` comes from the reader
    /// ([`Container::volumes`]) on the same, unchanged device.
    pub fn open(device: D, offset: u64, volume: &Volume) -> Result<Self> {
        Ok(Self {
            txn: txn::Txn::open(device, offset, volume)?,
            failed: false,
        })
    }

    fn guard<T>(&mut self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn check(&self) -> Result<()> {
        if self.failed {
            return refused("an earlier operation of this transaction failed");
        }
        Ok(())
    }

    /// Exchange the entries `name_a` and `name_b` of the directory at
    /// `dir_path`, as `renamex_np(a, b, RENAME_SWAP)` does within one
    /// directory: each directory record takes the other's inode and type,
    /// each inode's name field takes its new name, and the inodes' change
    /// time and the directory's change and modification times become
    /// `now_ns` (nanoseconds since 1970). Symbolic links in `dir_path` are
    /// refused rather than followed.
    pub fn swap_entries(
        &mut self,
        dir_path: &str,
        name_a: &str,
        name_b: &str,
        now_ns: u64,
    ) -> Result<()> {
        self.check()?;
        let result = fs::swap_entries(&mut self.txn, dir_path, name_a, name_b, now_ns);
        self.guard(result)
    }

    /// Remove the entry `name` of the directory at `dir_path` and, if it
    /// is a directory, everything under it: inodes, directory records,
    /// extended attributes and data streams, whose blocks go to the free
    /// queue once no physical extent record references them. The tree's
    /// inodes and records are checked before anything changes; hard links,
    /// clones sharing a data stream, encrypted extents, directory
    /// statistics (kept by the tree, the directory or any of its ancestors)
    /// and document identifiers are refused. Where the file extents point
    /// is checked only as the removal comes to them: a file extent outside
    /// the container, or a physical extent record refused or malformed
    /// there, leaves this transaction half done, and it then refuses to
    /// commit, so nothing is written. The directory's change and
    /// modification times become `now_ns`.
    pub fn remove_tree(&mut self, dir_path: &str, name: &str, now_ns: u64) -> Result<()> {
        self.check()?;
        let result = remove::remove_tree(&mut self.txn, dir_path, name, now_ns);
        self.guard(result)
    }

    /// Create the directory `name` in the directory at `parent_path`;
    /// returns its inode number. For building test images.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_dir(&mut self, parent_path: &str, name: &str, now_ns: u64) -> Result<u64> {
        self.check()?;
        let result = fs::create(
            &mut self.txn,
            parent_path,
            name,
            fs::NewKind::Directory,
            now_ns,
        );
        self.guard(result)
    }

    /// Create the regular file `name` holding `data` in the directory at
    /// `parent_path`; returns its inode number. For building test images.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_file(
        &mut self,
        parent_path: &str,
        name: &str,
        data: &[u8],
        now_ns: u64,
    ) -> Result<u64> {
        self.check()?;
        let result = fs::create(
            &mut self.txn,
            parent_path,
            name,
            fs::NewKind::File(data),
            now_ns,
        );
        self.guard(result)
    }

    /// How many nodes each free queue (internal pool, main device) had
    /// before this transaction returned their blocks to the bitmaps.
    #[cfg(any(test, feature = "test-support"))]
    pub fn free_queue_nodes(&self) -> [u64; 2] {
        self.txn.sm.queue_nodes
    }

    /// How many nodes the file-system tree has now. For tests of splits.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fs_tree_nodes(&mut self) -> Result<u64> {
        self.txn.tree_node_count(btree::TreeId::Fs)
    }

    /// The file-system tree leaf that holds inode `ino`'s record now. For
    /// tests of splits.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fs_leaf_of_inode(&mut self, ino: u64) -> Result<u64> {
        self.txn.leaf_of(btree::TreeId::Fs, &fs::inode_key(ino))
    }

    /// Whether the container was not cleanly unmounted: block zero was older
    /// than the newest valid checkpoint, or failed its checksum, and this
    /// transaction started from that checkpoint after verifying its map and
    /// ephemeral objects. The commit writes block zero again.
    pub fn recovered_from_unclean_unmount(&self) -> bool {
        self.txn.recovered
    }

    /// Commit the transaction: record this writer in the volume's
    /// modification history at `now_ns`, then write the new checkpoint.
    /// [`WriteError::Io`] means it did not take effect and
    /// [`WriteError::Uncertain`] that it may have; `Ok` means it did, even
    /// when block zero lags ([`Committed::block_zero_error`]) or no longer
    /// lets the container open ([`Committed::opens`]).
    pub fn commit(self, now_ns: u64) -> Result<Committed<D>> {
        self.check()?;
        self.txn.commit(now_ns)
    }
}

/// [`Writer::swap_entries`] in a transaction of its own, committed at once.
pub fn swap_entries<D: WriteAt>(
    device: D,
    offset: u64,
    volume: &Volume,
    dir_path: &str,
    name_a: &str,
    name_b: &str,
    now_ns: u64,
) -> Result<Committed<D>> {
    let mut writer = Writer::open(device, offset, volume)?;
    writer.swap_entries(dir_path, name_a, name_b, now_ns)?;
    writer.commit(now_ns)
}

/// [`Writer::remove_tree`] in a transaction of its own, committed at once.
pub fn remove_tree<D: WriteAt>(
    device: D,
    offset: u64,
    volume: &Volume,
    dir_path: &str,
    name: &str,
    now_ns: u64,
) -> Result<Committed<D>> {
    let mut writer = Writer::open(device, offset, volume)?;
    writer.remove_tree(dir_path, name, now_ns)?;
    writer.commit(now_ns)
}

/// The volume with role `role` of the container at `offset`, read fresh
/// for a [`Writer`].
pub fn volume_with_role<D: WriteAt>(device: &mut D, offset: u64, role: u16) -> Result<Volume> {
    Ok(Container::open(&mut *device, offset)?.volume_with_role(role)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apfs::{tests::fixture, volume::APFS_VOL_ROLE_PREBOOT};
    use crate::payload::ReadAt;
    use btree::TreeId;
    use core::cmp::Ordering;
    use node::{APFS_TYPE_DIR_REC, Node, j_id_type};

    /// The reader's in-memory fixture, writable.
    pub(super) struct Memory(pub(super) crate::apfs::tests::Memory);

    impl ReadAt for Memory {
        type Error = &'static str;
        fn len(&self) -> u64 {
            self.0.len()
        }
        fn read_at(
            &mut self,
            offset: u64,
            buffer: &mut [u8],
        ) -> core::result::Result<(), Self::Error> {
            self.0.read_at(offset, buffer)
        }
    }

    impl WriteAt for Memory {
        fn write_at(&mut self, offset: u64, bytes: &[u8]) -> core::result::Result<(), Self::Error> {
            let start = offset as usize;
            let target = self
                .0
                .0
                .get_mut(start..start + bytes.len())
                .ok_or("past end")?;
            target.copy_from_slice(bytes);
            Ok(())
        }
        fn flush(&mut self) -> core::result::Result<(), Self::Error> {
            Ok(())
        }
    }

    pub(super) fn fixture_txn(device: &mut Memory) -> txn::Txn<&mut Memory> {
        let volume = Container::open(&mut *device, 0)
            .unwrap()
            .volume_with_role(APFS_VOL_ROLE_PREBOOT)
            .unwrap();
        txn::Txn::open(device, 0, &volume).unwrap()
    }

    #[test]
    fn name_hashes_match_the_ones_apple_stored() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let mut checked = 0;
        let all = |_: &[u8]| -> Result<Ordering> { Ok(Ordering::Greater) };
        txn.tree_scan(TreeId::Fs, &all, &mut |key, _| {
            if j_id_type(key)?.1 == APFS_TYPE_DIR_REC {
                let stored = le32(key, 8)?;
                let length = (stored & 0x3ff) as usize;
                let name = core::str::from_utf8(&key[12..12 + length - 1]).unwrap();
                assert_eq!(name_hash(name, true), Some(stored >> 10), "{name}");
                checked += 1;
            }
            Ok(true)
        })
        .unwrap();
        assert!(checked > 10, "{checked} names");
    }

    #[test]
    fn allocations_within_a_volume_reserve_are_counted() {
        let mut device = Memory(fixture());
        // Give the volume a reserve above what it holds.
        let mut txn = fixture_txn(&mut device);
        let alloc = le64(txn.vsb(), txn::vsb::ALLOC_COUNT).unwrap();
        let reserve = alloc + 20;
        txn.vsb_set(txn::vsb::RESERVE_BLOCK_COUNT, reserve);
        let counts = spaceman::reserves(&mut txn);
        assert_eq!(counts, &[0; 16]);
        put64(counts, 0, reserve);
        put64(counts, 8, alloc);
        txn.commit(1).unwrap();
        // A file of 64 blocks fills the reserve.
        let volume = Container::open(&mut device, 0)
            .unwrap()
            .volume_with_role(APFS_VOL_ROLE_PREBOOT)
            .unwrap();
        let mut writer = Writer::open(&mut device, 0, &volume).unwrap();
        writer.create_file("/", "big", &[7; 64 * 4096], 2).unwrap();
        writer.commit(2).unwrap();
        let mut txn = fixture_txn(&mut device);
        let alloc = le64(txn.vsb(), txn::vsb::ALLOC_COUNT).unwrap();
        assert!(alloc > reserve);
        let counts = spaceman::reserves(&mut txn);
        assert_eq!(
            (le64(counts, 0).unwrap(), le64(counts, 8).unwrap()),
            (reserve, reserve)
        );
        drop(txn);
        // And removing it gives the reserve back.
        let volume = Container::open(&mut device, 0)
            .unwrap()
            .volume_with_role(APFS_VOL_ROLE_PREBOOT)
            .unwrap();
        remove_tree(&mut device, 0, &volume, "/", "big", 3).unwrap();
        let mut txn = fixture_txn(&mut device);
        let alloc = le64(txn.vsb(), txn::vsb::ALLOC_COUNT).unwrap();
        assert!(alloc < reserve);
        let counts = spaceman::reserves(&mut txn);
        assert_eq!(le64(counts, 8).unwrap(), alloc);
        drop(txn);
        match std::env::var_os("STELA_APFSCK") {
            Some(apfsck) => {
                // A name of this test and process: parallel runs and other
                // users of the temporary directory do not collide.
                let path = std::env::temp_dir().join(alloc::format!(
                    "stela-allocations_within_a_volume_reserve_are_counted-{}.img",
                    std::process::id()
                ));
                std::fs::write(&path, &device.0.0).unwrap();
                let status = std::process::Command::new(apfsck)
                    .arg("-cw")
                    .arg(&path)
                    .status();
                std::fs::remove_file(&path).unwrap();
                assert!(status.unwrap().success());
            }
            None => {
                // Straight to stderr: the harness captures `eprintln!`.
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "allocations_within_a_volume_reserve_are_counted: apfsck skipped, STELA_APFSCK unset"
                );
            }
        }
    }

    #[test]
    fn nodes_keep_their_records_through_the_compact_layout() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let mut nodes = 0;
        for tree in [
            TreeId::NxOmap,
            TreeId::VolOmap,
            TreeId::Fs,
            TreeId::ExtentRef,
            TreeId::FreeQueue(1),
        ] {
            let kind = txn.kind(tree);
            let mut pending = alloc::vec![txn.root(tree).unwrap()];
            while let Some(id) = pending.pop() {
                let node = txn.read_node(tree, id).unwrap();
                let block = node.encode(txn.block_size, kind, id, 7).unwrap();
                let again = Node::parse(&block, kind).unwrap();
                assert_eq!(again.records, node.records);
                assert_eq!(
                    (again.flags, again.level, again.info),
                    (node.flags, node.level, node.info)
                );
                if !node.is_leaf() {
                    for index in 0..node.records.len() {
                        pending.push(node.child(index).unwrap());
                    }
                }
                nodes += 1;
            }
        }
        assert!(nodes >= 7, "{nodes} nodes");
    }

    fn is_malformed<T: fmt::Debug>(result: &Result<T>) -> bool {
        matches!(result, Err(WriteError::Apfs(ApfsError::Malformed(_))))
    }

    #[test]
    fn freed_ranges_outside_the_container_are_malformed() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let end = txn.block_count;
        for (paddr, count) in [
            (u64::MAX - 1, 4),
            (1, u64::MAX),
            (end - 1, 2),
            (end, 1),
            (0, 1),
            (5, 0),
        ] {
            let result = spaceman::free_blocks(&mut txn, paddr, count);
            assert!(is_malformed(&result), "{paddr:#x}+{count:#x}: {result:?}");
        }
    }

    #[test]
    fn a_freed_range_over_blocks_the_transaction_writes_is_malformed() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let vsb = txn.vsb_paddr;
        let result = spaceman::free_blocks(&mut txn, vsb, 1);
        assert!(is_malformed(&result), "{result:?}");
        // The volume superblock copy is still there to write.
        assert!(txn.is_new(vsb));
        assert_eq!(&txn.vsb()[32..36], b"APSB");
    }

    #[test]
    fn object_map_records_newer_than_the_checkpoint_are_malformed() {
        // A record of the file-system root past the checkpoint, and one of
        // the new transaction for a block the transaction does not write.
        for later in [2, 1] {
            let mut device = Memory(fixture());
            let mut txn = fixture_txn(&mut device);
            let root = txn.root(TreeId::Fs).unwrap();
            let mapping = txn.omap_lookup(TreeId::VolOmap, root).unwrap().unwrap();
            assert!(mapping.xid <= txn.checkpoint_xid);
            let xid = txn.xid + later - 1;
            assert!(xid > txn.checkpoint_xid);
            let mut key = alloc::vec![0u8; 16];
            put64(&mut key, 0, root);
            put64(&mut key, 8, xid);
            let mut value = alloc::vec![0u8; 16];
            put32(&mut value, 4, txn.block_size as u32);
            put64(&mut value, 8, mapping.paddr);
            txn.tree_insert(TreeId::VolOmap, key, Some(value)).unwrap();
            let result = txn.omap_lookup(TreeId::VolOmap, root);
            assert!(is_malformed(&result), "{xid}: {result:?}");
        }
    }

    /// The first file extent record of the file `name` in the root.
    fn file_extent(txn: &mut txn::Txn<&mut Memory>, name: &str) -> (Vec<u8>, Vec<u8>) {
        let root = fs::resolve_dir(txn, "/").unwrap();
        let entry = fs::find(txn, root, name).unwrap().unwrap();
        let inode = fs::read_inode(txn, entry.file_id().unwrap()).unwrap();
        let stream = le64(&inode, 8).unwrap();
        remove::records_of(txn, stream)
            .unwrap()
            .into_iter()
            .find(|(key, _)| j_id_type(key).unwrap().1 == node::APFS_TYPE_FILE_EXTENT)
            .unwrap()
    }

    #[test]
    fn a_file_extent_outside_the_container_is_malformed() {
        for physical in [u64::MAX - 1, 1 << 59] {
            let mut device = Memory(fixture());
            let mut txn = fixture_txn(&mut device);
            let (key, mut value) = file_extent(&mut txn, "pattern.bin");
            put64(&mut value, 8, physical);
            txn.tree_replace(TreeId::Fs, &key, (key.clone(), Some(value)))
                .unwrap();
            let result = remove::remove_tree(&mut txn, "/", "pattern.bin", 1);
            assert!(is_malformed(&result), "{physical:#x}: {result:?}");
        }
    }

    #[test]
    fn a_physical_extent_past_the_container_is_malformed() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let (_, value) = file_extent(&mut txn, "pattern.bin");
        let physical = le64(&value, 8).unwrap();
        let key = node::j_header(physical, node::APFS_TYPE_EXTENT).to_le_bytes();
        let Some((key, Some(mut value))) = txn.tree_floor(TreeId::ExtentRef, &key).unwrap() else {
            panic!("no physical extent record");
        };
        // The largest count the record holds, its kind kept.
        let length_and_kind = le64(&value, 0).unwrap();
        put64(&mut value, 0, length_and_kind | 0x0fff_ffff_ffff_ffff);
        txn.tree_replace(TreeId::ExtentRef, &key, (key.clone(), Some(value)))
            .unwrap();
        let result = remove::remove_tree(&mut txn, "/", "pattern.bin", 1);
        assert!(is_malformed(&result), "{result:?}");
    }

    #[test]
    fn removing_a_file_from_a_volume_that_counts_no_files_is_malformed() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        txn.vsb_set(txn::vsb::NUM_FILES, 0);
        let result = remove::remove_tree(&mut txn, "/", "pattern.bin", 1);
        assert!(is_malformed(&result), "{result:?}");
        assert_eq!(le64(txn.vsb(), txn::vsb::NUM_FILES), Ok(0));
    }

    #[test]
    fn a_physical_extent_of_another_kind_than_new_is_refused() {
        const KIND_UPDATE: u64 = 2;
        let mut device = Memory(fixture());
        let volume = Container::open(&mut device, 0)
            .unwrap()
            .volume_with_role(APFS_VOL_ROLE_PREBOOT)
            .unwrap();
        let mut writer = Writer::open(&mut device, 0, &volume).unwrap();
        let txn = &mut writer.txn;
        let (_, value) = file_extent(txn, "pattern.bin");
        let physical = le64(&value, 8).unwrap();
        let key = node::j_header(physical, node::APFS_TYPE_EXTENT).to_le_bytes();
        let Some((key, Some(mut value))) = txn.tree_floor(TreeId::ExtentRef, &key).unwrap() else {
            panic!("no physical extent record");
        };
        let length = le64(&value, 0).unwrap() & 0x0fff_ffff_ffff_ffff;
        put64(&mut value, 0, (KIND_UPDATE << 60) | length);
        txn.tree_replace(TreeId::ExtentRef, &key, (key.clone(), Some(value)))
            .unwrap();
        let result = writer.remove_tree("/", "pattern.bin", 1);
        assert!(
            matches!(&result, Err(WriteError::Refused(why)) if why.contains("kind 2")),
            "{result:?}"
        );
        // And the transaction, half done, cannot be committed.
        assert!(matches!(writer.commit(1), Err(WriteError::Refused(_))));
    }

    /// A directory named by a second record of its parent would be walked
    /// once per record, at every level of the tree; it is refused at the
    /// second record, before anything changes.
    #[test]
    fn an_inode_named_by_two_directory_records_is_malformed() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let txn = &mut txn;
        fs::create(txn, "/", "twice", fs::NewKind::Directory, 1).unwrap();
        let sub = fs::create(txn, "twice", "sub", fs::NewKind::Directory, 1).unwrap();
        fs::create(txn, "twice/sub", "f", fs::NewKind::File(b"f"), 1).unwrap();
        fs::create(txn, "twice", "other", fs::NewKind::Directory, 1).unwrap();
        // `other`'s record now names `sub` as well.
        let twice = fs::resolve_dir(txn, "twice").unwrap();
        let entry = fs::find(txn, twice, "other").unwrap().unwrap();
        let mut value = entry.value.clone();
        put64(&mut value, 0, sub);
        txn.tree_replace(TreeId::Fs, &entry.key, (entry.key.clone(), Some(value)))
            .unwrap();
        let result = remove::remove_tree(txn, "/", "twice", 2);
        assert!(
            matches!(&result, Err(WriteError::Apfs(ApfsError::Malformed(why))) if why.contains("two directory records")),
            "{result:?}"
        );
        assert!(fs::find(txn, sub, "f").unwrap().is_some());
    }

    #[test]
    fn removals_under_a_directory_that_keeps_statistics_are_refused() {
        const INO_INTERNAL_FLAGS: usize = 48;
        const INODE_MAINTAIN_DIR_STATS: u64 = 0x02;
        let mut device = Memory(fixture());
        let volume = Container::open(&mut device, 0)
            .unwrap()
            .volume_with_role(APFS_VOL_ROLE_PREBOOT)
            .unwrap();
        let mut writer = Writer::open(&mut device, 0, &volume).unwrap();
        let stats = writer.create_dir("/", "stats", 1).unwrap();
        writer.create_dir("stats", "sub", 1).unwrap();
        writer.create_file("stats/sub", "f", b"f", 1).unwrap();
        writer.create_file("stats", "g", b"g", 1).unwrap();
        writer.commit(1).unwrap();
        // Only `stats` keeps them, as if its subdirectory had not inherited
        // the flag.
        let mut txn = fixture_txn(&mut device);
        let txn = &mut txn;
        let mut inode = fs::read_inode(txn, stats).unwrap();
        let flags = le64(&inode, INO_INTERNAL_FLAGS).unwrap();
        put64(
            &mut inode,
            INO_INTERNAL_FLAGS,
            flags | INODE_MAINTAIN_DIR_STATS,
        );
        fs::write_inode(txn, stats, inode).unwrap();
        for (dir, name) in [("stats", "g"), ("stats/sub", "f"), ("/", "stats")] {
            let result = remove::remove_tree(txn, dir, name, 2);
            assert!(
                matches!(&result, Err(WriteError::Refused(why)) if why.contains("statistics")),
                "{dir}/{name}: {result:?}"
            );
        }
        // Elsewhere, removal goes on.
        remove::remove_tree(txn, "/", "pattern.bin", 2).unwrap();
    }

    /// The checkpoint rings take only the checkpoint the commit lays out: a
    /// block of the transaction there is refused before anything is
    /// written, here one over the checkpoint the transaction follows.
    #[test]
    fn a_new_block_inside_a_checkpoint_area_fails_the_commit_before_any_write() {
        let mut device = Memory(fixture());
        let before = device.0.0.clone();
        // The first block of the newest checkpoint in each ring.
        for (base, index) in [
            (txn::nx::DESC_BASE, txn::nx::DESC_INDEX),
            (txn::nx::DATA_BASE, txn::nx::DATA_INDEX),
        ] {
            let mut txn = fixture_txn(&mut device);
            let paddr = le64(&txn.nx, base).unwrap() + u64::from(le32(&txn.nx, index).unwrap());
            let data = alloc::vec![0xa5; txn.block_size];
            txn.dirty.insert(
                paddr,
                txn::Block {
                    data,
                    object: false,
                },
            );
            let result = txn.commit(1);
            assert!(
                matches!(&result, Err(WriteError::Apfs(ApfsError::Malformed(why))) if why.contains("checkpoint area")),
                "{paddr:#x}: {:?}",
                result.err()
            );
            assert!(device.0.0 == before);
        }
    }

    /// The reserve arithmetic takes the counts' difference exactly: an
    /// allocation count past `i64::MAX` neither wraps nor overflows.
    #[test]
    fn a_reserve_follows_an_allocation_count_past_i64() {
        let mut device = Memory(fixture());
        let mut txn = fixture_txn(&mut device);
        let initial = le64(txn.vsb(), txn::vsb::ALLOC_COUNT).unwrap();
        assert!(initial > 0);
        let alloc = 1u64 << 63;
        txn.vsb_set(txn::vsb::ALLOC_COUNT, alloc);
        txn.vsb_set(txn::vsb::RESERVE_BLOCK_COUNT, u64::MAX);
        assert_eq!(le64(spaceman::reserves(&mut txn), 8).unwrap(), 0);
        txn.commit(1).unwrap();
        let mut txn = fixture_txn(&mut device);
        assert_eq!(
            le64(spaceman::reserves(&mut txn), 8).unwrap(),
            alloc - initial
        );
    }
}

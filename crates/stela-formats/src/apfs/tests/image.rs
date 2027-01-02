//! A small APFS container made in memory, for the volume layouts no fixture
//! has: several boot directories, and System volumes with sealed snapshots.
//!
//! Each tree is one leaf in a 64 KiB block, and only the fields this
//! project's reader uses are set. Apple's tools never wrote or read it: that
//! the reader reads their volumes, the fixtures show. `stela-loader`'s tests
//! include this file too.
use alloc::{string::String, vec, vec::Vec};
use stela_crypto::{Sha256, digest::Digest};
use stela_formats::apfs::object::fletcher64;

const BLOCK: usize = 65536;
const PHYSICAL: u32 = 0x4000_0000;
const NX_SUPERBLOCK: u32 = 1;
const BTREE: u32 = 2;
const OMAP: u32 = 0xb;
const FS: u32 = 0xd;
const INTEGRITY_META: u32 = 0x1e;
/// `BTNODE_ROOT | BTNODE_LEAF`, and `BTREE_PHYSICAL` and `BTREE_HASHED`.
const ROOT_LEAF: u16 = 3;
const TREE_PHYSICAL: u32 = 0x10;
const TREE_HASHED: u32 = 0x80;
const LIVE_XID: u64 = 1000;

/// One file system: its tree's block and, when sealed, that block's digest
/// and the block of its integrity metadata.
#[derive(Clone, Copy)]
pub(crate) struct Files {
    tree: u64,
    pub(crate) seal: Option<[u8; 32]>,
    meta: u64,
}

#[derive(Clone)]
pub(crate) struct Image {
    blocks: Vec<Vec<u8>>,
    volumes: Vec<u64>,
}

fn put(block: &mut [u8], at: usize, bytes: &[u8]) {
    block[at..at + bytes.len()].copy_from_slice(bytes);
}

fn seal_block(block: &mut [u8]) {
    let sum = fletcher64(block);
    put(block, 0, &sum.to_le_bytes());
}

/// An object of `kind` with `fields` at their offsets.
fn object(kind: u32, xid: u64, fields: &[(usize, &[u8])]) -> Vec<u8> {
    let mut block = vec![0; BLOCK];
    put(&mut block, 8, &1u64.to_le_bytes());
    put(&mut block, 16, &xid.to_le_bytes());
    put(&mut block, 24, &(kind | PHYSICAL).to_le_bytes());
    for (at, bytes) in fields {
        put(&mut block, *at, bytes);
    }
    seal_block(&mut block);
    block
}

/// A B-tree of one root leaf with `entries`, which are in key order.
fn tree(flags: u32, sizes: (u32, u32), entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    const TABLE: usize = 56;
    let info = BLOCK - 40;
    let mut table = Vec::new();
    let mut keys = Vec::new();
    let mut values = 0;
    let mut block = object(BTREE, LIVE_XID, &[(32, &ROOT_LEAF.to_le_bytes())]);
    for (key, value) in entries {
        values += value.len();
        put(&mut block, info - values, value);
        for field in [keys.len(), key.len(), values, value.len()] {
            table.extend((field as u16).to_le_bytes());
        }
        keys.extend(key);
    }
    assert!(TABLE + table.len() + keys.len() + values <= info);
    put(&mut block, 36, &(entries.len() as u32).to_le_bytes());
    put(&mut block, 42, &(table.len() as u16).to_le_bytes());
    put(&mut block, TABLE, &table);
    put(&mut block, TABLE + table.len(), &keys);
    for (at, field) in [flags, BLOCK as u32, sizes.0, sizes.1].iter().enumerate() {
        put(&mut block, info + at * 4, &field.to_le_bytes());
    }
    seal_block(&mut block);
    block
}

/// A file-system record's key: its object, its type and the rest.
fn key(oid: u64, kind: u64, rest: &[u8]) -> Vec<u8> {
    let mut key = (oid | kind << 60).to_le_bytes().to_vec();
    key.extend(rest);
    key
}

impl Image {
    pub(crate) fn new() -> Self {
        // Block 0 is the container superblock's.
        Self {
            blocks: vec![vec![0; BLOCK]],
            volumes: Vec::new(),
        }
    }

    fn block(&mut self, block: Vec<u8>) -> u64 {
        self.blocks.push(block);
        self.blocks.len() as u64 - 1
    }

    /// A file system of regular files, with the directories their paths name.
    pub(crate) fn files(&mut self, files: &[(&str, &[u8])], sealed: bool) -> Files {
        const DIRECTORY: u16 = 0o040_755;
        const REGULAR: u16 = 0o100_644;
        // Each path's object: 2 is the root directory, 16 the first other.
        let mut objects: Vec<(String, u64)> = vec![(String::new(), 2)];
        let mut records = vec![(key(2, 3, &[]), inode(2, DIRECTORY, 0))];
        for (path, bytes) in files {
            let mut parent = 2;
            let mut ends: Vec<usize> = path.match_indices('/').map(|(at, _)| at).collect();
            ends.push(path.len());
            for end in ends {
                let whole = &path[..end];
                if let Some((_, oid)) = objects.iter().find(|(known, _)| known == whole) {
                    parent = *oid;
                    continue;
                }
                let oid = 15 + objects.len() as u64;
                let file = end == path.len();
                let name = whole.rsplit('/').next().unwrap();
                let mut rest = (name.len() as u16 + 1).to_le_bytes().to_vec();
                rest.extend(name.as_bytes());
                rest.push(0);
                let mut entry = oid.to_le_bytes().to_vec();
                entry.extend([0; 8]);
                entry.extend(if file { 8u16 } else { 4 }.to_le_bytes());
                records.push((key(parent, 9, &rest), entry));
                let (mode, size) = if file {
                    (REGULAR, bytes.len())
                } else {
                    (DIRECTORY, 0)
                };
                records.push((key(oid, 3, &[]), inode(oid, mode, size as u64)));
                if file && !bytes.is_empty() {
                    let first = self.blocks.len() as u64;
                    for part in bytes.chunks(BLOCK) {
                        let mut block = part.to_vec();
                        block.resize(BLOCK, 0);
                        self.block(block);
                    }
                    let mut extent = Vec::new();
                    for field in [bytes.len().next_multiple_of(BLOCK) as u64, first, 0] {
                        extent.extend(field.to_le_bytes());
                    }
                    records.push((key(oid, 8, &[0; 8]), extent));
                }
                objects.push((whole.into(), oid));
                parent = oid;
            }
        }
        records.sort_by_key(|(key, _)| {
            let first = u64::from_le_bytes(key[..8].try_into().unwrap());
            (first << 4 >> 4, first >> 60)
        });
        let flags = TREE_PHYSICAL | if sealed { TREE_HASHED } else { 0 };
        let node = tree(flags, (0, 0), &records);
        let seal = sealed.then(|| Sha256::digest(&node).into());
        let tree = self.block(node);
        let meta = seal.map_or(0, |seal: [u8; 32]| {
            // Hash type 1 is SHA-256; the root hash follows the fields.
            let fields: [(usize, &[u8]); 3] = [
                (40, &1u32.to_le_bytes()),
                (44, &64u32.to_le_bytes()),
                (64, &seal),
            ];
            self.block(object(INTEGRITY_META, LIVE_XID, &fields))
        });
        Files { tree, seal, meta }
    }

    fn superblock(&mut self, role: u16, group: [u8; 16], xid: u64, live: Files, maps: [u64; 2]) {
        const SEALED: u64 = 0x20;
        let sealed = if live.seal.is_some() { SEALED } else { 0 };
        let tree_type = (PHYSICAL | BTREE).to_le_bytes();
        let fields: [(usize, &[u8]); 14] = [
            (32, b"APSB"),
            (56, &sealed.to_le_bytes()),
            (116, &tree_type),
            (124, &tree_type),
            (128, &maps[0].to_le_bytes()),
            (136, &live.tree.to_le_bytes()),
            (152, &maps[1].to_le_bytes()),
            (240, &[role as u8 + 1; 16]),
            // `APFS_FS_UNENCRYPTED`.
            (264, &1u64.to_le_bytes()),
            (704, b"Made"),
            (964, &role.to_le_bytes()),
            (1008, &group),
            // The integrity metadata's identifier is its block.
            (1024, &live.meta.to_le_bytes()),
            (1040, &tree_type),
        ];
        self.block(object(FS, xid, &fields));
    }

    /// A volume of `role` in `group` with `live` as its file system and
    /// `snapshots` by name and transaction, which ascend and are below 1000.
    pub(crate) fn volume(
        &mut self,
        role: u16,
        group: [u8; 16],
        live: Files,
        snapshots: &[(&str, u64, Files)],
    ) {
        let metas = snapshots.iter().map(|(_, _, files)| files.meta);
        let mut metas: Vec<u64> = metas.chain([live.meta]).filter(|&meta| meta != 0).collect();
        metas.sort_unstable();
        let entries: Vec<_> = metas.iter().map(|&meta| (meta, 1, meta)).collect();
        let map = self.map(&entries);
        let mut metadata = Vec::new();
        for (name, xid, files) in snapshots {
            self.superblock(role, group, *xid, *files, [map, 0]);
            let mut value = vec![0; 48];
            put(&mut value, 8, &(self.blocks.len() as u64 - 1).to_le_bytes());
            value.extend((name.len() as u16 + 1).to_le_bytes());
            value.extend(name.as_bytes());
            value.push(0);
            metadata.push((key(*xid, 1, &[]), value));
        }
        let list = match metadata.is_empty() {
            true => 0,
            false => self.block(tree(TREE_PHYSICAL, (0, 0), &metadata)),
        };
        self.superblock(role, group, LIVE_XID, live, [map, list]);
        self.volumes.push(self.blocks.len() as u64 - 1);
    }

    /// An object map of `(oid, xid, paddr)`, in order.
    fn map(&mut self, entries: &[(u64, u64, u64)]) -> u64 {
        let entries: Vec<_> = entries
            .iter()
            .map(|(oid, xid, paddr)| {
                let key = [oid.to_le_bytes(), xid.to_le_bytes()].concat();
                let value = [(BLOCK as u64) << 32, *paddr]
                    .map(u64::to_le_bytes)
                    .concat();
                (key, value)
            })
            .collect();
        let tree = self.block(tree(TREE_PHYSICAL, (16, 16), &entries));
        let fields: [(usize, &[u8]); 2] = [
            (40, &(PHYSICAL | BTREE).to_le_bytes()),
            (48, &tree.to_le_bytes()),
        ];
        self.block(object(OMAP, LIVE_XID, &fields))
    }

    /// The container's bytes.
    pub(crate) fn finish(mut self) -> Vec<u8> {
        // Volume `n` has the virtual identifier `n + 1`.
        let volumes = self.volumes.clone();
        let entries: Vec<_> = (1..).zip(volumes).map(|(oid, at)| (oid, 1, at)).collect();
        let map = self.map(&entries);
        let oids: Vec<u8> = entries.iter().flat_map(|e| e.0.to_le_bytes()).collect();
        let fields: [(usize, &[u8]); 6] = [
            (32, b"NXSB"),
            (36, &(BLOCK as u32).to_le_bytes()),
            (40, &(self.blocks.len() as u64).to_le_bytes()),
            (160, &map.to_le_bytes()),
            (180, &100u32.to_le_bytes()),
            (184, &oids),
        ];
        self.blocks[0] = object(NX_SUPERBLOCK, LIVE_XID, &fields);
        self.blocks.concat()
    }
}

fn inode(oid: u64, mode: u16, size: u64) -> Vec<u8> {
    let mut value = vec![0; 92];
    put(&mut value, 8, &oid.to_le_bytes());
    put(&mut value, 80, &mode.to_le_bytes());
    // One extended field, the data stream: `j_dstream_t` of 40 bytes.
    value.extend([1, 0, 40, 0, 8, 0, 40, 0]);
    value.extend(size.to_le_bytes());
    value.extend([0; 32]);
    value
}

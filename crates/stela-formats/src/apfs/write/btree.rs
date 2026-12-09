// SPDX-License-Identifier: GPL-2.0-only
//! Copy-on-write B-tree updates: lookups, insertion, replacement and
//! removal of leaf records with node splits, and the object maps on top.
//!
//! Ported from linux-apfs-rw `btree.c` and `node.c` (commit e9bd164b),
//! Copyright (C) 2018 Ernesto A. Fernández <ernesto.mnd.fernandez@gmail.com>.
//! A change first copies every node on its path for writing, from the root
//! down (`apfs_query_join_transaction`): a physical node's parent then
//! names the copy, a virtual node is remapped in its object map, and an
//! ephemeral node changes in memory. The change is then applied to the leaf
//! and carried up: a node that overflows splits in two halves by record
//! count (`apfs_node_split`; a root first gains a level,
//! `apfs_btree_inc_height`), a node left empty is deleted with its parent
//! record (`__apfs_btree_remove`), and a changed first key is copied into
//! the parent record.
use super::{
    Result, le32, le64, malformed,
    node::{BTNODE_LEAF, BTNODE_ROOT, Kind, Node, Record, info},
    put64, refused, spaceman,
    txn::{Block, Ephemeral, Txn, vsb},
};
use crate::apfs::object::{
    OBJ_EPHEMERAL, OBJ_PHYSICAL, OBJ_STORAGETYPE_MASK, OBJECT_TYPE_BTREE_NODE,
};
use crate::payload::WriteAt;
use alloc::{collections::BTreeSet, vec, vec::Vec};
use core::cmp::Ordering;

/// Deeper trees are refused rather than followed (linux-apfs-rw uses 12).
const MAX_DEPTH: usize = 12;
pub(super) const OMAP_TREE_OID: usize = 0x30;
const OMAP_VAL_DELETED: u32 = 0x01;
const OMAP_VAL_SAVED: u32 = 0x02;
const OMAP_VAL_ENCRYPTED: u32 = 0x04;
const OMAP_VAL_NOHEADER: u32 = 0x08;

/// The trees a transaction changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TreeId {
    /// The container's object map, which maps the volume superblocks.
    NxOmap,
    /// The volume's object map, which maps its file-system tree nodes.
    VolOmap,
    /// The volume's file-system tree.
    Fs,
    /// The volume's extent-reference tree.
    ExtentRef,
    /// A free queue of the space manager, by `SFQ_*` index.
    FreeQueue(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Storage {
    Physical,
    Virtual,
    Ephemeral,
}

impl TreeId {
    fn storage(self) -> Storage {
        match self {
            Self::NxOmap | Self::VolOmap | Self::ExtentRef => Storage::Physical,
            Self::Fs => Storage::Virtual,
            Self::FreeQueue(_) => Storage::Ephemeral,
        }
    }
}

/// Where an object map maps a virtual object: the newest record's
/// transaction, flags and block.
#[derive(Debug, Clone, Copy)]
pub(super) struct Mapping {
    pub(super) xid: u64,
    pub(super) flags: u32,
    pub(super) paddr: u64,
}

/// Orders a key against the target of a scan.
pub(super) type Target<'a> = dyn Fn(&[u8]) -> Result<Ordering> + 'a;
/// Receives each record a scan visits; returns whether to go on.
pub(super) type Visit<'a> = dyn FnMut(&[u8], Option<&[u8]>) -> Result<bool> + 'a;

/// One [`Txn::tree_scan`]: its target, its visitor and the nodes it met.
struct Scan<'s, 't, 'v> {
    target: &'s Target<'t>,
    visit: &'s mut Visit<'v>,
    seen: BTreeSet<u64>,
}

/// A change to a parent record, carried up from a child.
enum ParentOp {
    SetKey(usize, Vec<u8>),
    Remove(usize),
    Insert(usize, Record),
}

enum Change {
    Insert(Record),
    Replace(Record),
    Remove,
}

impl<D: WriteAt> Txn<D> {
    pub(super) fn kind(&self, tree: TreeId) -> Kind {
        match tree {
            TreeId::NxOmap | TreeId::VolOmap => Kind::Omap,
            TreeId::Fs => self.fs_kind,
            TreeId::ExtentRef => Kind::ExtentRef,
            TreeId::FreeQueue(_) => Kind::FreeQueue,
        }
    }

    pub(super) fn root(&mut self, tree: TreeId) -> Result<u64> {
        match tree {
            TreeId::NxOmap | TreeId::VolOmap => {
                let phys = self.omap_phys(tree)?;
                le64(&self.read_object(phys)?, OMAP_TREE_OID)
            }
            TreeId::Fs => le64(self.vsb(), vsb::ROOT_TREE_OID),
            TreeId::ExtentRef => le64(self.vsb(), vsb::EXTENTREF_TREE_OID),
            TreeId::FreeQueue(queue) => spaceman::free_queue_tree(self, queue),
        }
    }

    /// Point the owner of a physical tree at its root's new block.
    fn set_root(&mut self, tree: TreeId, root: u64) -> Result<()> {
        match tree {
            TreeId::NxOmap | TreeId::VolOmap => {
                let phys = self.omap_phys_writable(tree)?;
                let mut block = self.read_object(phys)?;
                put64(&mut block, OMAP_TREE_OID, root);
                self.put_block(phys, block, true)
            }
            TreeId::ExtentRef => {
                self.vsb_set(vsb::EXTENTREF_TREE_OID, root);
                Ok(())
            }
            TreeId::Fs | TreeId::FreeQueue(_) => malformed("only physical tree roots move"),
        }
    }

    fn ephemeral_index(&self, oid: u64) -> Result<usize> {
        match self.ephemeral.iter().position(|object| object.oid == oid) {
            Some(index) => Ok(index),
            None => malformed("an ephemeral node is missing from the checkpoint"),
        }
    }

    /// The block holding node `id`: its address for physical nodes, its
    /// mapping for virtual ones.
    fn node_paddr(&mut self, tree: TreeId, id: u64) -> Result<u64> {
        match tree.storage() {
            Storage::Physical => Ok(id),
            Storage::Virtual => match self.omap_lookup(TreeId::VolOmap, id)? {
                Some(mapping) => {
                    if mapping.flags & (OMAP_VAL_DELETED | OMAP_VAL_ENCRYPTED | OMAP_VAL_NOHEADER)
                        != 0
                    {
                        return refused("deleted, encrypted or header-less file-system nodes");
                    }
                    Ok(mapping.paddr)
                }
                None => malformed("a file-system node missing from the object map"),
            },
            Storage::Ephemeral => malformed("ephemeral nodes have no block"),
        }
    }

    pub(super) fn read_node(&mut self, tree: TreeId, id: u64) -> Result<Node> {
        let kind = self.kind(tree);
        let (block, storage_flag) = match tree.storage() {
            Storage::Ephemeral => {
                let object = &self.ephemeral[self.ephemeral_index(id)?];
                if object.data.len() != self.block_size {
                    return refused("ephemeral B-tree nodes larger than a block");
                }
                (object.data.clone(), OBJ_EPHEMERAL)
            }
            storage => {
                let paddr = self.node_paddr(tree, id)?;
                let flag = if storage == Storage::Physical {
                    OBJ_PHYSICAL
                } else {
                    0
                };
                (self.read_object(paddr)?, flag)
            }
        };
        if le64(&block, 8)? != id || le32(&block, 24)? & OBJ_STORAGETYPE_MASK != storage_flag {
            return malformed("a B-tree node disagrees with its identifier");
        }
        Node::parse(&block, kind)
    }

    /// Make node `id` writable; returns its identifier afterwards, which
    /// changes for a physical node.
    fn node_writable(&mut self, tree: TreeId, id: u64) -> Result<u64> {
        match tree.storage() {
            Storage::Physical => self.cow_physical(id),
            Storage::Virtual => {
                self.cow_virtual(TreeId::VolOmap, id)?;
                Ok(id)
            }
            Storage::Ephemeral => Ok(id),
        }
    }

    fn store_node(&mut self, tree: TreeId, id: u64, node: &Node) -> Result<()> {
        let block = node.encode(self.block_size, self.kind(tree), id, self.xid)?;
        match tree.storage() {
            Storage::Ephemeral => {
                let index = self.ephemeral_index(id)?;
                self.ephemeral[index].data = block;
                Ok(())
            }
            _ => {
                let paddr = self.node_paddr(tree, id)?;
                if !self.is_new(paddr) {
                    return malformed("a B-tree node was changed before it was copied");
                }
                self.put_block(paddr, block, true)
            }
        }
    }

    /// A new object identifier for a node of `tree` that no object of its
    /// kind has yet. linux-apfs-rw trusts `nx_next_oid`; a counter at or
    /// below an identifier in use would have a new virtual node's mapping
    /// shadow the existing object's, or two ephemeral objects share one
    /// identifier, of which only the first is ever found (apfsck reports an
    /// object at or past `nx_next_oid`). The volume's object map is looked
    /// at only for a virtual node: an ephemeral one (a free-queue node) can
    /// be made while an object map is being changed, or before the volume
    /// superblock is copied.
    fn unused_oid(&mut self, tree: TreeId) -> Result<u64> {
        // Looked at before `next_oid` takes it, so a refusal stages nothing.
        let oid = le64(&self.nx, super::txn::nx::NEXT_OID)?;
        if self.ephemeral.iter().any(|object| object.oid == oid)
            || (tree.storage() == Storage::Virtual
                && self.omap_lookup(TreeId::VolOmap, oid)?.is_some())
        {
            return malformed("the container's next object identifier is in use");
        }
        self.next_oid()
    }

    /// A new nonroot node holding `node` (`apfs_create_node`).
    fn create_node(&mut self, tree: TreeId, mut node: Node) -> Result<u64> {
        let kind = self.kind(tree);
        node.flags &= !BTNODE_ROOT;
        node.info = None;
        match tree.storage() {
            Storage::Physical => {
                if tree == TreeId::NxOmap {
                    return refused("growing the container object map");
                }
                let paddr = spaceman::allocate(self, true)?;
                self.vsb_add(vsb::ALLOC_COUNT, 1)?;
                self.vsb_add(vsb::TOTAL_BLOCKS_ALLOCED, 1)?;
                node.type_flags = OBJ_PHYSICAL;
                let block = node.encode(self.block_size, kind, paddr, self.xid)?;
                self.dirty.insert(
                    paddr,
                    Block {
                        data: block,
                        object: true,
                    },
                );
                Ok(paddr)
            }
            Storage::Virtual => {
                let oid = self.unused_oid(tree)?;
                let paddr = spaceman::allocate(self, true)?;
                self.vsb_add(vsb::ALLOC_COUNT, 1)?;
                self.vsb_add(vsb::TOTAL_BLOCKS_ALLOCED, 1)?;
                node.type_flags = 0;
                let block = node.encode(self.block_size, kind, oid, self.xid)?;
                self.dirty.insert(
                    paddr,
                    Block {
                        data: block,
                        object: true,
                    },
                );
                self.omap_insert(TreeId::VolOmap, oid, paddr)?;
                Ok(oid)
            }
            Storage::Ephemeral => {
                let oid = self.unused_oid(tree)?;
                node.type_flags = OBJ_EPHEMERAL;
                let data = node.encode(self.block_size, kind, oid, self.xid)?;
                self.ephemeral.push(Ephemeral {
                    object_type: OBJ_EPHEMERAL | OBJECT_TYPE_BTREE_NODE,
                    subtype: kind.subtype(),
                    fs_oid: 0,
                    oid,
                    data,
                });
                Ok(oid)
            }
        }
    }

    /// Delete a nonroot node (`apfs_delete_node`).
    fn delete_node(&mut self, tree: TreeId, id: u64) -> Result<()> {
        match tree.storage() {
            Storage::Physical => {
                if tree == TreeId::NxOmap {
                    return refused("shrinking the container object map");
                }
                spaceman::free_node(self, id)?;
                self.vsb_add(vsb::ALLOC_COUNT, -1)?;
                self.vsb_add(vsb::TOTAL_BLOCKS_FREED, 1)?;
                Ok(())
            }
            Storage::Virtual => {
                let paddr = self.node_paddr(tree, id)?;
                // The mapping goes first: it is this transaction's while the
                // node's copy is still among the blocks it writes.
                self.omap_remove(TreeId::VolOmap, id)?;
                spaceman::free_node(self, paddr)?;
                self.vsb_add(vsb::ALLOC_COUNT, -1)?;
                self.vsb_add(vsb::TOTAL_BLOCKS_FREED, 1)?;
                Ok(())
            }
            Storage::Ephemeral => {
                let index = self.ephemeral_index(id)?;
                self.ephemeral.remove(index);
                Ok(())
            }
        }
    }

    /// The path from the root to the leaf where `key` is or belongs: each
    /// node with the index taken in it (in the leaf, the first record not
    /// below `key`), and whether the leaf holds `key` itself.
    fn descend(&mut self, tree: TreeId, key: &[u8]) -> Result<(Vec<(u64, usize)>, bool)> {
        let kind = self.kind(tree);
        let mut id = self.root(tree)?;
        let mut path = Vec::new();
        let mut level = None;
        for depth in 0..MAX_DEPTH {
            let node = self.read_node(tree, id)?;
            if node.is_root() != (depth == 0)
                || level.is_some_and(|level| node.level.checked_add(1) != Some(level))
            {
                return malformed("B-tree node levels are inconsistent");
            }
            level = Some(node.level);
            if node.is_leaf() {
                let mut position = node.records.len();
                let mut exact = false;
                for (index, (record_key, _)) in node.records.iter().enumerate() {
                    match kind.compare(record_key, key)? {
                        Ordering::Less => continue,
                        ordering => {
                            position = index;
                            exact = ordering == Ordering::Equal;
                            break;
                        }
                    }
                }
                path.push((id, position));
                return Ok((path, exact));
            }
            if node.records.is_empty() {
                return malformed("an empty B-tree index node");
            }
            // The last child whose first key is not above `key`.
            let mut index = 0;
            for (i, (record_key, _)) in node.records.iter().enumerate() {
                if kind.compare(record_key, key)? == Ordering::Greater {
                    break;
                }
                index = i;
            }
            path.push((id, index));
            id = node.child(index)?;
        }
        malformed("B-tree is too deep")
    }

    /// The leaf where `key` is or belongs; tests follow splits with it.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn leaf_of(&mut self, tree: TreeId, key: &[u8]) -> Result<u64> {
        let (path, _) = self.descend(tree, key)?;
        Ok(path.last().expect("a path reaches a leaf").0)
    }

    /// The record with `key`.
    pub(super) fn tree_get(&mut self, tree: TreeId, key: &[u8]) -> Result<Option<Record>> {
        let (path, exact) = self.descend(tree, key)?;
        if !exact {
            return Ok(None);
        }
        let &(leaf, position) = path.last().expect("a path reaches a leaf");
        Ok(Some(
            self.read_node(tree, leaf)?.records.swap_remove(position),
        ))
    }

    /// The record with the greatest key not above `key`.
    pub(super) fn tree_floor(&mut self, tree: TreeId, key: &[u8]) -> Result<Option<Record>> {
        let (path, exact) = self.descend(tree, key)?;
        let &(leaf, position) = path.last().expect("a path reaches a leaf");
        let index = if exact {
            position
        } else if position > 0 {
            position - 1
        } else {
            return Ok(None);
        };
        Ok(Some(self.read_node(tree, leaf)?.records.swap_remove(index)))
    }

    /// The record with the smallest key.
    pub(super) fn tree_first(&mut self, tree: TreeId) -> Result<Option<Record>> {
        let mut first = None;
        let all = |_: &[u8]| -> Result<Ordering> { Ok(Ordering::Greater) };
        self.tree_scan(tree, &all, &mut |key, value| {
            first = Some((key.to_vec(), value.map(<[u8]>::to_vec)));
            Ok(false)
        })?;
        Ok(first)
    }

    /// Insert a record whose key the tree does not hold
    /// (`apfs_btree_insert`).
    pub(super) fn tree_insert(
        &mut self,
        tree: TreeId,
        key: Vec<u8>,
        value: Option<Vec<u8>>,
    ) -> Result<()> {
        let (path, exact) = self.descend(tree, &key)?;
        if exact {
            return malformed("a B-tree insertion of a key that exists");
        }
        self.modify(tree, path, Change::Insert((key, value)))
    }

    /// Replace the record with `key` by one whose key sorts in the same
    /// place (`apfs_btree_replace`).
    pub(super) fn tree_replace(&mut self, tree: TreeId, key: &[u8], record: Record) -> Result<()> {
        let (path, exact) = self.descend(tree, key)?;
        if !exact {
            return malformed("a B-tree replacement of a missing key");
        }
        let kind = self.kind(tree);
        let &(leaf, position) = path.last().expect("a path reaches a leaf");
        let node = self.read_node(tree, leaf)?;
        let before = position.checked_sub(1).map(|i| &node.records[i].0);
        let after = node.records.get(position + 1).map(|r| &r.0);
        let less = |a: &[u8], b: &[u8]| kind.compare(a, b) == Ok(Ordering::Less);
        if before.is_some_and(|b| !less(b, &record.0)) || after.is_some_and(|a| !less(&record.0, a))
        {
            return malformed("a B-tree replacement would reorder the keys");
        }
        self.modify(tree, path, Change::Replace(record))
    }

    /// Remove the record with `key` (`apfs_btree_remove`).
    pub(super) fn tree_remove(&mut self, tree: TreeId, key: &[u8]) -> Result<()> {
        let (path, exact) = self.descend(tree, key)?;
        if !exact {
            return malformed("a B-tree removal of a missing key");
        }
        self.modify(tree, path, Change::Remove)
    }

    /// Every record from the first whose key is not below the target, in
    /// order, while `visit` returns true. `target(key)` orders a key
    /// against the target.
    pub(super) fn tree_scan(
        &mut self,
        tree: TreeId,
        target: &Target<'_>,
        visit: &mut Visit<'_>,
    ) -> Result<()> {
        let root = self.root(tree)?;
        let mut scan = Scan {
            target,
            visit,
            seen: BTreeSet::from([root]),
        };
        self.scan_node(tree, root, true, None, &mut scan)
            .map(|_| ())
    }

    /// Scan the subtree of node `id`, which is the root when `level` is
    /// `None` and otherwise sits at that level. The levels are checked as
    /// [`Txn::descend`] checks them, and a node met a second time is
    /// refused: in a B-tree each node has one parent, and a damaged index
    /// that names a node again, itself included, would otherwise be walked
    /// once per reference, a number of reads exponential in the depth.
    fn scan_node(
        &mut self,
        tree: TreeId,
        id: u64,
        first: bool,
        level: Option<u16>,
        scan: &mut Scan<'_, '_, '_>,
    ) -> Result<bool> {
        let node = self.read_node(tree, id)?;
        if node.is_root() != level.is_none() || level.is_some_and(|level| node.level != level) {
            return malformed("B-tree node levels are inconsistent");
        }
        // Each child is one level down, so the root's level bounds the
        // depth of the scan.
        if usize::from(node.level) >= MAX_DEPTH {
            return malformed("B-tree is too deep");
        }
        if node.is_leaf() {
            for (key, value) in &node.records {
                if first && (scan.target)(key)? == Ordering::Less {
                    continue;
                }
                if !(scan.visit)(key, value.as_deref())? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if node.records.is_empty() {
            return malformed("an empty B-tree index node");
        }
        // Start in the last child whose first key is below the target: an
        // equal key can also end the previous child.
        let mut start = 0;
        if first {
            for (index, (key, _)) in node.records.iter().enumerate() {
                if (scan.target)(key)? == Ordering::Less {
                    start = index;
                } else {
                    break;
                }
            }
        }
        // An index node is never at level zero (`Node::parse`).
        let Some(child_level) = node.level.checked_sub(1) else {
            return malformed("B-tree node levels are inconsistent");
        };
        for index in start..node.records.len() {
            let child = node.child(index)?;
            if !scan.seen.insert(child) {
                return malformed("a B-tree node is referenced twice");
            }
            let first = first && index == start;
            if !self.scan_node(tree, child, first, Some(child_level), scan)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The number of nodes the tree's root reports.
    pub(super) fn tree_node_count(&mut self, tree: TreeId) -> Result<u64> {
        let root = self.root(tree)?;
        match self.read_node(tree, root)?.info {
            Some(info) => Ok(info::node_count(&info)),
            None => malformed("a B-tree root without its info"),
        }
    }

    fn modify(&mut self, tree: TreeId, mut path: Vec<(u64, usize)>, change: Change) -> Result<()> {
        let kind = self.kind(tree);
        let block_size = self.block_size;
        // Copy the path for writing from the root down.
        for level in 0..path.len() {
            let old = path[level].0;
            let new = self.node_writable(tree, old)?;
            if new == old {
                continue;
            }
            path[level].0 = new;
            if level == 0 {
                self.set_root(tree, new)?;
            } else {
                let (parent, index) = path[level - 1];
                let mut node = self.read_node(tree, parent)?;
                node.records[index].1 = Some(new.to_le_bytes().to_vec());
                self.store_node(tree, parent, &node)?;
            }
        }

        let mut level = path.len() - 1;
        let (leaf, position) = path[level];
        let mut node = self.read_node(tree, leaf)?;
        let mut old_first = node.records.first().map(|r| r.0.clone());
        let (keys, sizes) = match change {
            Change::Insert(record) => {
                let sizes = (record.0.len(), record.1.as_ref().map_or(0, Vec::len));
                node.records.insert(position, record);
                (1, sizes)
            }
            Change::Replace(record) => {
                let sizes = (record.0.len(), record.1.as_ref().map_or(0, Vec::len));
                node.records[position] = record;
                (0, sizes)
            }
            Change::Remove => {
                node.records.remove(position);
                (-1, (0, 0))
            }
        };
        let mut nodes = 0i64;
        loop {
            let id = path[level].0;
            let root = level == 0;
            let parent_index = if root { 0 } else { path[level - 1].1 };
            let mut ops = Vec::new();
            let first_changed = node.records.first().map(|r| &r.0) != old_first.as_ref();
            if node.records.is_empty() && !root {
                self.delete_node(tree, id)?;
                nodes -= 1;
                ops.push(ParentOp::Remove(parent_index));
            } else if node.records.is_empty() {
                // All descendants are gone: the root is the whole tree.
                node.level = 0;
                node.flags |= BTNODE_LEAF;
                self.store_node(tree, id, &node)?;
            } else if node.fits(block_size, kind) {
                self.store_node(tree, id, &node)?;
                if first_changed && !root {
                    ops.push(ParentOp::SetKey(parent_index, node.records[0].0.clone()));
                }
            } else {
                let child_flags = node.flags & !BTNODE_ROOT;
                let records = core::mem::take(&mut node.records);
                let mut parts = split(records, child_flags, block_size, kind)?.into_iter();
                if root {
                    // Gain a level: the root's records move to new children.
                    let mut entries = Vec::new();
                    for part in parts {
                        let first_key = part[0].0.clone();
                        let child = Node {
                            type_flags: 0,
                            flags: child_flags,
                            level: node.level,
                            records: part,
                            info: None,
                        };
                        let child_id = self.create_node(tree, child)?;
                        nodes += 1;
                        entries.push((first_key, Some(child_id.to_le_bytes().to_vec())));
                    }
                    node.records = entries;
                    node.level += 1;
                    node.flags &= !BTNODE_LEAF;
                    if !node.fits(block_size, kind) {
                        return refused("a B-tree root that overflows after gaining a level");
                    }
                    self.store_node(tree, id, &node)?;
                } else {
                    node.records = parts.next().expect("a split keeps a first part");
                    self.store_node(tree, id, &node)?;
                    if node.records.first().map(|r| &r.0) != old_first.as_ref() {
                        ops.push(ParentOp::SetKey(parent_index, node.records[0].0.clone()));
                    }
                    for (offset, part) in parts.enumerate() {
                        let first_key = part[0].0.clone();
                        let sibling = Node {
                            type_flags: 0,
                            flags: node.flags,
                            level: node.level,
                            records: part,
                            info: None,
                        };
                        let sibling_id = self.create_node(tree, sibling)?;
                        nodes += 1;
                        let entry = (first_key, Some(sibling_id.to_le_bytes().to_vec()));
                        ops.push(ParentOp::Insert(parent_index + 1 + offset, entry));
                    }
                }
            }
            if root {
                break;
            }
            level -= 1;
            node = self.read_node(tree, path[level].0)?;
            old_first = node.records.first().map(|r| r.0.clone());
            for op in ops {
                match op {
                    ParentOp::SetKey(index, key) => node.records[index].0 = key,
                    ParentOp::Remove(index) => {
                        node.records.remove(index);
                    }
                    ParentOp::Insert(index, record) => node.records.insert(index, record),
                }
            }
        }

        // The tree's counts, in the info footer of the root.
        let root = path[0].0;
        let mut node = self.read_node(tree, root)?;
        let Some(mut footer) = node.info else {
            return malformed("a B-tree root without its info");
        };
        info::adjust(&mut footer, keys, nodes, sizes.0, sizes.1)?;
        node.info = Some(footer);
        self.store_node(tree, root, &node)
    }

    /// The newest mapping of `oid` in an object map.
    ///
    /// The reader looks a mapping up as of its checkpoint's transaction
    /// (its `Omap::lookup`, as Apple's driver and linux-apfs-rw do). Here
    /// the newest record must be one the reader takes as well, or one this
    /// transaction staged: of the checkpoint's transaction or older, or of
    /// the new transaction and mapping a block the transaction writes.
    /// Any other record is newer than the checkpoint whose map holds it,
    /// which copy-on-write never leaves; the map is malformed rather than
    /// read differently from the reader.
    pub(super) fn omap_lookup(&mut self, omap: TreeId, oid: u64) -> Result<Option<Mapping>> {
        let mut key = vec![0u8; 16];
        put64(&mut key, 0, oid);
        put64(&mut key, 8, u64::MAX);
        let Some((key, Some(value))) = self.tree_floor(omap, &key)? else {
            return Ok(None);
        };
        if le64(&key, 0)? != oid {
            return Ok(None);
        }
        let xid = le64(&key, 8)?;
        let paddr = le64(&value, 8)?;
        if xid > self.checkpoint_xid && (xid != self.xid || !self.is_new(paddr)) {
            return malformed("an object map record newer than its checkpoint");
        }
        let flags = le32(&value, 0)?;
        if flags & (OMAP_VAL_DELETED | OMAP_VAL_SAVED) != 0 {
            return refused("object map records flagged deleted or saved");
        }
        if le32(&value, 4)? as usize != self.block_size {
            return refused("virtual objects larger than a block");
        }
        Ok(Some(Mapping { xid, flags, paddr }))
    }

    fn omap_value(&self, flags: u32, paddr: u64) -> Vec<u8> {
        let mut value = vec![0u8; 16];
        value[0..4].copy_from_slice(&flags.to_le_bytes());
        value[4..8].copy_from_slice(&(self.block_size as u32).to_le_bytes());
        put64(&mut value, 8, paddr);
        value
    }

    /// Map `oid` at `paddr` under this transaction in place of its record
    /// of transaction `old_xid` (the volume has no snapshots to preserve).
    pub(super) fn omap_move(
        &mut self,
        omap: TreeId,
        oid: u64,
        old_xid: u64,
        flags: u32,
        paddr: u64,
    ) -> Result<()> {
        let mut old_key = vec![0u8; 16];
        put64(&mut old_key, 0, oid);
        put64(&mut old_key, 8, old_xid);
        let mut new_key = old_key.clone();
        put64(&mut new_key, 8, self.xid);
        let value = self.omap_value(flags, paddr);
        self.tree_replace(omap, &old_key, (new_key, Some(value)))
    }

    /// Map a new object `oid` at `paddr` (`apfs_create_omap_rec`).
    fn omap_insert(&mut self, omap: TreeId, oid: u64, paddr: u64) -> Result<()> {
        let mut key = vec![0u8; 16];
        put64(&mut key, 0, oid);
        put64(&mut key, 8, self.xid);
        let value = self.omap_value(0, paddr);
        self.tree_insert(omap, key, Some(value))
    }

    /// Drop the mapping of a deleted object (`apfs_delete_omap_rec`).
    fn omap_remove(&mut self, omap: TreeId, oid: u64) -> Result<()> {
        let Some(mapping) = self.omap_lookup(omap, oid)? else {
            return malformed("removal of an unmapped object");
        };
        let mut key = vec![0u8; 16];
        put64(&mut key, 0, oid);
        put64(&mut key, 8, mapping.xid);
        self.tree_remove(omap, &key)
    }
}

/// Split records into parts that each fit a node: in two halves by count,
/// the second half the smaller, again until each part fits
/// (`apfs_node_split`).
fn split(
    mut records: Vec<Record>,
    flags: u16,
    block_size: usize,
    kind: Kind,
) -> Result<Vec<Vec<Record>>> {
    if Node::records_fit(&records, flags, block_size, kind) {
        return Ok(vec![records]);
    }
    if records.len() < 2 {
        return refused("a B-tree record too large for a node of its own");
    }
    let right = records.split_off(records.len() - records.len() / 2);
    let mut parts = split(records, flags, block_size, kind)?;
    parts.extend(split(right, flags, block_size, kind)?);
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::super::{
        WriteError,
        node::{BTNODE_LEAF, BTNODE_ROOT},
        tests::{Memory, fixture_txn},
        txn::nx,
    };
    use super::*;
    use crate::apfs::{ApfsError, tests::fixture};

    /// A counter naming the file-system root (virtual, in the volume's
    /// object map) or a free-queue root (ephemeral), or a reserved
    /// identifier, is refused before a node takes it.
    #[test]
    fn a_new_node_never_takes_an_identifier_in_use_or_reserved() {
        for (tree, reserved) in [
            (TreeId::Fs, None),
            (TreeId::FreeQueue(1), None),
            (TreeId::Fs, Some(1)),
            (TreeId::FreeQueue(1), Some(1023)),
        ] {
            let mut device = Memory(fixture());
            let mut txn = fixture_txn(&mut device);
            let (next, why) = match reserved {
                Some(oid) => (oid, "reserved"),
                None => (txn.root(tree).unwrap(), "in use"),
            };
            put64(&mut txn.nx, nx::NEXT_OID, next);
            let leaf = Node {
                type_flags: 0,
                flags: BTNODE_LEAF,
                level: 0,
                records: vec![],
                info: None,
            };
            let result = txn.create_node(tree, leaf);
            assert!(
                matches!(&result, Err(WriteError::Apfs(ApfsError::Malformed(what))) if what.contains(why)),
                "{tree:?} {next:#x}: {result:?}"
            );
        }
    }

    /// The records a whole scan of the file-system tree visits.
    fn scan_all(txn: &mut Txn<&mut Memory>) -> Result<usize> {
        let all = |_: &[u8]| -> Result<Ordering> { Ok(Ordering::Greater) };
        let mut visited = 0;
        txn.tree_scan(TreeId::Fs, &all, &mut |_, _| {
            visited += 1;
            Ok(true)
        })?;
        Ok(visited)
    }

    #[test]
    fn scans_refuse_an_index_that_names_a_node_twice_or_skips_a_level() {
        // The root made an index node at `level` whose records name these
        // children: a leaf twice, a leaf two levels down, itself twice.
        for (level, children) in [(1, "leaf leaf"), (2, "leaf"), (1, "root root")] {
            let mut device = Memory(fixture());
            let mut txn = fixture_txn(&mut device);
            let tree = TreeId::Fs;
            let (key, value) = txn.tree_first(tree).unwrap().unwrap();
            let leaf = Node {
                type_flags: 0,
                flags: BTNODE_LEAF,
                level: 0,
                records: vec![(key.clone(), value)],
                info: None,
            };
            let leaf = txn.create_node(tree, leaf).unwrap();
            let root = txn.root(tree).unwrap();
            txn.node_writable(tree, root).unwrap();
            let mut node = txn.read_node(tree, root).unwrap();
            node.flags = BTNODE_ROOT;
            node.level = level;
            node.records = children
                .split(' ')
                .map(|child| {
                    let id = if child == "leaf" { leaf } else { root };
                    (key.clone(), Some(id.to_le_bytes().to_vec()))
                })
                .collect();
            txn.store_node(tree, root, &node).unwrap();
            let result = scan_all(&mut txn);
            assert!(
                matches!(result, Err(WriteError::Apfs(ApfsError::Malformed(_)))),
                "{level} {children}: {result:?}"
            );
        }
    }
}

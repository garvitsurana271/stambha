//! Fault-around of the shadow page tables (`stela-boot`'s `engine::host`
//! faults): the other guest leaves in the window of a fault just filled,
//! mapped by the same fault, each from its own guest descriptor.
//!
//! Arm lets a TLB walk and cache any valid translation before an access
//! needs it, and a fault-around entry is recorded in the half's extents
//! like a demand fill's, so the same TLBIs, context switches and resets
//! remove it. Every walk outcome a read fill would not map is left to the
//! leaf's own fault: translation, Access flag (no hardware AF update) and
//! permission faults, watchpoints, Tag Checks, Tagged leaves under checks
//! and devices, whose translation is not cached either.
//!
//! About three and a half leaves follow each fault, so what one costs
//! counts more than the fault's own walk. Most were mapped by the guest in
//! one run with the fault's and differ from it in the output address alone:
//! those take the fault's translation with their own address
//! ([`mmu::translate_beside`]), and the others a walk from the table the
//! fault's walk ended in ([`mmu::translate_from`]).

use crate::ram::{self, RamRange};
use crate::shadow_leaf;
use stela_engine::machine::Regime;
use stela_engine::machine::mmu::{
    self, Access, Outcome, TableMemory, Translation, WalkLeaf, WalkTable, attributes,
    shadow::{self, Extents},
    translated::Tlb,
};

/// The page a shadow entry maps.
const PAGE: u64 = 4096;
/// An entry's address bits, and what one table of them maps.
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
const TABLE_BITS: u32 = 21;

/// What the walk of a fault leaves the leaves around it: the table its last
/// descriptor lies in and the leaf it translated.
#[derive(Debug, Clone, Copy, Default)]
pub struct Walked {
    pub table: Option<WalkTable>,
    pub leaf: Option<WalkLeaf>,
}

/// The rights of the shadow leaf of `translation` in a view `guarded` tells
/// of: EL1's root under SMAP, which EL1 with PAN shares. SMAP guards a leaf
/// there if a read with PAN set would be denied by either stage, or by
/// stage 1's PAN rules.
pub fn rights(translation: &Translation, guarded: bool) -> u64 {
    let user = guarded && (!translation.readable || translation.pan_sensitive);
    shadow_leaf::rights(translation.writable, user)
}

/// The state the leaves around one fault are mapped under, which none of
/// them changes.
pub struct Around<'a> {
    pub regime: &'a Regime,
    pub ram: &'a [RamRange],
    /// The device translations the engine holds: such a page is a device's
    /// until they are dropped.
    pub devices: &'a Tlb,
    /// The current view's root is EL1's under SMAP ([`rights`]).
    pub guarded: bool,
    /// The fault is in the lower half.
    pub lower: bool,
    /// The aligned bytes one fault maps of a leaf.
    pub window: u64,
    pub walked: Walked,
}

impl Around<'_> {
    /// Map the leaf at `address` through `entries`, the live table that
    /// maps the 2 MiB around the fault, exactly as a read fault at
    /// `address` would fill it. Lower-half global leaves are left to their
    /// fault (the shared span widens there), and pages already present are
    /// kept, so every entry written was absent and needs no flush.
    ///
    /// Returns the pages it mapped, or `None` when it maps nothing of the
    /// leaf whether present or not.
    ///
    /// # Safety
    /// `entries` is a live table of 512 shadow entries that only the caller
    /// manages, and it maps the 2 MiB around `address`.
    pub unsafe fn map(
        &self,
        memory: &mut impl TableMemory,
        entries: *mut u64,
        extents: &mut Extents,
        address: u64,
    ) -> Option<u64> {
        let regime = self.regime;
        if self
            .devices
            .device_physical(address, regime.requester, false)
            .is_some()
        {
            return None;
        }
        let translation = self.translate(memory, address)?;
        let checked = regime.tag_checks[usize::from(!self.lower)];
        if (self.lower && translation.global)
            || (checked && translation.attributes == attributes::TAGGED)
        {
            return None;
        }
        let (first, last) = shadow::window(address, translation.size, self.window);
        // `entries` maps the 2 MiB around `address` alone.
        if (first ^ address) >> TABLE_BITS != 0 || (last ^ address) >> TABLE_BITS != 0 {
            return None;
        }
        // Few leaves have a watched page: ask of the whole window once.
        let watch = &regime.watch;
        let watched = watch.overlaps(first, last);
        let own = address & !(PAGE - 1);
        if watched && watch.blocks(own) {
            return None;
        }
        // A leaf outside RAM is a device's. Contiguous backing is common:
        // one lookup serves the leaf's pages up to the end of the run.
        let physical = translation.physical & !(PAGE - 1);
        let (host, available) = ram::run(self.ram, physical)?;
        let rights = rights(&translation, self.guarded);
        let mut mapped = 0;
        for page in (first..=last).step_by(PAGE as usize) {
            // SAFETY: the index is below 512, in the caller's table.
            let entry = unsafe { entries.add((page >> 12 & 511) as usize) };
            // SAFETY: as above.
            let absent = unsafe { entry.read_volatile() } & shadow_leaf::PRESENT == 0;
            if !absent || watched && watch.blocks(page) {
                continue;
            }
            let offset = page.wrapping_sub(own);
            let host = if offset < available {
                host.checked_add(offset)
            } else {
                ram::run(self.ram, physical.wrapping_add(offset)).map(|(host, _)| host)
            };
            if let Some(host) = host {
                // SAFETY: as above.
                unsafe { entry.write_volatile((host & ADDRESS) | rights) };
                mapped += 1;
            }
        }
        if mapped != 0 {
            extents.record(address, translation.size, translation.global);
        }
        Some(mapped)
    }

    /// Whether the walk of `address` starts at the fault's last table.
    pub fn from_table(&self, address: u64) -> bool {
        self.walked.table.is_some_and(|table| table.holds(address))
    }

    /// The translation of a read at `address`, from its own descriptor.
    fn translate(&self, memory: &mut impl TableMemory, address: u64) -> Option<Translation> {
        let controls = &self.regime.controls;
        if let Some(leaf) = &self.walked.leaf
            && let Some(translation) =
                mmu::translate_beside(controls, leaf, address, Access::Read, memory)
        {
            return Some(translation);
        }
        let requester = self.regime.requester;
        let outcome = match &self.walked.table {
            Some(table) => {
                mmu::translate_from(controls, table, address, Access::Read, requester, memory)
            }
            None => mmu::translate(controls, address, Access::Read, requester, memory),
        };
        match outcome {
            Outcome::Mapped(translation) => Some(translation),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;

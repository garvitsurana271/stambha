//! Update sites: a few returns inside macOS's own software-update code where
//! the engine corrects an answer that is wrong for a Stambha guest, each
//! behind an option of its own ([`UpdateSites`]), all off by default.
//!
//! macOS updates itself: its update brain (`UpdateBrainLibrary`) prepares and
//! applies an update, and patchd finishes it in the update's ramdisk. Both ask
//! questions whose answer on this machine makes the update fail or stop
//! halfway: is the boot policy full security, does the Data volume support
//! eAPFS, where is the factory data, is this LocalPolicy Apple's. Each site
//! module says which question, what goes wrong and what the engine answers.
//!
//! **No code is ever changed.** Code pages, their hashes and the sealed
//! system stay as Apple's; the engine changes a register, or one word of a
//! caller's data, at the instruction that returns the answer.
//!
//! **How a site is reached.** A site is a return or a call through a signed
//! pointer, which compiled code completes on its own. So that the engine sees
//! it, no block runs into a site ([`Machine::before_update_site`], as none runs
//! into a device site), and the site's word is a block of one instruction that
//! exits to the engine ([`Machine::install_update_site`]).
//! [`Machine::update_site`] then acts and lets the instruction complete as any
//! other. A block that ends before a site is not the block its page's bytes
//! name, so the store neither gives nor takes it.
//!
//! **How a site is known.** By digests of the code that ends in it
//! ([`code::Ending`]); no Apple code is kept here. Code no digest names is
//! left alone, whatever the options: an update of a build whose code changed
//! behaves as with the options off. Sites are acted at in programs (EL0) only.
//!
//! With every option off nothing is looked up and no block differs.
use super::*;

mod code;
mod eapfs;
mod factory_data;
mod local_policy;
mod log;
mod reduced_security;

use code::BLRAAZ_X8;
use code::{ENDING_BYTES, Ending, RETAB};
use log::{Kind, Log};

/// Which update sites the engine acts at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpdateSites {
    /// `--guest-eapfs`: [`eapfs`].
    pub eapfs: bool,
    /// `--guest-reduced-security`: [`reduced_security`].
    pub reduced_security: bool,
    /// `--guest-hide-fdr-failure`: [`factory_data`].
    pub hide_fdr_failure: bool,
    /// `--guest-local-policy-trust`: [`local_policy`].
    pub local_policy_trust: bool,
}

impl UpdateSites {
    fn any(self) -> bool {
        self != Self::default()
    }
}

/// The code each option's sites are recognized by.
#[derive(Clone, Copy)]
struct Tables {
    eapfs: &'static [eapfs::Site],
    reduced_security: &'static [reduced_security::Site],
    factory_data: &'static [factory_data::Function],
    local_policy: local_policy::Known,
}

impl Default for Tables {
    fn default() -> Self {
        Self {
            eapfs: eapfs::SITES,
            reduced_security: reduced_security::SITES,
            factory_data: factory_data::FUNCTIONS,
            local_policy: local_policy::KNOWN,
        }
    }
}

/// The site a `retab` is.
enum RetabSite {
    Eapfs(usize),
    ReducedSecurity(usize),
    FactoryData(factory_data::Site),
}

/// A PE's update sites.
#[derive(Default)]
pub(super) struct State {
    pub(super) on: UpdateSites,
    /// [`Machine::install_update_site`] is installing: the block keeps its
    /// exit, which install would complete natively.
    pub(super) installing: bool,
    log: Log,
    page_ins: factory_data::PageIns,
    others: factory_data::Others,
    /// The code the sites are recognized by; a test has its own.
    tables: Tables,
}

/// XNU's page: what lies in one is one piece of RAM, and changes as one.
const GUEST_PAGE: u64 = 16 * 1024;

/// [`RamTables`] with every access flag set. XNU clears the flag of a page it
/// may reclaim, and the page stays as it was until it does: what is read there
/// for the engine's own use needs no fault first.
struct AgedTables<'a, H: Host>(RamTables<'a, H>);

impl<H: Host> mmu::TableMemory for AgedTables<'_, H> {
    fn read_descriptor(&mut self, physical: u64) -> Option<u64> {
        // Bit 10 of a page's or a block's descriptor; ignored in a table's.
        Some(self.0.read_descriptor(physical)? | 1 << 10)
    }

    fn update_descriptor(&mut self, _: u64, _: u64, _: u64) -> Option<bool> {
        None
    }
}

/// The guest bytes ending with a site's word, as far back as the guest's page
/// and the longest [`Ending`] go.
struct Before {
    bytes: [u8; ENDING_BYTES],
    from: usize,
}

impl Before {
    /// Those ending with the word at `physical`.
    fn read<H: Host>(host: &mut H, physical: u64) -> Option<Self> {
        let end = physical.checked_add(INSTRUCTION)?;
        let page = physical & !(GUEST_PAGE - 1);
        let start = page.max(end.saturating_sub(ENDING_BYTES as u64));
        let from = ENDING_BYTES - (end - start) as usize;
        let mut bytes = [0; ENDING_BYTES];
        host.read_ram(start, &mut bytes[from..])
            .then_some(Self { bytes, from })
    }

    fn is(&self, ending: &Ending) -> bool {
        ending.ends(&self.bytes[self.from..])
    }
}

impl<H: Host, D: Devices> Machine<H, D> {
    /// The update sites to act at, before the guest runs.
    pub fn set_update_sites(&mut self, on: UpdateSites) {
        self.update_sites.on = on;
    }

    /// What the update sites did since the last call, a line each, for the
    /// boot log. Each kind of event is reported once. After an update, an
    /// option without a line never met its code, or found nothing to correct.
    pub fn take_update_site_lines(&mut self) -> Vec<String> {
        self.update_sites.log.take()
    }

    /// Whether `word` at `physical` is a site of an option that is on.
    pub(super) fn is_update_site(&mut self, physical: u64, word: u32) -> bool {
        let on = self.update_sites.on;
        if !on.any() || !code::ends_in(word) {
            return false;
        }
        let Some(before) = Before::read(&mut self.host, physical) else {
            return false;
        };
        match word {
            RETAB => self.retab_site(&before).is_some(),
            BLRAAZ_X8 => {
                on.local_policy_trust
                    && local_policy::site(self.update_sites.tables.local_policy, &before).is_some()
            }
            _ => false,
        }
    }

    /// The site the `retab` after `before` is, among those of the options
    /// that are on.
    fn retab_site(&self, before: &Before) -> Option<RetabSite> {
        let State { on, tables, .. } = &self.update_sites;
        let eapfs = || eapfs::site(tables.eapfs, before).map(RetabSite::Eapfs);
        let reduced = || {
            reduced_security::site(tables.reduced_security, before).map(RetabSite::ReducedSecurity)
        };
        let factory_data =
            || factory_data::site(tables.factory_data, before).map(RetabSite::FactoryData);
        None.or_else(|| on.eapfs.then(eapfs).flatten())
            .or_else(|| on.reduced_security.then(reduced).flatten())
            .or_else(|| on.hide_fdr_failure.then(factory_data).flatten())
    }

    /// The offset of the first site in `source`, the bytes at `physical`: a
    /// block there ends before it, and one at offset 0 is the site's own.
    pub(super) fn before_update_site(&mut self, physical: u64, source: &[u8]) -> Option<usize> {
        if !self.update_sites.on.any() {
            return None;
        }
        source
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .map(|(index, word)| (index * 4, u32::from_le_bytes(*word)))
            .find(|&(at, word)| self.is_update_site(physical + at as u64, word))
            .map(|(at, _)| at)
    }

    /// Install the block of the site at `pc` and `physical`: native code that
    /// exits to the engine with the site's word as its one instruction, as the
    /// compiler ends a block at a PAC instruction it does not complete.
    pub(super) fn install_update_site(
        &mut self,
        pc: u64,
        physical: u64,
        variant: Variant,
        source: &[u8],
    ) -> Result<Fetched, Stop> {
        let block = stela_compiler::block::CompiledBlock {
            native: stela_compiler::NativeBlock {
                x86_64_code: chain::direct_exit(GuestAddress(pc), ExitKind::PointerAuthentication)
                    .to_vec(),
                source_map: alloc::vec![(GuestAddress(pc), 0)],
                // Never stored: the page's bytes do not name it.
                relocations: None,
            },
            source_bytes: INSTRUCTION as usize,
            direct_exits: Vec::new(),
            fault_recovery: Vec::new(),
            self_loop: false,
            region: false,
            cold: (0, 0),
            position_independent: false,
        };
        let preparation = self.preparation(variant);
        let emission = Arc::new(super::stored::Emission::new(
            source[..INSTRUCTION as usize].to_vec(),
            block,
            preparation,
        ));
        self.update_sites.installing = true;
        let installed = self.install(
            pc,
            physical,
            variant,
            source,
            recovery::Template::compiled(emission),
        );
        self.update_sites.installing = false;
        installed
    }

    /// At a PAC exit of `word`, the instruction at the PC, which ran from
    /// `physical`: act if it is a site. `None` lets it complete as usual; a
    /// step is what it did instead.
    pub(super) fn update_site(&mut self, word: u32, physical: u64) -> Option<Step> {
        let on = self.update_sites.on;
        if !on.any() || !code::ends_in(word) || self.cpu.pstate.el != 0 {
            return None;
        }
        let before = Before::read(&mut self.host, physical)?;
        match word {
            RETAB => match self.retab_site(&before)? {
                RetabSite::Eapfs(index) => {
                    self.eapfs_site(index);
                    None
                }
                RetabSite::ReducedSecurity(index) => {
                    self.reduced_security_site(index);
                    None
                }
                RetabSite::FactoryData(site) => self.factory_data_site(site, physical),
            },
            BLRAAZ_X8 if on.local_policy_trust => {
                let index = local_policy::site(self.update_sites.tables.local_policy, &before)?;
                self.local_policy_site(index)
            }
            _ => None,
        }
    }

    /// Note an event for [`Self::take_update_site_lines`].
    fn note_update_site(&mut self, kind: Kind, value: u64) {
        self.update_sites.log.note(kind, value);
    }

    /// Where the current regime maps `address` for `access`, whatever the
    /// access flags say ([`AgedTables`]).
    fn aged(&mut self, address: u64, access: Access) -> Option<u64> {
        let controls = self.cpu.controls(self.cpu.regime());
        let requester = self.cpu.requester();
        let mut tables = AgedTables(RamTables(&mut self.host));
        match mmu::translate(&controls, address, access, requester, &mut tables) {
            Translated::Mapped(translation) => Some(translation.physical),
            _ => None,
        }
    }

    /// The guest's word at `address`, read as data in the current regime.
    fn guest_word(&mut self, address: u64) -> Option<u32> {
        if !address.is_multiple_of(INSTRUCTION) {
            return None;
        }
        let physical = self.aged(address, Access::Read)?;
        let mut word = [0; 4];
        self.host
            .read_ram(physical, &mut word)
            .then(|| u32::from_le_bytes(word))
    }

    /// [`code::calls_function_of`] in the current regime.
    fn guest_calls_function_of(&mut self, returns: u64, retab: u64) -> Option<bool> {
        code::calls_function_of(&mut |address| self.guest_word(address), returns, retab)
    }
}

#[cfg(test)]
mod scan;
#[cfg(test)]
mod tests;

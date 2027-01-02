//! Stela-owned durable nonce/firmware-commitment substrate, not Apple's xART
//! on-disk format. `AppleSEPXART::nonce_generate/read/invalidate` (kernel
//! file 0x2d7171c/0x2d717ac/0x2d718cc) requires distinct persistent state from
//! the ROM nonce; `_nonce_action` 0x2d71698 requires a 20-byte destination.
//! Sandcat also exposes slots (0x2d7183c). The slot allocation and full xART
//! wire ABI remain gated: this module is not an advertised endpoint.
//!
//! Records are authenticated with a purpose-separated `keys::Roots::uid`
//! key. The store must protect its committed generation against rollback;
//! an HMAC alone cannot detect replacement by an older valid snapshot.
pub mod persist;

use super::{Entropy, keys::Roots};
use crate::Result;
use alloc::{collections::BTreeMap, vec::Vec};
use hmac::{Hmac, Mac};
use stela_contracts::refuse;
use stela_crypto::Sha256;
use zeroize::Zeroizing;

/// The record is version 2 at all times, so every Stela that reads version 2
/// opens the store whatever this one wrote. The durable policy epochs and
/// live policy nonce proposals of an update in progress go beside it, in the
/// head's [`Head::extension`] ([`PROPOSALS`]), only while a proposal is
/// pending. A Stela that reads only the record ignores them and, at its next
/// commit, drops them: the update then finds no proposal, as before
/// proposals were durable. With no extension the epochs restart at 0, which
/// is safe: they only guard a pending proposal, and none survives a commit,
/// reset or erase of its nonce.
const MAGIC: &[u8; 8] = b"STSEPN02";
/// The extension's magic: each policy nonce's epoch, then each one's optional
/// live proposal (a presence byte and, when present, its epoch and nonce),
/// then an HMAC over the record and these bytes, which binds them to that
/// exact record.
const PROPOSALS: &[u8; 8] = b"STSEPP01";
const PURPOSE: &[u8] = b"sepos/nonce-store/v1";
const SYSTEM_KEY_PURPOSE: &[u8] = b"keystore/system-key-root/v1";
const POLICY_KEY_PURPOSE: &[u8] = b"bootpolicy/local-policy-signing/v1";
const MAC_BYTES: usize = 32;
const HEADER_BYTES: usize = 18;
pub const NONCE_BYTES: usize = 20;
const RECORD_BYTES: usize = 1 + NONCE_BYTES;
const MAX_SLOTS: usize = 256;
pub const HASH_BYTES: usize = 48;
/// A BootPolicy nonce (recoveryOS and macOS LocalPolicy): the SEP keeps the
/// raw nonce; its SHA-384 digest is the policy's `ronh`/`lpnh`.
pub const POLICY_NONCE_BYTES: usize = 32;
/// Two optional policy nonces follow the firmware commitment, each a presence
/// byte and, when present, [`POLICY_NONCE_BYTES`].
const POLICY_TAIL_BYTES: usize = 2 * (1 + POLICY_NONCE_BYTES);
/// The extension's epochs and proposals ([`PROPOSALS`]).
const EPOCH_BYTES: usize = 8;
const PROPOSAL_TAIL_BYTES: usize = 2 * EPOCH_BYTES + 2 * (1 + EPOCH_BYTES + POLICY_NONCE_BYTES);
/// The AP boot slots a Sandcat SEP keeps a committed manifest hash for: the
/// AP's two (`AppleMobileApNonce::_getBootedSlotAndState` walks slots 0 and
/// 1).
pub const AP_SLOTS: u8 = 2;
/// Committed AP slot hashes follow the policy nonces only when there are
/// any: a count byte, then each slot and its hash in slot order. A record
/// without them keeps the earlier layout.
const AP_TAIL_BYTES: usize = 1 + AP_SLOTS as usize * (1 + HASH_BYTES);
const MAX_BYTES: usize = HEADER_BYTES
    + MAX_SLOTS * RECORD_BYTES
    + 1
    + HASH_BYTES
    + POLICY_TAIL_BYTES
    + AP_TAIL_BYTES
    + MAC_BYTES;
/// The largest extension: its magic, the epochs and proposals, and its MAC.
pub const MAX_EXTENSION_BYTES: usize = PROPOSALS.len() + PROPOSAL_TAIL_BYTES + MAC_BYTES;

/// A protected committed head. Generation is separate from the record so
/// loading a valid but stale HMAC record can be detected.
pub struct Head {
    pub generation: u64,
    pub record: Vec<u8>,
    /// What the backend keeps beside the record in the same atomic write,
    /// which a Stela that reads only the record ignores: the pending
    /// proposals ([`PROPOSALS`]). Empty when there is none.
    pub extension: Vec<u8>,
}

/// A Stela-owned store outside guest RAM. Implementations must durably and
/// atomically replace the record AND protected generation, compare the expected
/// generation, and never silently recreate a lost store. `None` means
/// unprovisioned. A commit error may have an uncertain outcome: the caller
/// poisons its live state and requires reopening, never acknowledges success.
pub trait Backend {
    fn load(&mut self) -> Result<Option<Head>>;
    fn commit(&mut self, expected: u64, next: Head) -> Result<()>;
}

impl Backend for alloc::boxed::Box<dyn Backend> {
    fn load(&mut self) -> Result<Option<Head>> {
        (**self).load()
    }
    fn commit(&mut self, expected: u64, next: Head) -> Result<()> {
        (**self).commit(expected, next)
    }
}

/// A store that lives as long as the machine: for a boot without a host
/// partition for SEP state. It keeps the full contract within one power
/// cycle and loses everything at power-off, which the boot reports.
#[derive(Default)]
pub struct Volatile {
    head: Option<Head>,
}

impl Backend for Volatile {
    fn load(&mut self) -> Result<Option<Head>> {
        Ok(self.head.as_ref().map(|head| Head {
            generation: head.generation,
            record: head.record.clone(),
            extension: head.extension.clone(),
        }))
    }
    fn commit(&mut self, expected: u64, next: Head) -> Result<()> {
        if self.head.as_ref().map_or(0, |head| head.generation) != expected {
            return Err(refuse!("SEP nonce store generation conflict"));
        }
        self.head = Some(next);
        Ok(())
    }
}

/// Which BootPolicy nonce a policy mutation touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyNonce {
    /// The host-signed recoveryOS LocalPolicy's nonce (`ronh`).
    Recovery,
    /// The Stela-signed macOS default LocalPolicy's nonce (`lpnh`).
    MacOs,
}

/// A live policy nonce proposal: the epoch of its nonce it was made in
/// ([`Nonces::policy_epoch`]) and the proposed nonce.
pub type Proposal = (u64, [u8; POLICY_NONCE_BYTES]);

#[derive(Clone)]
struct State {
    generation: u64,
    slots: BTreeMap<u8, [u8; NONCE_BYTES]>,
    firmware: Option<[u8; HASH_BYTES]>,
    recovery_policy: Option<[u8; POLICY_NONCE_BYTES]>,
    macos_policy: Option<[u8; POLICY_NONCE_BYTES]>,
    /// Counts, per policy nonce ([`PolicyNonce`] order), the commits and
    /// resets of it and the erases, durably as the proposals they guard are
    /// ([`Nonces::policy_epoch`]).
    policy_epochs: [u64; 2],
    /// Per policy nonce, the live proposal of an update in progress: durable,
    /// so a software update's proposal survives a power cycle inside its
    /// interruptible window as the update itself does.
    proposals: [Option<Proposal>; 2],
    ap_slots: BTreeMap<u8, [u8; HASH_BYTES]>,
}

impl State {
    fn empty() -> Self {
        Self {
            generation: 0,
            slots: BTreeMap::new(),
            firmware: None,
            recovery_policy: None,
            macos_policy: None,
            policy_epochs: [0; 2],
            proposals: [None; 2],
            ap_slots: BTreeMap::new(),
        }
    }
}

pub struct Nonces<B: Backend> {
    backend: B,
    key: Zeroizing<[u8; MAC_BYTES]>,
    system_key_root: Zeroizing<[u8; MAC_BYTES]>,
    policy_key_seed: Zeroizing<[u8; MAC_BYTES]>,
    state: Option<State>,
}

impl<B: Backend> Nonces<B> {
    /// Explicit first provisioning only. Reopening an existing machine uses
    /// `open`, which refuses loss/corruption rather than resetting its nonces.
    pub fn provision(roots: &Roots, mut backend: B) -> Result<Self> {
        if backend.load()?.is_some() {
            return Err(refuse!("SEP nonce store is already provisioned"));
        }
        let key = roots.uid(PURPOSE)?;
        let system_key_root = roots.uid(SYSTEM_KEY_PURPOSE)?;
        let policy_key_seed = roots.uid(POLICY_KEY_PURPOSE)?;
        let state = State {
            generation: 1,
            ..State::empty()
        };
        let (record, extension) = encode(&state, &key);
        backend.commit(
            0,
            Head {
                generation: 1,
                record,
                extension,
            },
        )?;
        Ok(Self {
            backend,
            key,
            system_key_root,
            policy_key_seed,
            state: Some(state),
        })
    }

    pub fn open(roots: &Roots, mut backend: B) -> Result<Self> {
        let key = roots.uid(PURPOSE)?;
        let system_key_root = roots.uid(SYSTEM_KEY_PURPOSE)?;
        let policy_key_seed = roots.uid(POLICY_KEY_PURPOSE)?;
        let head = backend.load()?.ok_or(refuse!(
            "SEP nonce store is missing; explicit provisioning required"
        ))?;
        let state = decode(head, &key)?;
        Ok(Self {
            backend,
            key,
            system_key_root,
            policy_key_seed,
            state: Some(state),
        })
    }

    /// Whether the store in `backend` is `roots`' own: its record's MAC
    /// verifies under their key. A missing store refuses as [`Self::open`]
    /// does; nothing is changed.
    pub fn authentic(roots: &Roots, mut backend: B) -> Result<bool> {
        let key = roots.uid(PURPOSE)?;
        let head = backend.load()?.ok_or(refuse!(
            "SEP nonce store is missing; explicit provisioning required"
        ))?;
        let bytes = head.record.as_slice();
        let Some(end) = bytes.len().checked_sub(MAC_BYTES) else {
            return Err(refuse!("SEP nonce store record length is invalid"));
        };
        let mut mac = Hmac::<Sha256>::new_from_slice(&*key).expect("HMAC accepts 256-bit keys");
        mac.update(&bytes[..end]);
        Ok(mac.verify_slice(&bytes[end..]).is_ok())
    }

    fn state(&self) -> Result<&State> {
        self.state.as_ref().ok_or(refuse!(
            "SEP nonce store commit outcome is uncertain; reopen required"
        ))
    }

    /// Immutable machine identity is separate from erasable nonce state. This
    /// seed is reconstructed from the same persisted roots on every open; it
    /// is never serialized into the nonce banks or exposed to the guest.
    pub(super) fn system_key_root(&self) -> Result<Zeroizing<[u8; MAC_BYTES]>> {
        self.state()?;
        Ok(self.system_key_root.clone())
    }

    /// The seed of the machine's LocalPolicy signing key, kept as the system
    /// key root is: from the roots, never in the banks or the guest's reach.
    pub(super) fn policy_key_seed(&self) -> Result<Zeroizing<[u8; MAC_BYTES]>> {
        self.state()?;
        Ok(self.policy_key_seed.clone())
    }

    /// The currently authenticated durable revision. Poisoned state cannot
    /// authorize a new transaction.
    #[cfg(test)]
    pub(super) fn generation(&self) -> Result<u64> {
        Ok(self.state()?.generation)
    }

    /// What a pending update of the `which` policy nonce binds to: it changes
    /// with every commit of that nonce and every erase, and with nothing else:
    /// a reset withdraws the proposal itself. The other nonce's commits leave
    /// it (a software update ends its recoveryOS nonce update while its local
    /// one is still open).
    /// xART's writes (the SEP nonce a software update's personalization
    /// generates, firmware and AP slot commitments) leave it, so they do not
    /// stale a proposal that update made. It is durable, as the proposals
    /// are. Poisoned state refuses.
    pub(super) fn policy_epoch(&self, which: PolicyNonce) -> Result<u64> {
        Ok(self.state()?.policy_epochs[which as usize])
    }

    /// The live proposal of the `which` policy nonce, with the epoch it was
    /// made in, if an update of that nonce is in progress.
    pub(super) fn proposal(&self, which: PolicyNonce) -> Result<Option<Proposal>> {
        Ok(self.state()?.proposals[which as usize])
    }

    /// Durably record `nonce` as the `which` policy nonce's live proposal in
    /// its current epoch, or withdraw the proposal (`None`). The committed
    /// nonce and the epoch are unchanged.
    pub(super) fn propose(
        &mut self,
        which: PolicyNonce,
        nonce: Option<[u8; POLICY_NONCE_BYTES]>,
    ) -> Result<()> {
        let mut next = self.state()?.clone();
        let epoch = next.policy_epochs[which as usize];
        next.proposals[which as usize] = nonce.map(|nonce| (epoch, nonce));
        self.update(next)
    }

    /// Durably record a proposal `made` in an earlier epoch of its nonce
    /// (at most the current one, or the store no longer opens). This Stela
    /// never writes one: every commit, reset or erase of a nonce withdraws
    /// its proposal in the same write. It stands in for a store written
    /// under another rule.
    #[cfg(test)]
    pub(super) fn propose_made(
        &mut self,
        which: PolicyNonce,
        made: u64,
        nonce: [u8; POLICY_NONCE_BYTES],
    ) -> Result<()> {
        let mut next = self.state()?.clone();
        assert!(made <= next.policy_epochs[which as usize]);
        next.proposals[which as usize] = Some((made, nonce));
        self.update(next)
    }

    fn update(&mut self, mut next: State) -> Result<()> {
        let expected = self.state()?.generation;
        next.generation = expected
            .checked_add(1)
            .ok_or(refuse!("SEP nonce store generation exhausted"))?;
        let (record, extension) = encode(&next, &self.key);
        // Poison before entering a backend whose error may mean that the
        // write reached durable storage but its acknowledgement was lost.
        self.state = None;
        self.backend.commit(
            expected,
            Head {
                generation: next.generation,
                record,
                extension,
            },
        )?;
        self.state = Some(next);
        Ok(())
    }

    pub fn read(&self, slot: u8) -> Result<[u8; NONCE_BYTES]> {
        self.state()?.slots.get(&slot).copied().ok_or(refuse!(
            "SEP nonce slot is not generated or was invalidated"
        ))
    }

    /// An absent nonce is distinct from a store whose last commit has an
    /// uncertain outcome. Service handlers must not turn the latter into a
    /// successful idempotent invalidation.
    pub fn contains(&self, slot: u8) -> Result<bool> {
        Ok(self.state()?.slots.contains_key(&slot))
    }

    /// Commits are already durable by the Backend contract. A flush still
    /// refuses poisoned state rather than acknowledging an unknown outcome.
    pub fn flush(&self) -> Result<()> {
        self.state().map(|_| ())
    }

    /// The service, once recovered, owns slot selection. No Apple slot count
    /// or allocation rule is inferred here. Entropy/commit failures yield no
    /// nonce reply; the previous state survives an entropy failure.
    pub fn generate(&mut self, slot: u8, entropy: &mut dyn Entropy) -> Result<[u8; NONCE_BYTES]> {
        let mut next = self.state()?.clone();
        let mut nonce = [0; NONCE_BYTES];
        entropy.fill(&mut nonce)?;
        next.slots.insert(slot, nonce);
        self.update(next)?;
        Ok(nonce)
    }

    pub fn invalidate(&mut self, slot: u8) -> Result<()> {
        let mut next = self.state()?.clone();
        if next.slots.remove(&slot).is_none() {
            return Err(refuse!(
                "SEP nonce slot is not generated or was invalidated"
            ));
        }
        self.update(next)
    }

    /// A measured, already-authorized manifest commitment. This stores bytes;
    /// it grants no Image4 authentication, signing or rollback authorization.
    pub fn commit_firmware(&mut self, digest: [u8; HASH_BYTES]) -> Result<()> {
        let mut next = self.state()?.clone();
        next.firmware = Some(digest);
        self.update(next)
    }

    pub fn firmware(&self) -> Result<Option<[u8; HASH_BYTES]>> {
        Ok(self.state()?.firmware)
    }

    /// Commit a BootPolicy nonce (the SEP keeps the raw nonce; its SHA-384
    /// digest is the policy's `ronh`/`lpnh`). Only an erase clears it. In the
    /// same write the nonce's epoch advances and its proposal, which can no
    /// longer commit, is withdrawn: an update's `end` commits its proposal
    /// and ends it at once.
    pub fn commit_policy_nonce(
        &mut self,
        which: PolicyNonce,
        nonce: [u8; POLICY_NONCE_BYTES],
    ) -> Result<()> {
        let mut next = self.state()?.clone();
        match which {
            PolicyNonce::Recovery => next.recovery_policy = Some(nonce),
            PolicyNonce::MacOs => next.macos_policy = Some(nonce),
        }
        let epoch = &mut next.policy_epochs[which as usize];
        *epoch = epoch.wrapping_add(1);
        next.proposals[which as usize] = None;
        self.update(next)
    }

    /// Commit a first BootPolicy nonce where none is committed. No proposal
    /// can depend on an absent nonce, so unlike [`Self::commit_policy_nonce`]
    /// this leaves the policy epoch and the proposal: a live proposal still
    /// commits over it.
    pub fn bless_policy_nonce(
        &mut self,
        which: PolicyNonce,
        nonce: [u8; POLICY_NONCE_BYTES],
    ) -> Result<()> {
        if self.policy_nonce(which)?.is_some() {
            return Err(refuse!("SEP policy nonce is already committed"));
        }
        let mut next = self.state()?.clone();
        match which {
            PolicyNonce::Recovery => next.recovery_policy = Some(nonce),
            PolicyNonce::MacOs => next.macos_policy = Some(nonce),
        }
        self.update(next)
    }

    /// The committed BootPolicy nonce, if any.
    pub fn policy_nonce(&self, which: PolicyNonce) -> Result<Option<[u8; POLICY_NONCE_BYTES]>> {
        let state = self.state()?;
        Ok(match which {
            PolicyNonce::Recovery => state.recovery_policy,
            PolicyNonce::MacOs => state.macos_policy,
        })
    }

    /// Commit the AP manifest hash of one of the AP's boot slots.
    pub fn commit_ap_slot(&mut self, slot: u8, hash: [u8; HASH_BYTES]) -> Result<()> {
        if slot >= AP_SLOTS {
            return Err(refuse!("SEP AP slot is outside the AP's two slots"));
        }
        let mut next = self.state()?.clone();
        next.ap_slots.insert(slot, hash);
        self.update(next)
    }

    /// The AP manifest hash committed for an AP boot slot, if any.
    pub fn ap_slot(&self, slot: u8) -> Result<Option<[u8; HASH_BYTES]>> {
        Ok(self.state()?.ap_slots.get(&slot).copied())
    }

    /// Erase every nonce, the firmware and AP slot commitments, the policy
    /// nonces and their proposals, as an Erase Install erases the SEP's
    /// anti-replay state; the generation keeps counting and each policy
    /// epoch advances.
    pub fn erase(&mut self) -> Result<()> {
        let epochs = self.state()?.policy_epochs;
        self.update(State {
            policy_epochs: epochs.map(|epoch| epoch.wrapping_add(1)),
            ..State::empty()
        })
    }

    pub fn into_backend(self) -> B {
        self.backend
    }
}

/// The record, and the extension that carries the pending proposals (empty
/// when none is pending).
fn encode(state: &State, key: &[u8; MAC_BYTES]) -> (Vec<u8>, Vec<u8>) {
    let mut record = Vec::new();
    record.extend_from_slice(MAGIC);
    record.extend_from_slice(&state.generation.to_be_bytes());
    record.extend_from_slice(&(state.slots.len() as u16).to_be_bytes());
    for (&slot, nonce) in &state.slots {
        record.push(slot);
        record.extend_from_slice(nonce);
    }
    record.push(u8::from(state.firmware.is_some()));
    if let Some(hash) = state.firmware {
        record.extend_from_slice(&hash);
    }
    for nonce in [state.recovery_policy, state.macos_policy] {
        record.push(u8::from(nonce.is_some()));
        if let Some(nonce) = nonce {
            record.extend_from_slice(&nonce);
        }
    }
    if !state.ap_slots.is_empty() {
        record.push(state.ap_slots.len() as u8);
        for (&slot, hash) in &state.ap_slots {
            record.push(slot);
            record.extend_from_slice(hash);
        }
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts 256-bit keys");
    mac.update(&record);
    record.extend_from_slice(&mac.finalize().into_bytes());
    if state.proposals.iter().all(Option::is_none) {
        return (record, Vec::new());
    }
    let mut extension = Vec::new();
    extension.extend_from_slice(PROPOSALS);
    for epoch in state.policy_epochs {
        extension.extend_from_slice(&epoch.to_be_bytes());
    }
    for proposal in state.proposals {
        extension.push(u8::from(proposal.is_some()));
        if let Some((epoch, nonce)) = proposal {
            extension.extend_from_slice(&epoch.to_be_bytes());
            extension.extend_from_slice(&nonce);
        }
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts 256-bit keys");
    mac.update(&record);
    mac.update(&extension);
    extension.extend_from_slice(&mac.finalize().into_bytes());
    (record, extension)
}

/// The epochs and proposals of `extension`, which must be [`encode`]'s for
/// exactly `record`; none without one.
fn decode_proposals(
    record: &[u8],
    extension: &[u8],
    key: &[u8; MAC_BYTES],
) -> Result<([u64; 2], [Option<Proposal>; 2])> {
    let mut policy_epochs = [0; 2];
    let mut proposals = [None; 2];
    if extension.is_empty() {
        return Ok((policy_epochs, proposals));
    }
    let invalid = || refuse!("SEP nonce store policy proposals are invalid");
    if !(PROPOSALS.len() + 2 * EPOCH_BYTES + 2 + MAC_BYTES..=MAX_EXTENSION_BYTES)
        .contains(&extension.len())
        || &extension[..PROPOSALS.len()] != PROPOSALS
    {
        return Err(invalid());
    }
    let end = extension.len() - MAC_BYTES;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts 256-bit keys");
    mac.update(record);
    mac.update(&extension[..end]);
    mac.verify_slice(&extension[end..]).map_err(|_| invalid())?;
    let epoch = |at: usize| -> Result<u64> {
        extension
            .get(at..at + EPOCH_BYTES)
            .filter(|_| at + EPOCH_BYTES <= end)
            .map(|epoch| u64::from_be_bytes(epoch.try_into().unwrap()))
            .ok_or_else(invalid)
    };
    let mut at = PROPOSALS.len();
    for slot in &mut policy_epochs {
        *slot = epoch(at)?;
        at += EPOCH_BYTES;
    }
    for (which, slot) in proposals.iter_mut().enumerate() {
        match extension.get(at) {
            Some(0) if at < end => at += 1,
            Some(1) if at + 1 + EPOCH_BYTES + POLICY_NONCE_BYTES <= end => {
                let made = epoch(at + 1)?;
                // A proposal is never newer than its nonce's epoch.
                if made > policy_epochs[which] {
                    return Err(invalid());
                }
                let start = at + 1 + EPOCH_BYTES;
                let nonce = extension[start..start + POLICY_NONCE_BYTES]
                    .try_into()
                    .unwrap();
                *slot = Some((made, nonce));
                at = start + POLICY_NONCE_BYTES;
            }
            _ => return Err(invalid()),
        }
    }
    if at != end || proposals.iter().all(Option::is_none) {
        return Err(invalid());
    }
    Ok((policy_epochs, proposals))
}

/// Parse one optional policy nonce (presence byte, then the nonce), advancing
/// `at`.
fn take_policy(
    bytes: &[u8],
    at: &mut usize,
    end: usize,
) -> Result<Option<[u8; POLICY_NONCE_BYTES]>> {
    match bytes.get(*at) {
        Some(0) => {
            *at += 1;
            Ok(None)
        }
        Some(1) if *at + 1 + POLICY_NONCE_BYTES <= end => {
            let nonce = bytes[*at + 1..*at + 1 + POLICY_NONCE_BYTES]
                .try_into()
                .unwrap();
            *at += 1 + POLICY_NONCE_BYTES;
            Ok(Some(nonce))
        }
        _ => Err(refuse!("SEP nonce store policy nonce is invalid")),
    }
}

fn decode(head: Head, key: &[u8; MAC_BYTES]) -> Result<State> {
    let bytes = head.record.as_slice();
    // Minimum: header, firmware-absent byte, two policy-absent bytes, MAC.
    if !(HEADER_BYTES + 3 + MAC_BYTES..=MAX_BYTES).contains(&bytes.len()) {
        return Err(refuse!("SEP nonce store record length is invalid"));
    }
    let end = bytes.len() - MAC_BYTES;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts 256-bit keys");
    mac.update(&bytes[..end]);
    mac.verify_slice(&bytes[end..])
        .map_err(|_| refuse!("SEP nonce store authentication failed"))?;
    if &bytes[..MAGIC.len()] != MAGIC {
        return Err(refuse!("SEP nonce store format is unsupported"));
    }
    let generation = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
    if generation == 0 || generation != head.generation {
        return Err(refuse!("SEP nonce store generation is stale or invalid"));
    }
    let count = usize::from(u16::from_be_bytes(bytes[16..18].try_into().unwrap()));
    if count > MAX_SLOTS || HEADER_BYTES + count * RECORD_BYTES + 1 > end {
        return Err(refuse!("SEP nonce store slot count is invalid"));
    }
    let mut slots = BTreeMap::new();
    let mut previous = None;
    let mut at = HEADER_BYTES;
    for _ in 0..count {
        let slot = bytes[at];
        if previous.is_some_and(|p| p >= slot) {
            return Err(refuse!("SEP nonce store slots are duplicated or unsorted"));
        }
        previous = Some(slot);
        slots.insert(slot, bytes[at + 1..at + RECORD_BYTES].try_into().unwrap());
        at += RECORD_BYTES;
    }
    let firmware = match bytes.get(at) {
        Some(0) => {
            at += 1;
            None
        }
        Some(1) if at + 1 + HASH_BYTES <= end => {
            let hash = bytes[at + 1..at + 1 + HASH_BYTES].try_into().unwrap();
            at += 1 + HASH_BYTES;
            Some(hash)
        }
        _ => return Err(refuse!("SEP nonce store commitment is invalid")),
    };
    let recovery_policy = take_policy(bytes, &mut at, end)?;
    let macos_policy = take_policy(bytes, &mut at, end)?;
    let (policy_epochs, proposals) = decode_proposals(bytes, &head.extension, key)?;
    let mut ap_slots = BTreeMap::new();
    if at != end {
        let count = bytes[at];
        at += 1;
        if count == 0 || count > AP_SLOTS || at + usize::from(count) * (1 + HASH_BYTES) > end {
            return Err(refuse!("SEP nonce store AP slot count is invalid"));
        }
        for _ in 0..count {
            let slot = bytes[at];
            if slot >= AP_SLOTS || ap_slots.keys().next_back().is_some_and(|&p| p >= slot) {
                return Err(refuse!("SEP nonce store AP slots are invalid or unsorted"));
            }
            ap_slots.insert(slot, bytes[at + 1..at + 1 + HASH_BYTES].try_into().unwrap());
            at += 1 + HASH_BYTES;
        }
    }
    if at != end {
        return Err(refuse!("SEP nonce store has trailing data"));
    }
    Ok(State {
        generation,
        slots,
        firmware,
        recovery_policy,
        macos_policy,
        policy_epochs,
        proposals,
        ap_slots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Memory {
        head: Option<Head>,
        fail: bool,
        fail_after: bool,
    }
    impl Backend for Memory {
        fn load(&mut self) -> Result<Option<Head>> {
            Ok(self.head.as_ref().map(|h| Head {
                generation: h.generation,
                record: h.record.clone(),
                extension: h.extension.clone(),
            }))
        }
        fn commit(&mut self, expected: u64, next: Head) -> Result<()> {
            if self.head.as_ref().map_or(0, |h| h.generation) != expected {
                return Err(refuse!("generation conflict"));
            }
            if self.fail {
                return Err(refuse!("write failed"));
            }
            self.head = Some(next);
            if self.fail_after {
                return Err(refuse!("acknowledgement lost"));
            }
            Ok(())
        }
    }
    fn roots() -> Roots {
        Roots::provisioned([1; 32], [2; 32], 0xa5a5_0002).unwrap()
    }
    fn entropy(bytes: &mut [u8]) -> Result<()> {
        bytes.fill(0x5a);
        Ok(())
    }
    #[test]
    fn nonces_and_commitments_survive_reopen() {
        let mut store = Nonces::provision(&roots(), Memory::default()).unwrap();
        assert!(store.read(0).is_err());
        let nonce = store.generate(7, &mut entropy).unwrap();
        store.commit_firmware([3; 48]).unwrap();
        let mut reopened = Nonces::open(&roots(), store.into_backend()).unwrap();
        assert_eq!(reopened.read(7), Ok(nonce));
        assert_eq!(reopened.firmware(), Ok(Some([3; 48])));
        reopened.invalidate(7).unwrap();
        let reopened = Nonces::open(&roots(), reopened.into_backend()).unwrap();
        assert!(reopened.read(7).is_err());
        assert!(Nonces::provision(&roots(), reopened.into_backend()).is_err());
        assert!(Nonces::open(&roots(), Memory::default()).is_err());
    }
    #[test]
    fn ap_slot_hashes_survive_reopen_extend_the_record_and_erase() {
        let mut store = Nonces::provision(&roots(), Memory::default()).unwrap();
        store.commit_firmware([3; 48]).unwrap();
        let without = store.backend.head.as_ref().unwrap().record.len();
        assert_eq!(store.ap_slot(0), Ok(None));
        store.commit_ap_slot(1, [4; 48]).unwrap();
        store.commit_ap_slot(0, [5; 48]).unwrap();
        assert!(store.commit_ap_slot(2, [6; 48]).is_err());
        assert_eq!(
            store.backend.head.as_ref().unwrap().record.len(),
            without + 1 + 2 * 49
        );
        let mut reopened = Nonces::open(&roots(), store.into_backend()).unwrap();
        assert_eq!(reopened.ap_slot(0), Ok(Some([5; 48])));
        assert_eq!(reopened.ap_slot(1), Ok(Some([4; 48])));
        assert_eq!(reopened.firmware(), Ok(Some([3; 48])));
        reopened.erase().unwrap();
        let reopened = Nonces::open(&roots(), reopened.into_backend()).unwrap();
        assert_eq!(reopened.ap_slot(0), Ok(None));
    }
    #[test]
    fn policy_proposals_and_epochs_survive_reopen_and_commit_or_erase_ends_them() {
        let mut store = Nonces::provision(&roots(), Memory::default()).unwrap();
        assert_eq!(store.proposal(PolicyNonce::MacOs), Ok(None));
        store.propose(PolicyNonce::MacOs, Some([9; 32])).unwrap();
        store.commit_ap_slot(0, [5; 48]).unwrap();
        let mut reopened = Nonces::open(&roots(), store.into_backend()).unwrap();
        assert_eq!(
            reopened.proposal(PolicyNonce::MacOs),
            Ok(Some((0, [9; 32])))
        );
        assert_eq!(reopened.proposal(PolicyNonce::Recovery), Ok(None));
        assert_eq!(reopened.ap_slot(0), Ok(Some([5; 48])));
        // Blessing leaves the epoch and the proposal.
        reopened
            .bless_policy_nonce(PolicyNonce::MacOs, [1; 32])
            .unwrap();
        assert_eq!(
            reopened.proposal(PolicyNonce::MacOs),
            Ok(Some((0, [9; 32])))
        );
        // A commit advances only its own nonce's epoch and ends its proposal.
        reopened
            .propose(PolicyNonce::Recovery, Some([7; 32]))
            .unwrap();
        reopened
            .commit_policy_nonce(PolicyNonce::MacOs, [9; 32])
            .unwrap();
        let mut reopened = Nonces::open(&roots(), reopened.into_backend()).unwrap();
        assert_eq!(reopened.policy_epoch(PolicyNonce::MacOs), Ok(1));
        assert_eq!(reopened.policy_epoch(PolicyNonce::Recovery), Ok(0));
        assert_eq!(reopened.proposal(PolicyNonce::MacOs), Ok(None));
        assert_eq!(
            reopened.proposal(PolicyNonce::Recovery),
            Ok(Some((0, [7; 32])))
        );
        reopened.propose(PolicyNonce::MacOs, Some([3; 32])).unwrap();
        assert_eq!(
            reopened.proposal(PolicyNonce::MacOs),
            Ok(Some((1, [3; 32])))
        );
        reopened.erase().unwrap();
        // With nothing pending there is no extension; the epochs restart.
        assert!(reopened.backend.head.as_ref().unwrap().extension.is_empty());
        let reopened = Nonces::open(&roots(), reopened.into_backend()).unwrap();
        assert_eq!(reopened.proposal(PolicyNonce::MacOs), Ok(None));
        assert_eq!(reopened.proposal(PolicyNonce::Recovery), Ok(None));
        assert_eq!(reopened.policy_epoch(PolicyNonce::MacOs), Ok(0));
        assert_eq!(reopened.policy_epoch(PolicyNonce::Recovery), Ok(0));
    }

    /// A version 2 record, as stores written before durable proposals hold.
    fn version2(generation: u64, macos: [u8; 32], key: &[u8; MAC_BYTES]) -> Head {
        let mut record = Vec::new();
        record.extend_from_slice(MAGIC);
        record.extend_from_slice(&generation.to_be_bytes());
        record.extend_from_slice(&1u16.to_be_bytes());
        record.push(4);
        record.extend_from_slice(&[6; NONCE_BYTES]);
        record.push(0);
        record.push(0);
        record.push(1);
        record.extend_from_slice(&macos);
        let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        mac.update(&record);
        record.extend_from_slice(&mac.finalize().into_bytes());
        Head {
            generation,
            record,
            extension: Vec::new(),
        }
    }

    #[test]
    fn a_version_2_store_opens_without_proposals_and_keeps_its_record_with_them() {
        let key = roots().uid(PURPOSE).unwrap();
        let backend = Memory {
            head: Some(version2(5, [8; 32], &key)),
            ..Memory::default()
        };
        let mut store = Nonces::open(&roots(), backend).unwrap();
        assert_eq!(store.read(4), Ok([6; NONCE_BYTES]));
        assert_eq!(store.policy_nonce(PolicyNonce::MacOs), Ok(Some([8; 32])));
        assert_eq!(store.policy_epoch(PolicyNonce::MacOs), Ok(0));
        assert_eq!(store.proposal(PolicyNonce::MacOs), Ok(None));
        store.propose(PolicyNonce::MacOs, Some([2; 32])).unwrap();
        let backend = store.into_backend();
        let head = backend.head.as_ref().unwrap();
        // The record stays version 2; the proposal is beside it.
        assert_eq!(&head.record[..8], MAGIC);
        assert_eq!(&head.extension[..8], PROPOSALS);
        let store = Nonces::open(&roots(), backend).unwrap();
        assert_eq!(store.generation(), Ok(6));
        assert_eq!(store.policy_nonce(PolicyNonce::MacOs), Ok(Some([8; 32])));
        assert_eq!(store.proposal(PolicyNonce::MacOs), Ok(Some((0, [2; 32]))));
    }

    /// While an update is in progress, the record is one a Stela that reads
    /// only version 2 records opens: it sees the same nonces, no proposal,
    /// and its next commit drops the proposal, as before proposals were
    /// durable. The record has no byte a version 2 reader would refuse.
    #[test]
    fn an_older_stela_opens_the_store_while_a_proposal_is_pending() {
        let mut store = Nonces::provision(&roots(), Memory::default()).unwrap();
        let slot = store.generate(3, &mut entropy).unwrap();
        store.commit_ap_slot(0, [5; 48]).unwrap();
        let plain = store.backend.head.as_ref().unwrap().record.len();
        store.propose(PolicyNonce::MacOs, Some([9; 32])).unwrap();
        store.propose(PolicyNonce::Recovery, Some([7; 32])).unwrap();
        let head = store.into_backend().head.unwrap();
        assert_eq!(head.record.len(), plain);
        // What the older Stela reads: the record alone.
        let older = Memory {
            head: Some(Head {
                generation: head.generation,
                record: head.record.clone(),
                extension: Vec::new(),
            }),
            ..Memory::default()
        };
        let mut older = Nonces::open(&roots(), older).unwrap();
        assert_eq!(older.read(3), Ok(slot));
        assert_eq!(older.ap_slot(0), Ok(Some([5; 48])));
        assert_eq!(older.proposal(PolicyNonce::MacOs), Ok(None));
        // Its commit leaves no extension; this Stela then finds no proposal.
        older.generate(4, &mut entropy).unwrap();
        let reopened = Nonces::open(&roots(), older.into_backend()).unwrap();
        assert_eq!(reopened.proposal(PolicyNonce::MacOs), Ok(None));
        assert_eq!(reopened.proposal(PolicyNonce::Recovery), Ok(None));
        assert_eq!(reopened.read(3), Ok(slot));
    }

    #[test]
    fn an_extension_of_another_record_or_tampered_refuses() {
        let mut store = Nonces::provision(&roots(), Memory::default()).unwrap();
        store.propose(PolicyNonce::MacOs, Some([9; 32])).unwrap();
        let first = store.backend.load().unwrap().unwrap();
        store.generate(1, &mut entropy).unwrap();
        let second = store.backend.load().unwrap().unwrap();
        let open = |head: Head| {
            Nonces::open(
                &roots(),
                Memory {
                    head: Some(head),
                    ..Memory::default()
                },
            )
        };
        // The newer record with the older record's extension.
        assert!(
            open(Head {
                extension: first.extension.clone(),
                ..second
            })
            .is_err()
        );
        let mut tampered = first.extension.clone();
        tampered[10] ^= 1;
        assert!(
            open(Head {
                generation: first.generation,
                record: first.record.clone(),
                extension: tampered,
            })
            .is_err()
        );
        assert!(open(first).is_ok());
    }

    #[test]
    fn wrong_machine_tampering_and_rollback_refuse_instead_of_reprovisioning() {
        let store = Nonces::provision(&roots(), Memory::default()).unwrap();
        let mut backend = store.into_backend();
        let other = Roots::provisioned([2; 32], [2; 32], 0xa5a5_0002).unwrap();
        assert!(
            Nonces::open(
                &other,
                Memory {
                    head: backend.load().unwrap(),
                    ..Memory::default()
                }
            )
            .is_err()
        );
        backend.head.as_mut().unwrap().generation += 1;
        assert!(
            Nonces::open(
                &roots(),
                Memory {
                    head: backend.load().unwrap(),
                    ..Memory::default()
                }
            )
            .is_err()
        );
        backend.head.as_mut().unwrap().record[0] ^= 1;
        assert!(Nonces::open(&roots(), backend).is_err());
    }
    #[test]
    fn entropy_failure_preserves_state_and_uncertain_commits_poison_until_reopen() {
        let mut store = Nonces::provision(&roots(), Memory::default()).unwrap();
        let first = store.generate(1, &mut entropy).unwrap();
        let mut fail = |bytes: &mut [u8]| {
            bytes[0] = 1;
            Err(refuse!("entropy failed"))
        };
        assert!(store.generate(1, &mut fail).is_err());
        assert_eq!(store.read(1), Ok(first));
        store.backend.fail = true;
        assert!(store.invalidate(1).is_err());
        assert!(store.read(1).is_err());
        assert!(store.contains(1).is_err());
        assert!(store.flush().is_err());
        assert!(store.firmware().is_err());
        let mut backend = store.into_backend();
        backend.fail = false;
        backend.fail_after = true;
        let mut store = Nonces::open(&roots(), backend).unwrap();
        assert_eq!(store.read(1), Ok(first));
        assert!(store.invalidate(1).is_err());
        assert!(store.read(1).is_err());
        let mut backend = store.into_backend();
        backend.fail_after = false;
        assert!(Nonces::open(&roots(), backend).unwrap().read(1).is_err());
    }
}

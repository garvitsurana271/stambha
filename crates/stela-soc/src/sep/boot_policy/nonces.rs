//! Policy nonce commands from the unchanged 26A434 AP builder.
//!
//! libbootpolicy __TEXT +0x64ac, +0xc8c8 and +0xcae0 select the recoveryOS
//! commands 8, 9 and 10, and +0x43d8, +0x55dc and +0x59d8 the local 2, 3 and
//! 4. Their common builder `_update_policy_nonce` +0x4538..0x4670 sends 0x124
//! bytes (the transport fills the 32-byte header), an optional ACM's u16
//! length at +0x20 and bytes at +0x22, and expects 32 back; restored passes
//! no ACM. The proposed/blessed digest getters +0xec7c/+0xe1b4 select 13/16,
//! and +0xe754/+0xe3c8 the local 11/14; helper +0xe8a8..0xe93c sends 32
//! bytes and copies exactly 48 after the reply header. Commands 5..7, 12 and
//! 15 are the remote nonce's, which stays refused.
//!
//! A software update brackets its long download and prepare in the local
//! nonce's interruptible window (26B123 libbootpolicy as dyld_info lists it
//! from the shared cache). `bootpolicy_update_local_policy_nonce_begin`
//! 0x1b7e903d8 sends command 2 and then disables system sleep;
//! `..._start_interruptible` 0x1b7e909dc sends command 22 (0x16) and enables
//! it, and `..._stop_interruptible` 0x1b7e90d7c sends command 25 (0x19) and
//! disables it again before `..._end`. Both are `_sep_command_with_fixed_output`
//! with a zeroed 0x124-byte request and a 32-byte reply, the shape of the
//! empty-body mutations: no ACM, nothing but the header. What a real SEP keeps
//! across that window is not recovered, but the window exists for a prepared
//! update to survive a restart: a macOS that resumes its prepare after a
//! reboot and finds the proposed digest changed gives up with
//! MSU_ERR_BOOTPOLICY_NONCES_CHANGED (67). So Stela's SEP keeps every
//! proposal durably in its store ([`Nonces::proposal`]), across a guest sleep
//! and a power cycle alike; `start` and `stop` only require a live local
//! proposal and change nothing.
//!
//! `begin` records its proposal durably before it answers, and restores the
//! earlier one if the answer cannot be delivered, so no answered proposal is
//! missing and no unanswered one stays. A store write whose outcome is
//! uncertain poisons the store and is never answered (the store's contract);
//! an error before a request's write changed nothing and is answered.
//!
//! A real SEP always has a blessed local nonce: setup's first local nonce
//! update commits it with the default LocalPolicy, and a volume "has no
//! LocalPolicy" only when no file carries its digest
//! (`bootpolicy_volume_has_local_policy_ex` 0x1b7e9d6c8 takes
//! `_bootpolicy_get_local_policy_ex`'s file I/O, 4, as no policy, and fails
//! on any other error). A Stela install skips that LocalPolicy unless a
//! production UCRT was made ([`super::local_policy`]), so the first blessed
//! local digest asked for (14) draws and commits one
//! ([`Nonces::bless_policy_nonce`]), which leaves the policy epoch: a software
//! update asks while its own proposal is live, and still ends it. The
//! recoveryOS nonce binds an Apple-signed policy and is never drawn so.
//!
//! The native trust policy permits one unauthenticated proposal per nonce
//! at a time, only for these empty bodies. A proposal belongs to its nonce's
//! policy epoch ([`Nonces::policy_epoch`]): a commit of that nonce or an
//! erase withdraws it in the same write and requires a fresh transaction, so
//! a stale proposal cannot commit. The other nonce's commit leaves it: a
//! software update ends its recoveryOS nonce update while its local one is
//! still open. xART's own writes, among them the SEP nonce a software update
//! generates while its local proposal is live, do not stale it. This
//! conservative conflict refusal is not evidence of Apple's private SEP
//! arbitration or authorization rules.
//!
//! **Reset** withdraws the proposal alone. The committed nonce is what the
//! blessed policy is bound to, and no caller resets to be rid of it (26C91):
//! the update brain resets both nonces when a stashed update is cancelled
//! (`_reset_bootpolicy_nonces`, from `_MSUCommitStashWithPreflight_server`),
//! and `kernelmanagerd`, `BootabilityBrain` and restored on their failure
//! paths, all with an installed macOS that is to go on booting, or on a first
//! install with nothing committed yet. libbootpolicy's own local reset goes
//! on to `__remove_garbage_policies`, which asks for the blessed digests (16,
//! 14) to know which policy files to keep. Only an erase clears a committed
//! nonce, and it does so in the store.
use super::{HEADER_BYTES, SUCCESS, delivered, not_supported, reply_header};
use crate::sep::{
    Entropy,
    message::Frame,
    policy::{self, Update},
    store::{Backend, Nonces, POLICY_NONCE_BYTES, PolicyNonce},
    transaction::{Payload, Refusal},
};
use stela_contracts::refuse;
use zeroize::Zeroizing;

const MUTATION_BYTES: usize = 0x124;
const DIGEST_REPLY_BYTES: usize = HEADER_BYTES + policy::DIGEST_BYTES;

/// One policy nonce's commands.
struct Commands {
    which: PolicyNonce,
    begin: u32,
    end: u32,
    reset: u32,
    proposed: u32,
    blessed: u32,
    /// The interruptible window's start and stop, which only the local
    /// nonce has.
    window: Option<(u32, u32)>,
}

const LOCAL: Commands = Commands {
    which: PolicyNonce::MacOs,
    begin: 2,
    end: 3,
    reset: 4,
    proposed: 11,
    blessed: 14,
    window: Some((22, 25)),
};
const RECOVERY: Commands = Commands {
    which: PolicyNonce::Recovery,
    begin: 8,
    end: 9,
    reset: 10,
    proposed: 13,
    blessed: 16,
    window: None,
};

impl Commands {
    fn window_contains(&self, command: u32) -> bool {
        self.window
            .is_some_and(|(start, stop)| command == start || command == stop)
    }
}

fn commands(command: u32) -> Option<&'static Commands> {
    [&LOCAL, &RECOVERY].into_iter().find(|nonce| {
        [
            nonce.begin,
            nonce.end,
            nonce.reset,
            nonce.proposed,
            nonce.blessed,
        ]
        .contains(&command)
            || nonce.window_contains(command)
    })
}

pub(super) fn accepts(command: u32) -> bool {
    commands(command).is_some()
}

/// The live proposal of `which` from the store: `None` when there is none,
/// and a refusal when it is stale. This Stela never leaves a stale one (a
/// commit, reset or erase withdraws it in the same write); the check guards
/// a store written under another rule, whose stale proposal must not commit.
fn stored<B: Backend>(store: &Nonces<B>, which: PolicyNonce) -> crate::Result<Option<Update>> {
    let epoch = store.policy_epoch(which)?;
    match store.proposal(which)? {
        None => Ok(None),
        Some((made, _)) if made != epoch => Err(refuse!(
            "SEP policy nonce proposal predates a policy nonce change or erase"
        )),
        Some((_, nonce)) => Ok(Some(policy::begin_with(which, &nonce))),
    }
}

/// The digest of the local nonce update in progress, which a policy made
/// during it binds as `lpnh`.
pub(super) fn proposed_local<B: Backend>(
    store: &Nonces<B>,
) -> crate::Result<[u8; policy::DIGEST_BYTES]> {
    let update = stored(store, PolicyNonce::MacOs)?.ok_or(refuse!(
        "SEP LocalPolicy creation is outside a local policy nonce update"
    ))?;
    Ok(update.proposed_digest())
}

/// The digests a system recoveryOS policy of this machine can bind as
/// `ronh`: the committed nonce's, and the live proposal's.
pub(super) fn recovery_digests<B: Backend>(
    store: &Nonces<B>,
) -> crate::Result<alloc::vec::Vec<[u8; policy::DIGEST_BYTES]>> {
    let committed = policy::committed_digest(store, PolicyNonce::Recovery)?;
    // A stale proposal binds nothing, and leaves the committed policy as it is.
    let proposed = stored(store, PolicyNonce::Recovery).ok().flatten();
    Ok(committed
        .into_iter()
        .chain(proposed.map(|update| update.proposed_digest()))
        .collect())
}

/// The proposals themselves are durable in the store; only the staged first
/// recoveryOS nonce is kept here, for the boot that set it.
#[derive(Default)]
pub(super) struct PolicyNonces {
    /// The nonce the next recoveryOS `begin` proposes instead of drawing
    /// one, used once ([`PolicyNonces::set_first_recovery`]).
    first_recovery: Option<Zeroizing<[u8; POLICY_NONCE_BYTES]>>,
}

impl PolicyNonces {
    /// Propose `nonce` at the next recoveryOS `begin` only: an install boot
    /// whose recoveryOS LocalPolicy setup had Apple sign for its digest.
    pub(super) fn set_first_recovery(&mut self, nonce: [u8; POLICY_NONCE_BYTES]) {
        self.first_recovery = Some(Zeroizing::new(nonce));
    }

    pub(super) fn request<B: Backend>(
        &mut self,
        command: u32,
        frame: Frame,
        payload: &mut dyn Payload,
        store: &mut Nonces<B>,
        entropy: &mut dyn Entropy,
    ) -> Result<Frame, Refusal> {
        let unsupported =
            |reason: stela_contracts::Refusal| Refusal::answered(reason, not_supported(frame));
        let nonce = commands(command)
            .ok_or_else(|| unsupported(refuse!("SEP policy nonce command is not implemented")))?;
        let window = nonce.window_contains(command);
        let mutation = window || [nonce.begin, nonce.end, nonce.reset].contains(&command);
        let expected = if mutation {
            MUTATION_BYTES
        } else {
            HEADER_BYTES
        };
        if frame.data as usize != expected {
            return Err(unsupported(refuse!(
                "SEP policy nonce request has an unsupported length"
            )));
        }
        if mutation {
            let mut body = [0; MUTATION_BYTES - HEADER_BYTES];
            payload.input(&mut body).map_err(unsupported)?;
            if body.iter().any(|&byte| byte != 0) {
                return Err(unsupported(refuse!(
                    "SEP policy nonce owner or authorization body is not implemented"
                )));
            }
        }
        // Every error before this request's store write changed nothing and
        // is answered, a store an earlier uncertain write poisoned among
        // them (refused here). Only the write and what follows it go
        // unanswered.
        store.flush().map_err(unsupported)?;
        let header = reply_header(SUCCESS);
        // The live proposal of this nonce, refused as `absent` when there is
        // none, and when it is stale.
        let live = |store: &Nonces<B>, absent: stela_contracts::Refusal| {
            stored(store, nonce.which)
                .map_err(unsupported)?
                .ok_or_else(|| unsupported(absent))
        };
        if command == nonce.begin {
            // A new begin supersedes any earlier proposal of this nonce. A
            // software update that never reached its end (one abandoned, or
            // whose upgrade boot failed) leaves its proposal, which is now
            // durable, and macOS's next attempt begins again: refusing it
            // failed that prepare with MSU 1260 "failed to generate boot
            // policy nonce" (2026-12-02). The superseded nonce was
            // never committed, so nothing it bound can boot.
            let chosen = match nonce.which {
                PolicyNonce::Recovery => self.first_recovery.clone(),
                PolicyNonce::MacOs => None,
            };
            let update = match &chosen {
                Some(chosen) => policy::begin_with(nonce.which, chosen),
                None => policy::begin(nonce.which, entropy).map_err(unsupported)?,
            };
            // What an undelivered answer restores: the proposal the guest
            // was last answered, if it can still commit (a stale one cannot,
            // and is not restamped into the current epoch).
            let epoch = store.policy_epoch(nonce.which).map_err(unsupported)?;
            let previous = store
                .proposal(nonce.which)
                .map_err(unsupported)?
                .filter(|&(made, _)| made == epoch)
                .map(|(_, proposed)| proposed);
            // Durable before the answer: an answered proposal survives a
            // power cycle. A write whose outcome is uncertain poisons the
            // store and is never answered.
            store
                .propose(nonce.which, Some(*update.proposed()))
                .map_err(Refusal::unanswerable)?;
            if let Err(reason) = payload.output(&header) {
                // Undelivered: restore the earlier proposal rather than
                // leave one the guest never saw, and keep the chosen nonce
                // for the next.
                store
                    .propose(nonce.which, previous)
                    .map_err(Refusal::unanswerable)?;
                return Err(unsupported(reason));
            }
            if chosen.is_some() {
                self.first_recovery = None;
            }
        } else if window {
            live(
                store,
                refuse!("SEP policy nonce interruptible window has no proposal"),
            )?;
            payload.output(&header).map_err(unsupported)?;
        } else if command == nonce.end {
            // Without a recoveryOS proposal the proposed digest answers as
            // the blessed one (below), and 26B131 patchd, finding it equal
            // to what its prepare recorded, ends the update it believes
            // open (MSU 43 then 1136 when refused, 2026-12-02).
            // Ending it commits what is already blessed: nothing changes.
            // With none blessed that digest is zeros, which no prepare
            // recorded, so no such update exists and `end` refuses.
            if nonce.which == PolicyNonce::Recovery
                && store.proposal(nonce.which).map_err(unsupported)?.is_none()
                && store
                    .policy_nonce(nonce.which)
                    .map_err(unsupported)?
                    .is_some()
            {
                payload.output(&header).map_err(unsupported)?;
                return Ok(delivered(frame, HEADER_BYTES));
            }
            let update = match live(store, refuse!("SEP policy nonce end has no proposal")) {
                Ok(update) => update,
                Err(refusal) => {
                    // A stale proposal is spent, not left to block the next
                    // begin.
                    if store.proposal(nonce.which).map_err(unsupported)?.is_some() {
                        store
                            .propose(nonce.which, None)
                            .map_err(Refusal::unanswerable)?;
                    }
                    return Err(refusal);
                }
            };
            // One write commits the nonce and ends its proposal. An error may
            // mean the commit reached stable storage. Neither retry nor a
            // failure answer is valid after this boundary.
            policy::commit(store, update).map_err(Refusal::unanswerable)?;
            payload.output(&header).map_err(Refusal::unanswerable)?;
        } else if command == nonce.reset {
            // Discard the live proposal, if any. The store owns uncertain
            // commit poisoning, including failed reset.
            policy::reset(store, nonce.which).map_err(Refusal::unanswerable)?;
            payload.output(&header).map_err(Refusal::unanswerable)?;
        } else {
            let digest = if command == nonce.proposed {
                match (
                    nonce.which,
                    stored(store, nonce.which).map_err(unsupported)?,
                ) {
                    (_, Some(update)) => update.proposed_digest(),
                    // 26B131 patchd's `_commit_recoveryos_bootpolicy_nonce_if_needed`
                    // (+0x4c34) asks for this digest in every danger zone and
                    // fails the update on an error (MSU 1136,
                    // 2026-12-02); it commits only when the digest equals
                    // the one its prepare recorded, and otherwise logs and
                    // goes on. An update that leaves the paired recoveryOS
                    // alone (27.2.1) recorded none, so a real SEP answers
                    // without a proposal. What it answers is not recovered:
                    // the blessed digest stands in, as no update is in
                    // progress, and zeros when none was committed, which no
                    // recorded digest equals.
                    (PolicyNonce::Recovery, None) => policy::committed_digest(store, nonce.which)
                        .map_err(unsupported)?
                        .unwrap_or([0; policy::DIGEST_BYTES]),
                    (PolicyNonce::MacOs, None) => {
                        return Err(unsupported(refuse!("SEP policy nonce has no proposal")));
                    }
                }
            } else {
                match policy::committed_digest(store, nonce.which).map_err(unsupported)? {
                    Some(digest) => digest,
                    // A Mac's SEP holds a blessed local nonce from its first
                    // setup; an install that skipped the default LocalPolicy
                    // left this one none, so it is drawn on first ask. The
                    // draw comes before the write: a failed one is answered.
                    None if nonce.which == PolicyNonce::MacOs => {
                        let drawn = policy::begin(nonce.which, entropy).map_err(unsupported)?;
                        policy::bless(store, drawn).map_err(Refusal::unanswerable)?
                    }
                    None => {
                        return Err(unsupported(refuse!(
                            "SEP policy nonce has not been committed"
                        )));
                    }
                }
            };
            let mut reply = [0; DIGEST_REPLY_BYTES];
            reply[..HEADER_BYTES].copy_from_slice(&header);
            reply[HEADER_BYTES..].copy_from_slice(&digest);
            payload.output(&reply).map_err(unsupported)?;
            return Ok(delivered(frame, DIGEST_REPLY_BYTES));
        }
        Ok(delivered(frame, HEADER_BYTES))
    }
}

#[cfg(test)]
mod tests;

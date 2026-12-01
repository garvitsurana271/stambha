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
//! across that window is not recovered; Stela's SEP keeps the proposal in host
//! RAM, which a guest sleep does not touch, so both only require a live local
//! proposal and change nothing. A power cycle inside the window loses it, as
//! any proposal: `stop` and `end` then refuse and the update begins again.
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
//! policy epoch ([`Nonces::policy_epoch`]): a commit or reset of that nonce,
//! or an erase, requires a fresh transaction, so a stale proposal cannot
//! commit. The other nonce's commit leaves it: a software update ends its
//! recoveryOS nonce update while its local one is still open. xART's own writes, among them the SEP nonce a software update
//! generates while its local proposal is live, do not stale it. This
//! conservative conflict refusal is not evidence of Apple's private SEP
//! arbitration or authorization rules.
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

struct Proposal {
    epoch: u64,
    update: Update,
}

#[derive(Default)]
pub(super) struct PolicyNonces {
    local: Option<Proposal>,
    recovery: Option<Proposal>,
    /// The nonce the next recoveryOS `begin` proposes instead of drawing
    /// one, used once ([`PolicyNonces::set_first_recovery`]).
    first_recovery: Option<Zeroizing<[u8; POLICY_NONCE_BYTES]>>,
}

impl PolicyNonces {
    fn proposal(&mut self, which: PolicyNonce) -> &mut Option<Proposal> {
        match which {
            PolicyNonce::MacOs => &mut self.local,
            PolicyNonce::Recovery => &mut self.recovery,
        }
    }

    /// Propose `nonce` at the next recoveryOS `begin` only: an install boot
    /// whose recoveryOS LocalPolicy setup had Apple sign for its digest.
    pub(super) fn set_first_recovery(&mut self, nonce: [u8; POLICY_NONCE_BYTES]) {
        self.first_recovery = Some(Zeroizing::new(nonce));
    }

    /// The digest of the local nonce update in progress, which a policy made
    /// during it binds as `lpnh`.
    pub(super) fn proposed_local<B: Backend>(
        &self,
        store: &Nonces<B>,
    ) -> crate::Result<[u8; policy::DIGEST_BYTES]> {
        let proposal = self.local.as_ref().ok_or(refuse!(
            "SEP LocalPolicy creation is outside a local policy nonce update"
        ))?;
        if proposal.epoch != store.policy_epoch(PolicyNonce::MacOs)? {
            return Err(refuse!(
                "SEP policy nonce proposal predates a policy nonce change or erase"
            ));
        }
        Ok(proposal.update.proposed_digest())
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
        let epoch = store.policy_epoch(nonce.which).map_err(unsupported)?;
        let header = reply_header(SUCCESS);
        // The live proposal of this nonce, refused as `absent` when there is
        // none, and when it is stale.
        let live = |proposal: Option<&Proposal>, absent: stela_contracts::Refusal| match proposal {
            None => Err(unsupported(absent)),
            Some(proposal) if proposal.epoch != epoch => Err(unsupported(refuse!(
                "SEP policy nonce proposal predates a policy nonce change or erase"
            ))),
            Some(_) => Ok(()),
        };
        if command == nonce.begin {
            if self.proposal(nonce.which).is_some() {
                return Err(unsupported(refuse!(
                    "SEP policy nonce update is already in progress"
                )));
            }
            let chosen = match nonce.which {
                PolicyNonce::Recovery => self.first_recovery.clone(),
                PolicyNonce::MacOs => None,
            };
            let update = match &chosen {
                Some(chosen) => policy::begin_with(nonce.which, chosen),
                None => policy::begin(nonce.which, entropy).map_err(unsupported)?,
            };
            // Output failure does not leave an invisible new proposal, nor
            // spend the chosen nonce.
            payload.output(&header).map_err(unsupported)?;
            if chosen.is_some() {
                self.first_recovery = None;
            }
            *self.proposal(nonce.which) = Some(Proposal { epoch, update });
        } else if window {
            live(
                self.proposal(nonce.which).as_ref(),
                refuse!("SEP policy nonce interruptible window has no proposal"),
            )?;
            payload.output(&header).map_err(unsupported)?;
        } else if command == nonce.end {
            // Taken first: a stale proposal is spent, not left to block the
            // next begin.
            let proposal = self.proposal(nonce.which).take();
            live(
                proposal.as_ref(),
                refuse!("SEP policy nonce end has no proposal"),
            )?;
            let proposal = proposal.unwrap();
            // An error may mean the commit reached stable storage. Neither
            // retry nor a failure answer is valid after this boundary.
            policy::commit(store, proposal.update).map_err(Refusal::unanswerable)?;
            payload.output(&header).map_err(Refusal::unanswerable)?;
        } else if command == nonce.reset {
            // Withdraw the policy nonce and discard the live proposal. The
            // store owns uncertain commit poisoning, including failed reset.
            *self.proposal(nonce.which) = None;
            policy::reset(store, nonce.which).map_err(Refusal::unanswerable)?;
            payload.output(&header).map_err(Refusal::unanswerable)?;
        } else {
            let digest = if command == nonce.proposed {
                let proposal = self.proposal(nonce.which).as_ref();
                live(proposal, refuse!("SEP policy nonce has no proposal"))?;
                proposal.unwrap().update.proposed_digest()
            } else {
                match policy::committed_digest(store, nonce.which).map_err(unsupported)? {
                    Some(digest) => digest,
                    // A Mac's SEP holds a blessed local nonce from its first
                    // setup; an install that skipped the default LocalPolicy
                    // left this one none, so it is drawn on first ask.
                    None if nonce.which == PolicyNonce::MacOs => {
                        policy::bless(store, nonce.which, entropy).map_err(Refusal::unanswerable)?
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

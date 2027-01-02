use super::super::{BootPolicy, HEADER_BYTES, REQUEST_MAGIC};
use super::*;
use crate::Result;
use crate::sep::{
    keys::Roots,
    store::{Head, Volatile},
};
use alloc::{rc::Rc, vec, vec::Vec};
use core::cell::Cell;
use stela_contracts::refuse;

const BEGIN: u32 = RECOVERY.begin;
const END: u32 = RECOVERY.end;
const RESET: u32 = RECOVERY.reset;
const PROPOSED_DIGEST: u32 = RECOVERY.proposed;
const BLESSED_DIGEST: u32 = RECOVERY.blessed;
const START_INTERRUPTIBLE: u32 = 22;
const STOP_INTERRUPTIBLE: u32 = 25;

struct Buffers {
    input: Vec<u8>,
    read: usize,
    output: Vec<u8>,
    fail_output: bool,
}

impl Payload for Buffers {
    fn input(&mut self, bytes: &mut [u8]) -> Result<()> {
        let source = self
            .input
            .get(self.read..self.read + bytes.len())
            .ok_or(refuse!("short input"))?;
        bytes.copy_from_slice(source);
        self.read += bytes.len();
        Ok(())
    }
    fn output(&mut self, bytes: &[u8]) -> Result<()> {
        if self.fail_output {
            return Err(refuse!("output DMA failed"));
        }
        self.output = bytes.to_vec();
        Ok(())
    }
}

fn command(op: u32) -> Buffers {
    let mutations = [
        BEGIN,
        END,
        RESET,
        LOCAL.begin,
        LOCAL.end,
        LOCAL.reset,
        START_INTERRUPTIBLE,
        STOP_INTERRUPTIBLE,
    ];
    let length = if mutations.contains(&op) {
        MUTATION_BYTES
    } else {
        HEADER_BYTES
    };
    let mut input = vec![0; length];
    input[..4].copy_from_slice(&REQUEST_MAGIC.to_le_bytes());
    input[4..8].copy_from_slice(&op.to_le_bytes());
    Buffers {
        input,
        read: 0,
        output: Vec::new(),
        fail_output: false,
    }
}

fn roots() -> Roots {
    Roots::provisioned([1; 32], [2; 32], 0x1234).unwrap()
}

fn store() -> Nonces<Volatile> {
    Nonces::provision(&roots(), Volatile::default()).unwrap()
}

fn entropy(bytes: &mut [u8]) -> Result<()> {
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = i as u8 + 1;
    }
    Ok(())
}

fn ask<B: Backend>(
    policy: &mut BootPolicy,
    store: &mut Nonces<B>,
    buffers: &mut Buffers,
) -> Result<Frame, Refusal> {
    ask_drawing(policy, store, buffers, &mut entropy)
}

/// [`ask`] with its own entropy.
fn ask_drawing<B: Backend>(
    policy: &mut BootPolicy,
    store: &mut Nonces<B>,
    buffers: &mut Buffers,
    entropy: &mut dyn Entropy,
) -> Result<Frame, Refusal> {
    let frame = Frame {
        service: super::super::ID,
        tag: 2,
        opcode: 0,
        parameter: 0,
        data: buffers.input.len() as u32,
    };
    policy.request(frame, buffers, store, entropy)
}

fn success<B: Backend>(policy: &mut BootPolicy, store: &mut Nonces<B>, op: u32) -> Vec<u8> {
    let mut buffers = command(op);
    let reply = ask(policy, store, &mut buffers).unwrap();
    assert_eq!(reply.data as usize, buffers.output.len());
    assert_eq!(buffers.read, buffers.input.len());
    assert_eq!(&buffers.output[..HEADER_BYTES], &reply_header(SUCCESS));
    buffers.output
}

/// Whether the recoveryOS proposed digest answers as no proposal: zeros, as
/// nothing is committed either (patchd's danger zone asks regardless).
fn unproposed<B: Backend>(policy: &mut BootPolicy, store: &mut Nonces<B>) -> bool {
    success(policy, store, PROPOSED_DIGEST)[HEADER_BYTES..]
        .iter()
        .all(|&byte| byte == 0)
}

#[test]
#[ignore = "oracle: STELA_TEST_BOOTPOLICY_TEXT"]
fn original_nonce_builders_select_the_recovered_commands_and_buffer_sizes() {
    use sha2::{Digest, Sha256};
    let text = std::fs::read(std::env::var("STELA_TEST_BOOTPOLICY_TEXT").unwrap()).unwrap();
    assert_eq!(text.len(), 291_536);
    assert_eq!(
        alloc::format!("{:x}", Sha256::digest(&text)),
        "992b85e6dedb76167c73b693e864f5920cc6dca780cf22933f4e1b60666b8536"
    );
    // Decode the ISA's MOVZ Wd,#imm16 form at the original AP builders;
    // no Apple instructions or guest image are committed as a fixture.
    let movz = |offset: usize, register: u32, immediate: u32| {
        let word = u32::from_le_bytes(text[offset..offset + 4].try_into().unwrap());
        assert_eq!(word & 0xffe0_001f, 0x5280_0000 | register);
        assert_eq!((word >> 5) & 0xffff, immediate);
    };
    for (at, command) in [
        (0x64ac, BEGIN),
        (0xc8c8, END),
        (0xcae0, RESET),
        (0xec7c, PROPOSED_DIGEST),
        (0xe1b4, BLESSED_DIGEST),
        (0x43d8, LOCAL.begin),
        (0x55dc, LOCAL.end),
        (0x59d8, LOCAL.reset),
        (0xe754, LOCAL.proposed),
        (0xe3c8, LOCAL.blessed),
    ] {
        movz(at, 0, command);
    }
    movz(0x4610, 1, MUTATION_BYTES as u32);
    movz(0x4664, 2, MUTATION_BYTES as u32);
    movz(0x466c, 4, HEADER_BYTES as u32);
    movz(0xe8dc, 1, HEADER_BYTES as u32);
    movz(0xe900, 1, DIGEST_REPLY_BYTES as u32);
    movz(0xe918, 2, HEADER_BYTES as u32);
    movz(0xe920, 4, DIGEST_REPLY_BYTES as u32);
}

#[test]
fn recovered_recovery_commands_bind_the_durable_nonce_and_exact_reply_lengths() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    let generation = store.generation().unwrap();
    // The proposal is one durable write, the commit that ends it another.
    assert_eq!(success(&mut policy, &mut store, BEGIN).len(), HEADER_BYTES);
    assert_eq!(store.generation(), Ok(generation + 1));
    assert_eq!(store.policy_nonce(PolicyNonce::Recovery), Ok(None));
    let proposed = success(&mut policy, &mut store, PROPOSED_DIGEST);
    assert_eq!(proposed.len(), DIGEST_REPLY_BYTES);
    assert!(ask(&mut policy, &mut store, &mut command(BLESSED_DIGEST)).is_err());
    success(&mut policy, &mut store, END);
    assert_eq!(store.generation(), Ok(generation + 2));
    assert_eq!(store.proposal(PolicyNonce::Recovery), Ok(None));
    assert_eq!(success(&mut policy, &mut store, BLESSED_DIGEST), proposed);
    assert_eq!(store.policy_nonce(PolicyNonce::MacOs), Ok(None));
    // With no update in progress the proposed digest is the blessed one.
    assert_eq!(success(&mut policy, &mut store, PROPOSED_DIGEST), proposed);
    let mut reopened = Nonces::open(&roots(), store.into_backend()).unwrap();
    let mut policy = BootPolicy::default();
    assert_eq!(
        success(&mut policy, &mut reopened, BLESSED_DIGEST),
        proposed
    );
    // A reset with no update in progress leaves the blessed nonce.
    success(&mut policy, &mut reopened, RESET);
    assert_eq!(
        success(&mut policy, &mut reopened, BLESSED_DIGEST),
        proposed
    );
}

/// Commands 4 and 10 cancel an update: what was blessed before it stays so,
/// durably, and the cancelled proposal can no longer be committed.
#[test]
fn a_reset_withdraws_the_proposal_and_keeps_the_blessed_nonce() {
    for nonce in [&LOCAL, &RECOVERY] {
        // An entropy that never repeats, so the two proposals differ.
        let mut next = 0u8;
        let mut entropy = |bytes: &mut [u8]| {
            next += 1;
            bytes.fill(next);
            Ok(())
        };
        let mut store = store();
        let mut policy = BootPolicy::default();
        let mut send = |store: &mut Nonces<Volatile>, op| {
            let mut buffers = command(op);
            let frame = Frame {
                service: super::super::ID,
                tag: 2,
                opcode: 0,
                parameter: 0,
                data: buffers.input.len() as u32,
            };
            policy
                .request(frame, &mut buffers, store, &mut entropy)
                .map(|_| buffers.output)
        };
        // With nothing blessed, as on a first install, a reset leaves nothing.
        send(&mut store, nonce.begin).unwrap();
        send(&mut store, nonce.reset).unwrap();
        assert_eq!(store.policy_nonce(nonce.which), Ok(None));
        assert_eq!(store.proposal(nonce.which), Ok(None));

        send(&mut store, nonce.begin).unwrap();
        send(&mut store, nonce.end).unwrap();
        let blessed = send(&mut store, nonce.blessed).unwrap();
        send(&mut store, nonce.begin).unwrap();
        assert_ne!(send(&mut store, nonce.proposed).unwrap(), blessed);
        send(&mut store, nonce.reset).unwrap();
        assert_eq!(store.proposal(nonce.which), Ok(None));
        assert_eq!(send(&mut store, nonce.blessed).unwrap(), blessed);
        let mut store = Nonces::open(&roots(), store.into_backend()).unwrap();
        assert_eq!(store.proposal(nonce.which), Ok(None));
        // An end now commits nothing: refused for the local nonce, and for
        // the recoveryOS one the end of what is blessed already.
        assert_eq!(
            send(&mut store, nonce.end).is_ok(),
            nonce.which == PolicyNonce::Recovery
        );
        assert_eq!(send(&mut store, nonce.blessed).unwrap(), blessed);
        // The next update goes through.
        send(&mut store, nonce.begin).unwrap();
        let proposed = send(&mut store, nonce.proposed).unwrap();
        send(&mut store, nonce.end).unwrap();
        assert_eq!(send(&mut store, nonce.blessed).unwrap(), proposed);
        assert_ne!(proposed, blessed);
    }
}

#[test]
fn the_local_nonce_keeps_its_own_lifecycle() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, LOCAL.begin);
    let proposed = success(&mut policy, &mut store, LOCAL.proposed);
    assert!(unproposed(&mut policy, &mut store));
    // Each nonce has its own proposal, and a commit of one leaves the other
    // live: a software update ends its recoveryOS update mid-local-update.
    success(&mut policy, &mut store, BEGIN);
    success(&mut policy, &mut store, LOCAL.end);
    assert_eq!(store.policy_nonce(PolicyNonce::Recovery), Ok(None));
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), proposed);
    success(&mut policy, &mut store, END);
    assert!(store.policy_nonce(PolicyNonce::Recovery).unwrap().is_some());
    // Nor does a reset of one touch the other's proposal.
    success(&mut policy, &mut store, BEGIN);
    success(&mut policy, &mut store, LOCAL.begin);
    success(&mut policy, &mut store, LOCAL.reset);
    assert_eq!(store.proposal(PolicyNonce::MacOs), Ok(None));
    assert!(store.proposal(PolicyNonce::Recovery).unwrap().is_some());
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), proposed);
}

#[test]
fn bad_requests_leave_state_unchanged() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, BEGIN);
    let proposed = success(&mut policy, &mut store, PROPOSED_DIGEST);
    let generation = store.generation().unwrap();
    // A second begin is no bad request: it supersedes the proposal
    // (a_new_begin_supersedes_an_abandoned_durable_proposal).
    let mut requests = vec![command(END), command(RESET), command(END)];
    requests[0].input[HEADER_BYTES] = 1;
    requests[1].input[MUTATION_BYTES - 1] = 1;
    requests[2].input.pop();
    for mut request in requests {
        let refused = ask(&mut policy, &mut store, &mut request).unwrap_err();
        assert!(refused.answer.is_some());
        assert!(request.output.is_empty());
        assert_eq!(store.generation(), Ok(generation));
        assert_eq!(success(&mut policy, &mut store, PROPOSED_DIGEST), proposed);
    }
    success(&mut policy, &mut store, END);
    assert_eq!(success(&mut policy, &mut store, BLESSED_DIGEST), proposed);
}

#[test]
fn entropy_and_begin_output_failures_never_publish_a_proposal() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    let mut buffers = command(BEGIN);
    let frame = Frame {
        service: super::super::ID,
        tag: 2,
        opcode: 0,
        parameter: 0,
        data: MUTATION_BYTES as u32,
    };
    let mut broken_entropy = |_: &mut [u8]| Err(refuse!("entropy unavailable"));
    assert!(
        policy
            .request(frame, &mut buffers, &mut store, &mut broken_entropy)
            .is_err()
    );
    assert!(buffers.output.is_empty());
    assert!(unproposed(&mut policy, &mut store));
    let mut buffers = command(BEGIN);
    buffers.fail_output = true;
    assert!(ask(&mut policy, &mut store, &mut buffers).is_err());
    assert!(unproposed(&mut policy, &mut store));
    // Withdrawn durably too: nothing comes back after a power cycle.
    assert_eq!(store.proposal(PolicyNonce::Recovery), Ok(None));
    let mut store = Nonces::open(&roots(), store.into_backend()).unwrap();
    assert!(unproposed(&mut policy, &mut store));
    success(&mut policy, &mut store, BEGIN);
}

/// The guest holds the digest of the last begin it was answered; a later
/// begin whose answer never arrived leaves that proposal the live one.
#[test]
fn a_begin_whose_reply_fails_leaves_the_answered_proposal_live() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, LOCAL.begin);
    let answered = success(&mut policy, &mut store, LOCAL.proposed);
    let mut other = |bytes: &mut [u8]| -> Result<()> {
        bytes.fill(0x77);
        Ok(())
    };
    let mut failed = command(LOCAL.begin);
    failed.fail_output = true;
    let refused = ask_drawing(&mut policy, &mut store, &mut failed, &mut other).unwrap_err();
    assert!(refused.answer.is_some());
    assert_eq!(success(&mut policy, &mut store, LOCAL.proposed), answered);
    let mut store = Nonces::open(&roots(), store.into_backend()).unwrap();
    assert_eq!(success(&mut policy, &mut store, LOCAL.proposed), answered);
    success(&mut policy, &mut store, LOCAL.end);
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), answered);
}

/// The first blessed local nonce is drawn before it is written: a failed
/// draw wrote nothing, so it is answered and the next ask draws again.
#[test]
fn a_blessing_whose_draw_fails_is_answered_and_writes_nothing() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    let generation = store.generation().unwrap();
    let mut broken = |_: &mut [u8]| Err(refuse!("entropy unavailable"));
    let mut buffers = command(LOCAL.blessed);
    let refused = ask_drawing(&mut policy, &mut store, &mut buffers, &mut broken).unwrap_err();
    assert!(refused.answer.is_some());
    assert!(buffers.output.is_empty());
    assert_eq!(store.generation(), Ok(generation));
    assert_eq!(store.policy_nonce(PolicyNonce::MacOs), Ok(None));
    success(&mut policy, &mut store, LOCAL.blessed);
}

/// A software update's proposals survive a Stela power-off inside the
/// update, as on a Mac, whose prepared update survives a restart: the
/// resume after a reboot failed with MSU_ERR_BOOTPOLICY_NONCES_CHANGED
/// (67) when they did not.
#[test]
fn a_live_proposal_survives_a_power_cycle_and_commits_after_it() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, LOCAL.begin);
    success(&mut policy, &mut store, START_INTERRUPTIBLE);
    let local = success(&mut policy, &mut store, LOCAL.proposed);
    success(&mut policy, &mut store, BEGIN);
    let recovery = success(&mut policy, &mut store, PROPOSED_DIGEST);
    // Power off: a new store over the same backend and a new service.
    let mut store = Nonces::open(&roots(), store.into_backend()).unwrap();
    let mut policy = BootPolicy::default();
    assert_eq!(success(&mut policy, &mut store, LOCAL.proposed), local);
    assert_eq!(success(&mut policy, &mut store, PROPOSED_DIGEST), recovery);
    assert_eq!(
        policy.nonces.proposed_local(&store).unwrap()[..],
        local[HEADER_BYTES..]
    );
    success(&mut policy, &mut store, END);
    success(&mut policy, &mut store, STOP_INTERRUPTIBLE);
    success(&mut policy, &mut store, LOCAL.end);
    let mut store = Nonces::open(&roots(), store.into_backend()).unwrap();
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), local);
    assert_eq!(success(&mut policy, &mut store, BLESSED_DIGEST), recovery);
    assert!(ask(&mut policy, &mut store, &mut command(LOCAL.proposed)).is_err());
}

/// An update that never reached its end leaves its durable proposal, and
/// macOS's next attempt begins again: the new begin supersedes it, and only
/// the new proposal commits (a prepare failed with MSU 1260 when a
/// second begin was refused).
#[test]
fn a_new_begin_supersedes_an_abandoned_durable_proposal() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, LOCAL.begin);
    let abandoned = success(&mut policy, &mut store, LOCAL.proposed);
    // The failed attempt's power cycle, then the next attempt.
    let mut store = Nonces::open(&roots(), store.into_backend()).unwrap();
    let mut policy = BootPolicy::default();
    // The next attempt's begin draws a different nonce.
    let mut fresh = |bytes: &mut [u8]| -> Result<()> {
        bytes.fill(0x77);
        Ok(())
    };
    let mut buffers = command(LOCAL.begin);
    let frame = Frame {
        service: super::super::ID,
        tag: 2,
        opcode: 0,
        parameter: 0,
        data: buffers.input.len() as u32,
    };
    policy
        .request(frame, &mut buffers, &mut store, &mut fresh)
        .unwrap();
    let next = success(&mut policy, &mut store, LOCAL.proposed);
    assert_ne!(next, abandoned);
    success(&mut policy, &mut store, LOCAL.end);
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), next);
}

#[test]
fn a_commit_or_erase_between_power_cycles_still_ends_the_proposal() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, BEGIN);
    store
        .commit_policy_nonce(PolicyNonce::Recovery, [9; 32])
        .unwrap();
    let mut store = Nonces::open(&roots(), store.into_backend()).unwrap();
    let mut policy = BootPolicy::default();
    assert_eq!(
        success(&mut policy, &mut store, PROPOSED_DIGEST),
        success(&mut policy, &mut store, BLESSED_DIGEST)
    );
    // Ending a recoveryOS update with no proposal commits nothing (patchd's
    // danger zone ends one it found blessed).
    assert_eq!(success(&mut policy, &mut store, END).len(), HEADER_BYTES);
    assert_eq!(store.policy_nonce(PolicyNonce::Recovery), Ok(Some([9; 32])));
    success(&mut policy, &mut store, LOCAL.begin);
    store.erase().unwrap();
    let mut store = Nonces::open(&roots(), store.into_backend()).unwrap();
    assert!(ask(&mut policy, &mut store, &mut command(LOCAL.proposed)).is_err());
    assert!(ask(&mut policy, &mut store, &mut command(START_INTERRUPTIBLE)).is_err());
    assert!(ask(&mut policy, &mut store, &mut command(LOCAL.end)).is_err());
    assert_eq!(store.policy_nonce(PolicyNonce::MacOs), Ok(None));
    success(&mut policy, &mut store, LOCAL.begin);
}

/// An erase withdraws the proposal in its own write: what `end` then finds
/// is no proposal at all, not a stale one.
#[test]
fn an_intervening_erase_withdraws_the_proposal_and_end_then_refuses() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, BEGIN);
    store.erase().unwrap();
    let generation = store.generation().unwrap();
    assert!(unproposed(&mut policy, &mut store));
    // Nothing proposed and nothing committed: there is no update to end.
    let refused = ask(&mut policy, &mut store, &mut command(END)).unwrap_err();
    assert!(refused.answer.is_some());
    assert_eq!(store.generation(), Ok(generation));
    assert_eq!(store.policy_nonce(PolicyNonce::Recovery), Ok(None));
    success(&mut policy, &mut store, BEGIN);
}

/// This Stela withdraws a proposal in the same write as any commit, reset
/// or erase of its nonce, so it never holds a stale one. A store written
/// under another rule can: its proposal from before the nonce's last commit
/// answers nothing, and `end` spends it instead of committing it.
#[test]
fn a_proposal_from_before_its_nonces_last_commit_is_refused_and_spent() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, LOCAL.begin);
    success(&mut policy, &mut store, LOCAL.end);
    let blessed = success(&mut policy, &mut store, LOCAL.blessed);
    let epoch = store.policy_epoch(PolicyNonce::MacOs).unwrap();
    store
        .propose_made(PolicyNonce::MacOs, epoch - 1, [9; 32])
        .unwrap();
    let mut store = Nonces::open(&roots(), store.into_backend()).unwrap();
    assert!(policy.nonces.proposed_local(&store).is_err());
    for op in [LOCAL.proposed, START_INTERRUPTIBLE, STOP_INTERRUPTIBLE] {
        let refused = ask(&mut policy, &mut store, &mut command(op)).unwrap_err();
        assert!(refused.answer.is_some());
    }
    let generation = store.generation().unwrap();
    let refused = ask(&mut policy, &mut store, &mut command(LOCAL.end)).unwrap_err();
    assert!(refused.answer.is_some());
    assert_eq!(store.generation(), Ok(generation + 1));
    assert_eq!(store.proposal(PolicyNonce::MacOs), Ok(None));
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), blessed);
    success(&mut policy, &mut store, LOCAL.begin);
}

#[test]
fn xart_writes_leave_a_live_proposal_committable() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, BEGIN);
    let proposed = success(&mut policy, &mut store, PROPOSED_DIGEST);
    store.generate(0, &mut entropy).unwrap();
    store.commit_firmware([7; 48]).unwrap();
    store.commit_ap_slot(0, [8; 48]).unwrap();
    assert_eq!(success(&mut policy, &mut store, PROPOSED_DIGEST), proposed);
    success(&mut policy, &mut store, END);
    assert_eq!(success(&mut policy, &mut store, BLESSED_DIGEST), proposed);
}

/// The 26B123 software update order: begin, the interruptible window around
/// its download and personalization (which generates the SEP nonce), end.
#[test]
fn a_software_update_commits_its_local_proposal_across_the_interruptible_window() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    // Asked before begin, with no update in progress: refused, as on 26B123.
    assert!(ask(&mut policy, &mut store, &mut command(LOCAL.proposed)).is_err());
    success(&mut policy, &mut store, LOCAL.begin);
    let generation = store.generation().unwrap();
    assert_eq!(
        success(&mut policy, &mut store, START_INTERRUPTIBLE).len(),
        HEADER_BYTES
    );
    assert_eq!(store.generation(), Ok(generation));
    let proposed = success(&mut policy, &mut store, LOCAL.proposed);
    store.generate(0, &mut entropy).unwrap();
    assert_eq!(
        success(&mut policy, &mut store, STOP_INTERRUPTIBLE).len(),
        HEADER_BYTES
    );
    success(&mut policy, &mut store, LOCAL.end);
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), proposed);
    assert_eq!(store.policy_nonce(PolicyNonce::Recovery), Ok(None));
}

#[test]
fn the_interruptible_window_needs_a_live_local_proposal_and_an_empty_body() {
    for op in [START_INTERRUPTIBLE, STOP_INTERRUPTIBLE] {
        let mut policy = BootPolicy::default();
        let mut store = store();
        // No proposal, or only a recoveryOS one.
        assert!(ask(&mut policy, &mut store, &mut command(op)).is_err());
        success(&mut policy, &mut store, BEGIN);
        let refused = ask(&mut policy, &mut store, &mut command(op)).unwrap_err();
        assert!(refused.answer.is_some());
        success(&mut policy, &mut store, LOCAL.begin);
        // A body, or a bare header.
        let mut body = command(op);
        body.input[HEADER_BYTES] = 1;
        assert!(ask(&mut policy, &mut store, &mut body).is_err());
        let mut short = command(op);
        short.input.truncate(HEADER_BYTES);
        assert!(ask(&mut policy, &mut store, &mut short).is_err());
        // A failed reply changes nothing.
        let mut failed = command(op);
        failed.fail_output = true;
        assert!(ask(&mut policy, &mut store, &mut failed).is_err());
        success(&mut policy, &mut store, op);
        // A proposal an erase withdrew.
        store.erase().unwrap();
        assert!(ask(&mut policy, &mut store, &mut command(op)).is_err());
        assert!(ask(&mut policy, &mut store, &mut command(LOCAL.end)).is_err());
        assert_eq!(store.policy_nonce(PolicyNonce::MacOs), Ok(None));
        success(&mut policy, &mut store, LOCAL.begin);
    }
}

#[test]
fn successful_commit_with_failed_output_is_not_answered_or_replayed() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, BEGIN);
    let proposed = success(&mut policy, &mut store, PROPOSED_DIGEST);
    let mut buffers = command(END);
    buffers.fail_output = true;
    let refusal = ask(&mut policy, &mut store, &mut buffers).unwrap_err();
    assert!(refusal.answer.is_none());
    assert_eq!(success(&mut policy, &mut store, BLESSED_DIGEST), proposed);
    let generation = store.generation().unwrap();
    assert_eq!(success(&mut policy, &mut store, END).len(), HEADER_BYTES);
    assert_eq!(store.generation(), Ok(generation));
}

#[test]
fn reset_cancels_a_live_proposal_and_failed_reset_output_never_acknowledges() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, BEGIN);
    let mut buffers = command(RESET);
    buffers.fail_output = true;
    assert!(
        ask(&mut policy, &mut store, &mut buffers)
            .unwrap_err()
            .answer
            .is_none()
    );
    assert_eq!(store.policy_nonce(PolicyNonce::Recovery), Ok(None));
    assert!(unproposed(&mut policy, &mut store));
    assert!(
        ask(&mut policy, &mut store, &mut command(END))
            .unwrap_err()
            .answer
            .is_some()
    );
    assert_eq!(store.policy_nonce(PolicyNonce::Recovery), Ok(None));
    success(&mut policy, &mut store, BEGIN);
}

struct Uncertain {
    inner: Volatile,
    fail: Rc<Cell<bool>>,
}
impl Backend for Uncertain {
    fn load(&mut self) -> Result<Option<Head>> {
        self.inner.load()
    }
    fn commit(&mut self, expected: u64, next: Head) -> Result<()> {
        self.inner.commit(expected, next)?;
        if self.fail.get() {
            Err(refuse!("commit acknowledgement lost"))
        } else {
            Ok(())
        }
    }
}

#[test]
fn uncertain_end_or_reset_poison_the_shared_store_without_an_acknowledgement() {
    for op in [END, RESET] {
        let fail = Rc::new(Cell::new(false));
        let mut store = Nonces::provision(
            &roots(),
            Uncertain {
                inner: Volatile::default(),
                fail: fail.clone(),
            },
        )
        .unwrap();
        let mut policy = BootPolicy::default();
        success(&mut policy, &mut store, BEGIN);
        let proposed = success(&mut policy, &mut store, PROPOSED_DIGEST);
        fail.set(true);
        let refusal = ask(&mut policy, &mut store, &mut command(op)).unwrap_err();
        assert!(refusal.answer.is_none());
        assert!(store.generation().is_err());
        // A later mutation refuses before any write of its own: it changed
        // nothing and is answered.
        for later in [BEGIN, RESET] {
            let refused = ask(&mut policy, &mut store, &mut command(later)).unwrap_err();
            assert!(refused.answer.is_some());
        }
        fail.set(false);
        let mut reopened = Nonces::open(&roots(), store.into_backend()).unwrap();
        if op == END {
            assert_eq!(
                success(&mut BootPolicy::default(), &mut reopened, BLESSED_DIGEST),
                proposed
            );
        } else {
            assert_eq!(reopened.policy_nonce(PolicyNonce::Recovery), Ok(None));
        }
    }
}

#[test]
fn only_the_first_recovery_proposal_takes_the_staged_nonce() {
    use sha2::{Digest, Sha384};
    let staged = [0x3c; 32];
    let mut drawn = [0; 32];
    entropy(&mut drawn).unwrap();
    let mut policy = BootPolicy::default();
    policy.set_first_recovery_nonce(staged);
    let mut store = store();
    // The local nonce never takes it.
    success(&mut policy, &mut store, LOCAL.begin);
    assert_eq!(
        success(&mut policy, &mut store, LOCAL.proposed)[HEADER_BYTES..],
        Sha384::digest(drawn)[..]
    );
    success(&mut policy, &mut store, LOCAL.reset);
    // A begin whose reply fails proposes nothing and keeps it.
    let mut failed = command(BEGIN);
    failed.fail_output = true;
    assert!(ask(&mut policy, &mut store, &mut failed).is_err());
    success(&mut policy, &mut store, BEGIN);
    assert_eq!(
        success(&mut policy, &mut store, PROPOSED_DIGEST)[HEADER_BYTES..],
        Sha384::digest(staged)[..]
    );
    success(&mut policy, &mut store, END);
    assert_eq!(store.policy_nonce(PolicyNonce::Recovery), Ok(Some(staged)));
    // Every later proposal is drawn.
    success(&mut policy, &mut store, BEGIN);
    assert_eq!(
        success(&mut policy, &mut store, PROPOSED_DIGEST)[HEADER_BYTES..],
        Sha384::digest(drawn)[..]
    );
}

/// A store an install left without a blessed local nonce draws one the
/// first time it is asked, once, durably, and the recoveryOS nonce never.
#[test]
fn the_first_blessed_local_digest_draws_and_keeps_a_nonce() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    assert_eq!(store.policy_nonce(PolicyNonce::MacOs), Ok(None));
    let first = success(&mut policy, &mut store, LOCAL.blessed);
    assert_eq!(first.len(), DIGEST_REPLY_BYTES);
    let committed = store.policy_nonce(PolicyNonce::MacOs).unwrap().unwrap();
    use sha2::{Digest, Sha384};
    assert_eq!(first[HEADER_BYTES..], Sha384::digest(committed)[..]);
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), first);
    let mut reopened = Nonces::open(&roots(), store.into_backend()).unwrap();
    assert_eq!(
        success(&mut BootPolicy::default(), &mut reopened, LOCAL.blessed),
        first
    );
    assert!(ask(&mut policy, &mut reopened, &mut command(BLESSED_DIGEST)).is_err());
    assert_eq!(reopened.policy_nonce(PolicyNonce::Recovery), Ok(None));
}

/// Software Update asks for the blessed digest inside its own update: the
/// drawn nonce does not stale the proposal, which then replaces it.
#[test]
fn a_drawn_blessed_nonce_leaves_a_live_proposal_committable() {
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, LOCAL.begin);
    success(&mut policy, &mut store, START_INTERRUPTIBLE);
    let proposed = success(&mut policy, &mut store, LOCAL.proposed);
    success(&mut policy, &mut store, LOCAL.blessed);
    let generation = store.generation().unwrap();
    assert!(store.policy_nonce(PolicyNonce::MacOs).unwrap().is_some());
    success(&mut policy, &mut store, STOP_INTERRUPTIBLE);
    success(&mut policy, &mut store, LOCAL.end);
    assert_eq!(store.generation(), Ok(generation + 1));
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), proposed);
}

#[test]
fn a_blessing_whose_commit_is_uncertain_is_never_answered() {
    let fail = Rc::new(Cell::new(false));
    let mut store = Nonces::provision(
        &roots(),
        Uncertain {
            inner: Volatile::default(),
            fail: fail.clone(),
        },
    )
    .unwrap();
    fail.set(true);
    let mut buffers = command(LOCAL.blessed);
    let refusal = ask(&mut BootPolicy::default(), &mut store, &mut buffers).unwrap_err();
    assert!(refusal.answer.is_none());
    assert!(buffers.output.is_empty());
    assert!(store.generation().is_err());
}

#[test]
fn ending_the_recovery_update_leaves_the_local_proposal_live() {
    // A software update's apply ends its recoveryOS nonce update while its
    // local one is still open, then asks the local proposed digest for the
    // splat ticket's verification and ends the local update.
    let mut policy = BootPolicy::default();
    let mut store = store();
    success(&mut policy, &mut store, LOCAL.begin);
    let proposed = success(&mut policy, &mut store, LOCAL.proposed);
    success(&mut policy, &mut store, RECOVERY.begin);
    let recovery = success(&mut policy, &mut store, RECOVERY.proposed);
    success(&mut policy, &mut store, RECOVERY.end);
    assert_eq!(success(&mut policy, &mut store, RECOVERY.blessed), recovery);
    assert_eq!(success(&mut policy, &mut store, LOCAL.proposed), proposed);
    success(&mut policy, &mut store, LOCAL.end);
    assert_eq!(success(&mut policy, &mut store, LOCAL.blessed), proposed);
    // The other way round too; an erase still withdraws both.
    success(&mut policy, &mut store, RECOVERY.begin);
    success(&mut policy, &mut store, LOCAL.begin);
    success(&mut policy, &mut store, LOCAL.end);
    success(&mut policy, &mut store, RECOVERY.end);
    success(&mut policy, &mut store, LOCAL.begin);
    success(&mut policy, &mut store, RECOVERY.begin);
    store.erase().unwrap();
    assert!(ask(&mut policy, &mut store, &mut command(LOCAL.proposed)).is_err());
    // No recoveryOS proposal and none committed: patchd's question still
    // has an answer.
    assert!(unproposed(&mut policy, &mut store));
}

use super::super::{ACM_REFUSED, BootPolicy, ID, NOT_SUPPORTED, TAG};
use super::*;
use crate::sep::{keys::Roots, store::Volatile};
use core::sync::atomic::{AtomicU8, Ordering};

mod update;

struct Buffers {
    input: Vec<u8>,
    output: Vec<u8>,
}

impl Payload for Buffers {
    fn input(&mut self, bytes: &mut [u8]) -> Result<()> {
        if self.input.len() < bytes.len() {
            return Err(refuse!("short input"));
        }
        let rest = self.input.split_off(bytes.len());
        bytes.copy_from_slice(&self.input);
        self.input = rest;
        Ok(())
    }
    fn output(&mut self, bytes: &[u8]) -> Result<()> {
        self.output = bytes.to_vec();
        Ok(())
    }
}

fn store() -> Nonces<Volatile> {
    let roots = Roots::provisioned([7; 32], [8; 32], 0xbeef_0001).unwrap();
    Nonces::provision(&roots, Volatile::default()).unwrap()
}

/// A different nonce for every update.
fn entropy(bytes: &mut [u8]) -> Result<()> {
    static NEXT: AtomicU8 = AtomicU8::new(1);
    bytes.fill(NEXT.fetch_add(1, Ordering::Relaxed));
    Ok(())
}

fn ask(
    policy: &mut BootPolicy,
    store: &mut Nonces<Volatile>,
    input: Vec<u8>,
) -> (core::result::Result<Frame, Refusal>, Vec<u8>) {
    let frame = Frame {
        service: ID,
        tag: TAG,
        opcode: 0,
        parameter: 0,
        data: input.len() as u32,
    };
    let mut buffers = Buffers {
        input,
        output: Vec::new(),
    };
    let reply = policy.request(frame, &mut buffers, store, &mut entropy);
    (reply, buffers.output)
}

fn header(command: u32) -> Vec<u8> {
    let mut bytes = vec![0; HEADER_BYTES];
    bytes[..4].copy_from_slice(b"hcPB");
    bytes[4..8].copy_from_slice(&command.to_le_bytes());
    bytes
}

fn context(tag: u8, value: &[u8]) -> Vec<u8> {
    der::encode(CONTEXT | tag, value)
}

/// A request as libbootpolicy lays it out, with `fields` in order.
fn encoded(command: u32, fields: &[Vec<u8>]) -> Vec<u8> {
    let encoded = fields.concat();
    let mut bytes = header(command);
    bytes.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
    bytes.extend(encoded);
    bytes
}

const GROUP: [u8; UUID_BYTES] = [9; UUID_BYTES];

fn paired_request(boot_policy: u8) -> Vec<u8> {
    encoded(
        CREATE_PAIRED,
        &[
            context(FORMAT as u8, &[1]),
            context(OS_MANIFEST as u8, b"manifest"),
            context(VOLUME_GROUP as u8, &GROUP),
            context(BOOT_POLICY as u8, &[boot_policy]),
            context(AUTHORIZATION as u8, &[]),
        ],
    )
}

fn macos_request(paired: &[u8], splat: bool, boot_policy: u8) -> Vec<u8> {
    let mut fields = vec![
        context(FORMAT as u8, &[1]),
        context(OS_MANIFEST as u8, b"manifest"),
    ];
    if splat {
        fields.push(context(SPLAT_MANIFEST as u8, b"splat"));
    }
    fields.extend([
        context(PAIRED_POLICY as u8, paired),
        context(VOLUME_GROUP as u8, &GROUP),
        context(BOOT_POLICY as u8, &[boot_policy]),
        context(AUTHORIZATION as u8, &[]),
    ]);
    encoded(if splat { CREATE_WITH_SPLAT } else { CREATE }, &fields)
}

/// The policy file and nonce digest of a successful reply.
fn created(reply: &[u8]) -> (Vec<u8>, [u8; DIGEST_BYTES]) {
    assert_eq!(reply[..4], *b"hrPB");
    assert_eq!(reply[4..8], SUCCESS.to_le_bytes());
    let length = u32::from_le_bytes(reply[32..36].try_into().unwrap()) as usize;
    assert_eq!(reply.len(), 36 + length);
    let mut cursor = Cursor(&reply[36..]);
    let file = cursor.next_element().unwrap();
    assert_eq!((file.class, file.tag), (2, 7));
    let nonce = cursor.next_element().unwrap();
    assert_eq!((nonce.class, nonce.tag), (2, 6));
    cursor.end().unwrap();
    (file.value.to_vec(), nonce.value.try_into().unwrap())
}

fn mutation(command: u32) -> Vec<u8> {
    let mut bytes = header(command);
    bytes.resize(0x124, 0);
    bytes
}

/// Run restored's order up to the paired policy.
fn begun(policy: &mut BootPolicy, store: &mut Nonces<Volatile>) -> (Vec<u8>, [u8; DIGEST_BYTES]) {
    assert!(ask(policy, store, mutation(2)).0.is_ok());
    let (reply, output) = ask(policy, store, paired_request(1));
    assert_eq!(reply.unwrap().data as usize, output.len());
    created(&output)
}

#[test]
fn restoreds_order_signs_both_policies_under_the_proposed_nonce() {
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    let key = PolicyKey::derive(&store.policy_key_seed().unwrap()).unwrap();
    let (paired, nonce) = begun(&mut boot_policy, &mut store);
    let shown = local_policy::verify(&paired, key.public()).unwrap();
    assert_eq!(shown.volume_group, GROUP);
    assert_eq!(shown.nonce, nonce);
    assert_eq!(shown.security, Security::Full);
    assert_eq!(shown.paired, None);
    assert_eq!(
        shown.next_stage,
        <[u8; DIGEST_BYTES]>::from(Sha384::digest(b"manifest"))
    );
    // The local nonce's proposed digest is the one the policy binds.
    let (_, digest) = ask(&mut boot_policy, &mut store, header(11));
    assert_eq!(digest[HEADER_BYTES..], nonce);

    let (reply, output) = ask(
        &mut boot_policy,
        &mut store,
        macos_request(&paired, true, 3),
    );
    assert!(reply.is_ok());
    let (file, macos_nonce) = created(&output);
    assert_eq!(macos_nonce, nonce);
    let macos = local_policy::verify(&file, key.public()).unwrap();
    assert_eq!(macos.security, Security::Permissive);
    assert_eq!(
        macos.splat,
        Some(<[u8; DIGEST_BYTES]>::from(Sha384::digest(b"splat")))
    );
    assert_eq!(
        macos.paired,
        Some(<[u8; DIGEST_BYTES]>::from(Sha384::digest(&paired)))
    );

    // Ending the update makes the proposed digest the blessed one.
    assert!(ask(&mut boot_policy, &mut store, mutation(3)).0.is_ok());
    let (_, blessed) = ask(&mut boot_policy, &mut store, header(14));
    assert_eq!(blessed[HEADER_BYTES..], nonce);
}

#[test]
fn a_macos_policy_without_a_splat_binds_none() {
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    let key = PolicyKey::derive(&store.policy_key_seed().unwrap()).unwrap();
    let (paired, _) = begun(&mut boot_policy, &mut store);
    let (reply, output) = ask(
        &mut boot_policy,
        &mut store,
        macos_request(&paired, false, 1),
    );
    assert!(reply.is_ok());
    let macos = local_policy::verify(&created(&output).0, key.public()).unwrap();
    assert_eq!(macos.splat, None);
    assert_eq!(macos.security, Security::Full);
}

/// A tag read as libbootpolicy lays it out.
fn read_request(command: u32, file: &[u8], tag: [u8; 4]) -> Vec<u8> {
    let mut bytes = header(command);
    bytes.resize(HEADER_BYTES + READ_BYTES, 0);
    let body = &mut bytes[HEADER_BYTES..];
    body[..4].copy_from_slice(&(file.len() as u32).to_le_bytes());
    body[FILE_AT..FILE_AT + file.len()].copy_from_slice(file);
    body[TAG_AT..TAG_AT + 4].copy_from_slice(&u32::from_be_bytes(tag).to_le_bytes());
    bytes
}

#[test]
fn a_macos_policy_carries_the_machines_kext_grant_and_reads_it_back() {
    let kexts = Kexts {
        approved: [1; DIGEST_BYTES],
        collection: [2; DIGEST_BYTES],
        receipt: [3; DIGEST_BYTES],
    };
    let mut store = store();
    let mut boot_policy = BootPolicy::new(Some(kexts));
    let (paired, _) = begun(&mut boot_policy, &mut store);
    let request = macos_request(&paired, false, 2);
    let (reply, output) = ask(&mut boot_policy, &mut store, request);
    reply.unwrap();
    let (file, _) = created(&output);

    let mut read = |command, file: &[u8], tag: [u8; 4]| {
        let request = read_request(command, file, tag);
        let (reply, output) = ask(&mut boot_policy, &mut store, request);
        assert_eq!(reply.unwrap().data as usize, output.len());
        assert_eq!(output[..4], *b"hrPB");
        let result = u32::from_le_bytes(output[4..8].try_into().unwrap());
        (result, output[HEADER_BYTES..].to_vec())
    };
    assert_eq!(
        read(READ_BOOLEAN, &file, *b"smb2"),
        (SUCCESS, vec![1, 0, 0, 0])
    );
    assert_eq!(
        read(READ_INTEGER, &file, *b"sip0"),
        (SUCCESS, 0x201u64.to_le_bytes().to_vec())
    );
    assert_eq!(
        read(READ_DIGEST, &file, *b"auxp"),
        (SUCCESS, vec![1; DIGEST_BYTES])
    );
    assert_eq!(read(READ_BOOLEAN, &file, *b"love"), (TAG_ABSENT, vec![]));
    // The paired recoveryOS policy grants nothing.
    assert_eq!(read(READ_BOOLEAN, &paired, *b"smb2"), (TAG_ABSENT, vec![]));
    assert_eq!(read(READ_INTEGER, &paired, *b"sip0"), (TAG_ABSENT, vec![]));
}

#[test]
fn a_tag_read_refuses_a_policy_of_another_machine() {
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    let key = PolicyKey::derive(&[1; 32]).unwrap();
    let foreign = key.sign(&Policy {
        volume_group: GROUP,
        next_stage: [1; DIGEST_BYTES],
        nonce: [2; DIGEST_BYTES],
        splat: None,
        paired: None,
        security: Security::Full,
        kexts: None,
    });
    let request = read_request(READ_DIGEST, &foreign, *b"nsih");
    refused(&mut boot_policy, &mut store, request);
    let mut oversized = header(READ_BOOLEAN);
    oversized.resize(HEADER_BYTES + READ_BYTES, 0);
    oversized[HEADER_BYTES..HEADER_BYTES + 4].copy_from_slice(&0x4001u32.to_le_bytes());
    refused(&mut boot_policy, &mut store, oversized);
}

fn refused(boot_policy: &mut BootPolicy, store: &mut Nonces<Volatile>, input: Vec<u8>) {
    refused_with(NOT_SUPPORTED, boot_policy, store, input);
}

/// Refused for its ACM, which the update brain forgives at a prepare.
fn denied(boot_policy: &mut BootPolicy, store: &mut Nonces<Volatile>, input: Vec<u8>) {
    refused_with(ACM_REFUSED, boot_policy, store, input);
}

fn refused_with(
    result: u32,
    boot_policy: &mut BootPolicy,
    store: &mut Nonces<Volatile>,
    input: Vec<u8>,
) {
    let (reply, output) = ask(boot_policy, store, input);
    let answer = reply.unwrap_err().answer.unwrap();
    assert_eq!(answer.frame.data as usize, HEADER_BYTES);
    assert_eq!(answer.output, reply_header(result));
    assert!(output.is_empty());
}

#[test]
fn a_policy_needs_a_local_nonce_update_in_progress() {
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    refused(&mut boot_policy, &mut store, paired_request(1));
    // A recoveryOS nonce update is not a local one.
    assert!(ask(&mut boot_policy, &mut store, mutation(8)).0.is_ok());
    refused(&mut boot_policy, &mut store, paired_request(1));
}

#[test]
fn a_macos_policy_refuses_a_paired_policy_that_is_not_this_updates() {
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    let (paired, _) = begun(&mut boot_policy, &mut store);
    // Not a policy, and altered.
    let mut altered = paired.clone();
    *altered.last_mut().unwrap() ^= 1;
    for shown in [b"forged".to_vec(), altered] {
        refused(
            &mut boot_policy,
            &mut store,
            macos_request(&shown, false, 1),
        );
    }
    // One of an earlier nonce update.
    assert!(ask(&mut boot_policy, &mut store, mutation(4)).0.is_ok());
    assert!(ask(&mut boot_policy, &mut store, mutation(2)).0.is_ok());
    refused(
        &mut boot_policy,
        &mut store,
        macos_request(&paired, false, 1),
    );
}

#[test]
fn requests_outside_the_recovered_shape_refuse() {
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    begun(&mut boot_policy, &mut store);
    let field = |tag: usize, value: &[u8]| context(tag as u8, value);
    let good = [
        field(FORMAT, &[1]),
        field(OS_MANIFEST, b"manifest"),
        field(VOLUME_GROUP, &GROUP),
        field(BOOT_POLICY, &[1]),
        field(AUTHORIZATION, &[]),
    ];
    let with = |at: usize, value: Vec<u8>| {
        let mut fields = good.to_vec();
        fields[at] = value;
        encoded(CREATE_PAIRED, &fields)
    };
    // The DER's length, a format, a Permissive paired policy, a short
    // UUID, a repeated field, an unknown field and a constructed one.
    let mut wrong_length = encoded(CREATE_PAIRED, &good);
    wrong_length[32] += 1;
    for input in [
        wrong_length,
        with(0, field(FORMAT, &[2])),
        with(3, field(BOOT_POLICY, &[3])),
        with(2, field(VOLUME_GROUP, &[1; 15])),
        with(1, field(FORMAT, &[1])),
        encoded(CREATE_PAIRED, &[good.concat(), field(9, &[])]),
        encoded(CREATE_PAIRED, &[good.concat(), der::encode(0xa9, &[])]),
    ] {
        refused(&mut boot_policy, &mut store, input);
    }
    // A malformed ACM is refused as one never verified.
    let acm = with(4, field(AUTHORIZATION, &[1]));
    denied(&mut boot_policy, &mut store, acm);
}

/// A request as `request` builds it, with `authorization` as its [5].
fn authorized(request: Vec<u8>, authorization: &[u8]) -> Vec<u8> {
    let empty = context(AUTHORIZATION as u8, &[]);
    let at = request
        .windows(empty.len())
        .rposition(|window| window == empty)
        .unwrap();
    let mut fields = request[HEADER_BYTES + LENGTH_BYTES..at].to_vec();
    fields.extend(context(AUTHORIZATION as u8, authorization));
    fields.extend_from_slice(&request[at + empty.len()..]);
    let command = u32::from_le_bytes(request[4..8].try_into().unwrap());
    encoded(command, &[fields])
}

const OWNER: [u8; 16] = [0x5a; 16];

/// The 26B123 software update's order: the paired and macOS policies under
/// the ACM context the owner's passcode was verified for.
#[test]
fn a_software_update_signs_under_an_owner_verified_acm_context() {
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    let key = PolicyKey::derive(&store.policy_key_seed().unwrap()).unwrap();
    boot_policy.set_owner_contexts(&[[1; 16], OWNER]);
    assert!(ask(&mut boot_policy, &mut store, mutation(2)).0.is_ok());
    let (reply, output) = ask(
        &mut boot_policy,
        &mut store,
        authorized(paired_request(1), &OWNER),
    );
    reply.unwrap();
    let (paired, nonce) = created(&output);
    let request = authorized(macos_request(&paired, true, 1), &OWNER);
    let (reply, output) = ask(&mut boot_policy, &mut store, request);
    reply.unwrap();
    let (file, macos_nonce) = created(&output);
    assert_eq!(macos_nonce, nonce);
    let macos = local_policy::verify(&file, key.public()).unwrap();
    assert_eq!(macos.security, Security::Full);
    assert_eq!(
        macos.paired,
        Some(<[u8; DIGEST_BYTES]>::from(Sha384::digest(&paired)))
    );
}

#[test]
fn an_authorization_must_name_an_owner_verified_context_whole() {
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    assert!(ask(&mut boot_policy, &mut store, mutation(2)).0.is_ok());
    // No verified context yet.
    denied(
        &mut boot_policy,
        &mut store,
        authorized(paired_request(1), &OWNER),
    );
    boot_policy.set_owner_contexts(&[OWNER]);
    let mut other = OWNER;
    other[15] ^= 1;
    let mut longer = OWNER.to_vec();
    longer.push(0);
    for authorization in [&other[..], &OWNER[..15], &longer[..]] {
        denied(
            &mut boot_policy,
            &mut store,
            authorized(paired_request(1), authorization),
        );
    }
    // A context the keystore no longer keeps.
    boot_policy.set_owner_contexts(&[]);
    denied(
        &mut boot_policy,
        &mut store,
        authorized(paired_request(1), &OWNER),
    );
    // Unauthorized, as restored asks, still signs.
    assert!(
        ask(&mut boot_policy, &mut store, paired_request(1))
            .0
            .is_ok()
    );
}

/// A renewal as `__update_local_policy_for_new_local_nonce` lays it out.
fn renewal(file: &[u8], acm: &[u8]) -> Vec<u8> {
    let mut bytes = header(RENEW);
    bytes.resize(RENEW_BYTES, 0);
    bytes[0x20..0x22].copy_from_slice(&(file.len() as u16).to_le_bytes());
    bytes[0x28..0x28 + file.len()].copy_from_slice(file);
    bytes[0x4028..0x402a].copy_from_slice(&(acm.len() as u16).to_le_bytes());
    bytes[0x402a..0x402a + acm.len()].copy_from_slice(acm);
    bytes
}

/// The renewed file of a successful renewal reply.
fn renewed(reply: &[u8]) -> Vec<u8> {
    assert_eq!(reply.len(), RENEW_REPLY_BYTES);
    assert_eq!(reply[..HEADER_BYTES], reply_header(SUCCESS));
    let length = usize::from(u16::from_le_bytes([reply[0x20], reply[0x21]]));
    reply[0x22..0x22 + length].to_vec()
}

#[test]
fn a_software_update_renews_a_blessed_policy_for_its_proposed_nonce() {
    const OWNER: [u8; 16] = [0x77; 16];
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    boot_policy.set_owner_contexts(&[OWNER]);
    let key = PolicyKey::derive(&store.policy_key_seed().unwrap()).unwrap();
    // One update signs the paired policy and blesses its nonce.
    let (paired, blessed) = begun(&mut boot_policy, &mut store);
    assert!(ask(&mut boot_policy, &mut store, mutation(3)).0.is_ok());
    // The next update renews it for the nonce it proposes.
    assert!(ask(&mut boot_policy, &mut store, mutation(2)).0.is_ok());
    let (_, proposed) = ask(&mut boot_policy, &mut store, header(11));
    let proposed: [u8; DIGEST_BYTES] = proposed[HEADER_BYTES..].try_into().unwrap();
    assert_ne!(proposed, blessed);
    let (reply, output) = ask(&mut boot_policy, &mut store, renewal(&paired, &OWNER));
    assert_eq!(reply.unwrap().data as usize, RENEW_REPLY_BYTES);
    let shown = local_policy::verify(&paired, key.public()).unwrap();
    let file = renewed(&output);
    let renewed = local_policy::verify(&file, key.public()).unwrap();
    assert_eq!(renewed.nonce, proposed);
    assert_eq!(
        Policy {
            nonce: shown.nonce,
            ..renewed
        },
        shown
    );
    // Renewing the renewed policy again keeps it on the proposed nonce.
    let again = renewed_file(&mut boot_policy, &mut store, &file, &OWNER);
    assert_eq!(
        local_policy::verify(&again, key.public()).unwrap().nonce,
        proposed
    );
}

fn renewed_file(
    boot_policy: &mut BootPolicy,
    store: &mut Nonces<Volatile>,
    file: &[u8],
    acm: &[u8],
) -> Vec<u8> {
    let (reply, output) = ask(boot_policy, store, renewal(file, acm));
    assert!(reply.is_ok());
    renewed(&output)
}

#[test]
fn a_renewal_refuses_without_a_proposal_another_nonce_or_owner() {
    const OWNER: [u8; 16] = [0x77; 16];
    let mut store = store();
    let mut boot_policy = BootPolicy::default();
    boot_policy.set_owner_contexts(&[OWNER]);
    let (paired, _) = begun(&mut boot_policy, &mut store);
    // An ACM naming no verified context.
    denied(&mut boot_policy, &mut store, renewal(&paired, &[0x11; 16]));
    // Withdrawn: the local nonce is reset, so no proposal is live.
    assert!(ask(&mut boot_policy, &mut store, mutation(4)).0.is_ok());
    refused(&mut boot_policy, &mut store, renewal(&paired, &OWNER));
    // A new update whose committed nonce is not the one the policy binds.
    assert!(ask(&mut boot_policy, &mut store, mutation(2)).0.is_ok());
    refused(&mut boot_policy, &mut store, renewal(&paired, &OWNER));
    // Another machine's policy, or a short request.
    refused(
        &mut boot_policy,
        &mut store,
        renewal(b"not a policy", &OWNER),
    );
    let mut short = renewal(&paired, &OWNER);
    short.pop();
    refused(&mut boot_policy, &mut store, short);
}

/// A security-mode query as libbootpolicy lays it out.
fn mode_request(file: &[u8]) -> Vec<u8> {
    let mut bytes = header(SECURITY_MODE);
    bytes.resize(HEADER_BYTES + FILE_AT + FILE_BYTES, 0);
    let body = &mut bytes[HEADER_BYTES..];
    body[..4].copy_from_slice(&(file.len() as u32).to_le_bytes());
    body[FILE_AT..FILE_AT + file.len()].copy_from_slice(file);
    bytes
}

#[test]
fn the_security_mode_is_the_one_the_policy_grants() {
    for (boot_policy, mode) in [(1u8, 1u32), (2, 2), (3, 3)] {
        let mut store = store();
        let mut policy = BootPolicy::default();
        let (paired, _) = begun(&mut policy, &mut store);
        let (reply, output) = ask(
            &mut policy,
            &mut store,
            macos_request(&paired, false, boot_policy),
        );
        reply.unwrap();
        let (file, _) = created(&output);
        let (reply, output) = ask(&mut policy, &mut store, mode_request(&file));
        assert_eq!(reply.unwrap().data as usize, MODE_REPLY_BYTES);
        assert_eq!(output.len(), MODE_REPLY_BYTES);
        assert_eq!(output[..4], *b"hrPB");
        assert_eq!(
            u32::from_le_bytes(output[4..8].try_into().unwrap()),
            SUCCESS
        );
        assert_eq!(
            u32::from_le_bytes(output[HEADER_BYTES..].try_into().unwrap()),
            mode
        );
    }
}

#[test]
fn the_security_mode_refuses_another_machines_policy_and_bad_sizes() {
    let mut store = store();
    let mut policy = BootPolicy::default();
    let key = PolicyKey::derive(&[1; 32]).unwrap();
    let foreign = key.sign(&Policy {
        volume_group: GROUP,
        next_stage: [1; DIGEST_BYTES],
        nonce: [2; DIGEST_BYTES],
        splat: None,
        paired: None,
        security: Security::Reduced,
        kexts: None,
    });
    refused(&mut policy, &mut store, mode_request(&foreign));
    let mut short = mode_request(&foreign);
    short.pop();
    refused(&mut policy, &mut store, short);
}

/// The macOS policy to update, bound to the committed nonce, and the paired
/// policy of the update now open.
struct Updating {
    policy: BootPolicy,
    store: Nonces<Volatile>,
    key: PolicyKey,
    /// The blessed macOS policy, with a splat, Reduced Security and kexts.
    current: Vec<u8>,
    paired: Vec<u8>,
    proposed: [u8; DIGEST_BYTES],
}

const KEXTS: Kexts = Kexts {
    approved: [1; DIGEST_BYTES],
    collection: [2; DIGEST_BYTES],
    receipt: [3; DIGEST_BYTES],
};

/// An earlier update committed its macOS policy, and a new one has made its
/// paired policy, as the 27.3.1 prepare had when it sent 0x4f and 0x56.
fn updating() -> Updating {
    let mut store = store();
    let mut policy = BootPolicy::new(Some(KEXTS));
    policy.set_owner_contexts(&[OWNER]);
    let key = PolicyKey::derive(&store.policy_key_seed().unwrap()).unwrap();
    let (paired, _) = begun(&mut policy, &mut store);
    let (reply, output) = ask(&mut policy, &mut store, macos_request(&paired, true, 2));
    reply.unwrap();
    let (current, _) = created(&output);
    assert!(ask(&mut policy, &mut store, mutation(3)).0.is_ok());
    let (paired, proposed) = begun(&mut policy, &mut store);
    Updating {
        policy,
        store,
        key,
        current,
        paired,
        proposed,
    }
}

/// 0x4f as libbootpolicy lays it out.
fn os_update(current: &[u8], manifest: &[u8], paired: &[u8], acm: &[u8]) -> Vec<u8> {
    encoded(
        UPDATE,
        &[
            context(FORMAT as u8, &[1]),
            context(CURRENT_POLICY as u8, current),
            context(OS_MANIFEST as u8, manifest),
            context(PAIRED_POLICY as u8, paired),
            context(AUTHORIZATION as u8, acm),
        ],
    )
}

/// 0x56 as libbootpolicy lays it out.
fn splat_update(current: &[u8], manifest: &[u8], acm: &[u8]) -> Vec<u8> {
    encoded(
        UPDATE_SPLAT,
        &[
            context(FORMAT as u8, &[1]),
            context(CURRENT_POLICY as u8, current),
            context(SPLAT_MANIFEST as u8, manifest),
            context(AUTHORIZATION as u8, acm),
        ],
    )
}

#[test]
fn the_brains_update_order_moves_the_policy_and_keeps_the_rest() {
    let mut at = updating();
    let old = local_policy::verify(&at.current, at.key.public()).unwrap();
    assert_eq!(old.security, Security::Reduced);
    assert_eq!(old.kexts, Some(KEXTS));
    assert_ne!(old.nonce, at.proposed);

    // The probe: /dev/null as the manifest, no ACM. Its success would make
    // the brain skip the splat update.
    let probe = splat_update(&at.current, &[], &[]);
    refused(&mut at.policy, &mut at.store, probe);

    let request = os_update(&at.current, b"new manifest", &at.paired, &OWNER);
    let (reply, output) = ask(&mut at.policy, &mut at.store, request);
    assert_eq!(reply.unwrap().data as usize, output.len());
    let (moved, nonce) = created(&output);
    assert_eq!(nonce, at.proposed);
    assert_eq!(
        local_policy::verify(&moved, at.key.public()).unwrap(),
        Policy {
            next_stage: digest(b"new manifest"),
            paired: Some(digest(&at.paired)),
            nonce: at.proposed,
            ..old.clone()
        }
    );

    // The splat's turn shows the policy just written, the proposed one.
    let request = splat_update(&moved, b"new splat", &OWNER);
    let (reply, output) = ask(&mut at.policy, &mut at.store, request);
    reply.unwrap();
    let (file, nonce) = created(&output);
    assert_eq!(nonce, at.proposed);
    let done = local_policy::verify(&file, at.key.public()).unwrap();
    assert_eq!(
        done,
        Policy {
            next_stage: digest(b"new manifest"),
            splat: Some(digest(b"new splat")),
            paired: Some(digest(&at.paired)),
            nonce: at.proposed,
            ..old
        }
    );

    // Ending the nonce update blesses the digest the file is named for.
    assert!(ask(&mut at.policy, &mut at.store, mutation(3)).0.is_ok());
    let (_, blessed) = ask(&mut at.policy, &mut at.store, header(14));
    assert_eq!(blessed[HEADER_BYTES..], done.nonce);
}

#[test]
fn a_splat_only_update_moves_the_blessed_policy() {
    let mut at = updating();
    let old = local_policy::verify(&at.current, at.key.public()).unwrap();
    let request = splat_update(&at.current, b"new splat", &OWNER);
    let (reply, output) = ask(&mut at.policy, &mut at.store, request);
    reply.unwrap();
    assert_eq!(
        local_policy::verify(&created(&output).0, at.key.public()).unwrap(),
        Policy {
            splat: Some(digest(b"new splat")),
            nonce: at.proposed,
            ..old
        }
    );
}

/// Every refusal answers as an unknown command does, and leaves the update as
/// it was: the good requests still pass after all of them.
#[test]
fn an_update_refuses_what_is_not_this_updates() {
    let mut at = updating();
    let shown = local_policy::verify(&at.current, at.key.public()).unwrap();
    let (good_os, good_splat) = (
        os_update(&at.current, b"m", &at.paired, &OWNER),
        splat_update(&at.current, b"s", &OWNER),
    );
    let foreign = PolicyKey::derive(&[1; 32]).unwrap();
    let mut altered = at.current.clone();
    *altered.last_mut().unwrap() ^= 1;
    let stale = at.key.sign(&Policy {
        nonce: [0xee; DIGEST_BYTES],
        ..shown.clone()
    });
    let mut other = OWNER;
    other[0] ^= 1;
    let mut inputs = Vec::new();
    // The policy to update: none, altered, another machine's, one of another
    // nonce, a recoveryOS one.
    for current in [&[][..], &altered, &foreign.sign(&shown), &stale, &at.paired] {
        inputs.push(os_update(current, b"m", &at.paired, &OWNER));
        inputs.push(splat_update(current, b"s", &OWNER));
    }
    // An empty manifest.
    inputs.push(os_update(&at.current, &[], &at.paired, &OWNER));
    inputs.push(splat_update(&at.current, &[], &OWNER));
    // An ACM no owner's passcode was verified for.
    for acm in [&other[..], &OWNER[..15], &[OWNER, OWNER].concat()] {
        let os = os_update(&at.current, b"m", &at.paired, acm);
        denied(&mut at.policy, &mut at.store, os);
        let splat = splat_update(&at.current, b"s", acm);
        denied(&mut at.policy, &mut at.store, splat);
    }
    // The paired policy: another machine's, of the committed nonce, of
    // another volume group.
    let paired = local_policy::verify(&at.paired, at.key.public()).unwrap();
    for paired in [
        foreign.sign(&paired),
        at.key.sign(&Policy {
            nonce: shown.nonce,
            ..paired.clone()
        }),
        at.key.sign(&Policy {
            volume_group: [8; UUID_BYTES],
            ..paired.clone()
        }),
    ] {
        inputs.push(os_update(&at.current, b"m", &paired, &OWNER));
    }
    // The framing: a wrong length, a cut request, each field left out, one
    // repeated, one of the other command, another format.
    for good in [&good_os, &good_splat] {
        let mut wrong = good.clone();
        wrong[32] ^= 1;
        inputs.push(wrong);
        inputs.push(good[..good.len() - 1].to_vec());
        inputs.push(good[..HEADER_BYTES + 3].to_vec());
        let command = u32::from_le_bytes(good[4..8].try_into().unwrap());
        let mut fields = Vec::new();
        let mut cursor = Cursor(&good[HEADER_BYTES + LENGTH_BYTES..]);
        while !cursor.0.is_empty() {
            fields.push(cursor.next_element().unwrap().encoded.to_vec());
        }
        for left_out in 0..fields.len() {
            let mut fewer = fields.clone();
            fewer.remove(left_out);
            inputs.push(encoded(command, &fewer));
        }
        let extra = if command == UPDATE {
            context(SPLAT_MANIFEST as u8, b"s")
        } else {
            context(OS_MANIFEST as u8, b"m")
        };
        for extra in [fields[1].clone(), extra] {
            inputs.push(encoded(command, &[fields.concat(), extra]));
        }
        fields[0] = context(FORMAT as u8, &[2]);
        inputs.push(encoded(command, &fields));
    }
    for input in inputs {
        refused(&mut at.policy, &mut at.store, input);
    }
    for good in [good_os, good_splat] {
        let (reply, output) = ask(&mut at.policy, &mut at.store, good);
        reply.unwrap();
        assert_eq!(created(&output).1, at.proposed);
    }
}

#[test]
fn an_update_needs_a_local_nonce_update_in_progress() {
    let mut at = updating();
    assert!(ask(&mut at.policy, &mut at.store, mutation(4)).0.is_ok());
    for request in [
        os_update(&at.current, b"m", &at.paired, &OWNER),
        splat_update(&at.current, b"s", &OWNER),
    ] {
        refused(&mut at.policy, &mut at.store, request);
    }
}

/// Cancelling a stashed update (command 4) leaves the blessed policy as it
/// was: its digest still names its file, and the next update moves it.
#[test]
fn the_blessed_policy_outlives_a_cancelled_update() {
    let mut at = updating();
    let held = local_policy::verify(&at.current, at.key.public()).unwrap();
    assert!(ask(&mut at.policy, &mut at.store, mutation(4)).0.is_ok());
    let (_, blessed) = ask(&mut at.policy, &mut at.store, header(14));
    assert_eq!(blessed[HEADER_BYTES..], held.nonce);
    let (paired, proposed) = begun(&mut at.policy, &mut at.store);
    for request in [
        os_update(&at.current, b"m", &paired, &OWNER),
        splat_update(&at.current, b"s", &OWNER),
    ] {
        let (reply, output) = ask(&mut at.policy, &mut at.store, request);
        reply.unwrap();
        assert_eq!(created(&output).1, proposed);
    }
}

/// The brain asks for a kcOS token (0x32, laid out as a renewal) after it
/// updated a policy with `auxp`. A success would move the stop from the
/// prepare into the new system (`super::super::CREATE_KCOS_TOKEN`), so even
/// this update's own policy under the owner's ACM is refused.
#[test]
fn a_kcos_token_is_refused_for_this_updates_policy_and_owner() {
    let mut at = updating();
    let request = os_update(&at.current, b"m", &at.paired, &OWNER);
    let (reply, output) = ask(&mut at.policy, &mut at.store, request);
    reply.unwrap();
    let (moved, _) = created(&output);
    let shown = local_policy::verify(&moved, at.key.public()).unwrap();
    assert!(shown.paired.is_some());
    let before = at.store.generation().unwrap();
    for file in [&moved, &at.current] {
        // The same request is good as a renewal.
        let renewal = renewal(file, &OWNER);
        let mut token = renewal.clone();
        token[4..8].copy_from_slice(&0x32u32.to_le_bytes());
        refused(&mut at.policy, &mut at.store, token);
        ask(&mut at.policy, &mut at.store, renewal).0.unwrap();
    }
    assert_eq!(at.store.generation().unwrap(), before);
}

/// The brain (0x24c6a0..0x24c73c) sends 0x56 with `/dev/null` and no ACM to
/// learn whether the splat commands are real, and skips the splat update if
/// that succeeds. The empty manifest alone must refuse it, before the policy
/// shown or the ACM could.
#[test]
fn the_brains_dev_null_probe_is_refused_for_its_empty_manifest() {
    let mut at = updating();
    for acm in [&[][..], &OWNER] {
        let probe = splat_update(&at.current, &[], acm);
        let (reply, output) = ask(&mut at.policy, &mut at.store, probe);
        let refusal = reply.unwrap_err();
        assert!(
            format!("{:#}", refusal.reason).contains("names an empty manifest"),
            "{:#}",
            refusal.reason
        );
        let answer = refusal.answer.unwrap();
        assert_eq!(answer.output[4..8], NOT_SUPPORTED.to_le_bytes());
        assert!(output.is_empty());
    }
}

/// Apply compares the proposed policy's `nsih`, read with 0x3d, with the
/// SHA-384 of the staged ticket, the file 0x4f was given.
#[test]
fn an_updated_policy_reads_back_the_new_tickets_digest() {
    let mut at = updating();
    let request = os_update(&at.current, b"new ticket", &at.paired, &OWNER);
    let (reply, output) = ask(&mut at.policy, &mut at.store, request);
    reply.unwrap();
    let (file, _) = created(&output);
    for (file, ticket) in [(&at.current, &b"manifest"[..]), (&file, b"new ticket")] {
        let request = read_request(READ_DIGEST, file, *b"nsih");
        let (reply, output) = ask(&mut at.policy, &mut at.store, request);
        reply.unwrap();
        assert_eq!(output[HEADER_BYTES..], digest(ticket));
    }
}

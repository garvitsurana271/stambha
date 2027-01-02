//! LocalPolicy creation: the commands behind restored's
//! `ramrod_generate_default_local_policy` (26A434 R 0x1000413e0).
//!
//! **Order.** restored begins a local nonce update (R 0x1000417a8), creates
//! the paired recoveryOS policy, command 0x52 (R 0x1000418c8), then the macOS
//! policy, 0x55 with a splat manifest or 0x4e without (R 0x100041954,
//! 0x10004192c), and ends the update. A failure in any of those fails the step
//! with 0x5a, and the install's next boot would be recoveryOS. SIP flags
//! and Boolean tags between them are logged "Choosing not to fail".
//!
//! **When.** The step block (R 0x1000156ec) logs "Skipping local policy
//! generation." unless `create_production_ucrt` succeeded: that step alone
//! clears the flag (R 0x100015514), which starts true (R 0x10000dbd0). A
//! production UCRT needs Apple to accept the machine's SEP identity, so an
//! erase install here skips these commands; they serve a caller that reaches
//! them, and no run has yet.
//!
//! **Wire** (libbootpolicy B 0x15818..0x15884, 0x1611c..0x16198,
//! 0x168a4..0x16940). After the 32-byte header come a u32 DER length (B
//! 0xffe4) and the DER: ccder implicit context tags, written last to first,
//! so in order: [8] the integer 1, [1] the OS manifest, on 0x55 [15] the
//! splat manifest, on 0x4e and 0x55 [2] the paired recoveryOS policy file
//! just written (B 0x16010 `_input_local_policy`), [4] the volume group UUID,
//! [3] the boot policy and [5] the ACM. The reply repeats the framing after a
//! reply header (B 0x10a08 `__create_decode_blob`): [7] the policy file and
//! [6] the 48-byte nonce digest (B 0x161e4, 0x161f8), which libbootpolicy
//! writes unchecked under that digest's name (B 0x1df8).
//!
//! **Boot policy.** restored asks 1 for Full, 2 for Reduced and 3 for
//! Permissive Security, and 2 for the paired policy of any downgrade
//! (R 0x100041838..0x1000418a0).
//!
//! The SEP checks the paired policy it is shown is its own for this
//! nonce update and volume group.
//!
//! **Authorization.** The [5] field is empty when the caller passes no ACM
//! context, as restored does. A software update passes the LocalAuthentication
//! context it satisfied BootPolicy with (`evaluatePolicy:1014`): the 26B123
//! builder `bootpolicy_create_paired_recoveryos_local_policy` 0x1b7ea15dc
//! calls `__input_acm` 0x1b7e9b624 when its fifth argument is non-NULL, which
//! puts `ACMContextGetExternalForm` 0x1b7eb022c's form there: the 16 bytes at
//! the start of the context, its handle, after the credential manager's
//! command 0x13 accepts it. The SEP signs for a context only while its own
//! credential manager holds a volume owner's verified passcode in it
//! ([`super::BootPolicy::set_owner_contexts`],
//! [`Credentials::owner_contexts`](crate::sep::credentials::Credentials)).
//! Any other value refuses.
//!
//! **Kexts.** A machine provisioned with [`Kexts`] grants them on the macOS
//! policy of a downgraded boot. restored asks for no such thing: the grant is
//! Stela's, made by the boot bundle's owner, as `sip0` is.
//!
//! **Reading.** libbootpolicy reads a tag by showing the SEP the policy file
//! (`_input_local_policy`), so these answer from no state of their own: 0x3b
//! a boolean (B 0x152f4), 0x3c an integer (B 0x1410c), 0x3d a digest (B
//! 0x12b88). The body is the file's length at 0, the file at 8, and the tag at
//! 0x4008, 0x4010 bytes in all. A reply carries the value after the reply
//! header, in 36, 40 and 80 bytes; result 0xe says the policy lacks the tag,
//! which the caller does not treat as a failure (B 0x14128). A digest is also
//! read from the system recoveryOS's policy, which Apple signed
//! ([`super::system_policy`]).
//!
//! **Renewal.** A software update's finalize (26B123 `_unified_finalize`
//! 0x1b7e95108) asks the SEP to rebind a policy it already holds to the
//! local nonce being proposed, command 0x13
//! (`__update_local_policy_for_new_local_nonce` 0x1b7eae9f0): a fixed
//! 0x4130-byte request with the file's u16 length at 0x20, a zero byte at
//! 0x22, the file at 0x28 (at most 0x4000 bytes), the ACM's u16 length at
//! 0x4028 and the ACM at 0x402a (at most 0x100), answered by exactly 0x4024
//! bytes: the new file's u16 length at 0x20 and the file at 0x22, which
//! replaces the caller's. The SEP renews only its own policy, bound to the
//! committed local nonce or already to the proposed one, under the same
//! authorization as creation.
//!
//! **Update.** A volume group that already has a policy gets it updated
//! instead of created anew (libbootpolicy __TEXT offsets, the same image in
//! 26C62 and 26C91). Both commands frame their DER as creation does, [8] the
//! integer 1 first, then [9] the macOS policy to update and:
//! - 0x4f, `bootpolicy_update_local_policy_for_software_update_ex`
//!   +0x18510..0x1865c: [1] the new OS manifest, [2] the paired recoveryOS
//!   policy and [5] the ACM. It moves the policy to another OS.
//! - 0x56, `bootpolicy_update_local_policy_for_splat_update`
//!   +0x199d8..0x19af8: [15] the new splat manifest and [5] the ACM. It moves
//!   the policy to other cryptexes of the same OS.
//!
//! Both take creation's reply, [7] and [6], and write the file under the
//! digest [6] gives (+0x186b8, +0x19b54), so it must be the proposed nonce's:
//! the end of the nonce update then makes that file the blessed one. The
//! policy to update is the proposed one when its file exists, else the
//! blessed one (`_input_local_policy` +0x2470..0x2530), so either binding is
//! accepted, as in a renewal, and a paired policy only of the proposed nonce,
//! as in a creation.
//!
//! The update brain (26C62 `__create_or_update_local_bootpolicy_with_options_
//! internal` 0x24c6c4..0x24c834) sends 0x56 first as a probe: `/dev/null` as
//! the splat manifest and no ACM. Only a failure tells it that the splat
//! commands are real, and it then sends 0x4f and 0x56 with the real
//! manifests; a success makes it send 0x4f alone and leave the splat for a
//! later stage. So an empty manifest must be refused. Which error a real SEP
//! gives, and whether for the manifest or for the ACM, the caller doesn't
//! show; the brain treats every error alike.
//!
//! Apply then compares the proposed policy's `nsih` with the SHA-384 of the
//! whole ticket file 0x4f was given (`_validate_local_bootpolicy_for_volume`
//! 0x24d098..0x24d11c) and fails the update if they differ.
//!
//! Assumed, because no caller shows it: every property the request does not
//! name stays (the volume group, the security mode, the kext grant with its
//! `sip0`, on 0x4f the splat and on 0x56 the OS and the paired policy), and
//! the paired policy must be of the updated policy's volume group. The
//! authorization is creation's, so an empty ACM is accepted: the brain goes
//! on without one when it was given none.
use super::{
    Authority, Denied, HEADER_BYTES, SUCCESS, delivered, nonces, not_supported, reply_header,
    system_policy,
};
use crate::Result;
use crate::sep::{
    message::Frame,
    policy::PolicyKey,
    store::{Backend, Nonces},
    transaction::{Payload, Refusal},
};
use alloc::{vec, vec::Vec};
use sha2::{Digest, Sha384};
use stela_contracts::refuse;
use stela_formats::{
    der::{self, Cursor},
    local_policy::{self, DIGEST_BYTES, Kexts, Policy, Security, UUID_BYTES},
};

const CREATE: u32 = 0x4e;
const CREATE_PAIRED: u32 = 0x52;
const CREATE_WITH_SPLAT: u32 = 0x55;
const READ_BOOLEAN: u32 = 0x3b;
const READ_INTEGER: u32 = 0x3c;
const READ_DIGEST: u32 = 0x3d;
const RENEW: u32 = 0x13;
const UPDATE: u32 = 0x4f;
const UPDATE_SPLAT: u32 = 0x56;
/// The security mode a policy grants: 26B123 libbootpolicy
/// `_bootpolicy_get_security_mode_ex` 0x1b7e9e170 shows the volume's
/// blessed policy (`_input_local_policy` 0x1b7e9e2b0, its length at 0x20
/// and the file at 0x28, at most 0x4000 bytes, 0x4028 in all) and reads a
/// u32 at 0x20 of the exactly 0x24-byte reply (0x1b7e9e2d8): 1 Full, 2
/// Reduced, 3 Permissive Security, as the boot policy creation asks for. A
/// software update's brain verifies its boot environment's AP nonces only
/// in Full Security (`_create_update_context_with_error`).
const SECURITY_MODE: u32 = 0x11;
const MODE_REPLY_BYTES: usize = HEADER_BYTES + 4;
/// A renewal's request and reply sizes and its fields, from the end of the
/// header.
const RENEW_BYTES: usize = 0x4130;
const RENEW_REPLY_BYTES: usize = 0x4024;
const RENEW_FILE_AT: usize = 0x28 - HEADER_BYTES;
const RENEW_ACM_LENGTH_AT: usize = 0x4028 - HEADER_BYTES;
const RENEW_ACM_AT: usize = 0x402a - HEADER_BYTES;
/// The longest ACM external form libbootpolicy sends.
pub(super) const ACM_BYTES: usize = 0x100;
/// The result that says a policy lacks a tag.
const TAG_ABSENT: u32 = 0xe;
/// A read's fields, from the end of the header.
const FILE_AT: usize = 8;
const FILE_BYTES: usize = 0x4000;
const TAG_AT: usize = FILE_AT + FILE_BYTES;
const READ_BYTES: usize = TAG_AT + 8;

/// Request and reply field tags.
const OS_MANIFEST: usize = 1;
const PAIRED_POLICY: usize = 2;
const BOOT_POLICY: usize = 3;
const VOLUME_GROUP: usize = 4;
const AUTHORIZATION: usize = 5;
const REPLY_NONCE: u8 = 6;
const REPLY_POLICY: u8 = 7;
const FORMAT: usize = 8;
const CURRENT_POLICY: usize = 9;
const SPLAT_MANIFEST: usize = 15;
const FIELDS: usize = SPLAT_MANIFEST + 1;
/// A context-specific primitive tag.
const CONTEXT: u8 = 0x80;
/// The DER's u32 length after the header.
const LENGTH_BYTES: usize = 4;

pub(super) fn accepts(command: u32) -> bool {
    matches!(
        command,
        CREATE
            | CREATE_PAIRED
            | CREATE_WITH_SPLAT
            | READ_BOOLEAN
            | READ_INTEGER
            | READ_DIGEST
            | RENEW
            | UPDATE
            | UPDATE_SPLAT
            | SECURITY_MODE
    )
}

/// The security mode of the policy file `body`, the request after its
/// header, shows ([`SECURITY_MODE`]).
fn security_mode(body: &[u8], key: &PolicyKey) -> Result<u32> {
    if body.len() != FILE_AT + FILE_BYTES {
        return Err(refuse!(
            "SEP LocalPolicy security mode is not libbootpolicy's size"
        ));
    }
    let length = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
    if length > FILE_BYTES {
        return Err(refuse!(
            "SEP LocalPolicy security mode shows too long a file"
        ));
    }
    let policy =
        local_policy::verify(&body[FILE_AT..FILE_AT + length], key.public()).map_err(|_| {
            refuse!("SEP LocalPolicy security mode shows a policy that is not this SEP's")
        })?;
    Ok(match policy.security {
        Security::Full => 1,
        Security::Reduced => 2,
        Security::Permissive => 3,
    })
}

/// An empty ACM, as restored sends, or one naming a context this SEP
/// verified the volume owner's passcode for.
pub(super) fn authorize(acm: &[u8], owners: &[[u8; 16]]) -> Result<(), Denied> {
    if !acm.is_empty() && !owners.iter().any(|owner| owner[..] == *acm) {
        return Err(Denied::Acm(refuse!(
            "SEP LocalPolicy authorization names no ACM context this SEP verified the owner's passcode for"
        )));
    }
    Ok(())
}

/// The fields of `bytes` by tag: each once, context-specific and primitive.
pub(super) fn fields(mut bytes: &[u8]) -> Result<[Option<&[u8]>; FIELDS]> {
    let mut fields = [None; FIELDS];
    while !bytes.is_empty() {
        let mut cursor = Cursor(bytes);
        let element = cursor.next_element()?;
        bytes = cursor.0;
        let field = fields
            .get_mut(element.tag as usize)
            .filter(|_| element.class == 2 && !element.constructed)
            .ok_or(refuse!("SEP LocalPolicy request has an unmodeled field"))?;
        if field.replace(element.value).is_some() {
            return Err(refuse!("SEP LocalPolicy request repeats a field"));
        }
    }
    Ok(fields)
}

pub(super) fn integer(bytes: &[u8]) -> Result<u64> {
    let digits = der::unsigned(bytes)?;
    if digits.len() > 8 {
        return Err(refuse!("SEP LocalPolicy request integer is too large"));
    }
    Ok(digits.iter().fold(0, |value, &b| value << 8 | u64::from(b)))
}

/// The DER fields of `body`, a creation or update request after its header.
struct Request<'a>([Option<&'a [u8]>; FIELDS]);

impl<'a> Request<'a> {
    fn parse(body: &'a [u8]) -> Result<Self> {
        let (length, encoded) = body
            .split_first_chunk::<LENGTH_BYTES>()
            .ok_or(refuse!("SEP LocalPolicy request has no DER length"))?;
        if u32::from_le_bytes(*length) as usize != encoded.len() {
            return Err(refuse!("SEP LocalPolicy request's DER length is wrong"));
        }
        let mut request = Self(fields(encoded)?);
        if integer(request.take(FORMAT)?)? != 1 {
            return Err(refuse!("SEP LocalPolicy request format is not modeled"));
        }
        Ok(request)
    }

    fn take(&mut self, tag: usize) -> Result<&'a [u8]> {
        self.0[tag]
            .take()
            .ok_or(refuse!("SEP LocalPolicy request lacks a field"))
    }

    /// Refuse what no `take` asked for.
    fn end(self) -> Result<()> {
        if self.0.iter().any(Option::is_some) {
            return Err(refuse!("SEP LocalPolicy request has an unmodeled field"));
        }
        Ok(())
    }
}

fn digest(bytes: &[u8]) -> [u8; DIGEST_BYTES] {
    Sha384::digest(bytes).into()
}

/// The digest of `file`, which must be the paired policy this SEP signed for
/// `volume_group` in the nonce update of `nonce`.
fn paired(
    file: &[u8],
    key: &PolicyKey,
    volume_group: [u8; UUID_BYTES],
    nonce: [u8; DIGEST_BYTES],
) -> Result<[u8; DIGEST_BYTES]> {
    let shown = local_policy::verify(file, key.public())
        .map_err(|_| refuse!("SEP LocalPolicy's paired policy is not this SEP's"))?;
    if shown.volume_group != volume_group || shown.nonce != nonce {
        return Err(refuse!(
            "SEP LocalPolicy's paired policy is of another update or volume group"
        ));
    }
    Ok(digest(file))
}

/// The policy `file` shows, which must be this SEP's and bound to the
/// `proposed` local nonce digest or the `committed` one.
fn held(
    file: &[u8],
    key: &PolicyKey,
    proposed: [u8; DIGEST_BYTES],
    committed: Option<[u8; DIGEST_BYTES]>,
) -> Result<Policy> {
    let shown = local_policy::verify(file, key.public())
        .map_err(|_| refuse!("SEP LocalPolicy request shows a policy that is not this SEP's"))?;
    if shown.nonce != proposed && Some(shown.nonce) != committed {
        return Err(refuse!(
            "SEP LocalPolicy request shows a policy of another local nonce"
        ));
    }
    Ok(shown)
}

/// The macOS policy the update `body` shows, moved to the manifest it names
/// and the `proposed` nonce, with everything else as it was.
fn update(
    command: u32,
    body: &[u8],
    key: &PolicyKey,
    proposed: [u8; DIGEST_BYTES],
    committed: Option<[u8; DIGEST_BYTES]>,
    owners: &[[u8; 16]],
) -> Result<Policy, Denied> {
    let mut request = Request::parse(body)?;
    authorize(request.take(AUTHORIZATION)?, owners)?;
    let manifest = request.take(if command == UPDATE {
        OS_MANIFEST
    } else {
        SPLAT_MANIFEST
    })?;
    // The brain's probe, which must fail.
    if manifest.is_empty() {
        return Err(refuse!("SEP LocalPolicy update names an empty manifest").into());
    }
    let shown = held(request.take(CURRENT_POLICY)?, key, proposed, committed)?;
    // Every macOS policy this SEP signs names its paired one.
    if shown.paired.is_none() {
        return Err(refuse!("SEP LocalPolicy update shows no macOS policy").into());
    }
    let updated = if command == UPDATE {
        let file = request.take(PAIRED_POLICY)?;
        Policy {
            next_stage: digest(manifest),
            paired: Some(paired(file, key, shown.volume_group, proposed)?),
            nonce: proposed,
            ..shown
        }
    } else {
        Policy {
            splat: Some(digest(manifest)),
            nonce: proposed,
            ..shown
        }
    };
    request.end()?;
    Ok(updated)
}

/// The policy `body`, the request after its header, asks for.
fn policy(
    command: u32,
    body: &[u8],
    nonce: [u8; DIGEST_BYTES],
    key: &PolicyKey,
    kexts: Option<&Kexts>,
    owners: &[[u8; 16]],
) -> Result<Policy, Denied> {
    let mut request = Request::parse(body)?;
    authorize(request.take(AUTHORIZATION)?, owners)?;
    let security = match (integer(request.take(BOOT_POLICY)?)?, command) {
        (1, _) => Security::Full,
        (2, _) => Security::Reduced,
        (3, CREATE | CREATE_WITH_SPLAT) => Security::Permissive,
        _ => return Err(refuse!("SEP LocalPolicy boot policy is not modeled").into()),
    };
    let volume_group: [u8; UUID_BYTES] = request
        .take(VOLUME_GROUP)?
        .try_into()
        .map_err(|_| refuse!("SEP LocalPolicy volume group is not a UUID"))?;
    let next_stage = digest(request.take(OS_MANIFEST)?);
    let splat = (command == CREATE_WITH_SPLAT)
        .then(|| request.take(SPLAT_MANIFEST).map(digest))
        .transpose()?;
    let paired = (command != CREATE_PAIRED)
        .then(|| paired(request.take(PAIRED_POLICY)?, key, volume_group, nonce))
        .transpose()?;
    request.end()?;
    Ok(Policy {
        volume_group,
        next_stage,
        nonce,
        splat,
        paired,
        security,
        kexts: kexts
            .filter(|_| command != CREATE_PAIRED && security != Security::Full)
            .cloned(),
    })
}

/// The value of the tag `body` asks for in the policy file it shows: this
/// SEP's own, or for a digest one `system` reads.
fn read(
    command: u32,
    body: &[u8],
    key: &PolicyKey,
    system: impl FnOnce(&[u8], [u8; 4]) -> Result<Option<[u8; DIGEST_BYTES]>>,
) -> Result<Option<Vec<u8>>> {
    if body.len() != READ_BYTES {
        return Err(refuse!(
            "SEP LocalPolicy tag read is not libbootpolicy's size"
        ));
    }
    let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
    let length = word(0) as usize;
    if length > FILE_BYTES {
        return Err(refuse!("SEP LocalPolicy tag read shows too long a file"));
    }
    let file = &body[FILE_AT..FILE_AT + length];
    let tag = word(TAG_AT).to_be_bytes();
    let policy = match local_policy::verify(file, key.public()) {
        Ok(policy) => policy,
        Err(_) if command == READ_DIGEST => {
            let digest = system(file, tag).map_err(|cause| {
                refuse!("SEP LocalPolicy tag read shows neither this SEP's policy nor Apple's")
                    .because(cause)
            })?;
            return Ok(digest.map(|digest| digest.to_vec()));
        }
        Err(_) => {
            return Err(refuse!(
                "SEP LocalPolicy tag read shows a policy that is not this SEP's"
            ));
        }
    };
    Ok(match command {
        READ_BOOLEAN => policy
            .boolean_tag(tag)
            .map(|value| u32::from(value).to_le_bytes().to_vec()),
        READ_INTEGER => policy
            .integer_tag(tag)
            .map(|value| value.to_le_bytes().to_vec()),
        _ => policy.digest_tag(tag).map(|value| value.to_vec()),
    })
}

/// The renewal reply for the request `body`: this SEP's policy it shows,
/// signed again for the `proposed` local nonce digest. Only the nonce
/// changes: a macOS policy keeps naming its paired policy by the digest it
/// was signed with, which differs from the renewed paired policy's when that
/// was bound to the committed nonce. Nothing here compares the two.
fn renew(
    body: &[u8],
    key: &PolicyKey,
    proposed: [u8; DIGEST_BYTES],
    committed: Option<[u8; DIGEST_BYTES]>,
    owners: &[[u8; 16]],
) -> Result<Vec<u8>, Denied> {
    if body.len() != RENEW_BYTES - HEADER_BYTES {
        return Err(refuse!("SEP LocalPolicy renewal is not libbootpolicy's size").into());
    }
    let half = |at: usize| usize::from(u16::from_le_bytes([body[at], body[at + 1]]));
    let length = half(0);
    let acm = half(RENEW_ACM_LENGTH_AT);
    if length > FILE_BYTES || acm > ACM_BYTES {
        return Err(refuse!("SEP LocalPolicy renewal field is too long").into());
    }
    authorize(&body[RENEW_ACM_AT..RENEW_ACM_AT + acm], owners)?;
    let file = &body[RENEW_FILE_AT..RENEW_FILE_AT + length];
    let file = key.sign(&Policy {
        nonce: proposed,
        ..held(file, key, proposed, committed)?
    });
    if file.len() > RENEW_REPLY_BYTES - HEADER_BYTES - 2 {
        return Err(refuse!("SEP LocalPolicy renewal's policy is too long").into());
    }
    let mut reply = reply_header(SUCCESS).to_vec();
    reply.extend_from_slice(&(file.len() as u16).to_le_bytes());
    reply.extend(file);
    reply.resize(RENEW_REPLY_BYTES, 0);
    Ok(reply)
}

/// Sign the policy the request asks for, during the local nonce update, or
/// read a tag of one it shows.
pub(super) fn request<B: Backend>(
    command: u32,
    frame: Frame,
    payload: &mut dyn Payload,
    store: &Nonces<B>,
    kexts: Option<&Kexts>,
    authority: &Authority<'_>,
) -> core::result::Result<Frame, Refusal> {
    let owners = authority.owners;
    let unsupported =
        |reason: stela_contracts::Refusal| Refusal::answered(reason, not_supported(frame));
    let mut body = vec![0; frame.data as usize - HEADER_BYTES];
    payload.input(&mut body).map_err(unsupported)?;
    let reply = (|| -> Result<Vec<u8>, Denied> {
        let key = PolicyKey::derive(&*store.policy_key_seed()?)?;
        if command == SECURITY_MODE {
            let mut reply = reply_header(SUCCESS).to_vec();
            reply.extend_from_slice(&security_mode(&body, &key)?.to_le_bytes());
            debug_assert_eq!(reply.len(), MODE_REPLY_BYTES);
            return Ok(reply);
        }
        if matches!(command, READ_BOOLEAN | READ_INTEGER | READ_DIGEST) {
            let system = |file: &[u8], tag| {
                let nonces = nonces::recovery_digests(store)?;
                system_policy::verify(file, authority.system_root, &nonces)?.digest_tag(tag)
            };
            return Ok(match read(command, &body, &key, system)? {
                Some(value) => [&reply_header(SUCCESS)[..], &value].concat(),
                None => reply_header(TAG_ABSENT).to_vec(),
            });
        }
        let nonce = nonces::proposed_local(store)?;
        let committed =
            || crate::sep::policy::committed_digest(store, crate::sep::store::PolicyNonce::MacOs);
        if command == RENEW {
            return renew(&body, &key, nonce, committed()?, owners);
        }
        let file = key.sign(&if matches!(command, UPDATE | UPDATE_SPLAT) {
            update(command, &body, &key, nonce, committed()?, owners)?
        } else {
            policy(command, &body, nonce, &key, kexts, owners)?
        });
        let mut encoded = der::encode(CONTEXT | REPLY_POLICY, &file);
        encoded.extend(der::encode(CONTEXT | REPLY_NONCE, &nonce));
        let mut reply: Vec<u8> = reply_header(SUCCESS).to_vec();
        reply.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        reply.extend(encoded);
        Ok(reply)
    })()
    .map_err(|denied| denied.answer(frame))?;
    payload.output(&reply).map_err(unsupported)?;
    Ok(delivered(frame, reply.len()))
}

#[cfg(test)]
mod tests;

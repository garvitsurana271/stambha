//! SiDP measurements: the policy measurements a software update's finalize
//! (26B123 `_unified_finalize`) hands the SEP for each blessed and proposed
//! LocalPolicy, then seals with one finalize. Both are fatal to the update
//! when they fail, and both need the ACM context the owner authorized
//! ("no way to generate SiDP data without a valid ACM context").
//!
//! **Measure**, command 0x50 (`__create_sidp_measurement` 0x1b7eae194,
//! framed by `__allocate_encoded_in_and_out` 0x1b7e9bf5c): after the header a
//! u32 DER length and the DER, ccder context tags: [8] the integer 1, [9] a
//! LocalPolicy file, [12] a file the caller reads from a path it names (each
//! at most 0x8000 bytes), [10] and [11] two flags (the caller's mode, and
//! whether legacy SiDP finalize is off) and [5] the ACM. The caller allocates
//! the reply for an empty body, a header and a zero u32, and never reads it.
//!
//! **Finalize**, command 0x4d (`__finalize_sidp_measurements`): a fixed
//! 0x124-byte request with the ACM's u16 length at 0x20 and the ACM at 0x22,
//! answered by a bare 32-byte header.
//!
//! **Measure the system recoveryOS**, command 0x51 (26C91
//! `__create_system_recoveryos_sidp_measurements` +0x21c84), framed and
//! answered the same: [13] its policy, [14] its fallback's or nothing, and
//! [8], [12], [10], [11] and [5] as above. Finalize sends it for the current
//! and the proposed policy of a system recoveryOS that the update replaces,
//! and requires both to succeed. Apple signs these policies
//! ([`super::system_policy`]); the SEP measures only this machine's.
//!
//! What a real SEP derives from these is not recovered. Stambha's keystore
//! seals nothing to LocalPolicy measurements, so the SEP checks each request
//! and its authorization and keeps nothing: the policies themselves remain
//! the boot's to verify. Both require a non-empty ACM naming a context whose
//! owner's passcode this SEP verified.
use super::{
    Authority, Denied, HEADER_BYTES, SUCCESS, delivered,
    local_policy::{ACM_BYTES, fields, integer},
    nonces, not_supported, reply_header, system_policy,
};
use crate::Result;
use crate::sep::{
    message::Frame,
    store::{Backend, Nonces},
    transaction::{Payload, Refusal},
};
use alloc::{vec, vec::Vec};
use stela_contracts::refuse;

pub(super) const MEASURE: u32 = 0x50;
pub(super) const MEASURE_SYSTEM: u32 = 0x51;
pub(super) const FINALIZE: u32 = 0x4d;
const FINALIZE_BYTES: usize = 0x124;
/// The measure reply: the header and an empty body's u32 length.
const MEASURE_REPLY_BYTES: usize = HEADER_BYTES + 4;
/// The longest file a measure carries.
const FILE_BYTES: usize = 0x8000;

/// Measure fields.
const AUTHORIZATION: usize = 5;
const FORMAT: usize = 8;
const POLICY: usize = 9;
const MODE: usize = 10;
const MODERN: usize = 11;
const FILE: usize = 12;
const SYSTEM_POLICY: usize = 13;
const FALLBACK_POLICY: usize = 14;

pub(super) fn accepts(command: u32) -> bool {
    matches!(command, MEASURE | MEASURE_SYSTEM | FINALIZE)
}

/// A non-empty ACM naming an owner-verified context.
fn authorize(acm: &[u8], owners: &[[u8; 16]]) -> Result<(), Denied> {
    if acm.is_empty() {
        return Err(Denied::Acm(refuse!(
            "SEP SiDP request carries no ACM context"
        )));
    }
    super::local_policy::authorize(acm, owners)
}

/// Check the measure `command`. `system` verifies a system recoveryOS policy.
fn measure(
    command: u32,
    body: &[u8],
    owners: &[[u8; 16]],
    system: impl Fn(&[u8]) -> Result<()>,
) -> Result<(), Denied> {
    let (length, encoded) = body
        .split_first_chunk::<4>()
        .ok_or(refuse!("SEP SiDP measure has no DER length"))?;
    if u32::from_le_bytes(*length) as usize != encoded.len() {
        return Err(refuse!("SEP SiDP measure's DER length is wrong").into());
    }
    let mut fields = fields(encoded)?;
    let mut take = |tag: usize| {
        fields[tag]
            .take()
            .ok_or(refuse!("SEP SiDP measure lacks a field"))
    };
    if integer(take(FORMAT)?)? != 1 {
        return Err(refuse!("SEP SiDP measure format is not modeled").into());
    }
    authorize(take(AUTHORIZATION)?, owners)?;
    let (policy, fallback) = if command == MEASURE_SYSTEM {
        (take(SYSTEM_POLICY)?, take(FALLBACK_POLICY)?)
    } else {
        (take(POLICY)?, &[][..])
    };
    let file = take(FILE)?;
    if policy.is_empty()
        || [policy, fallback, file]
            .iter()
            .any(|f| f.len() > FILE_BYTES)
    {
        return Err(refuse!("SEP SiDP measure carries an empty or too long file").into());
    }
    for flag in [MODE, MODERN] {
        if integer(take(flag)?)? > 1 {
            return Err(refuse!("SEP SiDP measure flag is not modeled").into());
        }
    }
    if fields.iter().any(Option::is_some) {
        return Err(refuse!("SEP SiDP measure has an unmodeled field").into());
    }
    if command == MEASURE_SYSTEM {
        system(policy)?;
        if !fallback.is_empty() {
            system(fallback)?;
        }
    }
    Ok(())
}

fn finalize(body: &[u8], owners: &[[u8; 16]]) -> Result<(), Denied> {
    if body.len() != FINALIZE_BYTES - HEADER_BYTES {
        return Err(refuse!("SEP SiDP finalize is not libbootpolicy's size").into());
    }
    let length = usize::from(u16::from_le_bytes([body[0], body[1]]));
    if length > ACM_BYTES {
        return Err(refuse!("SEP SiDP finalize ACM is too long").into());
    }
    authorize(&body[2..2 + length], owners)
}

/// Check a measure or finalize and its authorization; keep nothing.
pub(super) fn request<B: Backend>(
    command: u32,
    frame: Frame,
    payload: &mut dyn Payload,
    store: &Nonces<B>,
    authority: &Authority<'_>,
) -> core::result::Result<Frame, Refusal> {
    let owners = authority.owners;
    let unsupported =
        |reason: stela_contracts::Refusal| Refusal::answered(reason, not_supported(frame));
    let mut body = vec![0; frame.data as usize - HEADER_BYTES];
    payload.input(&mut body).map_err(unsupported)?;
    let reply: Vec<u8> = if command != FINALIZE {
        let system = |policy: &[u8]| {
            let nonces = nonces::recovery_digests(store)?;
            system_policy::verify(policy, authority.system_root, &nonces).map(drop)
        };
        measure(command, &body, owners, system).map_err(|denied| denied.answer(frame))?;
        let mut reply = reply_header(SUCCESS).to_vec();
        reply.resize(MEASURE_REPLY_BYTES, 0);
        reply
    } else {
        finalize(&body, owners).map_err(|denied| denied.answer(frame))?;
        reply_header(SUCCESS).to_vec()
    };
    payload.output(&reply).map_err(unsupported)?;
    Ok(delivered(frame, reply.len()))
}

#[cfg(test)]
mod tests {
    use super::super::{ACM_REFUSED, BootPolicy, ID, NOT_SUPPORTED, TAG};
    use super::*;
    use crate::sep::{
        keys::Roots,
        store::{Nonces, Volatile},
    };
    use stela_formats::der;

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

    const OWNER: [u8; 16] = [0x5a; 16];

    fn ask(
        policy: &mut BootPolicy,
        input: Vec<u8>,
    ) -> (core::result::Result<Frame, Refusal>, Vec<u8>) {
        let roots = Roots::provisioned([7; 32], [8; 32], 0xbeef_0001).unwrap();
        let mut store = Nonces::provision(&roots, Volatile::default()).unwrap();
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
        let mut entropy = |bytes: &mut [u8]| {
            bytes.fill(1);
            Ok(())
        };
        let reply = policy.request(frame, &mut buffers, &mut store, &mut entropy);
        (reply, buffers.output)
    }

    fn header(command: u32) -> Vec<u8> {
        let mut bytes = vec![0; HEADER_BYTES];
        bytes[..4].copy_from_slice(b"hcPB");
        bytes[4..8].copy_from_slice(&command.to_le_bytes());
        bytes
    }

    fn measure_request(acm: &[u8], extra: Option<Vec<u8>>) -> Vec<u8> {
        let context = |tag: usize, value: &[u8]| der::encode(0x80 | tag as u8, value);
        let mut fields = vec![
            context(FORMAT, &[1]),
            context(POLICY, b"policy"),
            context(FILE, b"file"),
            context(MODE, &[0]),
            context(MODERN, &[1]),
            context(AUTHORIZATION, acm),
        ];
        fields.extend(extra);
        let encoded = fields.concat();
        let mut bytes = header(MEASURE);
        bytes.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        bytes.extend(encoded);
        bytes
    }

    fn finalize_request(acm: &[u8]) -> Vec<u8> {
        let mut bytes = header(FINALIZE);
        bytes.resize(FINALIZE_BYTES, 0);
        bytes[0x20..0x22].copy_from_slice(&(acm.len() as u16).to_le_bytes());
        bytes[0x22..0x22 + acm.len()].copy_from_slice(acm);
        bytes
    }

    fn owned() -> BootPolicy {
        let mut policy = BootPolicy::default();
        policy.set_owner_contexts(&[OWNER]);
        policy
    }

    fn refused(result: u32, reply: core::result::Result<Frame, Refusal>) {
        let answer = reply.unwrap_err().answer.unwrap();
        assert_eq!(answer.output, reply_header(result));
    }

    #[test]
    fn a_measure_under_an_owner_verified_context_is_answered_with_an_empty_body() {
        let (reply, output) = ask(&mut owned(), measure_request(&OWNER, None));
        assert_eq!(reply.unwrap().data, 36);
        assert_eq!(output.len(), 36);
        assert_eq!(output[..HEADER_BYTES], reply_header(SUCCESS));
        assert_eq!(output[HEADER_BYTES..], [0; 4]);
    }

    #[test]
    fn a_finalize_under_an_owner_verified_context_is_a_bare_header() {
        let (reply, output) = ask(&mut owned(), finalize_request(&OWNER));
        assert_eq!(reply.unwrap().data, 32);
        assert_eq!(output, reply_header(SUCCESS));
    }

    #[test]
    fn sidp_needs_an_owner_verified_acm() {
        for acm in [&[][..], &[0x11; 16]] {
            refused(ACM_REFUSED, ask(&mut owned(), measure_request(acm, None)).0);
            refused(ACM_REFUSED, ask(&mut owned(), finalize_request(acm)).0);
        }
        // Without any verified context, even the right handle refuses.
        refused(
            ACM_REFUSED,
            ask(&mut BootPolicy::default(), finalize_request(&OWNER)).0,
        );
    }

    #[test]
    fn a_measure_with_an_unmodeled_field_or_size_is_refused() {
        let extra = der::encode(0x80 | 13, b"x");
        refused(
            NOT_SUPPORTED,
            ask(&mut owned(), measure_request(&OWNER, Some(extra))).0,
        );
        let mut short = finalize_request(&OWNER);
        short.pop();
        refused(NOT_SUPPORTED, ask(&mut owned(), short).0);
    }
}

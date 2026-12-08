//! The BootPolicy service, `pnon`, seen from the SEP.
//!
//! **Transport** (26A434 J473 kernel file offsets). `BootPolicy::sendSEPCommand`
//! 0x329d408 writes the request to its OOL send buffer and
//! `sendSEPCommandMessage` 0x329dd50 sends tag 2 with the request byte count
//! in the data word. `handleSEPMessage` 0x329d940..0x329d9b4 accepts a reply
//! with tag 2, takes its opcode byte as the status and its data word, at most
//! 0x14000, as the byte count it copies from the receive buffer. A nonzero
//! status is returned to the user client as the command's result, which
//! libbootpolicy reports as BOOTPOLICY "SEP communication (2)".
//! `getSEPEndpoint` 0x329dff8..0x329e094 requires more than six send and
//! more than four receive pages of 16 KiB and allocates the advertised
//! maximum, so [`CAPACITIES`] gives exactly 0x1c000 bytes in and 0x14000
//! out.
//!
//! **Command** (26A434 libbootpolicy, shared-cache image 0x1b31e2000;
//! offsets from its `__TEXT`). `__sep_command` +0x100b4 writes a 32-byte
//! header before any body: u32 [`REQUEST_MAGIC`] (bytes "hcPB"), the u32
//! command and 24 zero bytes. The kernel's `validateSEPCommand`
//! 0x329c9a8..0x329c9c0 requires at least those 32 bytes and the magic. A
//! reply must be at least 32 bytes, start with u32 [`REPLY_MAGIC`]
//! ("hrPB") and fit the caller's buffer (+0x10110..+0x10130). Its u32 at +4
//! is the BootPolicy result the call returns; libbootpolicy's result names
//! (+0x42ee7..+0x4303c) give 0 "success" and 255 "not supported". Bytes
//! 8..23 are diagnostics it logs. The current OS type (command 0x3e,
//! `bootpolicy_get_current_os_type`, +0x3670..+0x369c) is a bare header
//! answered by exactly 36 bytes with the type in byte 32, named by
//! libbootpolicy's type table (+0x404a0..+0x408ad).
//!
//! Local and recoveryOS policy nonce commands have the recovered zero-body
//! request and digest reply shapes ([`nonces`]). They bind to the same
//! durable store as xART. A LocalPolicy created during a local nonce update
//! is signed with the machine's key ([`local_policy`]). The current OS type is
//! the one iBoot wrote to `/chosen` `osenvironment` for the AP
//! ([`stela_soc_data::sep::CurrentOs`]); a software update's finalize
//! (26B123 `_unified_finalize` 0x1b7e92cd8) requires it, allowing partial
//! success only in a recoveryOS. An environment whose type is not
//! recovered stays not supported.
//!
//! Finalize then asks the SEP's known linked manifest tags (command 0x2d,
//! `bootpolicy_get_linked_manifest_tag_list` 0x1b7ead544): a bare header
//! answered by exactly 0x124 bytes, a u16 count at 32 and up to 32
//! eight-byte (manifest tag, link tag) pairs, four-byte aligned at 36, which
//! end the reply, and fails the update on any error. For each pair it looks
//! the manifest tag up in the LocalPolicy (`image4_get`, 0x1b7e93290) and
//! skips a pair the policy lacks. No policy Stela's SEP signs links a
//! manifest, so it knows none: the list is empty.
//!
//! Authenticated/owner-bearing bodies, remote nonce transactions, SIP flags
//! and tags remain explicit refusals; restored logs the last two as
//! "Choosing not to fail". The remote nonce opens `create_production_ucrt`,
//! whose failure restored logs as "proceeding anyways", and which skips the
//! default LocalPolicy ([`local_policy`]).
//! A frame or header outside the envelope gets a transport failure.
mod local_policy;
mod nonces;
use super::{
    Entropy,
    endpoint::Service,
    message::Frame,
    store::{Backend, Nonces},
    transaction::{Answer, Payload, Refusal},
};
use crate::Result;
use stela_contracts::refuse;
use stela_formats::local_policy::Kexts;

/// Stela's catalog ID for the service.
pub const ID: u8 = 0x13;
pub const NAME: u32 = u32::from_be_bytes(*b"pnon");
pub const CAPACITIES: [u8; 4] = [7, 7, 5, 5];

const TAG: u8 = 2;
pub const REQUEST_MAGIC: u32 = u32::from_le_bytes(*b"hcPB");
pub const REPLY_MAGIC: u32 = u32::from_le_bytes(*b"hrPB");
pub const HEADER_BYTES: usize = 32;
pub const CURRENT_OS_TYPE: u32 = 0x3e;
/// The OS type reply: the header and the type in byte 32, a u32's width.
const OS_TYPE_REPLY_BYTES: usize = HEADER_BYTES + 4;
pub const LINKED_MANIFEST_TAGS: u32 = 0x2d;
/// The linked manifest tag list reply: the header, a u16 count at 32, two
/// bytes that align the pairs, and 0x100 bytes of eight-byte (manifest tag,
/// link tag) pairs at 36.
const LINKED_MANIFEST_TAGS_REPLY_BYTES: usize = 0x124;
/// BootPolicy results.
const SUCCESS: u32 = 0;
pub const NOT_SUPPORTED: u32 = 255;
/// A transport failure's status byte. Any nonzero value fails the command;
/// this one is Stela's.
pub const TRANSPORT_FAILURE: u8 = 1;

pub fn service() -> Service {
    Service {
        id: ID,
        name: NAME,
        capacities: CAPACITIES,
    }
}

/// The transport failure reply to `frame`: status [`TRANSPORT_FAILURE`],
/// no bytes.
pub fn transport_failure(frame: Frame) -> Frame {
    Frame {
        opcode: TRANSPORT_FAILURE,
        parameter: 0,
        data: 0,
        ..frame
    }
}

fn reply_header(result: u32) -> [u8; HEADER_BYTES] {
    let mut header = [0; HEADER_BYTES];
    header[..4].copy_from_slice(&REPLY_MAGIC.to_le_bytes());
    header[4..8].copy_from_slice(&result.to_le_bytes());
    header
}

fn delivered(frame: Frame, bytes: usize) -> Frame {
    Frame {
        opcode: 0,
        parameter: 0,
        data: bytes as u32,
        ..frame
    }
}

/// The not-supported answer: a bare reply header with result 255.
pub(super) fn not_supported(frame: Frame) -> Answer {
    Answer {
        frame: delivered(frame, HEADER_BYTES),
        output: reply_header(NOT_SUPPORTED).to_vec(),
    }
}

#[derive(Default)]
pub struct BootPolicy {
    nonces: nonces::PolicyNonces,
    kexts: Option<Kexts>,
    /// The booted OS the current OS type reports
    /// ([`BootPolicy::set_current_os`]).
    current_os: Option<stela_soc_data::sep::CurrentOs>,
}

impl BootPolicy {
    /// The service of a machine whose macOS policies grant `kexts`.
    pub fn new(kexts: Option<Kexts>) -> Self {
        Self {
            kexts,
            ..Self::default()
        }
    }

    /// Propose `nonce` at the next recoveryOS policy nonce `begin` instead
    /// of drawing one, once: the install boot whose recoveryOS LocalPolicy
    /// setup had Apple sign for this nonce. Every later proposal is drawn.
    pub fn set_first_recovery_nonce(&mut self, nonce: [u8; crate::sep::store::POLICY_NONCE_BYTES]) {
        self.nonces.set_first_recovery(nonce);
    }

    /// Report `os` as the booted OS (command 0x3e), which a software
    /// update's finalize asks for; `None` stays not supported.
    pub fn set_current_os(&mut self, os: Option<stela_soc_data::sep::CurrentOs>) {
        self.current_os = os;
    }

    /// Read one AP command and write its reply using the same machine store
    /// as xART. A durable or uncertain mutation is never automatically retried
    /// and cannot receive a failure acknowledgement.
    pub fn request<B: Backend>(
        &mut self,
        frame: Frame,
        payload: &mut dyn Payload,
        store: &mut Nonces<B>,
        entropy: &mut dyn Entropy,
    ) -> Result<Frame, Refusal> {
        let transport = |reason: stela_contracts::Refusal| {
            Refusal::answered(reason, Answer::frame(transport_failure(frame)))
        };
        if frame.service != ID || frame.tag != TAG || frame.opcode != 0 || frame.parameter != 0 {
            return Err(transport(refuse!(
                "SEP BootPolicy frame is not the kernel's tag-2 command"
            )));
        }
        let length = frame.data as usize;
        if length < HEADER_BYTES {
            return Err(transport(refuse!(
                "SEP BootPolicy command is shorter than its 32-byte header"
            )));
        }
        let mut header = [0; HEADER_BYTES];
        payload.input(&mut header).map_err(transport)?;
        let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
        if word(0) != REQUEST_MAGIC || header[8..].iter().any(|&byte| byte != 0) {
            return Err(transport(refuse!(
                "SEP BootPolicy command header is not libbootpolicy's"
            )));
        }
        let unsupported =
            |reason: stela_contracts::Refusal| Refusal::answered(reason, not_supported(frame));
        if nonces::accepts(word(4)) {
            return self.nonces.request(word(4), frame, payload, store, entropy);
        }
        if local_policy::accepts(word(4)) {
            let kexts = self.kexts.as_ref();
            return local_policy::request(word(4), frame, payload, store, &self.nonces, kexts);
        }
        if word(4) == CURRENT_OS_TYPE && length == HEADER_BYTES {
            let os = self.current_os.ok_or(unsupported(refuse!(
                "SEP BootPolicy OS type names an OS whose type is not recovered"
            )))?;
            let mut reply = [0; OS_TYPE_REPLY_BYTES];
            reply[..HEADER_BYTES].copy_from_slice(&reply_header(SUCCESS));
            reply[HEADER_BYTES] = os as u8;
            payload.output(&reply).map_err(unsupported)?;
            return Ok(delivered(frame, OS_TYPE_REPLY_BYTES));
        }
        if word(4) == LINKED_MANIFEST_TAGS && length == HEADER_BYTES {
            // No pairs: a zero count and zeroed entries.
            let mut reply = [0; LINKED_MANIFEST_TAGS_REPLY_BYTES];
            reply[..HEADER_BYTES].copy_from_slice(&reply_header(SUCCESS));
            payload.output(&reply).map_err(unsupported)?;
            return Ok(delivered(frame, LINKED_MANIFEST_TAGS_REPLY_BYTES));
        }
        Err(unsupported(refuse!(
            "SEP BootPolicy command is not implemented"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    struct Buffers {
        input: Vec<u8>,
        output: Vec<u8>,
    }

    impl Payload for Buffers {
        fn input(&mut self, bytes: &mut [u8]) -> Result<()> {
            let source = self
                .input
                .get(..bytes.len())
                .ok_or(refuse!("short input"))?;
            bytes.copy_from_slice(source);
            Ok(())
        }
        fn output(&mut self, bytes: &[u8]) -> Result<()> {
            self.output = bytes.to_vec();
            Ok(())
        }
    }

    fn command(command: u32, body: usize) -> Vec<u8> {
        let mut bytes = vec![0; HEADER_BYTES + body];
        bytes[..4].copy_from_slice(b"hcPB");
        bytes[4..8].copy_from_slice(&command.to_le_bytes());
        bytes
    }

    fn frame(length: usize) -> Frame {
        Frame {
            service: ID,
            tag: TAG,
            opcode: 0,
            parameter: 0,
            data: length as u32,
        }
    }

    fn ask(
        policy: &mut BootPolicy,
        frame: Frame,
        input: Vec<u8>,
    ) -> (Result<Frame, Refusal>, Vec<u8>) {
        let mut buffers = Buffers {
            input,
            output: Vec::new(),
        };
        let roots = super::super::keys::Roots::provisioned([1; 32], [2; 32], 0x1234).unwrap();
        let mut store =
            Nonces::provision(&roots, super::super::store::Volatile::default()).unwrap();
        let mut entropy = |bytes: &mut [u8]| {
            bytes.fill(1);
            Ok(())
        };
        (
            policy.request(frame, &mut buffers, &mut store, &mut entropy),
            buffers.output,
        )
    }

    #[test]
    fn the_wire_magics_are_the_libbootpolicy_constants() {
        assert_eq!(REQUEST_MAGIC, 0x4250_6368);
        assert_eq!(REPLY_MAGIC, REQUEST_MAGIC + 0xf00);
        assert!(service().accepts(true, 0x1c000, 0x4000));
        assert!(service().accepts(false, 0x14000, 0x4000));
    }

    #[test]
    fn an_unrecovered_os_type_is_not_supported() {
        let (reply, output) = ask(
            &mut BootPolicy::default(),
            frame(32),
            command(CURRENT_OS_TYPE, 0),
        );
        let answer = reply.unwrap_err().answer.unwrap();
        assert_eq!(answer.frame, frame(32));
        assert_eq!(answer.output, reply_header(NOT_SUPPORTED));
        assert!(output.is_empty());
    }

    #[test]
    fn the_os_type_is_the_booted_os_in_byte_32_of_36() {
        use stela_soc_data::sep::CurrentOs;
        let mut policy = BootPolicy::default();
        for (os, byte) in [
            (CurrentOs::MacOs, 0),
            (CurrentOs::OrdinaryRecoveryOs, 2),
            (CurrentOs::KcOs, 3),
            (CurrentOs::RestoreOs, 4),
        ] {
            policy.set_current_os(Some(os));
            let (reply, output) = ask(&mut policy, frame(32), command(CURRENT_OS_TYPE, 0));
            assert_eq!(reply.unwrap(), delivered(frame(32), 36));
            assert_eq!(output.len(), 36);
            assert_eq!(output[..HEADER_BYTES], reply_header(SUCCESS));
            assert_eq!(output[HEADER_BYTES..], [byte, 0, 0, 0]);
        }
        // Unset, it is not supported again.
        policy.set_current_os(None);
        let (reply, _) = ask(&mut policy, frame(32), command(CURRENT_OS_TYPE, 0));
        assert_eq!(
            reply.unwrap_err().answer.unwrap().output,
            reply_header(NOT_SUPPORTED)
        );
    }

    #[test]
    fn the_sep_knows_no_linked_manifest_tags() {
        let mut policy = BootPolicy::default();
        let (reply, output) = ask(&mut policy, frame(32), command(LINKED_MANIFEST_TAGS, 0));
        assert_eq!(reply.unwrap(), delivered(frame(32), 0x124));
        assert_eq!(output.len(), 0x124);
        assert_eq!(output[..HEADER_BYTES], reply_header(SUCCESS));
        assert!(output[HEADER_BYTES..].iter().all(|&byte| byte == 0));
        // A body is not the recovered request.
        let (reply, _) = ask(&mut policy, frame(36), command(LINKED_MANIFEST_TAGS, 4));
        assert_eq!(
            reply.unwrap_err().answer.unwrap().output,
            reply_header(NOT_SUPPORTED)
        );
    }

    #[test]
    fn other_commands_are_not_supported_and_malformed_ones_fail_transport() {
        let mut policy = BootPolicy::default();
        // A LocalPolicy-sized command, and the OS type with a body.
        for (length, input) in [
            (0x4130, command(0x35, 0x4110)),
            (36, command(CURRENT_OS_TYPE, 4)),
        ] {
            let (reply, output) = ask(&mut policy, frame(length), input);
            let answer = reply.unwrap_err().answer.unwrap();
            assert_eq!(answer.frame, frame(32));
            assert_eq!(answer.output[4..8], 255u32.to_le_bytes());
            assert!(output.is_empty());
        }
        let mut bad_magic = command(CURRENT_OS_TYPE, 0);
        bad_magic[0] = b'x';
        let mut reserved = command(CURRENT_OS_TYPE, 0);
        reserved[20] = 1;
        let mut tagged = frame(32);
        tagged.tag = 3;
        let mut foreign = frame(32);
        foreign.service = ID + 1;
        for (frame, input) in [
            (frame(31), command(CURRENT_OS_TYPE, 0)),
            (frame(32), bad_magic),
            (frame(32), reserved),
            (tagged, command(CURRENT_OS_TYPE, 0)),
            (foreign, command(CURRENT_OS_TYPE, 0)),
            (frame(32), Vec::new()),
        ] {
            let (reply, _) = ask(&mut policy, frame, input);
            let answer = reply.unwrap_err().answer.unwrap();
            assert_eq!(answer.frame, transport_failure(frame));
            assert!(answer.output.is_empty());
        }
    }
}

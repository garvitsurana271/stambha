//! ACM's commands over its pool of credential sets (contexts), after the
//! reference executor `_ProcessRawCommand` (26B123 VA 0xfffffe00092954b8).
//!
//! **Contexts.** `CreateCredentialSet` 0xfffffe0009296b3c takes exactly a
//! u32, the session UID, and makes a set with a random 16-byte handle
//! (`Util_GenerateRandom`, never the null handle `__nullHandle`, never the
//! all-0xff global set's, never one in use; retried), the tracking number
//! `counter % 99901 + 100` from a counter that starts at 0
//! (`__credSetTrackingNumberCounter`, +0x198..+0x1c8) and the
//! non-auto-disposable flag for command 52. Its output is the handle, the
//! logging level byte and the u32 tracking number; command 1 stops after
//! the level. At most 0xc0 sets are non-auto-disposable (-31, +0x2ac); when
//! all 0x100 places are used, the least recently used auto-disposable set is
//! deleted for the new one (+0x354..+0x440).
//!
//! **Credentials.** `DeserializeAddCredential` 0xfffffe00092d9f5c reads the
//! handle, a credential and a u32 scope. A credential is 32 bytes of header
//! (u32 type at 0, domain at 4 below 4, a u32 at 8 at most 0x100, the data
//! length at 0x1c) and its data, whose length is fixed per type
//! (`DeserializeCredential` 0xfffffe00092d9094): PassphraseEntered (2) has
//! 0x88 bytes, a u32 purpose, the u32 passphrase length and 128 bytes
//! (`ACMCredentialSetProperty` in LocalAuthenticationCore 0x1b24fb0d4
//! stores at most 0x80 bytes at data+8 with the length at data+4);
//! PasscodeValidated (1) has 0x1c. Scope bit 0 is the context, bit 1 the
//! global set (`addCredential` 0xfffffe0009290c80, "scope ==
//! kACMScopeContext" with scope 1).
//!
//! **Data.** ContextSetData (`Exec_ACMContextSetData` 0xfffffe0009289f48)
//! and ContextGetData (`Exec_ACMContextGetData` 0xfffffe0009289c30) keep
//! one item per data type in the context's storage (`Storage_SetData`
//! 0xfffffe00092e14fc, `Storage_GetDataProperty` 0xfffffe00092e010c), whose
//! fifteen types are the slots of `_storageSlots` 0xfffffe000cb40990 (0x70
//! bytes each: the type, the read and write caller masks at +8 and +0x10,
//! flags at +0x18, the largest item at +0x20, a provider at +0x58). SetData's
//! input (`LibSer_StorageSetData_Deserialize` 0xfffffe00092dc2ac) is the
//! handle, the u32 type, the u32 data length, the data and parameters; less
//! than 24 bytes, or a length past the input, is -3. A type past the slots
//! is -3 (`findSlot` 0xfffffe00092e0a80), a slot whose write mask names no
//! AP caller -1 (`Permissions_VerifyCaller`, below), data past its slot's
//! size -20 (`validateInputData` 0xfffffe00092e1c00), and no data clears
//! the item. GetData's (`LibSer_StorageGetData_Deserialize`
//! 0xfffffe00092dc78c) is the handle, a u32 whose low half is the type and
//! high half the property (0, the data itself), a size-only byte and
//! parameters; 20 bytes or fewer is -3. A slot whose read mask names no AP
//! caller is -1. It answers the data, or with the size-only byte its u32
//! length; an item never set is empty (inferred: `findItem`
//! 0xfffffe00092e29e0 finds no item without an error).
//!
//! **Slots** (the 27.2 kernelcache's table, 0xfffffe000cb84f20, whose sizes
//! and provider flags are 26B123's). `Permissions_VerifyCaller`
//! 0xfffffe00092b98c4 answers -1 when the caller's bits miss the mask.
//! `Permissions_ConvertToDomain` 0xfffffe00092b99b0 puts the AP in domain
//! 1, 0xf_000f_ffff; the transport seed (13) is for LocalAuthentication to
//! read and its read mask is 0xfffff, so the AP's callers are taken as
//! those twenty bits. The passphrase (5) is written by the AP (write mask
//! 0xf_000f_ffff) and read only inside the SEP (0x0800_0000_ff00_0000);
//! `otiControl` 0xfffffe0009307bd8 moves a stashed passphrase there and
//! `OTI_getPassphraseMetadataProvider` describes it. The kernel keystore
//! reads it too, as exactly the passphrase (`fv_init_cred_from_secret`
//! 0xfffffe0009d07008, when the context has no such credential), through the
//! same endpoint: `ACMKernelTransport` 0xfffffe000930c998 gives the session
//! UID -1 or -2, where a user session's client gives its own, so those two
//! are also the caller 0x0200_0000. A daemon outside a user session gives -1
//! as well; nothing in the request tells it from the kernel. The transport seed and
//! the storage protection key (14) are made by their providers
//! ([`transport`]); 14 is the SEP's alone.
//!
//! **The password sheet** (LocalAuthenticationCore and
//! LocalAuthenticationCredentialServices, 27.2 shared cache).
//! LocalAuthentication gets the transport seed, seals the password with it
//! and sets it as type 5 (`LACCredentialSecurePassphrase`) or 7
//! (`LACCredentialExtractablePassword`) with parameter 14
//! (`-[LACSUnmanagedContext storeCredentialData:securely:error:]`
//! 0x2963fc038, `-[LACACMHelper setData:type:encoded:error:]` 0x1b23e0d14).
//! With no seed the latter sets nothing, and parameter 14 is 0: the 37 bytes
//! of Pajerito79's 0.6.5 tests 3 and 5 at each try. Type 7 is read back
//! sealed (`fetchCredentialData:` 0x2963fbbd4), after
//! `LACCredentialExtractablePasswordAuthorizer` 0x1b246f28c checked its age:
//! environment variable 71, the milliseconds since boot
//! (`DataProvider_SEPTimeSinceBootInMs`), less the item's property 1, the
//! same clock when it was set (0 with no item). The keystore's verify reads
//! type 5 through [`Link::passphrase`] when the context holds no
//! PassphraseEntered credential.
//!
//! **ACL constraints.** VerifyAclConstraint (11) and, with an operation, 32
//! (`verifyAclConstraintSerialized` 0xfffffe00092aa610) answer as
//! VerifyPolicy does. A DER boolean needs no credential: true is satisfied,
//! false is not. LocalAuthentication sends one while System Settings is in use
//! (38 bytes, a 3-byte constraint and a 2-byte operation), not for the
//! password sheet. With an operation the context must exist
//! (`getContextOperationCounter` 0xfffffe00092a0300).
//!
//! **Environment.** Get- and SetEnvironmentVariable reach the variables of
//! [`environment`]; Lockdown Mode (41), which lives in the persistent
//! locker, reads as off.
//!
//! **Model.** Only PassphraseEntered is added from the AP: PasscodeValidated
//! comes from the keystore's verify ([`Link::passcode_validated`]), and
//! PasscodeValidated2, the volume owner's, from its volume-key unwrap
//! ([`Link::owner_validated`]), so no client can claim a passcode it did not
//! give. The global set, other
//! credential types, credential lifetimes beyond their context, usage
//! counts, operation counts, ACL parameters and constraints other than a
//! boolean, context data parameters other than transport encryption, data
//! lifetimes and properties other than 1, and storage protection at rest (flags bit 1) are not
//! modeled; each is named once when a request needs it.
use super::super::Entropy;
use super::super::observe::Journal;
use super::environment::{Refused, Variables};
use super::policy;
use super::transport;
use crate::Result;
use alloc::{format, string::String, vec, vec::Vec};
use stela_contracts::refuse;
use zeroize::Zeroizing;

pub const HANDLE_BYTES: usize = 16;
/// An ACM context's handle, which is also its external form.
pub type Handle = [u8; HANDLE_BYTES];
const NULL_HANDLE: Handle = [0; HANDLE_BYTES];
const GLOBAL_HANDLE: Handle = [0xff; HANDLE_BYTES];

/// `handleExists` 0xfffffe0009293480 on a context never externalized.
const NOT_EXTERNALIZED: i32 = -1;
/// `findCredentialSet` 0xfffffe000928b188 for a handle in no set.
const NO_CONTEXT: i32 = -2;
/// kACMErrorBadParameter.
pub(super) const BAD_PARAMETER: i32 = -3;
/// The non-auto-disposable sets are all used.
const POOL_FULL: i32 = -31;

const CONTEXT_CREATE: u8 = 1;
const CONTEXT_DELETE: u8 = 2;
const VERIFY_POLICY: u8 = 3;
const VERIFY_ACL_CONSTRAINT: u8 = 11;
const VERIFY_ACL_CONSTRAINT_FOR_OPERATION: u8 = 32;
const CONTAINS_CREDENTIAL_TYPE: u8 = 4;
const ADD_CREDENTIAL: u8 = 5;
const REMOVE_CREDENTIAL_BY_TYPE: u8 = 9;
/// Also what `performSCRDInitialization` sends with no input: the level is
/// the command head's byte 5 (`_ProcessRawCommand`+0x678).
const SET_LOGGING_LEVEL: u8 = 10;
const HANDLE_EXISTS: u8 = 18;
const EXTERNALIZE_CONTEXT: u8 = 19;
const GET_SUPPORTED_VERSION: u8 = 22;
const SET_ENVIRONMENT_VARIABLE: u8 = 24;
const GET_ENVIRONMENT_VARIABLE: u8 = 25;
/// SetEnvironmentVariable with parameters: `ACMCmdRequest_
/// SetEnvironmentVariableExtended`, the u32 variable, the u32 version
/// [`EXTENDED_VERSION`], the u32 data length, 32 bytes of policy parameters
/// and the data at [`EXTENDED_DATA`].
const SET_ENVIRONMENT_VARIABLE_EXTENDED: u8 = 44;
const CONTEXT_CREATE_WITH_TRACKING: u8 = 36;
const HANDLE_EXISTS_WITH_TRACKING: u8 = 37;
const CONTEXT_CREATE_NON_AUTO_DISPOSABLE_WITH_TRACKING: u8 = 52;
const CONTEXT_SET_DATA: u8 = 40;
const CONTEXT_GET_DATA: u8 = 41;

/// A storage data type's slot (`_storageSlots`).
struct Slot {
    /// The callers that may get it (+8) and set it (+0x10).
    read: u64,
    write: u64,
    /// Its largest item (+0x20).
    largest: usize,
}

const ALL: u64 = u64::MAX;
const SEP_ONLY: u64 = 0x2000_0000_0000_0000;
const AP_DOMAIN: u64 = 0xf_000f_ffff;
/// The AP's callers (module docs).
const AP_CALLERS: u64 = 0xf_ffff;
/// The kernel's own requests, and the session UIDs they come with.
const KERNEL_CALLER: u64 = 0x0200_0000;
const KERNEL_SESSIONS: [u32; 2] = [-1i32 as u32, -2i32 as u32];

const fn slot(read: u64, write: u64, largest: usize) -> Slot {
    Slot {
        read,
        write,
        largest,
    }
}

const SLOTS: [Slot; 15] = [
    slot(0, 0, 0),
    slot(ALL, ALL, 0xe00),
    slot(0x1200_0000_0000, 0x1200_0000_0000, 0x20),
    slot(ALL, ALL, 0xe00),
    slot(0x2000_0400_0000_0000, SEP_ONLY, 0x6f8),
    slot(0x0800_0000_ff00_0000, AP_DOMAIN, 0x100),
    slot(0x0400_0000_0000, 0x8000_0000_0000, 0xe00),
    slot(ALL, ALL, 0x100),
    slot(SEP_ONLY, SEP_ONLY, 0x2b),
    slot(SEP_ONLY, 2, 0x14),
    slot(ALL, ALL, 0x10),
    slot(AP_CALLERS, AP_CALLERS, 0xe00),
    slot(ALL, SEP_ONLY, 0x100),
    slot(AP_CALLERS, 0, transport::SEED_BYTES),
    slot(0, SEP_ONLY, 0x20),
];
/// The type whose item is the passphrase the SEP reads.
const PASSPHRASE: u32 = 5;
/// The type of the extractable password (`LACCredentialExtractablePassword`),
/// which some sheets set instead of [`PASSPHRASE`].
const EXTRACTABLE_PASSWORD: u32 = 7;
/// The type the seed provider answers.
const TRANSPORT_SEED: u32 = 13;
/// GetData's property for when the item was set.
const SET_AT: u32 = 1;
/// `Permissions_VerifyCaller` for a caller the mask does not name.
const NOT_PERMITTED: i32 = -1;
/// SetData's parameter whose one byte is the transport encryption version.
const TRANSPORT_PARAMETER: u32 = 14;
/// SetData's parameter whose one nonzero byte allows only no data
/// (`Storage_SetData` 0xfffffe00092f3f94: -3 with data).
const NO_DATA_PARAMETER: u32 = 16;
/// SetData's bytes before its data: the handle, the type and the length.
const SET_DATA_HEAD: usize = HANDLE_BYTES + 8;
/// GetData's bytes before its parameters: the handle, the type and
/// property, and the size-only byte.
const GET_DATA_HEAD: usize = HANDLE_BYTES + 5;
/// `validateInputData` for data past its slot's size.
const TOO_LARGE: i32 = -20;

/// `_getVersion` 0xfffffe0009299478's answer.
const SUPPORTED_VERSION: u8 = 2;
/// `gACMLoggingLevel`'s initial value in the kext (0xfffffe000cb40988),
/// taken as sepOS's until the kernel sets one.
const INITIAL_LOGGING_LEVEL: u8 = 0x28;
/// The environment variable `LDMCheckParity` compares with NVRAM.
const LOCKDOWN_MODE: u32 = 41;
const LOCKDOWN_OFF: u8 = 0;
/// The environment variable `DataProvider_SEPTimeSinceBootInMs` answers.
const TIME_SINCE_BOOT: u32 = 71;
/// The environment variable the context pool's statistics provider answers
/// (0xfffffe00092e3c6c, registered by `InitCredentialEngine`).
const POOL_STATISTICS: u32 = 69;
/// The provider's answer is 0x1a bytes: the pool's size and its
/// non-auto-disposable bound as two u16, then eleven u16 counts
/// (0xfffffe00092e3a44).
const POOL_AGE_LIMITS: [u64; 7] = [
    604_801_000,
    86_401_000,
    43_201_000,
    3_601_000,
    1_801_000,
    601_000,
    61_000,
];
/// The executor's answer to a command shorter than its input
/// (`Exec_ACMGetEnvironmentVariable`+0x194,
/// `Exec_ACMSetEnvironmentVariable` 0xfffffe0009289668 +0x1b8, +0x248).
const SHORT_COMMAND: i32 = -5;
/// `kCmdCurrentVersion_SetEnvironmentVariableExtended`.
const EXTENDED_VERSION: u32 = 2;
const EXTENDED_DATA: usize = 0x2c;
/// The executor's answer to another extended version (+0x240).
const BAD_VERSION: i32 = -15;

const SETS: usize = 0x100;
const NON_AUTO_DISPOSABLE_SETS: usize = 0xc0;
const TRACKING_MODULUS: u32 = 99_901;
const TRACKING_BASE: u32 = 100;
/// Tries for a fresh random handle; a bound of the model, not of ACM.
const HANDLE_TRIES: usize = 8;
/// Credentials one context holds; a bound of the model, not of ACM.
const CREDENTIALS_PER_SET: usize = 16;

pub(super) const PASSCODE_VALIDATED: u32 = 1;
/// PasscodeValidated2, which names a volume's crypto user and is what macOS's
/// BootPolicy looks for (`_verifyBootPolicy`).
const OWNER_VALIDATED: u32 = 10;
const PASSPHRASE_ENTERED: u32 = 2;
const CREDENTIAL_HEADER: usize = 0x20;
const PASSPHRASE_DATA: usize = 0x88;
const PASSPHRASE_MAX: usize = 0x80;
const PASSCODE_VALIDATED_DATA: usize = 0x1c;
const SCOPE_CONTEXT: u32 = 1;
const ADD_INPUT_MIN: usize = 0x34;
const TYPE_AND_SCOPE_INPUT: usize = HANDLE_BYTES + 8;

/// A command's head after the magic.
#[derive(Clone, Copy)]
pub(super) struct Head {
    pub command: u8,
    /// Byte 5: the level of [`SET_LOGGING_LEVEL`].
    pub argument: u8,
    /// Byte 7: the version the requirement serializer follows.
    pub version: u8,
    /// The session UID of the request's payload.
    pub session: u32,
}

impl Head {
    /// The storage callers this request stands for.
    fn callers(&self) -> u64 {
        if KERNEL_SESSIONS.contains(&self.session) {
            AP_CALLERS | KERNEL_CALLER
        } else {
            AP_CALLERS
        }
    }
}

/// Why a command produced no output.
pub(super) enum Failure {
    /// The executor's own answer: its ACM error code.
    Acm(i32),
    /// Outside the model: refused and reported.
    Unmodeled(stela_contracts::Refusal),
}

impl From<i32> for Failure {
    fn from(code: i32) -> Self {
        Self::Acm(code)
    }
}

/// What the keystore asks of the credential manager inside the SEP.
pub trait Link {
    /// The passphrase of the newest PassphraseEntered credential in
    /// `context`, or with none its passphrase context data (type 5, or
    /// failing that the extractable password, type 7).
    fn passphrase(&self, context: &Handle) -> Result<Zeroizing<Vec<u8>>>;
    fn exists(&self, context: &Handle) -> bool;
    /// The passphrase `context` stands for: the later of the one its
    /// PasscodeValidated credential was given for and the one typed into it
    /// ([`Self::passphrase`]).
    /// A verify may take the password from one context and credit another,
    /// and a volume-key unwrap then names the credited one.
    fn proven_passphrase(&self, context: &Handle) -> Result<Zeroizing<Vec<u8>>>;
    /// Give `context` a PasscodeValidated credential for `passphrase`, which
    /// opened a user keybag. It stays in the SEP, for
    /// [`Self::proven_passphrase`], as long as the credential.
    fn passcode_validated(&mut self, context: &Handle, passphrase: &[u8]) -> Result<()>;
    /// Give `context` a PasscodeValidated2 credential: `passphrase` opened a
    /// volume owner's KEK. That is no keybag verify, so it gives no
    /// PasscodeValidated, and a later verify of another password takes it
    /// away.
    fn owner_validated(&mut self, context: &Handle, passphrase: &[u8]) -> Result<()>;
}

/// No credential manager: every ACM reference is refused.
pub struct Unlinked;

impl Link for Unlinked {
    fn passphrase(&self, _: &Handle) -> Result<Zeroizing<Vec<u8>>> {
        Err(refuse!(
            "SEP keybag verify names an ACM context, and no credential manager runs"
        ))
    }
    fn exists(&self, _: &Handle) -> bool {
        false
    }
    fn proven_passphrase(&self, context: &Handle) -> Result<Zeroizing<Vec<u8>>> {
        self.passphrase(context)
    }
    fn passcode_validated(&mut self, _: &Handle, _: &[u8]) -> Result<()> {
        Err(refuse!(
            "SEP keybag verify names an ACM context, and no credential manager runs"
        ))
    }
    fn owner_validated(&mut self, context: &Handle, passphrase: &[u8]) -> Result<()> {
        self.passcode_validated(context, passphrase)
    }
}

struct Credential {
    kind: u32,
    /// [`Credentials::now`] when it was given (+0x10 of its header); a volume
    /// owner's, when the password behind it was.
    given: u64,
    data: Zeroizing<Vec<u8>>,
    /// The passphrase a PasscodeValidated or a PasscodeValidated2 was given
    /// for, kept as long as the credential. No request reads it.
    proven: Option<Zeroizing<Vec<u8>>>,
}

/// One item of a context's storage.
struct Item {
    kind: u32,
    /// [`Credentials::now`] when it was set.
    set_at: u64,
    data: Zeroizing<Vec<u8>>,
}

struct Set {
    handle: Handle,
    tracking: u32,
    non_auto_disposable: bool,
    externalized: bool,
    /// Its place in the use order: larger is more recent.
    used: u64,
    /// [`Credentials::now`] when it was made.
    created: u64,
    credentials: Vec<Credential>,
    /// The storage's items, one per data type.
    data: Vec<Item>,
    /// Its transport seed was made (flag 0x40).
    seeded: bool,
}

/// ACM's credential sets, as the SEP keeps them for this boot.
pub struct Credentials {
    sets: Vec<Set>,
    /// The transport seeds' salt, drawn when a seed is first made.
    salt: Option<Zeroizing<[u8; transport::SALT_BYTES]>>,
    /// Milliseconds of the system counter at the request served.
    now: u64,
    tracking: u32,
    uses: u64,
    logging: u8,
    variables: Variables,
    diagnostics: Journal,
    reported: Vec<String>,
}

impl Default for Credentials {
    fn default() -> Self {
        Self {
            sets: Vec::new(),
            salt: None,
            now: 0,
            tracking: 0,
            uses: 0,
            logging: INITIAL_LOGGING_LEVEL,
            variables: Variables::new(),
            diagnostics: Journal::default(),
            reported: Vec::new(),
        }
    }
}

impl Credentials {
    /// Name what is not modeled, once per boot each; never a secret.
    fn report(&mut self, line: String) {
        if !self.reported.contains(&line) {
            self.diagnostics
                .record(format!("SEP credential manager: {line}"));
            self.reported.push(line);
        }
    }

    fn unmodeled(&mut self, line: String, reason: stela_contracts::Refusal) -> Failure {
        self.report(line);
        Failure::Unmodeled(reason)
    }

    /// The diagnostics lines waiting for the boot log.
    pub(in super::super) fn diagnostics(&mut self) -> impl Iterator<Item = String> + '_ {
        self.diagnostics.drain()
    }

    /// The time, in milliseconds since boot, of the requests that follow.
    pub(in super::super) fn set_time(&mut self, milliseconds: u64) {
        self.now = milliseconds;
    }

    /// The contexts a volume owner's passcode was verified for
    /// ([`Link::owner_validated`]), which a BootPolicy request may name as its
    /// authorization. Deleting a context, or removing the credential from it,
    /// ends that.
    pub(in super::super) fn owner_contexts(&self) -> Vec<Handle> {
        let owned = |set: &&Set| set.credentials.iter().any(|c| c.kind == OWNER_VALIDATED);
        self.sets
            .iter()
            .filter(owned)
            .map(|set| set.handle)
            .collect()
    }

    /// Give `context` one credential of `kind`, in place of an earlier one.
    fn credit(
        &mut self,
        context: &Handle,
        kind: u32,
        data: usize,
        proven: &[u8],
        given: u64,
    ) -> Result<()> {
        let set = self
            .sets
            .iter_mut()
            .find(|set| set.handle == *context)
            .ok_or(refuse!(
                "SEP keystore verify's ACM context was deleted before the verify ended"
            ))?;
        set.credentials.retain(|credential| credential.kind != kind);
        if set.credentials.len() >= CREDENTIALS_PER_SET {
            set.credentials.remove(0);
        }
        set.credentials.push(Credential {
            kind,
            given,
            data: Zeroizing::new(vec![0; data]),
            proven: Some(Zeroizing::new(proven.to_vec())),
        });
        Ok(())
    }

    /// The contexts in the pool.
    #[cfg(test)]
    pub fn contexts(&self) -> usize {
        self.sets.len()
    }

    /// Run one command on `input`, the bytes after its head.
    pub(super) fn execute(
        &mut self,
        head: Head,
        input: &[u8],
        entropy: &mut dyn Entropy,
    ) -> core::result::Result<Vec<u8>, Failure> {
        match head.command {
            GET_SUPPORTED_VERSION => {
                if input.len() != 1 {
                    return Err(BAD_PARAMETER.into());
                }
                Ok(vec![SUPPORTED_VERSION])
            }
            SET_LOGGING_LEVEL => {
                self.logging = head.argument;
                Ok(Vec::new())
            }
            CONTEXT_CREATE
            | CONTEXT_CREATE_WITH_TRACKING
            | CONTEXT_CREATE_NON_AUTO_DISPOSABLE_WITH_TRACKING => self.create(
                input,
                head.command == CONTEXT_CREATE_NON_AUTO_DISPOSABLE_WITH_TRACKING,
                head.command != CONTEXT_CREATE,
                entropy,
            ),
            CONTEXT_DELETE => {
                let handle = handle_input(input)?;
                usable(&handle)?;
                let at = self.position(&handle)?;
                self.delete(at);
                Ok(Vec::new())
            }
            HANDLE_EXISTS | HANDLE_EXISTS_WITH_TRACKING => {
                let handle = handle_input(input)?;
                if handle == GLOBAL_HANDLE {
                    return Err(self.global("handle query"));
                }
                let set = self.find(&handle)?;
                if !set.externalized {
                    return Err(NOT_EXTERNALIZED.into());
                }
                let tracking = set.tracking;
                // handleExistsSerialized 0xfffffe0009298678: u32 1, then for
                // 37 the tracking number at byte 5. Byte 4 is not written
                // there; this model sends 0.
                let mut output = vec![0; 5];
                output[0] = 1;
                if head.command == HANDLE_EXISTS_WITH_TRACKING {
                    output.extend_from_slice(&tracking.to_le_bytes());
                }
                Ok(output)
            }
            EXTERNALIZE_CONTEXT => {
                let handle = handle_input(input)?;
                usable(&handle)?;
                self.find(&handle)?.externalized = true;
                Ok(Vec::new())
            }
            ADD_CREDENTIAL => self.add(input),
            CONTAINS_CREDENTIAL_TYPE | REMOVE_CREDENTIAL_BY_TYPE => {
                let (handle, kind, scope) = type_and_scope(input)?;
                if handle == NULL_HANDLE {
                    return Err(BAD_PARAMETER.into());
                }
                if scope != SCOPE_CONTEXT || handle == GLOBAL_HANDLE {
                    return Err(self.global("credential scope other than the context"));
                }
                let set = self.find(&handle)?;
                if head.command == REMOVE_CREDENTIAL_BY_TYPE {
                    set.credentials.retain(|credential| credential.kind != kind);
                    return Ok(Vec::new());
                }
                // containsCredentialType 0xfffffe0009292c08 fails a type
                // the set lacks with kACMErrorNotFound, -7, which
                // containsCredentialTypeSerialized 0xfffffe000929823c
                // answers as a u32 0.
                let found = set.credentials.iter().any(|c| c.kind == kind);
                Ok(u32::from(found).to_le_bytes().to_vec())
            }
            VERIFY_POLICY => self.verify_policy(head.version, input),
            VERIFY_ACL_CONSTRAINT | VERIFY_ACL_CONSTRAINT_FOR_OPERATION => self
                .verify_acl_constraint(input, head.command == VERIFY_ACL_CONSTRAINT_FOR_OPERATION),
            CONTEXT_SET_DATA => self
                .set_data(head.callers(), input, entropy)
                .map(|()| Vec::new()),
            CONTEXT_GET_DATA => self.get_data(head.callers(), input, entropy),
            GET_ENVIRONMENT_VARIABLE => self.environment_variable(input),
            SET_ENVIRONMENT_VARIABLE | SET_ENVIRONMENT_VARIABLE_EXTENDED => self
                .set_environment_variable(head.command == SET_ENVIRONMENT_VARIABLE_EXTENDED, input)
                .map(|()| Vec::new()),
            command => {
                let leading = input.get(..4).map_or(0, |word| {
                    u32::from_le_bytes(word.try_into().expect("4 bytes"))
                });
                Err(self.unmodeled(
                    format!("command {command} is not implemented"),
                    refuse!(
                        "SEP credential manager command is not implemented",
                        command,
                        input = input.len(),
                        leading = %format_args!("{leading:#x}")
                    ),
                ))
            }
        }
    }

    /// GetEnvironmentVariable (`Exec_ACMGetEnvironmentVariable`
    /// 0xfffffe000928948c): no input is -3, less than the u32 variable is
    /// -5, and bytes after it are not read. The output is the variable's
    /// data ([`Variables::get`]).
    fn environment_variable(&mut self, input: &[u8]) -> core::result::Result<Vec<u8>, Failure> {
        if input.is_empty() {
            return Err(BAD_PARAMETER.into());
        }
        let Some(word) = input.get(..4) else {
            return Err(SHORT_COMMAND.into());
        };
        let variable = u32::from_le_bytes(word.try_into().expect("4 bytes"));
        if variable == LOCKDOWN_MODE {
            // LDMCheckParity reads one byte: Lockdown Mode is off, so
            // enabling it does not survive a reboot.
            return Ok(vec![LOCKDOWN_OFF]);
        }
        if variable == TIME_SINCE_BOOT {
            return Ok(self.now.to_le_bytes().to_vec());
        }
        if variable == POOL_STATISTICS {
            return Ok(self.pool_statistics());
        }
        let answer = self.variables.get(variable);
        answer.map_err(|refused| self.environment_refused(refused))
    }

    /// The pool's statistics (variable 69), which LocalAuthentication reads
    /// whenever it makes a context: with no answer it takes the pool for
    /// full and deletes the caller's own earlier context for the new one.
    /// The sets in use, those auto-disposable and not, then by age
    /// (milliseconds since made): at least 7 days, 1 day, 12 hours, 1 hour,
    /// 30 minutes, 10 minutes, 61 seconds, and the rest.
    fn pool_statistics(&self) -> Vec<u8> {
        let pinned = self
            .sets
            .iter()
            .filter(|set| set.non_auto_disposable)
            .count();
        let mut counts = [0u16; 11];
        counts[0] = self.sets.len() as u16;
        counts[1] = (self.sets.len() - pinned) as u16;
        counts[2] = pinned as u16;
        for set in &self.sets {
            let age = self.now.saturating_sub(set.created);
            let bucket = POOL_AGE_LIMITS
                .iter()
                .position(|&limit| age >= limit)
                .unwrap_or(POOL_AGE_LIMITS.len());
            counts[3 + bucket] += 1;
        }
        let mut answer = Vec::with_capacity(26);
        answer.extend_from_slice(&(SETS as u16).to_le_bytes());
        answer.extend_from_slice(&(NON_AUTO_DISPOSABLE_SETS as u16).to_le_bytes());
        for count in counts {
            answer.extend_from_slice(&count.to_le_bytes());
        }
        answer
    }

    /// SetEnvironmentVariable (`Exec_ACMSetEnvironmentVariable`
    /// 0xfffffe0009289668). Command 24: no input is -3, less than the u32
    /// variable -5, and the rest is the data (none clears). Command 44: up
    /// to the data offset -5, another version -15, input shorter than its
    /// data -5, and a data length of 0 clears. The policy parameters only
    /// matter to variables with a policy, which [`Variables::set`] refuses.
    fn set_environment_variable(
        &mut self,
        extended: bool,
        input: &[u8],
    ) -> core::result::Result<(), Failure> {
        if input.is_empty() {
            return Err(BAD_PARAMETER.into());
        }
        let word = |at: usize| {
            input
                .get(at..at + 4)
                .map(|word| u32::from_le_bytes(word.try_into().expect("4 bytes")))
        };
        let (variable, data) = if extended {
            let (Some(variable), Some(version), Some(length)) = (word(0), word(4), word(8)) else {
                return Err(SHORT_COMMAND.into());
            };
            if input.len() < EXTENDED_DATA {
                return Err(SHORT_COMMAND.into());
            }
            if version != EXTENDED_VERSION {
                return Err(BAD_VERSION.into());
            }
            let Some(data) = input.get(EXTENDED_DATA..EXTENDED_DATA + length as usize) else {
                return Err(SHORT_COMMAND.into());
            };
            (variable, (length != 0).then_some(data))
        } else {
            let Some(variable) = word(0) else {
                return Err(SHORT_COMMAND.into());
            };
            let data = &input[4..];
            (variable, (!data.is_empty()).then_some(data))
        };
        let answer = self.variables.set(variable, data);
        answer.map_err(|refused| self.environment_refused(refused))
    }

    fn environment_refused(&mut self, refused: Refused) -> Failure {
        match refused {
            Refused::Acm(code) => code.into(),
            Refused::Unmodeled(variable, what) => self.unmodeled(
                Refused::line(variable, what),
                refuse!(
                    "SEP credential manager does not model this environment variable use",
                    variable,
                    what
                ),
            ),
        }
    }

    fn global(&mut self, what: &'static str) -> Failure {
        self.unmodeled(
            format!("the global credential set ({what}) is not modeled"),
            refuse!(
                "SEP credential manager does not model the global credential set",
                what
            ),
        )
    }

    fn create(
        &mut self,
        input: &[u8],
        non_auto_disposable: bool,
        tracked: bool,
        entropy: &mut dyn Entropy,
    ) -> core::result::Result<Vec<u8>, Failure> {
        // The session UID: CreateCredentialSet logs it and keeps it in the
        // set; nothing this model serves reads it.
        if input.len() != 4 {
            return Err(BAD_PARAMETER.into());
        }
        let pinned = self
            .sets
            .iter()
            .filter(|set| set.non_auto_disposable)
            .count();
        if non_auto_disposable && pinned >= NON_AUTO_DISPOSABLE_SETS {
            return Err(POOL_FULL.into());
        }
        let mut handle = NULL_HANDLE;
        let mut fresh = false;
        for _ in 0..HANDLE_TRIES {
            entropy.fill(&mut handle).map_err(Failure::Unmodeled)?;
            if handle != NULL_HANDLE
                && handle != GLOBAL_HANDLE
                && self.sets.iter().all(|set| set.handle != handle)
            {
                fresh = true;
                break;
            }
        }
        if !fresh {
            return Err(Failure::Unmodeled(refuse!(
                "SEP credential manager drew no fresh context handle"
            )));
        }
        if self.sets.len() >= SETS {
            // The least recently used auto-disposable set gives way. With
            // none, the reference deletes nothing and fails (inferred:
            // deleteCredentialSetEntry of no entry).
            let oldest = self
                .sets
                .iter()
                .enumerate()
                .filter(|(_, set)| !set.non_auto_disposable)
                .min_by_key(|(_, set)| set.used)
                .map(|(at, _)| at)
                .ok_or(BAD_PARAMETER)?;
            self.delete(oldest);
        }
        let tracking = self.tracking % TRACKING_MODULUS + TRACKING_BASE;
        self.tracking = self.tracking.wrapping_add(1);
        self.uses += 1;
        self.sets.push(Set {
            handle,
            tracking,
            non_auto_disposable,
            externalized: false,
            used: self.uses,
            created: self.now,
            credentials: Vec::new(),
            data: Vec::new(),
            seeded: false,
        });
        let mut output = handle.to_vec();
        output.push(self.logging);
        if tracked {
            output.extend_from_slice(&tracking.to_le_bytes());
        }
        Ok(output)
    }

    /// Delete the set at `at`; with no seeded set left, the seeds' salt
    /// goes too (`deleteCredentialSetEntry`, [`transport`]).
    fn delete(&mut self, at: usize) {
        self.sets.remove(at);
        if !self.sets.iter().any(|set| set.seeded) {
            self.salt = None;
        }
    }

    fn position(&self, handle: &Handle) -> core::result::Result<usize, Failure> {
        self.sets
            .iter()
            .position(|set| set.handle == *handle)
            .ok_or(Failure::Acm(NO_CONTEXT))
    }

    /// The set of `handle`, now its most recent use.
    fn find(&mut self, handle: &Handle) -> core::result::Result<&mut Set, Failure> {
        if *handle == NULL_HANDLE {
            return Err(BAD_PARAMETER.into());
        }
        let at = self.position(handle)?;
        self.uses += 1;
        let set = &mut self.sets[at];
        set.used = self.uses;
        Ok(set)
    }

    fn add(&mut self, input: &[u8]) -> core::result::Result<Vec<u8>, Failure> {
        if input.len() < ADD_INPUT_MIN {
            return Err(BAD_PARAMETER.into());
        }
        let handle: Handle = input[..HANDLE_BYTES].try_into().expect("16 bytes");
        let header = &input[HANDLE_BYTES..HANDLE_BYTES + CREDENTIAL_HEADER];
        let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().expect("4 bytes"));
        let (kind, domain, count, length) = (word(0), word(4), word(8), word(0x1c) as usize);
        if !(1..=0x17).contains(&kind) || domain >= 4 || count > 0x100 {
            return Err(BAD_PARAMETER.into());
        }
        if kind != PASSPHRASE_ENTERED {
            return Err(self.unmodeled(
                format!("adding credential type {kind} is not modeled"),
                refuse!(
                    "SEP credential manager does not add this credential type",
                    kind
                ),
            ));
        }
        let data_at = HANDLE_BYTES + CREDENTIAL_HEADER;
        if length != PASSPHRASE_DATA || input.len() < data_at + length + 4 {
            return Err(BAD_PARAMETER.into());
        }
        let data = &input[data_at..data_at + length];
        let passphrase = u32::from_le_bytes(data[4..8].try_into().expect("4 bytes")) as usize;
        if passphrase > PASSPHRASE_MAX {
            return Err(BAD_PARAMETER.into());
        }
        let scope = u32::from_le_bytes(
            input[data_at + length..data_at + length + 4]
                .try_into()
                .expect("4 bytes"),
        );
        if handle == NULL_HANDLE {
            return Err(BAD_PARAMETER.into());
        }
        if scope != SCOPE_CONTEXT || handle == GLOBAL_HANDLE {
            return Err(self.global("credential scope other than the context"));
        }
        let given = self.now;
        let set = self.find(&handle)?;
        if set.credentials.len() >= CREDENTIALS_PER_SET {
            set.credentials.remove(0);
        }
        set.credentials.push(Credential {
            kind,
            given,
            data: Zeroizing::new(data.to_vec()),
            proven: None,
        });
        Ok(Vec::new())
    }

    /// The slot of data type `kind`: -3 past the table.
    fn slot(kind: u32) -> core::result::Result<&'static Slot, Failure> {
        Ok(SLOTS.get(kind as usize).ok_or(BAD_PARAMETER)?)
    }

    /// The set of a storage command's `handle`.
    fn storage(&mut self, handle: &Handle) -> core::result::Result<&mut Set, Failure> {
        if *handle == GLOBAL_HANDLE {
            return Err(self.global("context data"));
        }
        self.find(handle)
    }

    /// Name the parameters no slot evaluates here, such as an ACL (11).
    fn parameters_unchecked(&mut self, parameters: &[(u32, &[u8])]) {
        if parameters
            .iter()
            .any(|&(kind, _)| kind != TRANSPORT_PARAMETER)
        {
            self.report(String::from(
                "context data parameters other than transport encryption, such as an ACL, are not evaluated",
            ));
        }
    }

    /// The transport seed of the context `handle`, which marks it seeded;
    /// the salt is drawn first (`OTI_TransportSeed_StorageDataProvider`).
    fn transport_seed(
        &mut self,
        handle: &Handle,
        entropy: &mut dyn Entropy,
    ) -> core::result::Result<Zeroizing<[u8; transport::SEED_BYTES]>, Failure> {
        if self.salt.is_none() {
            let mut salt = Zeroizing::new([0; transport::SALT_BYTES]);
            entropy.fill(&mut *salt).map_err(Failure::Unmodeled)?;
            self.salt = Some(salt);
        }
        self.find(handle)?.seeded = true;
        let salt = self.salt.as_ref().expect("drawn above");
        Ok(transport::seed(handle, salt))
    }

    /// ContextSetData: store `kind`'s data in the context, opened first
    /// when it comes under transport encryption, or clear it.
    fn set_data(
        &mut self,
        callers: u64,
        input: &[u8],
        entropy: &mut dyn Entropy,
    ) -> core::result::Result<(), Failure> {
        if input.len() < SET_DATA_HEAD {
            return Err(BAD_PARAMETER.into());
        }
        let handle: Handle = input[..HANDLE_BYTES].try_into().expect("16 bytes");
        let word = |at: usize| u32::from_le_bytes(input[at..at + 4].try_into().expect("4 bytes"));
        let (kind, length) = (word(HANDLE_BYTES), word(HANDLE_BYTES + 4) as usize);
        let data = input
            .get(SET_DATA_HEAD..SET_DATA_HEAD + length)
            .ok_or(BAD_PARAMETER)?;
        let parameters = policy::parameter_list(&input[SET_DATA_HEAD + length..])?;
        // The context first (`Storage_GetForContext`), then the slot.
        self.storage(&handle)?;
        let slot = Self::slot(kind)?;
        if slot.write & callers == 0 {
            return Err(NOT_PERMITTED.into());
        }
        if length > slot.largest {
            return Err(TOO_LARGE.into());
        }
        self.parameters_unchecked(&parameters);
        let no_data = parameters
            .iter()
            .any(|&(kind, value)| kind == NO_DATA_PARAMETER && value.len() == 1 && value[0] != 0);
        if no_data && !data.is_empty() {
            return Err(BAD_PARAMETER.into());
        }
        if data.is_empty() {
            self.storage(&handle)?.data.retain(|item| item.kind != kind);
            return Ok(());
        }
        let version = transport_version(&parameters);
        let data = if version == 0 {
            Zeroizing::new(data.to_vec())
        } else {
            let seed = self.transport_seed(&handle, entropy)?;
            let opened = transport::open(version, &seed, &handle, data);
            // For the boot log: which credential the password sheet sets,
            // never its bytes or length.
            self.report(match opened {
                Ok(_) => format!("context data type {kind} was set under transport encryption"),
                Err(code) => format!(
                    "context data type {kind} under transport encryption did not open ({code})"
                ),
            });
            opened?
        };
        let set_at = self.now;
        let set = self.storage(&handle)?;
        set.data.retain(|item| item.kind != kind);
        set.data.push(Item { kind, set_at, data });
        Ok(())
    }

    /// ContextGetData: the context's data of a type, or its length; the
    /// transport seed is made, not stored.
    fn get_data(
        &mut self,
        callers: u64,
        input: &[u8],
        entropy: &mut dyn Entropy,
    ) -> core::result::Result<Vec<u8>, Failure> {
        if input.len() < GET_DATA_HEAD {
            return Err(BAD_PARAMETER.into());
        }
        let handle: Handle = input[..HANDLE_BYTES].try_into().expect("16 bytes");
        let word = u32::from_le_bytes(
            input[HANDLE_BYTES..HANDLE_BYTES + 4]
                .try_into()
                .expect("4 bytes"),
        );
        let (kind, property) = (word & 0xffff, word >> 16);
        let size_only = input[HANDLE_BYTES + 4] != 0;
        let parameters = policy::parameter_list(&input[GET_DATA_HEAD..])?;
        self.storage(&handle)?;
        if Self::slot(kind)?.read & callers == 0 {
            return Err(NOT_PERMITTED.into());
        }
        if property > SET_AT || (property == SET_AT && kind == TRANSPORT_SEED) {
            return Err(self.unmodeled(
                format!("context data property {property} is not modeled"),
                refuse!(
                    "SEP credential manager does not model this context data property",
                    property
                ),
            ));
        }
        self.parameters_unchecked(&parameters);
        if kind == TRANSPORT_SEED {
            let seed = self.transport_seed(&handle, entropy)?;
            return Ok(if size_only {
                (seed.len() as u32).to_le_bytes().to_vec()
            } else {
                seed.to_vec()
            });
        }
        let item = self
            .storage(&handle)?
            .data
            .iter()
            .find(|item| item.kind == kind);
        let data = if property == SET_AT {
            let set_at = item.map_or(0, |item| item.set_at);
            Zeroizing::new(set_at.to_le_bytes().to_vec())
        } else {
            item.map(|item| item.data.clone()).unwrap_or_default()
        };
        let version = transport_version(&parameters);
        if version == 0 || data.is_empty() {
            return Ok(if size_only {
                (data.len() as u32).to_le_bytes().to_vec()
            } else {
                data.to_vec()
            });
        }
        let length = transport::sealed_length(version, data.len())?;
        if size_only {
            return Ok((length as u32).to_le_bytes().to_vec());
        }
        let seed = self.transport_seed(&handle, entropy)?;
        let mut iv = [0; transport::IV_BYTES];
        entropy.fill(&mut iv).map_err(Failure::Unmodeled)?;
        Ok(transport::seal(version, &seed, &handle, &iv, &data))
    }

    /// VerifyAclConstraint, with an operation for command 32: a boolean
    /// constraint, whose answer rests on no credential.
    fn verify_acl_constraint(
        &mut self,
        input: &[u8],
        for_operation: bool,
    ) -> core::result::Result<Vec<u8>, Failure> {
        let request = policy::AclRequest::parse(input, for_operation)?;
        if request.handle == NULL_HANDLE {
            return Err(BAD_PARAMETER.into());
        }
        let Some(allowed) = request.boolean() else {
            let tag = request.constraint[0];
            return Err(self.unmodeled(
                format!("an ACL constraint with DER tag {tag:#x} is not modeled"),
                refuse!(
                    "SEP credential manager evaluates only boolean ACL constraints",
                    tag
                ),
            ));
        };
        if !request.operation.is_empty() {
            if request.handle == GLOBAL_HANDLE {
                return Err(self.global("ACL constraint"));
            }
            self.find(&request.handle)?;
        }
        let mut output = u32::from(allowed).to_le_bytes().to_vec();
        output.extend_from_slice(&policy::constant(allowed));
        Ok(output)
    }

    fn verify_policy(
        &mut self,
        version: u8,
        input: &[u8],
    ) -> core::result::Result<Vec<u8>, Failure> {
        let request = policy::Request::parse(input).map_err(Failure::Acm)?;
        let Some(policy) = policy::Policy::named(request.policy) else {
            let name = String::from_utf8_lossy(request.policy).into_owned();
            return Err(self.unmodeled(
                format!("policy {name} is not modeled"),
                refuse!("SEP credential manager does not model this policy", name),
            ));
        };
        if request.handle == GLOBAL_HANDLE {
            return Err(BAD_PARAMETER.into());
        }
        let named = policy == policy::Policy::Boot && request.names_owner()?;
        if named {
            self.report(String::from(
                "BootPolicy for a named user and token is not modeled: it is not satisfied",
            ));
        } else if !request.parameters.is_empty()
            || (policy == policy::Policy::Boot && request.maximum_age != 0)
        {
            self.report(String::from(
                "ACL parameters, such as credential age limits, are not evaluated",
            ));
        }
        let now = self.now;
        let set = self.find(&request.handle)?;
        let owner = set.credentials.iter().any(|credential| {
            credential.kind == OWNER_VALIDATED
                && now.saturating_sub(credential.given) <= policy::OWNER_AGE
        });
        let passcode = set
            .credentials
            .iter()
            .any(|credential| credential.kind == PASSCODE_VALIDATED);
        let (satisfied, requirement) = match policy {
            policy::Policy::Biometrics => policy::biometrics(version),
            policy::Policy::Watch => policy::watch(),
            policy::Policy::Boot => policy::boot(owner && !named),
            _ => policy::device_owner(policy, version, passcode),
        };
        if satisfied && !request.preflight && policy != policy::Policy::Boot {
            self.report(String::from(
                "credential usage counts are not kept: a PasscodeValidated credential lasts as long as its context",
            ));
        }
        let mut output = u32::from(satisfied).to_le_bytes().to_vec();
        output.extend_from_slice(&requirement);
        Ok(output)
    }
}

impl Credentials {
    /// [`Link::passphrase`] and when it was typed.
    fn typed(&self, context: &Handle) -> Result<(Zeroizing<Vec<u8>>, u64)> {
        let set = self
            .sets
            .iter()
            .find(|set| set.handle == *context)
            .ok_or(refuse!("SEP keybag verify's ACM secret names no context"))?;
        if let Some(credential) = set
            .credentials
            .iter()
            .rev()
            .find(|credential| credential.kind == PASSPHRASE_ENTERED)
        {
            let length = u32::from_le_bytes(credential.data[4..8].try_into().expect("4 bytes"));
            let passphrase = &credential.data[8..8 + length as usize];
            return Ok((Zeroizing::new(passphrase.to_vec()), credential.given));
        }
        // The passphrase the password sheet sets as context data, or its
        // extractable password when it sets that alone.
        let item = set
            .data
            .iter()
            .find(|item| item.kind == PASSPHRASE)
            .or_else(|| {
                set.data
                    .iter()
                    .find(|item| item.kind == EXTRACTABLE_PASSWORD)
            })
            .ok_or(refuse!(
                "SEP keybag verify's ACM context holds no entered passphrase"
            ))?;
        Ok((item.data.clone(), item.set_at))
    }

    /// [`Link::proven_passphrase`] and when it was verified or typed.
    fn stands_for(&self, context: &Handle) -> Result<(Zeroizing<Vec<u8>>, u64)> {
        // The latest of the two kinds: a password typed after a verify is
        // the one the context stands for now.
        let set = self.sets.iter().find(|set| set.handle == *context);
        let latest = set.and_then(|set| {
            let mut latest = set.credentials.iter().rev();
            latest.find(|c| matches!(c.kind, PASSCODE_VALIDATED | PASSPHRASE_ENTERED))
        });
        let proven = latest.and_then(|c| Some((c.proven.clone()?, c.given)));
        proven.map_or_else(|| self.typed(context), Ok)
    }
}

impl Link for Credentials {
    fn passphrase(&self, context: &Handle) -> Result<Zeroizing<Vec<u8>>> {
        Ok(self.typed(context)?.0)
    }

    fn exists(&self, context: &Handle) -> bool {
        *context != NULL_HANDLE && self.sets.iter().any(|set| set.handle == *context)
    }

    fn proven_passphrase(&self, context: &Handle) -> Result<Zeroizing<Vec<u8>>> {
        Ok(self.stands_for(context)?.0)
    }

    fn passcode_validated(&mut self, context: &Handle, passphrase: &[u8]) -> Result<()> {
        // For another password the context stands for another user, whose
        // ownership nothing showed.
        if let Some(set) = self.sets.iter_mut().find(|set| set.handle == *context) {
            let same = |c: &Credential| c.proven.as_ref().is_some_and(|p| p[..] == *passphrase);
            if !set
                .credentials
                .iter()
                .any(|c| c.kind == OWNER_VALIDATED && same(c))
            {
                set.credentials.retain(|c| c.kind != OWNER_VALIDATED);
            }
        }
        self.credit(
            context,
            PASSCODE_VALIDATED,
            PASSCODE_VALIDATED_DATA,
            passphrase,
            self.now,
        )
    }

    fn owner_validated(&mut self, context: &Handle, passphrase: &[u8]) -> Result<()> {
        // Its data (its flags, a user's and a token's UUID) is not modeled:
        // no request reads it back, and a policy that compares the UUIDs is
        // not satisfied by it.
        //
        // It is as old as the password the context stands for: an unwrap asks
        // nobody for it again, so it cannot make BootPolicy's time start anew.
        let given = match self.stands_for(context) {
            Ok((known, given)) if known[..] == *passphrase => given,
            _ => self.now,
        };
        self.credit(context, OWNER_VALIDATED, 0, passphrase, given)
    }
}

/// The transport encryption version of parameter 14 when it is one byte,
/// else 0, plain text (`checkTransportEncryptionVersion`).
fn transport_version(parameters: &[(u32, &[u8])]) -> u8 {
    match parameters
        .iter()
        .find(|&&(kind, _)| kind == TRANSPORT_PARAMETER)
    {
        Some(&(_, &[version])) => version,
        _ => 0,
    }
}

fn handle_input(input: &[u8]) -> core::result::Result<Handle, Failure> {
    input.try_into().map_err(|_| Failure::Acm(BAD_PARAMETER))
}

/// Delete and externalize refuse the null and the global handle.
fn usable(handle: &Handle) -> core::result::Result<(), Failure> {
    if *handle == NULL_HANDLE || *handle == GLOBAL_HANDLE {
        return Err(BAD_PARAMETER.into());
    }
    Ok(())
}

/// Commands 4 and 9: the handle, a u32 credential type and a u32 scope.
fn type_and_scope(input: &[u8]) -> core::result::Result<(Handle, u32, u32), Failure> {
    if input.len() != TYPE_AND_SCOPE_INPUT {
        return Err(BAD_PARAMETER.into());
    }
    let word = |at: usize| u32::from_le_bytes(input[at..at + 4].try_into().expect("4 bytes"));
    Ok((
        input[..HANDLE_BYTES].try_into().expect("16 bytes"),
        word(16),
        word(20),
    ))
}

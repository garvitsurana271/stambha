//! VerifyPolicy (command 3) for the DeviceOwner policies, after
//! `verifyPolicySerialized` 0xfffffe000929796c (26B123 VAs).
//!
//! **Request** (`DeserializeVerifyPolicy` 0xfffffe00092d63b8): the context
//! handle, the policy name with its NUL (at most 0x80 bytes before it), a
//! preflight byte, a u32 maximum global credential age, then parameters
//! (`deserializeParameters` 0xfffffe00092d6824): nothing, or a u32 count
//! below 11 and per parameter a u32 type, a u32 length and its bytes.
//!
//! **Policy** (`_verifyPolicy` 0xfffffe000928c3dc): DeviceOwner,
//! DeviceOwnerAuthentication, DeviceOwnerAuthenticated, UserPresence and,
//! with its admin flag, DeviceAdminAuthentication all call
//! `verifyPolicyDeviceOwnerAuthenticationImpl` 0xfffffe000929eeb0. It builds
//! a one-of-three requirement (type 7, threshold 1) over passcode (type 1,
//! its data flags given 0x20), biometry (3) and type 15, each child state 2
//! when a valid credential is found (PasscodeValidated, BiometryMatched,
//! type 9) and 1 otherwise; biometry is looked at only when a biometry type
//! is present, and the admin flag also accepts PasscodeValidated2 (10).
//! `ReqAlgo_EvaluateSubrequirements` 0xfffffe00092ac83c makes the root 2
//! when at least threshold children are 2. New requirements start in state 1
//! with the u32 at +8 set to 1 (`Util_AllocRequirement` 0xfffffe00092ae69c).
//!
//! **Reply**: a u32, 1 when the root is satisfied, then the requirement
//! (`SerializeRequirement` 0xfffffe00092d8524): per node a u32 type, u32
//! state, the u32 at +8 and the u32 data size, then a leaf's data, or for
//! type 7 the u32 threshold, the u32 child count and the children. The data
//! size is the allocation's from version 2 (+0xc) and the table at
//! 0xfffffe000744e228 below it, which differ only for biometry.
//!
//! HumanPresence, UserIdentificationWithBiometrics and
//! DeviceOwnerAuthenticationWithBiometrics call `verifyPolicyBiometrics`
//! 0xfffffe000929aec4: a lone biometry requirement (type 3,
//! `Util_CreateRequirement`), which stays as allocated, state 1, when
//! `biometryTypePresent` 0xfffffe000929ee34 reads environment variable 6 as
//! 0, and the call succeeds; `_verifyPolicy` answers satisfied only for state
//! 2 (+0x5ac).
//!
//! DeviceOwnerAuthenticationWithWatch calls
//! `verifyPolicyDeviceOwnerAuthenticationWithWatch` 0xfffffe000929c7e8: a
//! lone type 15 requirement (`Util_CreateRequirement(15)`), state 2 only
//! when `findValidCredential` finds a valid type 9 credential, and the call
//! succeeds either way. LocalAuthentication asks it before it offers the
//! password sheet (System Settings' Screen Recording permission did on
//! Pajerito79's 0.6.5 test 3), and refused, the sheet never took a password.
//!
//! BootPolicy (`_verifyBootPolicy` 0xfffffe000929b528) is what Software
//! Update asks (LocalAuthentication's policy 1014, with interaction refused)
//! once the user typed the password into its own sheet. It is a lone passcode
//! requirement, its data flags given 0x30, state 2 when `findValidCredential`
//! finds a valid PasscodeValidated2, whose flags must hold bit 4, a volume
//! owner's, and not bit 0, no passcode. The credential may be
//! [`OWNER_AGE`] old, a day in recoveryOS (environment variable 29), or as
//! old as a shorter limit of a caller inside the SEP. Where
//! the request names both a user (parameter 6) and a token (7), 16 bytes each
//! or -3 (`_fillAclParameters` 0xfffffe000928bbac), the credential must name
//! the same; Software Update names neither.
//!
//! **Model.** No biometry and no watch credential exist on this machine
//! (environment variable 6 is 0, as `InitCredentialEngine` sets it), so
//! those children stay 1 and only PasscodeValidated satisfies the root. The
//! biometry child's 0xdd data bytes stay zero, as nothing is matched. A
//! volume owner's credential names no user or token, so a BootPolicy request
//! that names them is not satisfied. A volume owner is anyone whose password
//! opens a volume KEK this SEP wrapped (`super::super::keystore::volume_key`):
//! no list of a volume's owners is kept. The credential is as old as the
//! password behind it was verified or typed, not as the unwrap. recoveryOS's day is not modeled: there
//! the password is asked for again.
use super::acm::{BAD_PARAMETER, HANDLE_BYTES, Handle};
use alloc::vec::Vec;

const MAX_POLICY: usize = 0x80;
const MAX_PARAMETERS: u32 = 10;

const K_OF_N: u32 = 7;
const PASSCODE: u32 = 1;
const BIOMETRY: u32 = 3;
const WATCH: u32 = 15;
const ALWAYS: u32 = 9;
const NEVER: u32 = 10;
const DER_BOOLEAN: u8 = 1;
const MAX_OPERATION: usize = 15;
const REQUIRED: u32 = 1;
const SATISFIED: u32 = 2;
/// The u32 at +8 of every new requirement.
const DEFAULT_PLUS_EIGHT: u32 = 1;
/// The data of a one-of-n node: threshold, count, ten child pointers.
const K_OF_N_DATA: u32 = 0x58;
const PASSCODE_FLAGS: u32 = 0x20;
const BOOT_POLICY_FLAGS: u32 = 0x30;
/// How old a volume owner's credential may be, in milliseconds.
pub(super) const OWNER_AGE: u64 = 900_000;
/// The parameters that name a credential's user and token.
const USER: u32 = 6;
const TOKEN: u32 = 7;
const UUID_BYTES: usize = 16;
const PASSCODE_DATA: u32 = 4;
const BIOMETRY_DATA_V2: u32 = 0xdd;
const BIOMETRY_DATA_V1: u32 = 0x9c;

pub(super) struct Request<'a> {
    pub handle: Handle,
    pub policy: &'a [u8],
    pub preflight: bool,
    /// The most a credential of the global set may be old.
    pub maximum_age: u32,
    pub parameters: Vec<(u32, &'a [u8])>,
}

impl<'a> Request<'a> {
    pub fn parse(input: &'a [u8]) -> Result<Self, i32> {
        if input.len() < HANDLE_BYTES {
            return Err(BAD_PARAMETER);
        }
        let handle: Handle = input[..HANDLE_BYTES].try_into().expect("16 bytes");
        let rest = &input[HANDLE_BYTES..];
        let length = rest
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(rest.len());
        if length > MAX_POLICY || rest.len() <= length {
            return Err(BAD_PARAMETER);
        }
        let policy = &rest[..length];
        // The NUL, the preflight byte and the u32 maximum age.
        let fixed = length + 1 + 1 + 4;
        if rest.len() < fixed {
            return Err(BAD_PARAMETER);
        }
        let preflight = rest[length + 1] != 0;
        let maximum_age = u32::from_le_bytes(rest[length + 2..fixed].try_into().expect("4 bytes"));
        Ok(Self {
            handle,
            policy,
            preflight,
            maximum_age,
            parameters: parameter_list(&rest[fixed..])?,
        })
    }

    /// Whether the request names the user and the token of the credential it
    /// takes. One without the other names nothing.
    pub fn names_owner(&self) -> Result<bool, i32> {
        let named = |wanted: u32| {
            let mut values = self.parameters.iter().filter(|(kind, _)| *kind == wanted);
            match (values.next(), values.next()) {
                (None, _) => Ok(false),
                (Some((_, value)), None) if value.len() == UUID_BYTES => Ok(true),
                _ => Err(BAD_PARAMETER),
            }
        };
        Ok(named(USER)? & named(TOKEN)?)
    }
}

/// The parameters `bytes` holds, each its type and its bytes
/// (`deserializeParameters` 0xfffffe00092d6824): nothing, or a u32 count below
/// 11 and per parameter a u32 type, a u32 length and its bytes; what follows
/// them is not read.
pub(super) fn parameter_list(mut bytes: &[u8]) -> Result<Vec<(u32, &[u8])>, i32> {
    let mut list = Vec::new();
    if bytes.is_empty() {
        return Ok(list);
    }
    let word = |bytes: &[u8]| -> Result<u32, i32> {
        Ok(u32::from_le_bytes(
            bytes
                .get(..4)
                .ok_or(BAD_PARAMETER)?
                .try_into()
                .expect("4 bytes"),
        ))
    };
    let count = word(bytes)?;
    if count > MAX_PARAMETERS {
        return Err(BAD_PARAMETER);
    }
    bytes = &bytes[4..];
    for _ in 0..count {
        if bytes.len() < 8 {
            return Err(BAD_PARAMETER);
        }
        let kind = word(bytes)?;
        let length = word(&bytes[4..])? as usize;
        let value = bytes.get(8..8 + length).ok_or(BAD_PARAMETER)?;
        list.push((kind, value));
        bytes = &bytes[8 + length..];
    }
    Ok(list)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Policy {
    DeviceOwner,
    DeviceAdmin,
    /// `verifyPolicyBiometrics`'s policies.
    Biometrics,
    /// `verifyPolicyDeviceOwnerAuthenticationWithWatch`'s.
    Watch,
    /// `verifyBootPolicy`'s.
    Boot,
}

impl Policy {
    pub fn named(name: &[u8]) -> Option<Self> {
        match name {
            b"DeviceOwner"
            | b"DeviceOwnerAuthentication"
            | b"DeviceOwnerAuthenticated"
            | b"UserPresence" => Some(Self::DeviceOwner),
            b"DeviceAdminAuthentication" => Some(Self::DeviceAdmin),
            b"HumanPresence"
            | b"UserIdentificationWithBiometrics"
            | b"DeviceOwnerAuthenticationWithBiometrics" => Some(Self::Biometrics),
            b"DeviceOwnerAuthenticationWithWatch" => Some(Self::Watch),
            b"BootPolicy" => Some(Self::Boot),
            _ => None,
        }
    }
}

/// The biometry data size the requirement serializer gives for `version`.
fn biometry_data(version: u8) -> u32 {
    if version >= 2 {
        BIOMETRY_DATA_V2
    } else {
        BIOMETRY_DATA_V1
    }
}

/// A biometric policy on a machine with no biometry: never satisfied, and
/// its requirement is the biometry leaf as allocated, serialized for
/// `version`.
pub(super) fn biometrics(version: u8) -> (bool, Vec<u8>) {
    let data = biometry_data(version);
    let mut bytes = Vec::new();
    node(&mut bytes, BIOMETRY, REQUIRED, data);
    bytes.resize(bytes.len() + data as usize, 0);
    (false, bytes)
}

/// The watch policy on a machine with no watch credential: never
/// satisfied, and its requirement is the lone watch leaf, which has no data.
pub(super) fn watch() -> (bool, Vec<u8>) {
    let mut bytes = Vec::new();
    node(&mut bytes, WATCH, REQUIRED, 0);
    (false, bytes)
}

/// BootPolicy with or without a volume owner's valid credential (`owner`):
/// a lone passcode leaf.
pub(super) fn boot(owner: bool) -> (bool, Vec<u8>) {
    let state = if owner { SATISFIED } else { REQUIRED };
    let mut bytes = Vec::new();
    node(&mut bytes, PASSCODE, state, PASSCODE_DATA);
    bytes.extend_from_slice(&BOOT_POLICY_FLAGS.to_le_bytes());
    (owner, bytes)
}

/// Whether `policy` is satisfied with or without a PasscodeValidated
/// credential (`passcode`), and its requirement serialized for `version`.
/// The admin flag would also accept PasscodeValidated2; here a context needs
/// PasscodeValidated for either policy, so both answer alike.
pub(super) fn device_owner(_policy: Policy, version: u8, passcode: bool) -> (bool, Vec<u8>) {
    let passcode_state = if passcode { SATISFIED } else { REQUIRED };
    let root_state = if passcode_state == SATISFIED {
        SATISFIED
    } else {
        REQUIRED
    };
    let biometry_data = biometry_data(version);
    let mut bytes = Vec::new();
    node(&mut bytes, K_OF_N, root_state, K_OF_N_DATA);
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&3u32.to_le_bytes());
    node(&mut bytes, PASSCODE, passcode_state, PASSCODE_DATA);
    bytes.extend_from_slice(&PASSCODE_FLAGS.to_le_bytes());
    node(&mut bytes, BIOMETRY, REQUIRED, biometry_data);
    bytes.resize(bytes.len() + biometry_data as usize, 0);
    node(&mut bytes, WATCH, REQUIRED, 0);
    (root_state == SATISFIED, bytes)
}

/// A VerifyAclConstraint request (`DeserializeVerifyAclConstraint`
/// 0xfffffe00092e9990, 27.2 VAs): the handle, the u32 length and bytes of the
/// constraint, for command 32 those of the operation, a preflight byte, a u32
/// maximum global credential age and parameters.
pub(super) struct AclRequest<'a> {
    pub handle: Handle,
    pub constraint: &'a [u8],
    pub operation: &'a [u8],
}

impl<'a> AclRequest<'a> {
    pub fn parse(input: &'a [u8], for_operation: bool) -> Result<Self, i32> {
        fn sized(bytes: &[u8]) -> Result<(&[u8], &[u8]), i32> {
            let (length, rest) = bytes.split_first_chunk().ok_or(BAD_PARAMETER)?;
            rest.split_at_checked(u32::from_le_bytes(*length) as usize)
                .ok_or(BAD_PARAMETER)
        }
        let (handle, rest) = input.split_first_chunk().ok_or(BAD_PARAMETER)?;
        let (constraint, rest) = sized(rest)?;
        let (operation, rest) = if for_operation {
            sized(rest)?
        } else {
            (&[][..], rest)
        };
        // The preflight byte and the maximum age decide nothing a boolean
        // constraint's answer depends on.
        let parameters = parameter_list(rest.get(5..).ok_or(BAD_PARAMETER)?)?;
        // `VerifyAclConstraint` 0xfffffe000929fc64: types 2, 3, 4 and 9, each
        // once. The operation's name fits its counter's 15 bytes.
        let mut seen = 0u32;
        for (kind, _) in parameters {
            if !matches!(kind, 2 | 3 | 4 | 9) || seen & 1 << kind != 0 {
                return Err(BAD_PARAMETER);
            }
            seen |= 1 << kind;
        }
        if constraint.is_empty() || operation.len() > MAX_OPERATION {
            return Err(BAD_PARAMETER);
        }
        Ok(Self {
            handle: *handle,
            constraint,
            operation,
        })
    }

    /// The value of a DER boolean constraint, None for any other. A boolean
    /// that is not one byte is false (`acm_der_get_bool`).
    pub fn boolean(&self) -> Option<bool> {
        (self.constraint[0] == DER_BOOLEAN)
            .then_some(matches!(self.constraint, &[_, 1, value, ..] if value != 0))
    }
}

/// A boolean constraint's answer: a lone requirement, type 9 and satisfied
/// when it is true, type 10 as allocated when it is false; neither has data.
pub(super) fn constant(allowed: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    if allowed {
        node(&mut bytes, ALWAYS, SATISFIED, 0);
    } else {
        node(&mut bytes, NEVER, REQUIRED, 0);
    }
    bytes
}

fn node(bytes: &mut Vec<u8>, kind: u32, state: u32, data: u32) {
    for word in [kind, state, DEFAULT_PLUS_EIGHT, data] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
}

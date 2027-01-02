//! Request and reply fixtures built from the recovered layouts (no captured
//! bytes): the 28-byte request payload, the command head, then the input.
use super::*;
use crate::Result;

pub(crate) struct Buffers {
    pub input: Vec<u8>,
    pub output: Vec<u8>,
}

impl Payload for Buffers {
    fn input(&mut self, bytes: &mut [u8]) -> Result<()> {
        bytes.copy_from_slice(&self.input[..bytes.len()]);
        Ok(())
    }
    fn output(&mut self, bytes: &[u8]) -> Result<()> {
        self.output.extend_from_slice(bytes);
        Ok(())
    }
}

/// Request 0x12345678's payload, then the head of `command` with
/// `argument` in byte 5 and `version` in byte 7, then `input`.
pub(crate) fn command_bytes(command: u8, argument: u8, version: u8, input: &[u8]) -> Vec<u8> {
    let mut bytes = alloc::vec![0; REQUEST_BYTES];
    bytes[..8].copy_from_slice(&[1, 0, 28, 0, 0x78, 0x56, 0x34, 0x12]);
    bytes.extend_from_slice(b"DRCS");
    bytes.extend_from_slice(&[command, argument, 0, version]);
    bytes.extend_from_slice(input);
    bytes
}

fn frame(tag: u8, length: usize) -> Frame {
    let [opcode, parameter] = (length as u16).to_le_bytes();
    Frame {
        service: ID,
        tag,
        opcode,
        parameter,
        data: 0,
    }
}

const HEAD: [u8; 12] = [2, 0, 12, 0, 0x78, 0x56, 0x34, 0x12, 0, 0, 0, 0];

/// Deterministic entropy: 1, 2, 3, ...
pub(crate) fn counter() -> impl FnMut(&mut [u8]) -> Result<()> {
    let mut next = 0u8;
    move |bytes: &mut [u8]| {
        for byte in bytes {
            next = next.wrapping_add(1);
            *byte = next;
        }
        Ok(())
    }
}

/// Send `command` (version 2) and return the status and the output after
/// the response head, checking the frame and head.
pub(crate) fn ask(
    credentials: &mut Credentials,
    entropy: &mut dyn Entropy,
    command: u8,
    input: &[u8],
) -> (u32, Vec<u8>) {
    ask_version(credentials, entropy, command, 2, input)
}

fn ask_version(
    credentials: &mut Credentials,
    entropy: &mut dyn Entropy,
    command: u8,
    version: u8,
    input: &[u8],
) -> (u32, Vec<u8>) {
    let bytes = command_bytes(command, 0, version, input);
    send(credentials, entropy, bytes)
}

/// [`ask`] with the payload's session UID `session`.
fn ask_session(
    credentials: &mut Credentials,
    entropy: &mut dyn Entropy,
    session: i32,
    command: u8,
    input: &[u8],
) -> (u32, Vec<u8>) {
    let mut bytes = command_bytes(command, 0, 2, input);
    bytes[SESSION].copy_from_slice(&session.to_le_bytes());
    send(credentials, entropy, bytes)
}

fn send(
    credentials: &mut Credentials,
    entropy: &mut dyn Entropy,
    bytes: Vec<u8>,
) -> (u32, Vec<u8>) {
    let sent = frame(PAYLOAD, bytes.len());
    let mut buffers = Buffers {
        input: bytes,
        output: Vec::new(),
    };
    let answer = request(sent, &mut buffers, credentials, entropy).unwrap();
    assert_eq!(answer.tag, PAYLOAD);
    assert_eq!(
        usize::from(u16::from_le_bytes([answer.opcode, answer.parameter])),
        buffers.output.len()
    );
    assert_eq!(buffers.output[..12], HEAD);
    (answer.data, buffers.output[12..].to_vec())
}

/// The refusal of a command outside the model, with its answer checked.
fn refused(credentials: &mut Credentials, command: u8, input: &[u8]) -> Refusal {
    let bytes = command_bytes(command, 0, 2, input);
    let mut buffers = Buffers {
        input: bytes.clone(),
        output: Vec::new(),
    };
    let refusal = request(
        frame(PAYLOAD, bytes.len()),
        &mut buffers,
        credentials,
        &mut counter(),
    )
    .unwrap_err();
    let answer = refusal.answer.clone().unwrap();
    assert_eq!(answer.frame, reply(frame(PAYLOAD, 0), 12, UNSUPPORTED));
    assert_eq!(answer.output, HEAD);
    assert!(buffers.output.is_empty());
    refusal
}

const BAD_PARAMETER: u32 = -3i32 as u32;
const NO_CONTEXT: u32 = -2i32 as u32;
const NOT_EXTERNALIZED: u32 = -1i32 as u32;
const POOL_FULL: u32 = -31i32 as u32;

/// Create a context for UID 501 with command 36: (handle, tracking).
pub(crate) fn create(credentials: &mut Credentials, entropy: &mut dyn Entropy) -> (Handle, u32) {
    let (status, output) = ask(credentials, entropy, 36, &501u32.to_le_bytes());
    assert_eq!(status, 0);
    assert_eq!(output.len(), 21);
    (
        output[..16].try_into().unwrap(),
        u32::from_le_bytes(output[17..].try_into().unwrap()),
    )
}

/// AddCredential (5) of a PassphraseEntered credential: the handle, the
/// 32-byte header (type 2, data length 0x88 at 0x1c), the data (purpose,
/// passphrase length, 128 bytes) and scope 1.
pub(crate) fn add_passphrase(handle: &Handle, passphrase: &[u8], scope: u32) -> Vec<u8> {
    let mut input = handle.to_vec();
    let mut header = [0u8; 32];
    header[..4].copy_from_slice(&2u32.to_le_bytes());
    header[0x1c..].copy_from_slice(&0x88u32.to_le_bytes());
    input.extend_from_slice(&header);
    input.extend_from_slice(&0u32.to_le_bytes());
    input.extend_from_slice(&(passphrase.len() as u32).to_le_bytes());
    let mut bytes = [0u8; 128];
    bytes[..passphrase.len()].copy_from_slice(passphrase);
    input.extend_from_slice(&bytes);
    input.extend_from_slice(&scope.to_le_bytes());
    input
}

fn type_and_scope(handle: &Handle, kind: u32, scope: u32) -> Vec<u8> {
    let mut input = handle.to_vec();
    input.extend_from_slice(&kind.to_le_bytes());
    input.extend_from_slice(&scope.to_le_bytes());
    input
}

/// VerifyPolicy (3): the handle, the policy with its NUL, preflight, the
/// maximum global age and no parameters.
pub(crate) fn verify_policy(handle: &Handle, policy: &[u8], preflight: bool) -> Vec<u8> {
    let mut input = handle.to_vec();
    input.extend_from_slice(policy);
    input.push(0);
    input.push(preflight.into());
    input.extend_from_slice(&0u32.to_le_bytes());
    input
}

/// The DeviceOwner requirement: one of passcode (flags 0x20), biometry and
/// type 15, with the passcode child's state and the biometry data size.
fn device_owner_reply(passcode: u32, biometry: u32) -> Vec<u8> {
    let words = |bytes: &mut Vec<u8>, words: &[u32]| {
        for word in words {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
    };
    let mut bytes = Vec::new();
    words(&mut bytes, &[u32::from(passcode == 2)]);
    words(&mut bytes, &[7, passcode, 1, 0x58, 1, 3]);
    words(&mut bytes, &[1, passcode, 1, 4, 0x20]);
    words(&mut bytes, &[3, 1, 1, biometry]);
    bytes.resize(bytes.len() + biometry as usize, 0);
    words(&mut bytes, &[15, 1, 1, 0]);
    bytes
}

#[test]
fn the_kernels_initialization_sets_the_logging_level_with_the_head_alone() {
    let mut credentials = Credentials::default();
    let bytes = command_bytes(10, 0x1e, 2, &[]);
    let mut buffers = Buffers {
        input: bytes.clone(),
        output: Vec::new(),
    };
    let answer = request(
        frame(PAYLOAD, 36),
        &mut buffers,
        &mut credentials,
        &mut counter(),
    )
    .unwrap();
    assert_eq!(answer, reply(frame(PAYLOAD, 36), 12, 0));
    assert_eq!(buffers.output, HEAD);
    // The next context reports that level.
    let (_, output) = ask(&mut credentials, &mut counter(), 1, &501u32.to_le_bytes());
    assert_eq!(output[16], 0x1e);
}

#[test]
fn lockdown_mode_reads_as_off_and_unset_variables_read_empty() {
    let mut credentials = Credentials::default();
    assert_eq!(
        ask(&mut credentials, &mut counter(), 25, &41u32.to_le_bytes()),
        (0, alloc::vec![0])
    );
    // Variable 2 is set only inside the SEP; nothing set it here.
    assert_eq!(
        ask(&mut credentials, &mut counter(), 25, &2u32.to_le_bytes()),
        (0, Vec::new())
    );
}

#[test]
fn the_engines_initial_variables_read_as_it_sets_them() {
    let mut credentials = Credentials::default();
    for (variable, value) in [(5u32, 0u8), (6, 0), (7, 0), (26, 0), (33, 1), (34, 0)] {
        assert_eq!(
            ask(
                &mut credentials,
                &mut counter(),
                25,
                &variable.to_le_bytes()
            ),
            (0, alloc::vec![value]),
            "variable {variable}"
        );
    }
    // Bytes after the variable are not read.
    let mut long = 7u32.to_le_bytes().to_vec();
    long.extend_from_slice(&[0xaa; 4]);
    assert_eq!(
        ask(&mut credentials, &mut counter(), 25, &long),
        (0, alloc::vec![0])
    );
    // No input, and less than the variable.
    assert_eq!(
        ask(&mut credentials, &mut counter(), 25, &[]),
        (BAD_PARAMETER, Vec::new())
    );
    assert_eq!(
        ask(&mut credentials, &mut counter(), 25, &[7, 0]),
        (-5i32 as u32, Vec::new())
    );
    // A variable answered by a data provider (75, resource usage) is named
    // once.
    refused(&mut credentials, 25, &75u32.to_le_bytes());
    refused(&mut credentials, 25, &75u32.to_le_bytes());
    let notes: Vec<_> = credentials.diagnostics().collect();
    assert_eq!(
        notes,
        [
            "SEP credential manager: environment variable 75 needs its data provider, which is not modeled"
        ]
    );
}

/// Variable 69 (the context pool's statistics) says how many contexts there
/// are: with no answer LocalAuthentication takes the pool for full and
/// deletes the caller's own earlier context when it makes another one, which
/// ends a password sheet's context while System Settings still holds it.
#[test]
fn the_pool_statistics_count_the_contexts_by_kind_and_age() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let statistics = |credentials: &mut Credentials, entropy: &mut dyn Entropy| {
        let (status, output) = ask(credentials, entropy, 25, &69u32.to_le_bytes());
        assert_eq!(status, 0);
        assert_eq!(output.len(), 26);
        assert_eq!(output[..4], [0x00, 0x01, 0xc0, 0x00]);
        output[4..]
            .chunks(2)
            .map(|count| u16::from_le_bytes([count[0], count[1]]))
            .collect::<Vec<_>>()
    };
    assert_eq!(statistics(&mut credentials, &mut entropy), [0; 11]);
    credentials.set_time(1_000);
    create(&mut credentials, &mut entropy);
    create(&mut credentials, &mut entropy);
    let (status, _) = ask(&mut credentials, &mut entropy, 52, &501u32.to_le_bytes());
    assert_eq!(status, 0);
    assert_eq!(
        statistics(&mut credentials, &mut entropy),
        [3, 2, 1, 0, 0, 0, 0, 0, 0, 0, 3]
    );
    // One minute and one second later the sets are 61 seconds old.
    credentials.set_time(62_000);
    assert_eq!(
        statistics(&mut credentials, &mut entropy),
        [3, 2, 1, 0, 0, 0, 0, 0, 0, 3, 0]
    );
    credentials.set_time(1_000 + 7 * 24 * 3600 * 1000 + 1_000);
    create(&mut credentials, &mut entropy);
    assert_eq!(
        statistics(&mut credentials, &mut entropy),
        [4, 3, 1, 3, 0, 0, 0, 0, 0, 0, 1]
    );
}

fn variable(id: u32) -> Vec<u8> {
    id.to_le_bytes().to_vec()
}

/// SetEnvironmentVariableExtended's input: variable, version, data length,
/// 32 bytes of policy parameters, data.
fn extended(id: u32, version: u32, data: &[u8]) -> Vec<u8> {
    let mut input = variable(id);
    input.extend_from_slice(&version.to_le_bytes());
    input.extend_from_slice(&(data.len() as u32).to_le_bytes());
    input.extend_from_slice(&[0; 32]);
    input.extend_from_slice(data);
    input
}

/// Issue #139's log: at sign-in the AP reads variables 16 and 20, which
/// nothing set, and later sets 39 (the MacBuddy secure store) with command
/// 44 and reads it back.
#[test]
fn variables_the_ap_sets_read_back_and_unset_ones_read_empty() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    for id in [16, 20, 39] {
        assert_eq!(
            ask(&mut credentials, &mut entropy, 25, &variable(id)),
            (0, Vec::new()),
            "variable {id}"
        );
    }
    let secret = [1, 2, 3, 4, 5, 6];
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            44,
            &extended(39, 2, &secret)
        ),
        (0, Vec::new())
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 25, &variable(39)),
        (0, secret.to_vec())
    );
    // Command 24 sets with the data after the variable, and the variable
    // alone clears.
    let mut plain = variable(39);
    plain.push(9);
    assert_eq!(
        ask(&mut credentials, &mut entropy, 24, &plain),
        (0, Vec::new())
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 25, &variable(39)),
        (0, alloc::vec![9])
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 24, &variable(39)),
        (0, Vec::new())
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 25, &variable(39)),
        (0, Vec::new())
    );
    // A data length of 0 clears too.
    ask(&mut credentials, &mut entropy, 44, &extended(16, 2, &[7]));
    assert_eq!(
        ask(&mut credentials, &mut entropy, 44, &extended(16, 2, &[])),
        (0, Vec::new())
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 25, &variable(16)),
        (0, Vec::new())
    );
    assert_eq!(credentials.diagnostics().count(), 0);
}

#[test]
fn environment_requests_answer_the_executors_codes() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let status = |code: i32| (code as u32, Vec::new());
    // No slot: 32, 76, 77, and past the table.
    for id in [32, 76, 77, 79, 1000] {
        assert_eq!(
            ask(&mut credentials, &mut entropy, 25, &variable(id)),
            status(-7)
        );
        assert_eq!(
            ask(&mut credentials, &mut entropy, 44, &extended(id, 2, &[1])),
            status(-7)
        );
    }
    // SEP-internal callers only: 10 reads, 7 sets.
    assert_eq!(
        ask(&mut credentials, &mut entropy, 25, &variable(10)),
        status(-1)
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 44, &extended(7, 2, &[1])),
        status(-1)
    );
    // Provider-only without a provider.
    assert_eq!(
        ask(&mut credentials, &mut entropy, 25, &variable(44)),
        status(-5)
    );
    // A boolean takes exactly one byte; data is 1 to 0x80 bytes.
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            44,
            &extended(42, 2, &[1, 2])
        ),
        status(-3)
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            44,
            &extended(39, 2, &[0; 0x81])
        ),
        status(-3)
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 44, &extended(42, 2, &[1])),
        (0, Vec::new())
    );
    // Shapes: no input, short, other version, data past the input.
    assert_eq!(ask(&mut credentials, &mut entropy, 24, &[]), status(-3));
    assert_eq!(
        ask(&mut credentials, &mut entropy, 24, &[39, 0]),
        status(-5)
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            44,
            &extended(39, 2, &[])[..0x2b]
        ),
        status(-5)
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 44, &extended(39, 1, &[1])),
        status(-15)
    );
    let mut long = extended(39, 2, &[1, 2]);
    long.pop();
    assert_eq!(ask(&mut credentials, &mut entropy, 44, &long), status(-5));
    assert_eq!(credentials.diagnostics().count(), 0);
}

#[test]
fn variables_in_the_locker_or_with_hooks_are_named_once() {
    let mut credentials = Credentials::default();
    // 72 (one-time entropy) lives in the persistent locker; 13 needs a
    // policy; 45 a data validation.
    refused(&mut credentials, 44, &extended(72, 2, &[1]));
    refused(&mut credentials, 25, &variable(72));
    refused(&mut credentials, 44, &extended(13, 2, &[1]));
    refused(&mut credentials, 44, &extended(13, 2, &[1]));
    // The initial variables keep their data: the AP may not set them.
    assert_eq!(
        ask(&mut credentials, &mut counter(), 44, &extended(33, 2, &[0])),
        (-1i32 as u32, Vec::new())
    );
    assert_eq!(
        ask(&mut credentials, &mut counter(), 25, &variable(33)),
        (0, alloc::vec![1])
    );
    let notes: Vec<_> = credentials.diagnostics().collect();
    assert_eq!(
        notes,
        [
            "SEP credential manager: environment variable 72 needs the persistent locker, which is not modeled",
            "SEP credential manager: environment variable 13 needs a policy verification, which is not modeled",
        ]
    );
}

#[test]
fn biometric_policies_are_never_satisfied_without_biometry() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    // The lone biometry leaf as allocated: type 3, state 1, +8 1 and the
    // data size of the version, its bytes zero.
    let leaf = |data: u32| {
        let mut bytes = 0u32.to_le_bytes().to_vec();
        for word in [3u32, 1, 1, data] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.resize(bytes.len() + data as usize, 0);
        bytes
    };
    for policy in [
        &b"HumanPresence"[..],
        b"UserIdentificationWithBiometrics",
        b"DeviceOwnerAuthenticationWithBiometrics",
    ] {
        assert_eq!(
            ask(
                &mut credentials,
                &mut entropy,
                3,
                &verify_policy(&handle, policy, true)
            ),
            (0, leaf(0xdd))
        );
    }
    // A validated passcode does not satisfy biometry.
    credentials.passcode_validated(&handle, b"").unwrap();
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            3,
            &verify_policy(&handle, b"DeviceOwnerAuthenticationWithBiometrics", false)
        ),
        (0, leaf(0xdd))
    );
    assert_eq!(
        ask_version(
            &mut credentials,
            &mut entropy,
            3,
            1,
            &verify_policy(&handle, b"UserIdentificationWithBiometrics", false)
        ),
        (0, leaf(0x9c))
    );
    // An unknown context is still ACM's own answer.
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            3,
            &verify_policy(&[9; 16], b"HumanPresence", true)
        ),
        (NO_CONTEXT, Vec::new())
    );
    assert!(credentials.diagnostics().next().is_none());
}

#[test]
fn the_supported_version_is_two_for_exactly_one_byte() {
    let mut credentials = Credentials::default();
    assert_eq!(
        ask(&mut credentials, &mut counter(), 22, &[2]),
        (0, alloc::vec![2])
    );
    assert_eq!(
        ask(&mut credentials, &mut counter(), 22, &[]),
        (BAD_PARAMETER, Vec::new())
    );
    assert_eq!(
        ask(&mut credentials, &mut counter(), 22, &[2, 2]),
        (BAD_PARAMETER, Vec::new())
    );
}

#[test]
fn contexts_get_random_handles_the_logging_level_and_tracking_numbers() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (status, output) = ask(&mut credentials, &mut entropy, 36, &501u32.to_le_bytes());
    assert_eq!(status, 0);
    let mut expected: Vec<u8> = (1..=16).collect();
    expected.push(0x28);
    expected.extend_from_slice(&100u32.to_le_bytes());
    assert_eq!(output, expected);
    // Command 1 stops after the level; 52 tracks like 36.
    let (_, output) = ask(&mut credentials, &mut entropy, 1, &(-1i32).to_le_bytes());
    assert_eq!(
        output,
        [(17..=32).collect::<Vec<u8>>(), alloc::vec![0x28]].concat()
    );
    let (_, output) = ask(&mut credentials, &mut entropy, 52, &501u32.to_le_bytes());
    assert_eq!(output[17..], 102u32.to_le_bytes());
    assert_eq!(credentials.contexts(), 3);
    for input in [&[][..], &[1, 2, 3], &[0; 5]] {
        assert_eq!(
            ask(&mut credentials, &mut entropy, 36, input),
            (BAD_PARAMETER, Vec::new())
        );
    }
    assert_eq!(credentials.contexts(), 3);
}

#[test]
fn a_null_global_or_used_handle_is_drawn_again() {
    let mut credentials = Credentials::default();
    let mut draws = [[0u8; 16], [0xff; 16], [7; 16], [7; 16], [8; 16]].into_iter();
    let mut entropy = move |bytes: &mut [u8]| {
        bytes.copy_from_slice(&draws.next().unwrap());
        Ok(())
    };
    assert_eq!(create(&mut credentials, &mut entropy).0, [7; 16]);
    assert_eq!(create(&mut credentials, &mut entropy).0, [8; 16]);
}

#[test]
fn a_handle_exists_only_once_externalized_and_until_deleted() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, tracking) = create(&mut credentials, &mut entropy);
    assert_eq!(
        ask(&mut credentials, &mut entropy, 37, &handle),
        (NOT_EXTERNALIZED, Vec::new())
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 19, &handle),
        (0, Vec::new())
    );
    let mut exists = alloc::vec![1, 0, 0, 0, 0];
    assert_eq!(
        ask(&mut credentials, &mut entropy, 18, &handle),
        (0, exists.clone())
    );
    exists.extend_from_slice(&tracking.to_le_bytes());
    assert_eq!(
        ask(&mut credentials, &mut entropy, 37, &handle),
        (0, exists)
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 2, &handle),
        (0, Vec::new())
    );
    for command in [2, 18, 19, 37] {
        assert_eq!(
            ask(&mut credentials, &mut entropy, command, &handle),
            (NO_CONTEXT, Vec::new())
        );
    }
    for command in [2, 19] {
        for bad in [[0u8; 16], [0xff; 16]] {
            assert_eq!(
                ask(&mut credentials, &mut entropy, command, &bad),
                (BAD_PARAMETER, Vec::new())
            );
        }
        assert_eq!(
            ask(&mut credentials, &mut entropy, command, &handle[..15]),
            (BAD_PARAMETER, Vec::new())
        );
    }
}

#[test]
fn a_passphrase_is_added_queried_and_removed_in_its_context_only() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (first, _) = create(&mut credentials, &mut entropy);
    let (second, _) = create(&mut credentials, &mut entropy);
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            5,
            &add_passphrase(&first, b"pw", 1)
        ),
        (0, Vec::new())
    );
    let contains = |credentials: &mut Credentials, handle: &Handle, kind| {
        ask(
            credentials,
            &mut counter(),
            4,
            &type_and_scope(handle, kind, 1),
        )
    };
    assert_eq!(
        contains(&mut credentials, &first, 2),
        (0, 1u32.to_le_bytes().to_vec())
    );
    assert_eq!(
        contains(&mut credentials, &first, 1),
        (0, 0u32.to_le_bytes().to_vec())
    );
    assert_eq!(
        contains(&mut credentials, &second, 2),
        (0, 0u32.to_le_bytes().to_vec())
    );
    assert_eq!(credentials.passphrase(&first).unwrap().as_slice(), b"pw");
    assert!(credentials.passphrase(&second).is_err());
    // The newest passphrase is the one the keystore reads.
    ask(
        &mut credentials,
        &mut entropy,
        5,
        &add_passphrase(&first, b"newer", 1),
    );
    assert_eq!(credentials.passphrase(&first).unwrap().as_slice(), b"newer");
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            9,
            &type_and_scope(&first, 2, 1)
        ),
        (0, Vec::new())
    );
    assert_eq!(
        contains(&mut credentials, &first, 2),
        (0, 0u32.to_le_bytes().to_vec())
    );
    // Malformed requests and unknown contexts.
    let mut long = add_passphrase(&first, b"", 1);
    long[16 + 32 + 4..16 + 32 + 8].copy_from_slice(&0x81u32.to_le_bytes());
    let mut short = add_passphrase(&first, b"x", 1);
    short.truncate(0x33);
    let mut wrong_length = add_passphrase(&first, b"x", 1);
    wrong_length[16 + 0x1c..16 + 0x20].copy_from_slice(&0x84u32.to_le_bytes());
    let mut domain = add_passphrase(&first, b"x", 1);
    domain[16 + 4] = 4;
    for input in [long, short, wrong_length, domain] {
        assert_eq!(
            ask(&mut credentials, &mut entropy, 5, &input),
            (BAD_PARAMETER, Vec::new())
        );
    }
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            5,
            &add_passphrase(&[9; 16], b"x", 1)
        ),
        (NO_CONTEXT, Vec::new())
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            4,
            &type_and_scope(&first, 2, 1)[..23]
        ),
        (BAD_PARAMETER, Vec::new())
    );
}

#[test]
fn no_client_adds_a_passcode_credential_or_reaches_the_global_set() {
    let mut credentials = Credentials::default();
    let (handle, _) = create(&mut credentials, &mut counter());
    let mut passcode = add_passphrase(&handle, b"", 1);
    passcode[16..20].copy_from_slice(&1u32.to_le_bytes());
    passcode[16 + 0x1c..16 + 0x20].copy_from_slice(&0x1cu32.to_le_bytes());
    refused(&mut credentials, 5, &passcode);
    refused(&mut credentials, 5, &add_passphrase(&handle, b"x", 2));
    refused(&mut credentials, 4, &type_and_scope(&handle, 2, 2));
    refused(&mut credentials, 9, &type_and_scope(&handle, 1, 3));
    let notes: Vec<_> = credentials.diagnostics().collect();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[0].contains("credential type 1"), "{notes:?}");
}

#[test]
fn device_owner_policy_is_satisfied_only_after_the_passcode_is_validated() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    for policy in [
        &b"DeviceOwnerAuthentication"[..],
        b"DeviceAdminAuthentication",
        b"UserPresence",
    ] {
        assert_eq!(
            ask(
                &mut credentials,
                &mut entropy,
                3,
                &verify_policy(&handle, policy, false)
            ),
            (0, device_owner_reply(1, 0xdd))
        );
    }
    // A passphrase alone satisfies nothing.
    ask(
        &mut credentials,
        &mut entropy,
        5,
        &add_passphrase(&handle, b"pw", 1),
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            3,
            &verify_policy(&handle, b"DeviceOwner", true)
        ),
        (0, device_owner_reply(1, 0xdd))
    );
    credentials.passcode_validated(&handle, b"").unwrap();
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            3,
            &verify_policy(&handle, b"DeviceOwnerAuthentication", false)
        ),
        (0, device_owner_reply(2, 0xdd))
    );
    // Below version 2 the biometry data has the table's size.
    assert_eq!(
        ask_version(
            &mut credentials,
            &mut entropy,
            3,
            1,
            &verify_policy(&handle, b"DeviceOwner", true)
        ),
        (0, device_owner_reply(2, 0x9c))
    );
    // Removing the credential takes the authorization away.
    ask(
        &mut credentials,
        &mut entropy,
        9,
        &type_and_scope(&handle, 1, 1),
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            3,
            &verify_policy(&handle, b"DeviceOwner", false)
        ),
        (0, device_owner_reply(1, 0xdd))
    );
}

#[test]
fn policy_requests_follow_the_recovered_layout() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    let good = verify_policy(&handle, b"DeviceOwner", false);
    // Every prefix that cuts the name, its NUL, preflight or the age fails.
    for end in 0..good.len() {
        assert_eq!(
            ask(&mut credentials, &mut entropy, 3, &good[..end]).0,
            BAD_PARAMETER,
            "prefix {end}"
        );
    }
    // Parameters: a count, then type, length and bytes each.
    let mut with = good.clone();
    with.extend_from_slice(&1u32.to_le_bytes());
    with.extend_from_slice(&5u32.to_le_bytes());
    with.extend_from_slice(&2u32.to_le_bytes());
    with.extend_from_slice(&[1, 2]);
    assert_eq!(ask(&mut credentials, &mut entropy, 3, &with).0, 0);
    let notes: Vec<_> = credentials.diagnostics().collect();
    assert!(
        notes.iter().any(|n| n.contains("ACL parameters")),
        "{notes:?}"
    );
    with.pop();
    assert_eq!(
        ask(&mut credentials, &mut entropy, 3, &with).0,
        BAD_PARAMETER
    );
    let mut many = good.clone();
    many.extend_from_slice(&11u32.to_le_bytes());
    assert_eq!(
        ask(&mut credentials, &mut entropy, 3, &many).0,
        BAD_PARAMETER
    );
    let mut name = handle.to_vec();
    name.extend_from_slice(&[b'A'; 0x81]);
    name.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    assert_eq!(
        ask(&mut credentials, &mut entropy, 3, &name).0,
        BAD_PARAMETER
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            3,
            &verify_policy(&[9; 16], b"DeviceOwner", false)
        ),
        (NO_CONTEXT, Vec::new())
    );
    let unknown = verify_policy(&handle, b"NoSuchPolicy", false);
    refused(&mut credentials, 3, &unknown);
    refused(&mut credentials, 3, &unknown);
    let notes: Vec<_> = credentials.diagnostics().collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
}

#[test]
fn contexts_are_independent_and_the_pool_keeps_acms_bounds() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (first, _) = create(&mut credentials, &mut entropy);
    let (second, _) = create(&mut credentials, &mut entropy);
    credentials.passcode_validated(&first, b"").unwrap();
    let policy = |credentials: &mut Credentials, handle: &Handle| {
        ask(
            credentials,
            &mut counter(),
            3,
            &verify_policy(handle, b"DeviceOwner", true),
        )
        .1[0]
    };
    assert_eq!(
        (
            policy(&mut credentials, &first),
            policy(&mut credentials, &second)
        ),
        (1, 0)
    );
    ask(&mut credentials, &mut entropy, 2, &first);
    assert!(credentials.passcode_validated(&first, b"").is_err());
    assert_eq!(policy(&mut credentials, &second), 0);

    // 0xc0 non-auto-disposable contexts at most.
    let mut credentials = Credentials::default();
    let mut next = 0u32;
    let mut entropy = move |bytes: &mut [u8]| {
        next += 1;
        bytes.fill(0);
        bytes[..4].copy_from_slice(&next.to_le_bytes());
        Ok(())
    };
    for _ in 0..0xc0 {
        assert_eq!(ask(&mut credentials, &mut entropy, 52, &[0; 4]).0, 0);
    }
    assert_eq!(
        ask(&mut credentials, &mut entropy, 52, &[0; 4]),
        (POOL_FULL, Vec::new())
    );
    // At 0x100 the least recently used auto-disposable context gives way.
    let (oldest, _) = create(&mut credentials, &mut entropy);
    let (older, _) = create(&mut credentials, &mut entropy);
    for _ in 0..0x3e {
        create(&mut credentials, &mut entropy);
    }
    assert_eq!(credentials.contexts(), 0x100);
    ask(&mut credentials, &mut entropy, 19, &oldest);
    let (newest, _) = create(&mut credentials, &mut entropy);
    assert_eq!(credentials.contexts(), 0x100);
    assert!(credentials.exists(&oldest) && credentials.exists(&newest));
    assert!(!credentials.exists(&older));
}

#[test]
fn foreign_magic_other_requests_and_lengths_are_refused() {
    let mut credentials = Credentials::default();
    let mut bytes = command_bytes(22, 0, 2, &[2]);
    bytes[28] = 0;
    let mut buffers = Buffers {
        input: bytes,
        output: Vec::new(),
    };
    let answer = request(
        frame(PAYLOAD, 37),
        &mut buffers,
        &mut credentials,
        &mut counter(),
    )
    .unwrap_err()
    .answer
    .unwrap();
    assert_eq!(answer.output, HEAD);
    assert_eq!(answer.frame.data, UNSUPPORTED);
    for (tag, length) in [(1, 37), (PAYLOAD, 35), (PAYLOAD, 0x4001)] {
        let mut buffers = Buffers {
            input: alloc::vec![0; 0x4001],
            output: Vec::new(),
        };
        let answer = request(
            frame(tag, length),
            &mut buffers,
            &mut credentials,
            &mut counter(),
        )
        .unwrap_err()
        .answer
        .unwrap();
        assert!(answer.output.is_empty());
        assert_eq!(answer.frame, failure(frame(tag, length)));
    }
}

#[test]
fn an_unimplemented_command_is_refused_and_named_once() {
    let mut credentials = Credentials::default();
    refused(&mut credentials, 46, &[0; 16]);
    refused(&mut credentials, 46, &[0; 16]);
    let notes: Vec<_> = credentials.diagnostics().collect();
    assert_eq!(
        notes,
        ["SEP credential manager: command 46 is not implemented"]
    );
}

#[test]
fn the_service_is_the_kernels_endpoint_with_its_16_kib_buffers() {
    let scrd = service();
    assert_eq!(scrd.id, 10);
    assert!(scrd.accepts(true, 0x4000, 0x4000));
    assert!(scrd.accepts(false, 0x4000, 0x4000));
    assert!(!scrd.accepts(true, 0x8000, 0x4000));
}

#[test]
fn the_watch_policy_is_never_satisfied_without_a_watch() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    // The lone watch leaf: type 15, state 1, +8 1, no data; not satisfied.
    let mut leaf = 0u32.to_le_bytes().to_vec();
    for word in [15u32, 1, 1, 0] {
        leaf.extend_from_slice(&word.to_le_bytes());
    }
    for preflight in [true, false] {
        assert_eq!(
            ask(
                &mut credentials,
                &mut entropy,
                3,
                &verify_policy(&handle, b"DeviceOwnerAuthenticationWithWatch", preflight)
            ),
            (0, leaf.clone())
        );
    }
    // A validated passcode is no watch.
    credentials.passcode_validated(&handle, b"").unwrap();
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            3,
            &verify_policy(&handle, b"DeviceOwnerAuthenticationWithWatch", false)
        ),
        (0, leaf)
    );
    assert!(credentials.diagnostics().next().is_none());
}

/// ContextSetData (40): the handle, the type, the data's length, the data
/// and a parameter count of 0.
fn set_data(handle: &Handle, kind: u32, data: &[u8]) -> Vec<u8> {
    let mut input = handle.to_vec();
    input.extend_from_slice(&kind.to_le_bytes());
    input.extend_from_slice(&(data.len() as u32).to_le_bytes());
    input.extend_from_slice(data);
    input.extend_from_slice(&0u32.to_le_bytes());
    input
}

/// ContextGetData (41): the handle, the type and property, the size-only
/// byte and a parameter count of 0.
fn get_data(handle: &Handle, kind: u32, size_only: bool) -> Vec<u8> {
    let mut input = handle.to_vec();
    input.extend_from_slice(&kind.to_le_bytes());
    input.push(size_only.into());
    input.extend_from_slice(&0u32.to_le_bytes());
    input
}

#[test]
fn a_context_keeps_the_data_local_authentication_gets_and_sets() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    let (other, _) = create(&mut credentials, &mut entropy);
    // Pajerito79's password sheet: 41 with 25 bytes, then 40 with 37.
    assert_eq!(get_data(&handle, 7, false).len(), 25);
    assert_eq!(set_data(&handle, 7, &[1; 9]).len(), 37);
    // Never set: empty, and a length of 0.
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&handle, 7, false)
        ),
        (0, Vec::new())
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&handle, 7, true)
        ),
        (0, 0u32.to_le_bytes().to_vec())
    );
    let data = [1, 2, 3, 4, 5, 6, 7, 8, 9];
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            40,
            &set_data(&handle, 7, &data)
        ),
        (0, Vec::new())
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&handle, 7, false)
        ),
        (0, data.to_vec())
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&handle, 7, true)
        ),
        (0, 9u32.to_le_bytes().to_vec())
    );
    // Its own context's only, and its own type's.
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&other, 7, false)
        ),
        (0, Vec::new())
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&handle, 3, false)
        ),
        (0, Vec::new())
    );
    // Set again it is replaced; with no data it is cleared.
    ask(
        &mut credentials,
        &mut entropy,
        40,
        &set_data(&handle, 7, &[9; 3]),
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&handle, 7, false)
        ),
        (0, alloc::vec![9; 3])
    );
    ask(
        &mut credentials,
        &mut entropy,
        40,
        &set_data(&handle, 7, &[]),
    );
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&handle, 7, true)
        ),
        (0, 0u32.to_le_bytes().to_vec())
    );
    // A deleted context takes its data with it.
    ask(
        &mut credentials,
        &mut entropy,
        40,
        &set_data(&handle, 7, &data),
    );
    ask(&mut credentials, &mut entropy, 2, &handle);
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&handle, 7, false)
        ),
        (NO_CONTEXT, Vec::new())
    );
    assert!(credentials.diagnostics().next().is_none());
}

#[test]
fn context_data_requests_answer_the_executors_codes() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    const TOO_LARGE: u32 = -20i32 as u32;
    let mut ask = |command: u8, input: &[u8]| ask(&mut credentials, &mut entropy, command, input);
    // Short inputs, a length past the input and a type past the slots: -3.
    assert_eq!(ask(40, &set_data(&handle, 7, &[])[..23]).0, BAD_PARAMETER);
    assert_eq!(ask(41, &get_data(&handle, 7, false)[..20]).0, BAD_PARAMETER);
    let mut past = set_data(&handle, 7, &[1; 4]);
    past[20] = 40;
    assert_eq!(ask(40, &past).0, BAD_PARAMETER);
    assert_eq!(ask(40, &set_data(&handle, 15, &[1])).0, BAD_PARAMETER);
    assert_eq!(ask(41, &get_data(&handle, 15, false)).0, BAD_PARAMETER);
    // Data past its slot's size: type 10 holds 16 bytes.
    assert_eq!(ask(40, &set_data(&handle, 10, &[1; 16])).0, 0);
    assert_eq!(ask(40, &set_data(&handle, 10, &[1; 17])).0, TOO_LARGE);
    // A slot whose mask names no AP caller: -1 before its size.
    for kind in [0, 2, 4, 6, 8, 12, 13, 14] {
        assert_eq!(ask(40, &set_data(&handle, kind, &[1])).0, NOT_PERMITTED);
    }
    assert_eq!(ask(40, &set_data(&handle, 0, &[1; 0x200])).0, NOT_PERMITTED);
    for kind in [0, 2, 4, 5, 6, 8, 9, 14] {
        assert_eq!(ask(41, &get_data(&handle, kind, false)).0, NOT_PERMITTED);
    }
    // The AP may set the passphrase and type 9 but not get them back.
    assert_eq!(ask(40, &set_data(&handle, 9, &[1])).0, 0);
    assert_eq!(ask(40, &set_data(&handle, 5, b"hunter2")).0, 0);
    assert_eq!(ask(41, &get_data(&handle, 5, true)).0, NOT_PERMITTED);
    // An unknown context.
    assert_eq!(ask(40, &set_data(&[9; 16], 7, &[1])).0, NO_CONTEXT);
    assert_eq!(ask(41, &get_data(&[0; 16], 7, false)).0, BAD_PARAMETER);
    assert_eq!(ask(41, &get_data(&[9; 16], 13, false)).0, NO_CONTEXT);
}

#[test]
fn other_properties_are_refused_and_named_once() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    refused(&mut credentials, 41, &get_data(&handle, 2 << 16 | 7, false));
    refused(&mut credentials, 41, &get_data(&handle, 2 << 16 | 7, false));
    let notes: Vec<_> = credentials.diagnostics().collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("property 2"), "{notes:?}");
}

const NOT_PERMITTED: u32 = -1i32 as u32;
const NO_PLAIN_TEXT: u32 = -16i32 as u32;
const CRYPTO_FAILED: u32 = -32i32 as u32;

/// A parameter list: the count, then each type, length and bytes.
fn parameters(list: &[(u32, &[u8])]) -> Vec<u8> {
    let mut bytes = (list.len() as u32).to_le_bytes().to_vec();
    for (kind, value) in list {
        bytes.extend_from_slice(&kind.to_le_bytes());
        bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
        bytes.extend_from_slice(value);
    }
    bytes
}

/// ContextSetData (40) of `data` with `list` as its parameters.
fn set_data_with(handle: &Handle, kind: u32, data: &[u8], list: &[(u32, &[u8])]) -> Vec<u8> {
    let mut input = set_data(handle, kind, data);
    input.truncate(input.len() - 4);
    input.extend_from_slice(&parameters(list));
    input
}

/// The transport seed of `handle`, as LocalAuthentication gets it.
pub(crate) fn transport_seed(
    credentials: &mut Credentials,
    entropy: &mut dyn Entropy,
    handle: &Handle,
) -> [u8; 32] {
    let (status, seed) = ask(credentials, entropy, 41, &get_data(handle, 13, false));
    assert_eq!(status, 0);
    seed.try_into().unwrap()
}

/// ContextSetData of `passphrase` as the password sheet sends it: type 5,
/// sealed under transport `version` with the context's `seed`.
pub(crate) fn set_sealed_passphrase(
    handle: &Handle,
    seed: &[u8; 32],
    version: u8,
    passphrase: &[u8],
) -> Vec<u8> {
    let sealed = super::transport::seal(version, seed, handle, &[0x5a; 16], passphrase);
    set_data_with(handle, 5, &sealed, &[(14, &[version])])
}

/// Pajerito79's 0.6.5 test 5: the password sheet's GetData of type 13 was
/// refused at each try, so it never sent the passphrase.
#[test]
fn the_password_sheet_gets_a_transport_seed_and_sets_its_passphrase_under_it() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    let (other, _) = create(&mut credentials, &mut entropy);
    // The sheet's request: 25 bytes, the type, no size-only, no parameters.
    assert_eq!(get_data(&handle, 13, false).len(), 25);
    let seed = transport_seed(&mut credentials, &mut entropy, &handle);
    assert_eq!(
        ask(
            &mut credentials,
            &mut entropy,
            41,
            &get_data(&handle, 13, true)
        ),
        (0, 32u32.to_le_bytes().to_vec())
    );
    // The same seed for the context all boot, another for another context.
    assert_eq!(
        transport_seed(&mut credentials, &mut entropy, &handle),
        seed
    );
    let other_seed = transport_seed(&mut credentials, &mut entropy, &other);
    assert_ne!(other_seed, seed);
    assert_ne!(seed, [0; 32]);

    // Sealed with the context's seed, either version, the passphrase is
    // stored opened, for the keystore alone.
    for version in [2, 1] {
        let input = set_sealed_passphrase(&handle, &seed, version, b"hunter2");
        assert_eq!(
            ask(&mut credentials, &mut entropy, 40, &input),
            (0, Vec::new())
        );
        assert_eq!(&credentials.passphrase(&handle).unwrap()[..], b"hunter2");
        assert_eq!(
            ask(
                &mut credentials,
                &mut entropy,
                41,
                &get_data(&handle, 5, false)
            )
            .0,
            NOT_PERMITTED
        );
        let clear = set_data_with(&handle, 5, &[], &[(14, &[version])]);
        assert_eq!(ask(&mut credentials, &mut entropy, 40, &clear).0, 0);
        assert!(credentials.passphrase(&handle).is_err());
    }

    // A changed byte, another context's seed or an unknown version stores
    // nothing.
    let mut changed = set_sealed_passphrase(&handle, &seed, 2, b"hunter2");
    changed[SET_DATA_START + 20] ^= 1;
    for (input, status) in [
        (changed, CRYPTO_FAILED),
        (
            set_sealed_passphrase(&handle, &other_seed, 2, b"hunter2"),
            CRYPTO_FAILED,
        ),
        (
            set_data_with(&handle, 5, &[2; 40], &[(14, &[3])]),
            NO_PLAIN_TEXT,
        ),
        (
            set_data_with(&handle, 5, &[2; 33], &[(14, &[2])]),
            NO_PLAIN_TEXT,
        ),
        (
            set_data_with(&handle, 5, &[1; 40], &[(14, &[2])]),
            NO_PLAIN_TEXT,
        ),
    ] {
        assert_eq!(ask(&mut credentials, &mut entropy, 40, &input).0, status);
        assert!(credentials.passphrase(&handle).is_err());
    }
    // Parameter 16 set allows no data; a transport parameter that is not
    // one byte is plain text.
    let refused = set_data_with(&handle, 5, b"x", &[(16, &[1])]);
    assert_eq!(
        ask(&mut credentials, &mut entropy, 40, &refused).0,
        BAD_PARAMETER
    );
    let plain = set_data_with(&handle, 5, b"plain", &[(14, &[2, 0])]);
    assert_eq!(ask(&mut credentials, &mut entropy, 40, &plain).0, 0);
    assert_eq!(&credentials.passphrase(&handle).unwrap()[..], b"plain");
    let notes: Vec<_> = credentials.diagnostics().collect();
    assert_eq!(notes.len(), 4, "{notes:?}");
    assert!(notes[0].contains("type 5 was set under"), "{notes:?}");
    assert!(notes[1].contains("did not open (-32)"), "{notes:?}");
    assert!(notes[2].contains("did not open (-16)"), "{notes:?}");
    assert!(notes[3].contains("other than transport"), "{notes:?}");
    assert!(!notes.iter().any(|n| n.contains("hunter2")), "{notes:?}");
    // A PassphraseEntered credential still comes first.
    let typed = add_passphrase(&handle, b"typed", 1);
    assert_eq!(ask(&mut credentials, &mut entropy, 5, &typed).0, 0);
    assert_eq!(&credentials.passphrase(&handle).unwrap()[..], b"typed");
}

/// SetData's bytes before its data in [`set_data`]'s input.
const SET_DATA_START: usize = 24;

/// ContextGetData (41) of `word` with parameter 14 set to `version`.
fn get_sealed(handle: &Handle, word: u32, size_only: bool, version: u8) -> Vec<u8> {
    let mut input = get_data(handle, word, size_only);
    input.truncate(input.len() - 4);
    input.extend_from_slice(&parameters(&[(14, &[version])]));
    input
}

/// What LocalAuthentication does with an extractable password: set type 7
/// sealed, check its age, then get its size and bytes sealed again.
#[test]
fn an_extractable_password_is_read_back_sealed_with_its_age() {
    const AGE: u32 = 1 << 16 | 7;
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    let seed = transport_seed(&mut credentials, &mut entropy, &handle);
    // Nothing set: no data, not a sealed nothing, and the time 0.
    for size_only in [false, true] {
        let empty = if size_only {
            alloc::vec![0; 4]
        } else {
            Vec::new()
        };
        let input = get_sealed(&handle, 7, size_only, 2);
        assert_eq!(ask(&mut credentials, &mut entropy, 41, &input), (0, empty));
    }
    let age = get_data(&handle, AGE, false);
    assert_eq!(
        ask(&mut credentials, &mut entropy, 41, &age),
        (0, alloc::vec![0; 8])
    );

    credentials.set_time(5_000);
    let sealed = super::transport::seal(2, &seed, &handle, &[0x5a; 16], b"hunter2");
    let input = set_data_with(&handle, 7, &sealed, &[(14, &[2])]);
    assert_eq!(ask(&mut credentials, &mut entropy, 40, &input).0, 0);
    credentials.set_time(65_000);
    assert_eq!(
        ask(&mut credentials, &mut entropy, 41, &age),
        (0, 5_000u64.to_le_bytes().to_vec())
    );
    assert_eq!(
        ask(&mut credentials, &mut entropy, 25, &variable(71)),
        (0, 65_000u64.to_le_bytes().to_vec())
    );

    for (version, length) in [(1, 39u32), (2, 40)] {
        let size = get_sealed(&handle, 7, true, version);
        assert_eq!(
            ask(&mut credentials, &mut entropy, 41, &size),
            (0, length.to_le_bytes().to_vec())
        );
        let input = get_sealed(&handle, 7, false, version);
        let (status, first) = ask(&mut credentials, &mut entropy, 41, &input);
        let (_, second) = ask(&mut credentials, &mut entropy, 41, &input);
        assert_eq!((status, first.len()), (0, length as usize));
        assert_ne!(first, second, "each answer has its own IV");
        for answer in [first, second] {
            let plain = super::transport::open(version, &seed, &handle, &answer).unwrap();
            assert_eq!(&plain[..], b"hunter2");
        }
    }
    let input = get_sealed(&handle, 7, false, 3);
    assert_eq!(
        ask(&mut credentials, &mut entropy, 41, &input).0,
        NO_PLAIN_TEXT
    );
    // With no type 5, the keystore's verify takes the type 7 password.
    assert_eq!(&credentials.passphrase(&handle).unwrap()[..], b"hunter2");
}

/// The kernel keystore's `fv_init_cred_from_secret` reads type 5; a user
/// session's client does not, sealed or plain.
#[test]
fn only_the_kernels_sessions_read_the_passphrase_back() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    let input = set_data(&handle, 5, b"hunter2");
    assert_eq!(ask(&mut credentials, &mut entropy, 40, &input).0, 0);
    for input in [
        get_data(&handle, 5, false),
        get_sealed(&handle, 5, false, 2),
    ] {
        assert_eq!(
            ask_session(&mut credentials, &mut entropy, 501, 41, &input),
            (NOT_PERMITTED, Vec::new())
        );
    }
    let input = get_data(&handle, 5, false);
    for session in [-1, -2] {
        assert_eq!(
            ask_session(&mut credentials, &mut entropy, session, 41, &input),
            (0, b"hunter2".to_vec())
        );
        // The SEP's own slots stay its own.
        let key = get_data(&handle, 14, false);
        assert_eq!(
            ask_session(&mut credentials, &mut entropy, session, 41, &key).0,
            NOT_PERMITTED
        );
    }
}

/// VerifyAclConstraint: the handle, the sized constraint and, for command
/// 32, the sized operation, no preflight, no maximum age and `list`.
fn acl(
    handle: &Handle,
    constraint: &[u8],
    operation: Option<&[u8]>,
    list: &[(u32, &[u8])],
) -> Vec<u8> {
    let mut input = handle.to_vec();
    for part in [Some(constraint), operation].into_iter().flatten() {
        input.extend_from_slice(&(part.len() as u32).to_le_bytes());
        input.extend_from_slice(part);
    }
    input.extend_from_slice(&[0; 5]);
    input.extend_from_slice(&parameters(list));
    input
}

#[test]
fn a_boolean_acl_constraint_answers_itself_and_any_other_is_refused() {
    const TRUE: &[u8] = &[1, 1, 0xff];
    const FALSE: &[u8] = &[1, 1, 0];
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    let words = |words: [u32; 5]| {
        words
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<_>>()
    };
    let allowed = words([1, 9, 2, 1, 0]);
    let denied = words([0, 10, 1, 1, 0]);
    // The 38 bytes every log's refused command 32 had.
    assert_eq!(acl(&handle, TRUE, Some(b"od"), &[]).len(), 38);
    for (constraint, answer) in [(TRUE, &allowed), (FALSE, &denied), (&[1, 0], &denied)] {
        for (command, operation) in [(32, Some(&b"od"[..])), (11, None)] {
            let input = acl(&handle, constraint, operation, &[]);
            assert_eq!(
                ask(&mut credentials, &mut entropy, command, &input),
                (0, answer.clone())
            );
        }
    }
    // It grants the context nothing.
    let policy = verify_policy(&handle, b"DeviceOwnerAuthentication", false);
    assert_eq!(ask(&mut credentials, &mut entropy, 3, &policy).1[0], 0);

    let good = acl(&handle, TRUE, Some(b"od"), &[]);
    for (input, status) in [
        (acl(&[9; 16], TRUE, Some(b"od"), &[]), NO_CONTEXT),
        (acl(&[0; 16], TRUE, Some(b"od"), &[]), BAD_PARAMETER),
        (acl(&handle, &[], Some(b"od"), &[]), BAD_PARAMETER),
        (acl(&handle, TRUE, Some(&[b'o'; 16]), &[]), BAD_PARAMETER),
        (acl(&handle, TRUE, Some(b"od"), &[(5, &[])]), BAD_PARAMETER),
        (
            acl(&handle, TRUE, Some(b"od"), &[(2, &[]), (2, &[])]),
            BAD_PARAMETER,
        ),
        (good[..30].to_vec(), BAD_PARAMETER),
        (good[..18].to_vec(), BAD_PARAMETER),
    ] {
        assert_eq!(
            ask(&mut credentials, &mut entropy, 32, &input),
            (status, Vec::new())
        );
    }
    // A set of conditions, such as a policy, is never taken as satisfied.
    let set = acl(&handle, &[0x31, 0], Some(b"od"), &[]);
    refused(&mut credentials, 32, &set);
    let notes: Vec<_> = credentials.diagnostics().collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("tag 0x31"), "{notes:?}");
}

#[test]
fn an_owners_credential_goes_with_its_context_or_its_removal() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    let (handle, _) = create(&mut credentials, &mut entropy);
    let removed = |kind| type_and_scope(&handle, kind, 1);
    credentials.owner_validated(&handle, b"pw").unwrap();
    assert_eq!(credentials.owner_contexts(), [handle]);
    // It is no keybag verify: macOS's own policies stay unsatisfied.
    let policy = verify_policy(&handle, b"DeviceOwnerAuthentication", true);
    assert_eq!(ask(&mut credentials, &mut entropy, 3, &policy).1[0], 0);
    // Again, or a verify of the same password, changes nothing.
    credentials.owner_validated(&handle, b"pw").unwrap();
    credentials.passcode_validated(&handle, b"pw").unwrap();
    assert_eq!(credentials.owner_contexts(), [handle]);
    assert_eq!(ask(&mut credentials, &mut entropy, 3, &policy).1[0], 1);
    // Another user's verify in the same context is no owner's.
    credentials.passcode_validated(&handle, b"other").unwrap();
    assert!(credentials.owner_contexts().is_empty());
    credentials.owner_validated(&handle, b"pw").unwrap();
    assert_eq!(ask(&mut credentials, &mut entropy, 9, &removed(10)).0, 0);
    assert!(credentials.owner_contexts().is_empty());
    // A password typed later is the one the context stands for.
    assert_eq!(*credentials.proven_passphrase(&handle).unwrap(), b"other");
    let typed = add_passphrase(&handle, b"typed", 1);
    assert_eq!(ask(&mut credentials, &mut entropy, 5, &typed).0, 0);
    assert_eq!(*credentials.proven_passphrase(&handle).unwrap(), b"typed");
    // The proven passphrase goes with the credential it was given for.
    for kind in [1, 2] {
        assert_eq!(ask(&mut credentials, &mut entropy, 9, &removed(kind)).0, 0);
    }
    assert!(credentials.proven_passphrase(&handle).is_err());
    ask(&mut credentials, &mut entropy, 2, &handle);
    assert!(credentials.owner_validated(&handle, b"pw").is_err());
}

/// Software Update asks BootPolicy after the user typed the password into its
/// sheet: a volume owner's credential satisfies it for a quarter of an hour,
/// and nothing else does.
#[test]
fn a_volume_owners_password_satisfies_boot_policy_for_a_quarter_of_an_hour() {
    let mut credentials = Credentials::default();
    let mut entropy = counter();
    credentials.set_time(5_000);
    let (handle, _) = create(&mut credentials, &mut entropy);
    let policy = verify_policy(&handle, b"BootPolicy", false);
    // A lone passcode leaf: type 1, its state, +8 1, 4 bytes of data, the
    // flags 0x30.
    let reply = |satisfied: bool| {
        [satisfied.into(), 1, 1 + u32::from(satisfied), 1, 4, 0x30]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>()
    };
    let mut asked =
        |credentials: &mut Credentials, policy: &[u8]| ask(credentials, &mut entropy, 3, policy);
    assert_eq!(asked(&mut credentials, &policy), (0, reply(false)));
    // A user's password that opened no volume owner's key.
    credentials.passcode_validated(&handle, b"pw").unwrap();
    assert_eq!(asked(&mut credentials, &policy), (0, reply(false)));
    credentials.owner_validated(&handle, b"pw").unwrap();
    assert_eq!(asked(&mut credentials, &policy), (0, reply(true)));
    // Asked again it holds, and one name without the other decides nothing.
    let with = |list: &[(u32, &[u8])]| [&policy[..], &parameters(list)].concat();
    let (user, token) = ((6, &[1; 16][..]), (7, &[2; 16][..]));
    for list in [&[][..], &[user], &[token]] {
        assert_eq!(asked(&mut credentials, &with(list)), (0, reply(true)));
    }
    // A named owner is not the credential's, which names none.
    let named = with(&[user, token]);
    assert_eq!(asked(&mut credentials, &named), (0, reply(false)));
    for list in [&[(6, &[1; 15][..])][..], &[user, user]] {
        assert_eq!(asked(&mut credentials, &with(list)).0, BAD_PARAMETER);
    }
    // The global set, and a context that is gone.
    let global = verify_policy(&[0xff; 16], b"BootPolicy", false);
    assert_eq!(asked(&mut credentials, &global).0, BAD_PARAMETER);
    let gone = verify_policy(&[9; 16], b"BootPolicy", false);
    assert_eq!(asked(&mut credentials, &gone).0, NO_CONTEXT);
    credentials.set_time(5_000 + 900_000);
    assert_eq!(asked(&mut credentials, &policy), (0, reply(true)));
    credentials.set_time(5_000 + 900_001);
    assert_eq!(asked(&mut credentials, &policy), (0, reply(false)));
    // Another unwrap with the password the context keeps is no newer.
    credentials.owner_validated(&handle, b"pw").unwrap();
    assert_eq!(asked(&mut credentials, &policy), (0, reply(false)));
    // The password again, and then another user's in the same context.
    credentials.passcode_validated(&handle, b"pw").unwrap();
    credentials.owner_validated(&handle, b"pw").unwrap();
    assert_eq!(asked(&mut credentials, &policy), (0, reply(true)));
    credentials.passcode_validated(&handle, b"other").unwrap();
    assert_eq!(asked(&mut credentials, &policy), (0, reply(false)));
}

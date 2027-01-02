use super::super::{BootPolicy, HEADER_BYTES, ID, NOT_SUPPORTED, SUCCESS, TAG, sidp};
use super::*;
use crate::sep::{
    keys::Roots,
    message::Frame,
    policy,
    store::{Nonces, PolicyNonce, Volatile},
    transaction::{Payload, Refusal},
};
use alloc::{format, string::ToString, vec, vec::Vec};
use stela_formats::{der, local_policy::PAYLOAD};

// Made for these tests with OpenSSL: a root, the certificate it issued, and
// that one's signatures of the two manifest bodies `body` builds. None of it
// comes from Apple.
const ROOT: &str = "
    3082010a0282010100d5afdb3b1e882c1d6629998bb101639e9b098938fc949127d0aced0002f42aaa9692a7be96991e
    be2140e9e1a225a21089e757a9d416b92503e0557ca1c7d8adac04e9fbba97995cef7d6fd0243e31b527b46f54699cc0
    f46d79e32117a8bb81cb133de8083df1567edeed82abdcd2c3a64d6e4f447ea5314146f438fa726c354cc8ff66a244d9
    278f7c1f8e715dc2c51434dadd9e414eb3f6a42aa7f005d3cff929eb8a4389219f79f16b27f1007ce8ffae00825db432
    65e1b3ce8299c80306e983a00ee4719250c1a8683817ef0b01dd7b0ca55441e577066bdd02599889e67274618ff23ea9
    d5c9f9a8ef7286f712b366a2a51499abe6aac859a28312a59d0203010001";
const LEAF: &str = "
    3082033a30820222a003020102021468a44c2087c43c9de481ad7e51bb257d3749611e300d06092a864886f70d01010c
    050030263124302206035504030c1b5374656c612d53796e7468657469632d506f6c6963792d526f6f74301e170d3236
    313232373232353534365a170d3336313232343232353534365a30263124302206035504030c1b5374656c612d53796e
    7468657469632d506f6c6963792d4c65616630820122300d06092a864886f70d01010105000382010f003082010a0282
    010100a995aa7655ae3a83a5c53b4e88896ca40b86661846f70c7d42cf7dc40d6add44129f520af4a58698d6aba36e23
    2e42435f5fd67e32654c01e6963dfb5699637ac1399a1ae77b0c4ef2e2c09b7564e975a7bf77627d16ef802a68bb9e12
    7afa5cc5b69602c02237da0d0a18df97f3ec632cacbe7d16d73789f6ac2a6f5ba6368ca8e207aaf4cc3ca06a1b237628
    b76874ea52a5db9313ef7c43098928b5db6a83ee97f428a9575bd174cb9e0ee03922d33aca9405659d646ef464e435b0
    48bd8ad13ca87147c0191677c8f000e44bca725bb119fabda07c0a954bcc573d8dbae14c2d13e2b993bffd3d89a5c5b4
    1ce0f6e571280ec4cd091e1306fff78f2264110203010001a360305e300c0603551d130101ff04023000300e0603551d
    0f0101ff040403020780301d0603551d0e041604148718424ea9057339f3efd5a552660a3c2b7a97d0301f0603551d23
    0418301680144f443409398964619a332004a27c393d1e314426300d06092a864886f70d01010c050003820101001eda
    8e29b01406c161e9ee5d9593ecc2d4316e3ced33392b8b44813e41cf00c55a037a364536e2f3d13bf9493e9e6b552dac
    5acf1935147d78796022a22e20181fe4140d059e2184567479719b6d05481e056a36bf76a1b61bb98f857885991c4dd6
    4a421ca822ae4f13383ed635d50639fba2088a91c1a93609ce48b7c007dd20a102d48cd46099ce5e1eb5915a47b5d424
    488e99977d847b51f69e06eb4ce1ae4bccd58f62ec041c5c4a8e0962c134643e30ab1e87db627904cc42cba92217a61f
    dae7caabc750341df5b7d1de7f8cc6ad5c36b4a81ecf86bdb2a1a7f3d29a3ad75c47f44b029517e7755dc09b95a6c56a
    4f40437517dc901c79d0525a7421";
const SIGNATURES: [&str; 2] = [
    "
    0914526c5efa6eaf733a58b3fddd877c278e0059bd396ec310e9b811e5a3dcbaefa4603958db2cde251731c7efefb6b6
    070917ce12c8b85b0155b03b685db21f2a08bcd76b410c13eba7059c4f2a8dffb62be2523a8ab02f9a362f88a3264dbe
    43d4e0510027b87e0e2fab14fdea210e695122bf63f3eec42c219f292378a81f9652ead5063e2ecf930bcf13aa0f584a
    63185e5123f32929ef89079af1f56da3e4399e0d8798fba214e985428a6ad36328c1f92625e184ce98a852ca79fc8456
    91fde3ae6d88e1e3780ead62a62ad0fbcf0e36a3a47b8e8ce766337c006e1c1263fc18b1d8a3a13ae60805f5db8f16f8
    de3319d96c762ac8b4d54033bb611c76",
    "
    6d035a9501a15acc07d8c2563aeb461e81676b63ab0bec60dc5e49139d9afc7140b00fc5fda1535ed4e19ce80ecd3e62
    4222e5f758f9b21c9fec080cef305bf3cc8b8a85007b2286297dd145c22553e6f6e9579ca7ff6103b07d2829178c003e
    5c601f50d2cb435d16e3176bf7a5bb46d82c2a39ffb483b5219a78f7541588adb0c51534c3077dcc63c4e99548153064
    765766efdd87fa2447b48e5c2a5ab274a9d9481a50d3f39ed34e4d9c1ab8b39d9969e93aed21bc0142ccfe52e6207abc
    6adab2c09d96f5613234c1118a30b2c00d991688599dae2d0957ff328e2e895fc0c236c594d9c692c025e54cb43971de
    6776b8149b0450de37a4f4962e5f0429",
];

const OWNER: [u8; 16] = [0x5a; 16];
const NSIH: [u8; 4] = *b"nsih";

fn unhex(text: &str) -> Vec<u8> {
    hex::decode(text.split_whitespace().collect::<alloc::string::String>()).unwrap()
}

/// The `nsih` of the policy for the recoveryOS policy nonce of `nonce`s.
fn nsih(nonce: u8) -> [u8; DIGEST_BYTES] {
    [nonce * 0x11; DIGEST_BYTES]
}

fn octets(value: &[u8]) -> Vec<u8> {
    der::encode(der::OCTET_STRING, value)
}

fn body(nonce: u8) -> Vec<u8> {
    let integer = |value: &[u8]| der::encode(der::INTEGER, value);
    let set = |entries: &[Vec<u8>]| der::encode(der::SET, &entries.concat());
    let properties = set(&[
        der::named(*b"BORD", &integer(&[0x24])),
        der::named(*b"CHIP", &integer(&[0, 0x81, 0x12])),
        der::named(*b"ECID", &integer(&[0x12, 0x34])),
        der::named(NSIH, &octets(&nsih(nonce))),
        der::named(*b"ronh", &octets(&Sha384::digest([nonce; 32]))),
        der::named(
            *b"vuid",
            &octets(&unhex("3d3287de280d4619aaabd97469ca9c71")),
        ),
    ]);
    let object = set(&[
        der::named(*b"DGST", &octets(&Sha384::digest(PAYLOAD))),
        der::named(*b"EPRO", &der::encode(der::BOOLEAN, &[0xff])),
    ]);
    set(&[der::named(
        *b"MANB",
        &set(&[
            der::named(*b"MANP", &properties),
            der::named(*b"lpol", &object),
        ]),
    )])
}

fn file(payload: &[u8], body: &[u8], signature: &[u8]) -> Vec<u8> {
    let manifest = [
        der::encode(der::IA5_STRING, b"IM4M"),
        der::encode(der::INTEGER, &[0]),
        body.to_vec(),
        octets(signature),
        der::encode(der::SEQUENCE, &unhex(LEAF)),
    ];
    img4::compose(payload, &der::encode(der::SEQUENCE, &manifest.concat()))
}

/// The policy signed for the recoveryOS policy nonce of `nonce`s, 1 or 2.
fn signed(nonce: u8) -> Vec<u8> {
    let signature = unhex(SIGNATURES[nonce as usize - 1]);
    file(&PAYLOAD, &body(nonce), &signature)
}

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

/// A SEP in the middle of an update that replaces the system recoveryOS: the
/// nonce of 1s is committed and that of 2s proposed.
struct Sep {
    service: BootPolicy,
    store: Nonces<Volatile>,
}

impl Sep {
    fn updating() -> Self {
        let roots = Roots::provisioned([7; 32], [8; 32], 0xbeef_0001).unwrap();
        let mut service = BootPolicy {
            system_root: Root::test(unhex(ROOT).leak()),
            ..Default::default()
        };
        service.set_owner_contexts(&[OWNER]);
        let mut sep = Self {
            service,
            store: Nonces::provision(&roots, Volatile::default()).unwrap(),
        };
        sep.nonce(8, 1);
        sep.nonce(9, 1);
        sep.nonce(8, 2);
        sep
    }

    /// Send the recoveryOS nonce command `command`, which may draw the nonce
    /// of `nonce`s.
    fn nonce(&mut self, command: u32, nonce: u8) {
        let mut request = header(command);
        request.resize(0x124, 0);
        self.send(request, nonce).1.unwrap();
    }

    fn send(
        &mut self,
        input: Vec<u8>,
        nonce: u8,
    ) -> (Vec<u8>, core::result::Result<Frame, Refusal>) {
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
            bytes.fill(nonce);
            Ok(())
        };
        let reply = self
            .service
            .request(frame, &mut buffers, &mut self.store, &mut entropy);
        if let Err(refusal) = &reply {
            buffers.output = refusal.answer.as_ref().unwrap().output.clone();
        }
        (buffers.output, reply)
    }

    /// The result code of `input`'s answer, and its body.
    fn ask(&mut self, input: Vec<u8>) -> (u32, Vec<u8>) {
        let (output, _) = self.send(input, 3);
        assert_eq!(output[..4], *b"hrPB");
        let result = u32::from_le_bytes(output[4..8].try_into().unwrap());
        (result, output[HEADER_BYTES..].to_vec())
    }

    /// Why `input` is refused, as the log prints it.
    fn refusal(&mut self, input: Vec<u8>) -> alloc::string::String {
        self.send(input, 3).1.unwrap_err().reason.to_string()
    }
}

fn header(command: u32) -> Vec<u8> {
    let mut bytes = vec![0; HEADER_BYTES];
    bytes[..4].copy_from_slice(b"hcPB");
    bytes[4..8].copy_from_slice(&command.to_le_bytes());
    bytes
}

fn measure(primary: &[u8], fallback: &[u8], acm: &[u8], extra: &[u8]) -> Vec<u8> {
    let context = |tag: u8, value: &[u8]| der::encode(0x80 | tag, value);
    let mut encoded = [
        context(8, &[1]),
        context(13, primary),
        context(14, fallback),
        context(12, b"ticket"),
        context(10, &[0]),
        context(11, &[1]),
        context(5, acm),
    ]
    .concat();
    encoded.extend(extra);
    let mut bytes = header(sidp::MEASURE_SYSTEM);
    bytes.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
    bytes.extend(encoded);
    bytes
}

fn read(command: u32, file: &[u8], tag: [u8; 4]) -> Vec<u8> {
    let mut bytes = header(command);
    bytes.resize(HEADER_BYTES + 0x4010, 0);
    let request = &mut bytes[HEADER_BYTES..];
    request[..4].copy_from_slice(&(file.len() as u32).to_le_bytes());
    request[8..8 + file.len()].copy_from_slice(file);
    request[0x4008..0x400c].copy_from_slice(&u32::from_be_bytes(tag).to_le_bytes());
    bytes
}

const READ_DIGEST: u32 = 0x3d;

#[test]
fn finalize_measures_and_reads_the_current_and_the_proposed_policy() {
    let mut sep = Sep::updating();
    for nonce in [1, 2] {
        let policy = signed(nonce);
        for fallback in [&[][..], &policy] {
            let request = measure(&policy, fallback, &OWNER, &[]);
            assert_eq!(sep.ask(request), (SUCCESS, vec![0; 4]));
        }
        let (result, digest) = sep.ask(read(READ_DIGEST, &policy, NSIH));
        assert_eq!((result, &digest[..]), (SUCCESS, &nsih(nonce)[..]));
        assert_eq!(sep.ask(read(READ_DIGEST, &policy, *b"spih")).0, 0xe);
    }
}

#[test]
fn only_a_policy_of_the_committed_or_proposed_nonce_passes() {
    let mut sep = Sep::updating();
    // The update ends: the first nonce's policy is history.
    sep.nonce(9, 2);
    assert_eq!(sep.ask(measure(&signed(2), &[], &OWNER, &[])).0, SUCCESS);
    let refused = [
        measure(&signed(1), &[], &OWNER, &[]),
        measure(&signed(2), &signed(1), &OWNER, &[]),
        read(READ_DIGEST, &signed(1), NSIH),
    ];
    for request in refused {
        assert_eq!(sep.ask(request.clone()).0, NOT_SUPPORTED);
        assert!(
            sep.refusal(request)
                .contains("another recoveryOS policy nonce")
        );
    }
    // Nor does any pass without a nonce.
    let roots = Roots::provisioned([7; 32], [8; 32], 0xbeef_0001).unwrap();
    sep.store = Nonces::provision(&roots, Volatile::default()).unwrap();
    assert_eq!(
        policy::committed_digest(&sep.store, PolicyNonce::Recovery),
        Ok(None)
    );
    assert_eq!(
        sep.ask(measure(&signed(2), &[], &OWNER, &[])).0,
        NOT_SUPPORTED
    );
}

#[test]
fn only_the_roots_signature_over_the_bare_payload_passes() {
    let nonces = [1, 2].map(|nonce: u8| Sha384::digest([nonce; 32]).into());
    let root = Root::test(unhex(ROOT).leak());
    assert!(verify(&signed(1), &root, &nonces).is_ok());

    let signature = unhex(SIGNATURES[0]);
    let mut payload = PAYLOAD.to_vec();
    *payload.last_mut().unwrap() ^= 1;
    for wrong in [
        // The other policy's signature, an altered body, another payload.
        file(&PAYLOAD, &body(2), &signature),
        file(&payload, &body(1), &signature),
        PAYLOAD.to_vec(),
        Vec::new(),
    ] {
        assert!(verify(&wrong, &root, &nonces).is_err());
    }
    // A root that did not issue the certificate: Apple's own.
    let refusal = verify(&signed(1), &Root::default(), &nonces).unwrap_err();
    assert!(refusal.to_string().contains("not signed by Apple"));
}

#[test]
fn a_measure_of_the_system_policy_is_as_strict_as_the_others() {
    let mut sep = Sep::updating();
    let policy = signed(1);
    for acm in [&[][..], &[0x11; 16]] {
        assert_eq!(sep.ask(measure(&policy, &[], acm, &[])).0, 7);
    }
    let extra = der::encode(0x80 | 7, b"more");
    for request in [
        measure(&policy, &[], &OWNER, &extra),
        measure(&[], &[], &OWNER, &[]),
        measure(b"policy", &[], &OWNER, &[]),
        measure(&policy, b"policy", &OWNER, &[]),
    ] {
        assert_eq!(sep.ask(request).0, NOT_SUPPORTED);
    }
    // Only a digest is read from it.
    for command in [0x3b, 0x3c] {
        assert_eq!(sep.ask(read(command, &policy, NSIH)).0, NOT_SUPPORTED);
    }
}

#[test]
fn a_refusal_names_its_command_and_result() {
    let mut sep = Sep::updating();
    let no_owner = sep.refusal(measure(&signed(1), &[], &[], &[]));
    assert!(no_owner.contains("SEP BootPolicy command 81 is refused with result 7: "));
    // Two commands without a model are two lines, not one.
    let [first, second] = [0x59, 0x5a].map(|command| sep.refusal(header(command)));
    assert!(first.contains("command 89 ") && second.contains("command 90 "));
    assert!(first.contains("is not implemented"));
    // A number no caller has cannot fill the log.
    let odd = [0x100, u32::MAX].map(|command| sep.refusal(header(command)));
    assert_eq!(odd[0], odd[1]);
    assert_eq!(sep.ask(header(0x100)).0, NOT_SUPPORTED);
}

#[test]
fn the_default_root_is_a_key() {
    assert!(Key::parse(Root::default().0).is_ok());
    assert_eq!(
        format!("{:x}", sha2::Sha256::digest(APPLE_SECURE_BOOT_ROOT_G6)),
        "d56cabd517002dc7d26696e97b455c38ed920db954ea19155d110e7a963898da"
    );
}

/// A policy file Apple signed (`<digest>.recovery.img4`) names its Mac, so
/// none is here.
#[test]
#[ignore = "oracle: STELA_TEST_SYSTEM_POLICY"]
fn a_policy_apple_signed_passes_under_apples_root() {
    let file = std::fs::read(std::env::var("STELA_TEST_SYSTEM_POLICY").unwrap()).unwrap();
    let manifest = img4::parse(&file).unwrap().manifest.unwrap();
    let nonce = signature::digest_property(manifest, *b"MANP", *b"ronh");
    let nonce = nonce.unwrap().unwrap();
    // No values in the messages: they identify a machine.
    let policy = verify(&file, &Root::default(), &[nonce]);
    assert!(policy.is_ok(), "refused");
    assert!(policy.unwrap().digest_tag(NSIH).unwrap().is_some(), "nsih");
    assert!(verify(&file, &Root::default(), &[nsih(1)]).is_err());
    let mut altered = file.clone();
    let at = file.windows(48).position(|bytes| bytes == nonce).unwrap();
    altered[at] ^= 1;
    let mut other = nonce;
    other[0] ^= 1;
    assert!(verify(&altered, &Root::default(), &[other]).is_err());
}

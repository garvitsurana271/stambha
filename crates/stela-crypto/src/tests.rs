//! Differential vectors for the host crypto facade.
use super::*;
use ::aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use sha2::Digest;

#[test]
fn sha_vectors_and_stream_boundaries() {
    assert_eq!(
        hex::encode(Sha256::digest(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex::encode(Sha256::digest(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let data: alloc::vec::Vec<u8> = (0..8193usize)
        .map(|i| (i.wrapping_mul(71) ^ (i >> 3)) as u8)
        .collect();
    for length in [
        0, 1, 55, 56, 63, 64, 65, 119, 120, 127, 128, 129, 4095, 4096, 4097, 8193,
    ] {
        let expected = sha2::Sha256::digest(&data[..length]);
        for chunk in [1, 7, 63, 64, 65, 511, 4096] {
            let mut actual = Sha256::new();
            for part in data[..length].chunks(chunk) {
                actual.update(part);
            }
            assert_eq!(actual.finalize(), expected, "length={length} chunk={chunk}");
        }
    }
    let mut reset = Sha256::new();
    reset.update(b"abc");
    assert_eq!(reset.finalize_reset(), sha2::Sha256::digest(b"abc"));
    assert_eq!(reset.finalize(), sha2::Sha256::digest(b""));
}

macro_rules! aes_vectors {
    ($name:ident, $cipher:ty, $reference:ty, $length:expr, $expected:literal) => {
        #[test]
        fn $name() {
            let key: alloc::vec::Vec<u8> = (0..$length).map(|v| v as u8).collect();
            let cipher = <$cipher>::new_from_slice(&key).unwrap();
            let reference = <$reference>::new_from_slice(&key).unwrap();
            let plain = hex::decode("00112233445566778899aabbccddeeff").unwrap();
            let mut block = GenericArray::clone_from_slice(&plain);
            cipher.encrypt_block(&mut block);
            assert_eq!(hex::encode(block), $expected);
            cipher.decrypt_block(&mut block);
            assert_eq!(block.as_slice(), plain);
            for count in [0, 1, 7, 8, 9, 16, 17, 256] {
                let mut actual = alloc::vec![GenericArray::default(); count];
                for (i, block) in actual.iter_mut().enumerate() {
                    for (j, b) in block.iter_mut().enumerate() { *b = (i * 7 + j) as u8; }
                }
                let plain = actual.clone();
                let mut expected = actual.clone();
                cipher.encrypt_blocks(&mut actual);
                reference.encrypt_blocks(&mut expected);
                assert_eq!(actual, expected, "count={count}");
                cipher.decrypt_blocks(&mut actual);
                assert_eq!(actual, plain, "count={count}");
            }
        }
    };
}
aes_vectors!(
    aes128_vectors_and_batches,
    Aes128,
    ::aes::Aes128,
    16,
    "69c4e0d86a7b0430d8cdb78070b4c55a"
);
aes_vectors!(
    aes192_vectors_and_batches,
    Aes192,
    ::aes::Aes192,
    24,
    "dda97ca4864cdfe06eaf70a0ec0d7191"
);
aes_vectors!(
    aes256_vectors_and_batches,
    Aes256,
    ::aes::Aes256,
    32,
    "8ea2b7ca516745bfeafc49904b496089"
);

#[test]
fn sha1_vectors_and_stream_boundaries() {
    assert_eq!(
        hex::encode(Sha1::digest(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    let data: alloc::vec::Vec<u8> = (0..8193usize).map(|i| i.wrapping_mul(71) as u8).collect();
    for length in [
        0, 1, 55, 56, 63, 64, 65, 119, 120, 127, 128, 129, 4095, 4096, 4097, 8193,
    ] {
        let expected = ::sha1::Sha1::digest(&data[..length]);
        for chunk in [1, 7, 63, 64, 65, 511, 4096] {
            let mut actual = Sha1::new();
            for part in data[..length].chunks(chunk) {
                actual.update(part);
            }
            assert_eq!(actual.finalize(), expected, "length={length} chunk={chunk}");
        }
    }
}

/// XTS as IEEE 1619 writes it, a block at a time over RustCrypto's AES: the
/// tweak doubles byte by byte, sharing nothing with the kernel.
fn reference_xts(data_key: &[u8; 16], tweak: [u8; 16], blocks: &mut [[u8; 16]], encrypt: bool) {
    let cipher = ::aes::Aes128::new_from_slice(data_key).unwrap();
    let mut tweak = tweak;
    for block in blocks {
        let mut value = *block;
        for (byte, mask) in value.iter_mut().zip(tweak) {
            *byte ^= mask;
        }
        let value_ref = GenericArray::from_mut_slice(&mut value);
        if encrypt {
            cipher.encrypt_block(value_ref);
        } else {
            cipher.decrypt_block(value_ref);
        }
        for (byte, mask) in value.iter_mut().zip(tweak) {
            *byte ^= mask;
        }
        *block = value;
        let mut carry = 0;
        for byte in &mut tweak {
            let out = *byte >> 7;
            *byte = *byte << 1 | carry;
            carry = out;
        }
        if carry != 0 {
            tweak[0] ^= 0x87;
        }
    }
}

/// Run the kernel, or say that this build or host has none.
fn xts_runs(cipher: &Aes128, tweak: &[u8; 16], blocks: &mut [[u8; 16]], encrypt: bool) -> bool {
    let before = blocks.to_vec();
    let ran = cipher.xts_in_place(tweak, blocks, encrypt);
    #[cfg(target_arch = "x86_64")]
    assert_eq!(ran, x86_64::aes_usable());
    if !ran {
        assert_eq!(blocks, before, "an unusable kernel touched the data");
    }
    ran
}

#[test]
fn xts_matches_the_ieee_1619_vectors() {
    let sequence: alloc::vec::Vec<u8> = (0..512).map(|i| i as u8).collect();
    let sequence_digest = "ebee4d64dd2395bb2d6a2d37a0a48ecb2bf4913cfc99d27c2214f2f4144715ea";
    // Vectors 1 to 4: data key, tweak key, unit, plaintext, first two
    // ciphertext blocks. Vector 4's 512 bytes are checked by their SHA-256.
    for (data_key, tweak_key, unit, plain, expected) in [
        (
            "00000000000000000000000000000000",
            "00000000000000000000000000000000",
            0u64,
            alloc::vec![0; 32],
            "917cf69ebd68b2ec9b9fe9a3eadda692cd43d2f59598ed858c02c2652fbf922e",
        ),
        (
            "11111111111111111111111111111111",
            "22222222222222222222222222222222",
            0x33_3333_3333,
            alloc::vec![0x44; 32],
            "c454185e6a16936e39334038acef838bfb186fff7480adc4289382ecd6d394f0",
        ),
        (
            "fffefdfcfbfaf9f8f7f6f5f4f3f2f1f0",
            "22222222222222222222222222222222",
            0x33_3333_3333,
            alloc::vec![0x44; 32],
            "af85336b597afc1a900b2eb21ec949d292df4c047e0b21532186a5971a227a89",
        ),
        (
            "27182818284590452353602874713526",
            "31415926535897932384626433832795",
            0,
            sequence,
            "27a7479befa1d476489f308cd4cfa6e2a96e4bbe3208ff25287dd3819616e89c",
        ),
    ] {
        let cipher = Aes128::new_from_slice(&hex::decode(data_key).unwrap()).unwrap();
        let tweaks = Aes128::new_from_slice(&hex::decode(tweak_key).unwrap()).unwrap();
        let mut tweak = GenericArray::from(u128::from(unit).to_le_bytes());
        tweaks.encrypt_block(&mut tweak);
        let mut data = plain.clone();
        if !xts_runs(&cipher, &tweak.into(), data.as_chunks_mut().0, true) {
            return;
        }
        assert_eq!(hex::encode(&data[..32]), expected);
        if data.len() == 512 {
            assert_eq!(hex::encode(Sha256::digest(&data)), sequence_digest);
        }
        assert!(xts_runs(
            &cipher,
            &tweak.into(),
            data.as_chunks_mut().0,
            false
        ));
        assert_eq!(data, plain);
    }
}

#[test]
fn xts_matches_the_reference_at_every_length_and_alignment_and_stays_in_bounds() {
    use rand_core::{Rng, SeedableRng};
    let mut random = chacha20::ChaCha8Rng::from_seed([0x58; 32]);
    const GUARD: usize = 32;
    let edges = [
        0,
        1,
        u128::MAX,
        1 << 127,
        1 << 63,
        1 << 64,
        (1 << 127) | (1 << 63),
        0xff << 120,
        0xff << 56,
        u128::from(u64::MAX),
        u128::from(u64::MAX) << 64,
    ];
    // Every length around the batches, then whole 4 KiB data units.
    for blocks in (0..=41).chain([64, 127, 128, 255, 256, 257]) {
        for alignment in 0..16 {
            let mut key = [0; 16];
            random.fill_bytes(&mut key);
            let cipher = Aes128::new_from_slice(&key).unwrap();
            let mut any = [0; 16];
            random.fill_bytes(&mut any);
            for tweak in [
                any,
                u128::to_le_bytes(edges[(blocks + alignment) % edges.len()]),
            ] {
                let mut original = alloc::vec![0; 16 + 2 * GUARD + blocks * 16];
                random.fill_bytes(&mut original);
                // Place the data at each offset from a 16-byte boundary.
                let mut actual = original.clone();
                let address = actual.as_ptr() as usize + GUARD;
                let start = GUARD + (alignment + 16 - address % 16) % 16;
                let range = start..start + blocks * 16;
                assert_eq!(actual[start..].as_ptr() as usize % 16, alignment);
                for encrypt in [true, false] {
                    let mut expected = original.clone();
                    reference_xts(
                        &key,
                        tweak,
                        expected[range.clone()].as_chunks_mut().0,
                        encrypt,
                    );
                    actual.copy_from_slice(&original);
                    let data = actual[range.clone()].as_chunks_mut().0;
                    if !xts_runs(&cipher, &tweak, data, encrypt) {
                        return;
                    }
                    // The guards around the data are compared too.
                    assert!(
                        actual == expected,
                        "blocks={blocks} alignment={alignment} encrypt={encrypt}"
                    );
                }
            }
        }
    }
}

#[test]
fn xts_matches_the_reference_for_random_keys_and_tweaks() {
    use rand_core::{Rng, SeedableRng};
    let mut random = chacha20::ChaCha8Rng::from_seed([0x74; 32]);
    let mut data = [[0u8; 16]; 24];
    for round in 0..20_000 {
        let (mut key, mut tweak) = ([0; 16], [0; 16]);
        random.fill_bytes(&mut key);
        random.fill_bytes(&mut tweak);
        random.fill_bytes(data.as_flattened_mut());
        let cipher = Aes128::new_from_slice(&key).unwrap();
        let blocks = 1 + round % data.len();
        let encrypt = round / data.len() % 2 == 0;
        let mut expected = data;
        reference_xts(&key, tweak, &mut expected[..blocks], encrypt);
        if !xts_runs(&cipher, &tweak, &mut data[..blocks], encrypt) {
            return;
        }
        assert_eq!(data, expected, "round={round}");
    }
}

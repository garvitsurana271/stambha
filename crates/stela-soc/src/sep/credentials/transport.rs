//! ACM's transport encryption of context data, after the 27.2 kernelcache's
//! copy of the executor (xnu-13432.41.4 T6020 VAs; the storage slot table
//! matches 26B123's sizes and provider flags).
//!
//! **Seed.** Data type 13 has no stored item: its slot's provider
//! (`_storageSlots` +0x58, `OTI_TransportSeed_StorageDataProvider`
//! 0xfffffe000930821c) answers 32 bytes, HKDF-SHA256 (`cchkdf`) of the
//! context handle's first 8 bytes with a 16-byte salt drawn once per boot
//! (`crypto_generateRandomSaltLazily` 0xfffffe00092e1f9c) and the info
//! `acm_transport_seed`, and marks the context (credential set flag 0x40).
//! The salt is cleared when a context is deleted and no marked context is
//! left (`deleteCredentialSetEntry` 0xfffffe00092b76d8). Only the AP's
//! callers may read the type and nobody may write it (read mask 0xfffff,
//! write mask 0).
//!
//! **Transport.** ContextSetData with parameter 14 of one byte, the version
//! (`checkTransportEncryptionVersion` 0xfffffe00092f342c; 0 is plain text),
//! carries its data sealed with the context's seed
//! (`handleIncomingEncryptedDataTransport` 0xfffffe00092f4684,
//! `crypto_deriveKeyAndDecryptData` 0xfffffe00092e1d30): AES-256-GCM with a
//! 16-byte IV, no associated data and a 16-byte tag. Version 1 is the IV,
//! the cipher text and the tag, keyed by HKDF-SHA256 of the seed with no
//! salt and the handle as info; version 2 is the byte 2, then the same,
//! keyed by HKDF-SHA256 of the seed with the handle as salt and the info
//! `acm_transport` (`crypto_generateKeyFromSharedInfo` 0xfffffe00092dfe30,
//! `crypto_decryptText_version1` 0xfffffe00092e124c and `_version2`
//! 0xfffffe00092e15f0). The plain text is what the slot stores. GetData with
//! the parameter answers an item that is not empty sealed the same way under
//! a random IV, or with the size-only byte the sealed length
//! (`handleOutcomingEncryptedDataTransport` 0xfffffe00092f3490).
//! LocalAuthenticationCore's `+[LACACMHelper encodeData:seed:
//! externalizedContext:error:]` (27.2 shared cache 0x1b23dd90c) seals with
//! version 2, and `_ACMEncryptDataEx` 0x1b24eedc8 with the same info.
use super::acm::{HANDLE_BYTES, Handle};
use aes_gcm::aead::consts::U16;
use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::aes::Aes256;
use alloc::vec::Vec;
use hmac::{Hmac, Mac};
use stela_crypto::Sha256;
use zeroize::Zeroizing;

pub(super) const SEED_BYTES: usize = 32;
pub(super) const SALT_BYTES: usize = 16;
const SEED_INFO: &[u8] = b"acm_transport_seed";
/// The handle bytes the seed provider derives from.
const SEED_HANDLE_BYTES: usize = 8;
const KEY_INFO_V2: &[u8] = b"acm_transport";
pub(super) const IV_BYTES: usize = 16;
const TAG_BYTES: usize = 16;
const VERSION_2: u8 = 2;

/// `crypto_plainTextLength` of no text, or of a version it does not know,
/// and version 2's leading byte not 2.
pub(super) const NO_PLAIN_TEXT: i32 = -16;
/// `checkCCError` of a failed corecrypto call: here a tag that does not
/// match.
pub(super) const CRYPTO_FAILED: i32 = -32;

type Gcm = aes_gcm::AesGcm<Aes256, U16>;

/// HKDF-SHA256 (RFC 5869) of `ikm` for 32 bytes, as `cchkdf` derives them;
/// an empty salt is HMAC's zero key, as RFC 5869 asks.
fn hkdf(ikm: &[u8], salt: &[u8], info: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut extract = Hmac::<Sha256>::new_from_slice(salt).expect("HMAC accepts any key length");
    extract.update(ikm);
    let prk = Zeroizing::new(extract.finalize().into_bytes());
    let mut expand = Hmac::<Sha256>::new_from_slice(&prk).expect("HMAC accepts any key length");
    expand.update(info);
    expand.update(&[1]);
    Zeroizing::new(expand.finalize().into_bytes().into())
}

/// The transport seed of the context `handle` under the boot's `salt`.
pub(super) fn seed(handle: &Handle, salt: &[u8; SALT_BYTES]) -> Zeroizing<[u8; SEED_BYTES]> {
    hkdf(&handle[..SEED_HANDLE_BYTES], salt, SEED_INFO)
}

fn key(version: u8, seed: &[u8; SEED_BYTES], handle: &Handle) -> Zeroizing<[u8; 32]> {
    if version == VERSION_2 {
        hkdf(seed, handle, KEY_INFO_V2)
    } else {
        hkdf(seed, &[], handle)
    }
}

/// The bytes before the IV in `version`'s text, or `None` for a version
/// `crypto_plainTextLength` does not know.
fn prefix(version: u8) -> Option<usize> {
    match version {
        1 => Some(0),
        VERSION_2 => Some(1),
        _ => None,
    }
}

/// The length of `plain` bytes sealed under `version`
/// (`crypto_encryptedTextLength`), or -16 for a version it does not know.
pub(super) fn sealed_length(version: u8, plain: usize) -> Result<usize, i32> {
    Ok(prefix(version).ok_or(NO_PLAIN_TEXT)? + IV_BYTES + plain + TAG_BYTES)
}

/// Open `sealed`, sent under transport `version` for the context `handle`
/// with its `seed`: the plain text, or ACM's code.
pub(super) fn open(
    version: u8,
    seed: &[u8; SEED_BYTES],
    handle: &Handle,
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, i32> {
    let prefix = prefix(version).ok_or(NO_PLAIN_TEXT)?;
    let overhead = prefix + IV_BYTES + TAG_BYTES;
    if sealed.len() <= overhead {
        return Err(NO_PLAIN_TEXT);
    }
    if version == VERSION_2 && sealed[0] != VERSION_2 {
        return Err(NO_PLAIN_TEXT);
    }
    let iv = &sealed[prefix..prefix + IV_BYTES];
    let (text, tag) = sealed[prefix + IV_BYTES..].split_at(sealed.len() - overhead);
    let key = key(version, seed, handle);
    let cipher = Gcm::new_from_slice(&*key).expect("AES-256 takes a 32-byte key");
    let mut plain = Zeroizing::new(text.to_vec());
    cipher
        .decrypt_inout_detached(
            iv.try_into().expect("16-byte IV"),
            &[],
            plain.as_mut_slice().into(),
            tag.try_into().expect("16-byte tag"),
        )
        .map_err(|_| CRYPTO_FAILED)?;
    Ok(plain)
}

/// Seal `plain` under the known `version` with the IV `iv`: the inverse of
/// [`open`].
pub(super) fn seal(
    version: u8,
    seed: &[u8; SEED_BYTES],
    handle: &Handle,
    iv: &[u8; IV_BYTES],
    plain: &[u8],
) -> Vec<u8> {
    let key = key(version, seed, handle);
    let cipher = Gcm::new_from_slice(&*key).expect("AES-256 takes a 32-byte key");
    let mut text = plain.to_vec();
    let tag = cipher
        .encrypt_inout_detached(iv.into(), &[], text.as_mut_slice().into())
        .expect("GCM seals any short text");
    let mut sealed = Vec::new();
    if version == VERSION_2 {
        sealed.push(VERSION_2);
    }
    sealed.extend_from_slice(iv);
    sealed.extend_from_slice(&text);
    sealed.extend_from_slice(&tag);
    sealed
}

const _: () = assert!(HANDLE_BYTES >= SEED_HANDLE_BYTES);

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 5869 test case 1, which pins the HKDF this module derives with.
    #[test]
    fn hkdf_follows_rfc_5869() {
        let ikm = [0x0b; 22];
        let salt: Vec<u8> = (0..=0x0c).collect();
        let info: Vec<u8> = (0xf0..=0xf9).collect();
        let okm = hkdf(&ikm, &salt, &info);
        assert_eq!(
            hex::encode(&okm[..]),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
        );
    }

    /// Each version opens what it seals, and refuses a changed byte
    /// anywhere, another context's key, an unknown version and a text with
    /// no plain text.
    #[test]
    fn sealed_text_opens_once_and_only_unchanged() {
        let seed = [7u8; SEED_BYTES];
        let handle = [3u8; HANDLE_BYTES];
        for version in [1, 2] {
            let sealed = seal(version, &seed, &handle, &[9; IV_BYTES], b"hunter2");
            assert_eq!(
                open(version, &seed, &handle, &sealed).unwrap().as_slice(),
                b"hunter2"
            );
            for at in 0..sealed.len() {
                let mut changed = sealed.clone();
                changed[at] ^= 1;
                assert!(open(version, &seed, &handle, &changed).is_err());
            }
            assert_eq!(
                open(version, &seed, &[4; HANDLE_BYTES], &sealed),
                Err(CRYPTO_FAILED)
            );
        }
        assert_eq!(open(3, &seed, &handle, &[0; 64]), Err(NO_PLAIN_TEXT));
        assert_eq!(open(1, &seed, &handle, &[0; 32]), Err(NO_PLAIN_TEXT));
        assert_eq!(open(2, &seed, &handle, &[2; 33]), Err(NO_PLAIN_TEXT));
    }
}

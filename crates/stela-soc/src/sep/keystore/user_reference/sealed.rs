//! Opaque, bag-bound references for the two default-policy constructors.
//! Only the public salt, attributes and (for Kyber) public key leave the SEP.
use super::{Entropy, Kind, field};
use crate::Result;
use aes_gcm::{
    Aes256Gcm,
    aead::{AeadInOut, KeyInit},
};
use alloc::vec::Vec;
use hmac::{Hmac, Mac};
use libcrux_ml_kem::kyber1024;
use sha2::Sha512;
use stela_contracts::refuse;
use stela_formats::der::{Cursor, encode};
use zeroize::Zeroizing;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Encrypt,
    Decrypt,
    Decapsulate,
}
impl Action {
    pub(super) fn kind(self) -> Kind {
        match self {
            Self::Decapsulate => Kind::Kyber1024,
            _ => Kind::Symmetric,
        }
    }
}

// Kyber public keys exceed the 255-byte limit of the short reply writer.

fn pair(name: &[u8], value: &[u8]) -> Vec<u8> {
    let mut body = encode(12, name);
    body.extend_from_slice(value);
    encode(0x30, &body)
}

fn attributes(kind: Kind) -> Result<Vec<u8>> {
    let (class, kt) = match kind {
        Kind::Symmetric => (10, 0),
        Kind::Kyber1024 => (8, 10),
        _ => return Err(refuse!("SEP unsupported sealed kind")),
    };
    let acl = encode(0x31, &pair(b"dacl", &encode(1, &[1])));
    let ed = encode(0x31, &pair(b"acl", &acl));
    let mut body = pair(b"bc", &encode(2, &[class]));
    body.extend(pair(b"ed", &ed));
    body.extend(pair(b"kt", &encode(2, &[kt])));
    Ok(body)
}

fn keyed(root: &[u8; 32], domain: &[u8], data: &[u8]) -> Hmac<Sha512> {
    let mut h = <Hmac<Sha512> as Mac>::new_from_slice(root).expect("fixed key");
    h.update(domain);
    h.update(data);
    h
}

fn seed(root: &[u8; 32], salt: &[u8; 32]) -> Zeroizing<[u8; 64]> {
    Zeroizing::new(
        keyed(root, b"Stela sealed reference key v1", salt)
            .finalize()
            .into_bytes()
            .into(),
    )
}

pub(super) fn create(root: &[u8; 32], kind: Kind, entropy: &mut dyn Entropy) -> Result<Vec<u8>> {
    let mut salt = [0; 32];
    entropy.fill(&mut salt)?;
    let mut body = attributes(kind)?;
    let prefix = body.len();
    if kind == Kind::Kyber1024 {
        let keys = kyber1024::generate_key_pair(*seed(root, &salt));
        body.extend(pair(b"pub", &encode(4, keys.pk())));
    }
    body.extend(pair(b"salt", &encode(4, &salt)));
    body.extend(pair(b"v", &encode(2, &[1])));
    let tag = keyed(root, b"Stela sealed descriptor v1", &body)
        .finalize()
        .into_bytes();
    let mut rk = body[..prefix].to_vec();
    rk.extend(pair(b"mac", &encode(4, &tag)));
    rk.extend_from_slice(&body[prefix..]);
    Ok(encode(0x31, &pair(b"rk", &encode(0x31, &rk))))
}

fn open(root: &[u8; 32], kind: Kind, blob: &[u8]) -> Result<Zeroizing<[u8; 64]>> {
    let mut outer = Cursor(blob);
    let mut set = Cursor(outer.take(17)?.value);
    outer.end()?;
    let mut rk = Cursor(field(&mut set, b"rk", 17)?);
    set.end()?;
    let mut signed = attributes(kind)?;
    rk.0 =
        rk.0.strip_prefix(signed.as_slice())
            .ok_or(refuse!("SEP wrong sealed key attributes"))?;
    let tag = field(&mut rk, b"mac", 4)?;
    signed.extend_from_slice(rk.0);
    if kind == Kind::Kyber1024 && field(&mut rk, b"pub", 4)?.len() != 1568 {
        return Err(refuse!("SEP invalid Kyber public key length"));
    }
    let salt = field(&mut rk, b"salt", 4)?
        .try_into()
        .map_err(|_| refuse!("SEP sealed salt length"))?;
    if field(&mut rk, b"v", 2)? != [1] {
        return Err(refuse!("SEP sealed version"));
    }
    rk.end()?;
    keyed(root, b"Stela sealed descriptor v1", &signed)
        .verify_slice(tag)
        .map_err(|_| refuse!("SEP sealed key authentication failed"))?;
    Ok(seed(root, salt))
}

pub(super) fn apply(
    root: &[u8; 32],
    action: Action,
    blob: &[u8],
    data: &[u8],
    entropy: &mut dyn Entropy,
) -> Result<Vec<u8>> {
    let secret = open(root, action.kind(), blob)?;
    if matches!(action, Action::Decapsulate) {
        let ct = data
            .try_into()
            .map_err(|_| refuse!("SEP Kyber ciphertext size"))?;
        let keys = kyber1024::generate_key_pair(*secret);
        let shared = Zeroizing::new(kyber1024::decapsulate(keys.private_key(), &ct));
        return Ok(encode(4, &shared[..]));
    }
    let cipher = Aes256Gcm::new_from_slice(&secret[..32]).expect("AES-256 key");
    // secd encrypts an item key, never an arbitrary item body.
    const SIZE: usize = 32;
    match action {
        Action::Encrypt if data.len() == SIZE => {
            let mut nonce = [0u8; 12];
            entropy.fill(&mut nonce)?;
            let mut text = Zeroizing::new(data.to_vec());
            let tag = cipher
                .encrypt_inout_detached((&nonce).into(), blob, text.as_mut_slice().into())
                .map_err(|_| refuse!("SEP item encryption failed"))?;
            let mut sealed = nonce.to_vec();
            sealed.extend_from_slice(&text);
            sealed.extend_from_slice(&tag);
            Ok(encode(4, &sealed))
        }
        Action::Decrypt => {
            let mut outer = Cursor(data);
            let sealed = outer.take(4)?.value;
            outer.end()?;
            if sealed.len() != 12 + SIZE + 16 {
                return Err(refuse!("SEP item key length"));
            }
            let mut plain = Zeroizing::new(sealed[12..12 + SIZE].to_vec());
            cipher
                .decrypt_inout_detached(
                    sealed[..12].try_into().unwrap(),
                    blob,
                    plain.as_mut_slice().into(),
                    sealed[12 + SIZE..].try_into().unwrap(),
                )
                .map_err(|_| refuse!("SEP item authentication failed"))?;
            Ok(encode(4, &plain))
        }
        _ => Err(refuse!("SEP invalid item key size")),
    }
}

#[cfg(test)]
mod tests;

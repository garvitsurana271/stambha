//! Bag-scoped user references. Require the bound bag after its first unlock
//! on every operation. Only unconditional rights can be granted here.
mod sealed;
use super::super::Entropy;
use super::{
    Fields,
    dictionary::{dictionary, number, tagged},
    keybag::Keybags,
    reference_key::ReferenceKey,
};
use crate::Result;
use alloc::vec::Vec;
use hmac::{Hmac, Mac};
use p384::{
    SecretKey,
    elliptic_curve::{bigint::U384, sec1::ToEncodedPoint},
};
use sha2::Sha384;
use stela_contracts::refuse;
use stela_formats::der::Cursor;
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Kyber1024,
    Symmetric,
    P256,
    P384,
}

/// Stable values authenticated by the class 10 P-256 descriptor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(super) enum Policy {
    Default = 0,
    PrivateKeyUsage = 1,
}

enum Request<'a> {
    Create(Kind, Policy),
    Sealed(sealed::Action, &'a [u8], &'a [u8]),
    Sign(&'a [u8], &'a [u8; 32]),
}

fn field<'a>(pairs: &mut Cursor<'a>, name: &[u8], tag: u32) -> Result<&'a [u8]> {
    let mut entry = Cursor(pairs.take(16)?.value);
    if entry.take(12)?.value != name {
        return Err(refuse!("SEP unexpected user reference parameter"));
    }
    let value = entry.take(tag)?.value;
    entry.end()?;
    Ok(value)
}

/// Security's SecAccessControlCreateWithFlags emits a default ACL or
/// per-operation rights for privateKeyUsage. A nested constraint (presence,
/// passcode, biometrics), false or additional field always fails closed.
fn policy(bytes: &[u8]) -> Result<Policy> {
    let mut external = Cursor(bytes);
    let mut acl = Cursor(field(&mut external, b"acl", 17)?);
    external.end()?;
    // macOS 26B131 sends the nested ACL in dictionary enumeration order,
    // independent of the sorted outer IPC fields. Normalize only the order.
    const RIGHTS: [&[u8]; 5] = [b"oa", b"ock", b"odel", b"okd", b"osgn"];
    let mut seen = [false; RIGHTS.len()];
    while !acl.0.is_empty() {
        let mut pair = Cursor(acl.take(16)?.value);
        let name = pair.take(12)?.value;
        if !matches!(pair.take(1)?.value, [0xff] | [1]) {
            return Err(refuse!(
                "SEP user reference requires an unconditional grant"
            ));
        }
        pair.end()?;
        if name == b"dacl" && !seen.contains(&true) {
            acl.end()?;
            return Ok(Policy::Default);
        }
        let index = RIGHTS
            .iter()
            .position(|&right| right == name)
            .ok_or(refuse!("SEP unsupported user access policy"))?;
        if seen[index] {
            return Err(refuse!("SEP duplicate user access right"));
        }
        seen[index] = true;
    }
    if seen.contains(&false) {
        return Err(refuse!("SEP incomplete user access policy"));
    }
    Ok(Policy::PrivateKeyUsage)
}

fn parse(bytes: &[u8]) -> Result<Request<'_>> {
    let mut outer = Cursor(bytes);
    let mut pairs = Cursor(outer.take(17)?.value);
    outer.end()?;
    // Presence of an ACM handle is not proof of authorization.
    if field(&mut pairs, b"acmh", 4)?.len() != 16 {
        return Err(refuse!("SEP unsupported user reference scope"));
    }
    let next = |bytes: &'_ [u8], name: &[u8]| -> Result<bool> {
        Ok(Cursor(Cursor(bytes).take(16)?.value).take(12)?.value == name)
    };
    let groups = next(pairs.0, b"ag")?;
    if groups && !field(&mut pairs, b"ag", 16)?.is_empty() {
        return Err(refuse!("SEP unsupported user access group"));
    }
    if next(pairs.0, b"d")? {
        let data = field(&mut pairs, b"d", 4)?;
        let external = next(pairs.0, b"ed")?;
        if external && policy(field(&mut pairs, b"ed", 17)?)? != Policy::Default {
            return Err(refuse!("SEP constrained operation"));
        }
        let op = field(&mut pairs, b"o", 12)?;
        let mut rk = Cursor(pairs.take(16)?.value);
        if rk.take(12)?.value != b"rk" {
            return Err(refuse!("SEP expected user key reference"));
        }
        let blob = rk.take(17)?.encoded;
        rk.end()?;
        pairs.end()?;
        use sealed::Action;
        return match op {
            b"osgn" if groups && !external => Ok(Request::Sign(
                blob,
                data.try_into()
                    .map_err(|_| refuse!("SEP user signing requires a SHA-256 digest"))?,
            )),
            b"oe" if !groups => Ok(Request::Sealed(Action::Encrypt, blob, data)),
            b"od" if !external && groups && data.len() == 1568 => {
                Ok(Request::Sealed(Action::Decapsulate, blob, data))
            }
            b"od" if !external => Ok(Request::Sealed(Action::Decrypt, blob, data)),
            _ => Err(refuse!("SEP unsupported user reference operation")),
        };
    }
    let class = field(&mut pairs, b"bc", 2)?;
    let policy = policy(field(&mut pairs, b"ed", 17)?)?;
    let kind = match (class, field(&mut pairs, b"kt", 2)?, groups, policy) {
        ([10], [4], true, _) => Kind::P256,
        ([10], [7], true, Policy::Default) => Kind::P384,
        ([10], [0], false, Policy::Default) => Kind::Symmetric,
        ([8], [10], true, Policy::Default) => Kind::Kyber1024,
        _ => return Err(refuse!("SEP unsupported user reference type or policy")),
    };
    if field(&mut pairs, b"o", 12)? != b"oc" {
        return Err(refuse!("SEP expected user reference creation"));
    }
    pairs.end()?;
    Ok(Request::Create(kind, policy))
}

pub(super) fn perform(
    handle: i32,
    fields: &mut Fields<'_>,
    bags: Option<&Keybags>,
    entropy: &mut dyn Entropy,
) -> Result<Vec<u8>> {
    if fields.word()? != 0 {
        return Err(refuse!("SEP unsupported user reference transport"));
    }
    let request = fields.blob()?;
    fields.end()?;
    let operation = parse(request)?;
    let bags = bags.ok_or(refuse!("SEP missing user bags"))?;
    match operation {
        Request::Create(Kind::P384, Policy::Default) => {
            let root = bags.user_reference_root(handle, Kind::P384)?;
            let mut salt = [0; 32];
            entropy.fill(&mut salt)?;
            descriptor(&root, &salt)
        }
        Request::Create(Kind::P384, _) => Err(refuse!("SEP unsupported P-384 policy")),
        Request::Create(Kind::P256, policy) => {
            let root = bags.user_reference_root(handle, Kind::P256)?;
            ReferenceKey::create_user(&root, policy, entropy)
        }
        Request::Create(kind @ (Kind::Symmetric | Kind::Kyber1024), Policy::Default) => {
            sealed::create(&*bags.user_reference_root(handle, kind)?, kind, entropy)
        }
        Request::Create(_, _) => Err(refuse!("SEP unsupported sealed policy")),
        Request::Sealed(action, blob, data) => sealed::apply(
            &*bags.user_reference_root(handle, action.kind())?,
            action,
            blob,
            data,
            entropy,
        ),
        Request::Sign(blob, digest) => {
            let root = bags.user_reference_root(handle, Kind::P256)?;
            ReferenceKey::sign_user(&root, blob, digest)
        }
    }
}

// A public salt identifies the pair. Reconstruct the same key from the
// bound bag without exporting a private scalar. Rejection sampling retains
// only the representative with smaller y for the compact x-only format.
fn derive(root: &[u8; 32], salt: &[u8; 32]) -> Result<SecretKey> {
    const P: U384 = U384::from_be_hex(
        "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff",
    );
    for counter in 0..256u32 {
        let mut h = Hmac::<Sha384>::new_from_slice(root).expect("fixed key");
        h.update(b"Stela user P-384 scalar v1");
        h.update(salt);
        h.update(&counter.to_be_bytes());
        let bytes = Zeroizing::new(<[u8; 48]>::from(h.finalize().into_bytes()));
        if let Ok(key) = SecretKey::from_slice(bytes.as_ref()) {
            let point = key.public_key().to_encoded_point(false);
            let y = U384::from_be_slice(point.y().unwrap());
            if y < P.wrapping_sub(&y) {
                return Ok(key);
            }
        }
    }
    Err(refuse!("SEP compact P-384 generation failed"))
}

fn descriptor(root: &[u8; 32], salt: &[u8; 32]) -> Result<Vec<u8>> {
    let point = derive(root, salt)?.public_key().to_encoded_point(false);
    let public = point.x().unwrap();
    let mut h = Hmac::<Sha384>::new_from_slice(root).expect("fixed key");
    h.update(b"Stela user P-384 descriptor v1");
    h.update(salt);
    h.update(public);
    let mac = h.finalize().into_bytes();
    let rk = dictionary(&[
        (b"bc", number(10)),
        (b"kt", number(7)),
        (b"mac", tagged(4, &mac)),
        (b"pub", tagged(4, public)),
        (b"salt", tagged(4, salt)),
        (b"v", number(1)),
    ]);
    Ok(dictionary(&[(b"rk", rk)]))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn request(class: u8, kind: u8, allowed: u8) -> Vec<u8> {
        with_acl(class, kind, dictionary(&[(b"dacl", tagged(1, &[allowed]))]))
    }

    fn with_acl(class: u8, kind: u8, acl: Vec<u8>) -> Vec<u8> {
        dictionary(&[
            (b"acmh", tagged(4, &[0; 16])),
            (b"ag", tagged(0x30, &[])),
            (b"bc", number(class)),
            (b"ed", dictionary(&[(b"acl", acl)])),
            (b"kt", number(kind)),
            (b"o", tagged(12, b"oc")),
        ])
    }

    #[test]
    fn the_default_policy_accepts_only_supported_types_and_complete_grants() {
        for kind in [4, 7] {
            let bytes = request(10, kind, 0xff);
            assert!(matches!(
                parse(&bytes),
                Ok(Request::Create(_, Policy::Default))
            ));
            for n in 0..bytes.len() {
                assert!(parse(&bytes[..n]).is_err());
            }
            assert!(parse(&request(10, kind, 0)).is_err());
            assert!(parse(&request(13, kind, 1)).is_err());
        }
        assert!(parse(&request(10, 0, 1)).is_err());
    }

    #[test]
    fn nested_acl_order_varies_but_duplicates_or_mixed_grants_never_authorize() {
        // 26B131 CryptoTokenKit enumeration order, independent of the
        // sorted top-level request. Use the general DER writer for this set.
        use stela_formats::der::encode;
        let decode = |rights: &[&str]| {
            let mut acl = Vec::new();
            for name in rights {
                let mut pair = encode(12, name.as_bytes());
                pair.extend(encode(1, &[1]));
                acl.extend(encode(0x30, &pair));
            }
            let external = dictionary(&[(b"acl", encode(0x31, &acl))]);
            policy(Cursor(&external).take(17).unwrap().value)
        };
        assert_eq!(
            decode(&["ock", "odel", "osgn", "oa", "okd"]).unwrap(),
            Policy::PrivateKeyUsage
        );
        assert!(decode(&["ock", "odel", "osgn", "oa", "okd", "oa"]).is_err());
        assert!(decode(&["dacl", "osgn"]).is_err());
        assert!(decode(&["osgn", "dacl"]).is_err());
        assert!(decode(&["ock", "odel", "osgn", "oa", "okd", "other"]).is_err());
    }

    #[test]
    fn private_usage_never_downgrades_a_constrained_or_missing_right() {
        let allow = tagged(1, &[1]);
        let mut rights: Vec<(&[u8], Vec<u8>)> =
            [b"oa".as_slice(), b"ock", b"odel", b"okd", b"osgn"]
                .into_iter()
                .map(|name| (name, allow.clone()))
                .collect();
        let request = with_acl(10, 4, dictionary(&rights));
        assert!(matches!(
            parse(&request),
            Ok(Request::Create(Kind::P256, Policy::PrivateKeyUsage))
        ));
        assert!(parse(&with_acl(10, 7, dictionary(&rights))).is_err());
        for i in 0..rights.len() {
            for restricted in [tagged(1, &[0]), dictionary(&[(b"require", allow.clone())])] {
                rights[i].1 = restricted;
                assert!(parse(&with_acl(10, 4, dictionary(&rights))).is_err());
            }
            rights[i].1 = allow.clone();
        }
        rights.pop();
        assert!(parse(&with_acl(10, 4, dictionary(&rights))).is_err());
    }

    #[test]
    fn compact_public_key_matches_the_bag_scoped_pair() {
        let root = [1; 32];
        let salt = [2; 32];
        let blob = descriptor(&root, &salt).unwrap();
        assert_ne!(blob, descriptor(&[3; 32], &salt).unwrap());
        assert_ne!(blob, descriptor(&root, &[4; 32]).unwrap());
        let mut outer = Cursor(blob.as_slice());
        let mut fields = Cursor(outer.take(17).unwrap().value);
        let mut rk = Cursor(field(&mut fields, b"rk", 17).unwrap());
        assert_eq!(field(&mut rk, b"bc", 2).unwrap(), [10]);
        assert_eq!(field(&mut rk, b"kt", 2).unwrap(), [7]);
        assert_eq!(field(&mut rk, b"mac", 4).unwrap().len(), 48);
        let x = field(&mut rk, b"pub", 4).unwrap();
        let point = derive(&root, &salt)
            .unwrap()
            .public_key()
            .to_encoded_point(false);
        assert_eq!(x, &point.as_bytes()[1..49]);
        assert!(point.as_bytes()[49] < 128);
    }
}

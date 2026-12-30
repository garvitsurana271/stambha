use super::super::{Policy, Request, parse};
use super::*;

fn fill(out: &mut [u8]) -> Result<()> {
    out.fill(42);
    Ok(())
}

#[test]
fn constructors_require_the_observed_scope_and_unconditional_policy() {
    for (kind, groups) in [(Kind::Kyber1024, true), (Kind::Symmetric, false)] {
        let request = |ag: bool, allowed: u8| {
            let mut params = pair(b"acmh", &encode(4, &[1; 16]));
            if ag {
                params.extend(pair(b"ag", &encode(0x30, &[])));
            }
            let mut attr = attributes(kind).unwrap();
            let pos = attr.windows(3).position(|w| w == [1, 1, 1]).unwrap();
            attr[pos + 2] = allowed;
            params.extend(attr);
            params.extend(pair(b"o", &encode(12, b"oc")));
            encode(0x31, &params)
        };
        assert!(
            matches!(parse(&request(groups,1)),Ok(Request::Create(k,Policy::Default)) if k==kind)
        );
        assert!(parse(&request(!groups, 1)).is_err());
        assert!(parse(&request(groups, 0)).is_err());
    }
}

#[test]
fn opaque_references_authenticate_every_field_and_the_bag() {
    for kind in [Kind::Symmetric, Kind::Kyber1024] {
        let mut blob = create(&[1; 32], kind, &mut fill).unwrap();
        assert!(open(&[1; 32], kind, &blob).is_ok());
        assert!(open(&[2; 32], kind, &blob).is_err());
        for i in [0, 20, blob.len() / 2, blob.len() - 11, blob.len() - 1] {
            blob[i] ^= 1;
            assert!(open(&[1; 32], kind, &blob).is_err());
            blob[i] ^= 1;
        }
    }
}

#[test]
fn kyber_public_reply_round_trips_with_the_bag_bound_key() {
    let root = [3; 32];
    let blob = create(&root, Kind::Kyber1024, &mut fill).unwrap();
    let mut set = Cursor(Cursor(&blob).take(17).unwrap().value);
    let mut rk = Cursor(field(&mut set, b"rk", 17).unwrap());
    rk.0 = &rk.0[attributes(Kind::Kyber1024).unwrap().len()..];
    field(&mut rk, b"mac", 4).unwrap();
    let pk = field(&mut rk, b"pub", 4).unwrap().try_into().unwrap();
    let (ct, expected) = kyber1024::encapsulate(&pk, [5; 32]);
    let out = apply(&root, Action::Decapsulate, &blob, ct.as_slice(), &mut fill).unwrap();
    assert!(Cursor(&out).take(4).unwrap().value == expected);
    assert!(apply(&root, Action::Decapsulate, &blob, &[0; 32], &mut fill).is_err());
    assert!(apply(&root, Action::Encrypt, &blob, &[0; 32], &mut fill).is_err());
}

#[test]
fn symmetric_item_key_requires_the_right_descriptor_and_intact_tag() {
    let root = [7; 32];
    let blob = create(&root, Kind::Symmetric, &mut fill).unwrap();
    let mut data = apply(&root, Action::Encrypt, &blob, &[1; 32], &mut fill).unwrap();
    let plain = apply(&root, Action::Decrypt, &blob, &data, &mut fill).unwrap();
    assert_eq!(plain, encode(4, &[1; 32]));
    assert!(apply(&root, Action::Encrypt, &blob, &[2; 31], &mut fill).is_err());
    assert!(apply(&[8; 32], Action::Decrypt, &blob, &data, &mut fill).is_err());
    data[20] ^= 1;
    assert!(apply(&root, Action::Decrypt, &blob, &data, &mut fill).is_err());
}

use super::*;
use proptest::prelude::*;
use std::vec;
use std::vec::Vec;

/// A certificate-shaped DER blob: a SEQUENCE with some bytes.
fn cert(n: u8) -> Vec<u8> {
    let mut der = vec![0x30, 0x82, 0x00, 0x04];
    der.extend([n; 4]);
    der
}

fn list(certs: &[Vec<u8>]) -> Vec<u8> {
    let size = OWNER_LEN + certs[0].len();
    let mut out = Vec::new();
    out.extend(CERT_X509);
    out.extend(
        u32::try_from(LIST_HEADER_LEN + size * certs.len())
            .unwrap()
            .to_le_bytes(),
    );
    out.extend(0_u32.to_le_bytes());
    out.extend(u32::try_from(size).unwrap().to_le_bytes());
    for c in certs {
        out.extend([0x11; OWNER_LEN]);
        out.extend(c);
    }
    out
}

/// An authentication header with a stand-in PKCS #7 signature, then `body`.
fn auth(body: &[u8]) -> Vec<u8> {
    let signature = [0x30, 0x03, 0x02, 0x01, 0x01];
    let mut out = Vec::new();
    // 2026-12-07 10:00:00, the zero fields zero.
    out.extend(2026_u16.to_le_bytes());
    out.extend([12, 7, 10, 0, 0, 0]);
    out.extend([0; 8]);
    out.extend(
        u32::try_from(WIN_CERT_HEADER_LEN + signature.len())
            .unwrap()
            .to_le_bytes(),
    );
    out.extend(WIN_CERT_REVISION.to_le_bytes());
    out.extend(WIN_CERT_TYPE_EFI_GUID.to_le_bytes());
    out.extend(CERT_TYPE_PKCS7);
    out.extend(signature);
    out.extend(body);
    out
}

#[test]
fn the_guids_are_in_uefi_byte_order() {
    // EFI_GLOBAL_VARIABLE as it sits in a variable store.
    assert_eq!(
        GLOBAL_VARIABLE,
        [
            0x61, 0xdf, 0xe4, 0x8b, 0xca, 0x93, 0xd2, 0x11, 0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03,
            0x2b, 0x8c
        ]
    );
    assert_eq!(Variable::Db.vendor(), IMAGE_SECURITY_DATABASE);
    assert_eq!(Variable::Pk.vendor(), GLOBAL_VARIABLE);
    assert_eq!(ATTRIBUTES, 0x27);
}

#[test]
fn the_state_follows_the_two_variables() {
    assert_eq!(state(Some(&[1]), Some(&[0])), State::On);
    assert_eq!(state(Some(&[0]), Some(&[1])), State::Setup);
    assert_eq!(state(None, Some(&[1])), State::Setup);
    assert_eq!(state(Some(&[0]), Some(&[0])), State::Off);
    assert_eq!(state(None, None), State::Unsupported);
    // Enforcing in setup mode can't be.
    assert_eq!(state(Some(&[1]), Some(&[1])), State::Unknown);
    assert_eq!(state(Some(&[1]), None), State::Unknown);
    assert_eq!(state(Some(&[2]), Some(&[0])), State::Unknown);
    assert_eq!(state(Some(&[0, 0]), Some(&[1])), State::Unknown);
}

#[test]
fn a_well_formed_file_is_taken() {
    let db = auth(&[list(&[cert(1), cert(2)]), list(&[cert(3)])].concat());
    let checked = check(Variable::Db, &db).unwrap();
    assert_eq!(checked.certificates, 3);
    assert_eq!(checked.bytes, &db[..]);
    let pk = auth(&list(&[cert(1)]));
    assert_eq!(check(Variable::Pk, &pk).unwrap().certificates, 1);
}

#[test]
fn an_empty_value_is_refused_because_it_would_delete_the_variable() {
    for v in ORDER {
        assert_eq!(check(v, &auth(&[])), Err(AuthError::Empty));
    }
}

#[test]
fn a_platform_key_is_one_certificate() {
    assert_eq!(
        check(Variable::Pk, &auth(&list(&[cert(1), cert(2)]))),
        Err(AuthError::PkCount)
    );
    assert_eq!(
        check(
            Variable::Pk,
            &auth(&[list(&[cert(1)]), list(&[cert(2)])].concat())
        ),
        Err(AuthError::PkCount)
    );
    assert!(check(Variable::Kek, &auth(&list(&[cert(1), cert(2)]))).is_ok());
}

#[test]
fn each_broken_field_has_its_reason() {
    let good = auth(&list(&[cert(1)]));
    let at = |i: usize, b: u8| {
        let mut f = good.clone();
        f[i] = b;
        f
    };
    // Nanosecond, TimeZone and Pad2.
    assert_eq!(check(Variable::Db, &at(8, 1)), Err(AuthError::Time));
    assert_eq!(check(Variable::Db, &at(12, 1)), Err(AuthError::Time));
    assert_eq!(check(Variable::Db, &at(15, 1)), Err(AuthError::Time));
    // wRevision, wCertificateType, CertType.
    assert_eq!(check(Variable::Db, &at(20, 0x01)), Err(AuthError::Header));
    assert_eq!(check(Variable::Db, &at(22, 0x02)), Err(AuthError::Header));
    assert_eq!(check(Variable::Db, &at(24, 0)), Err(AuthError::NotPkcs7));
    // The signature's first byte.
    assert_eq!(
        check(Variable::Db, &at(40, 0x31)),
        Err(AuthError::Signature)
    );
    // The list's type, its header size, and the certificate's first byte.
    let list_at = 40 + 5;
    assert_eq!(
        check(Variable::Db, &at(list_at, 0)),
        Err(AuthError::NotX509)
    );
    assert_eq!(
        check(Variable::Db, &at(list_at + 20, 1)),
        Err(AuthError::List)
    );
    assert_eq!(
        check(
            Variable::Db,
            &at(list_at + LIST_HEADER_LEN + OWNER_LEN, 0x04)
        ),
        Err(AuthError::Certificate)
    );
    // The second certificate of a list, not only the first.
    let mut two = auth(&list(&[cert(1), cert(2)]));
    let second = list_at + LIST_HEADER_LEN + (OWNER_LEN + cert(2).len()) + OWNER_LEN;
    two[second] = 0x04;
    assert_eq!(check(Variable::Db, &two), Err(AuthError::Certificate));
    // dwLength past the end.
    assert_eq!(
        check(Variable::Db, &at(17, 0xff)),
        Err(AuthError::Truncated)
    );
    // A list one byte short.
    assert_eq!(
        check(Variable::Db, &good[..good.len() - 1]),
        Err(AuthError::List)
    );
    assert_eq!(check(Variable::Db, &good[..10]), Err(AuthError::Truncated));
}

#[test]
fn nothing_is_enrolled_outside_setup_mode() {
    let f = auth(&list(&[cert(1)]));
    for s in [State::On, State::Off, State::Unsupported, State::Unknown] {
        assert_eq!(
            plan(s, [Some(&f), Some(&f), Some(&f)]),
            Err(Refusal::NotInSetupMode(s))
        );
    }
}

#[test]
fn every_file_is_checked_before_anything_is_written() {
    let good = auth(&list(&[cert(1)]));
    let two = auth(&list(&[cert(1), cert(2)]));
    // A PK of two certificates stops the plan, though db and KEK are fine.
    assert_eq!(
        plan(State::Setup, [Some(&good), Some(&good), Some(&two)]),
        Err(Refusal::Bad(Variable::Pk, AuthError::PkCount))
    );
    assert_eq!(
        plan(State::Setup, [Some(&good), None, Some(&good)]),
        Err(Refusal::Missing(Variable::Kek))
    );
    let order = plan(State::Setup, [Some(&two), Some(&good), Some(&good)])
        .unwrap()
        .map(|(v, a)| (v, a.certificates));
    assert_eq!(
        order,
        [(Variable::Db, 2), (Variable::Kek, 1), (Variable::Pk, 1)]
    );
}

proptest! {
    #[test]
    fn any_bytes_are_checked_without_panicking(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
        for v in ORDER {
            let _ = check(v, &bytes);
        }
    }

    #[test]
    fn any_cut_of_a_good_file_is_refused(certs in 1_usize..4, cut in 1_usize..400) {
        let certs: Vec<_> = (0..certs).map(|n| cert(u8::try_from(n).unwrap())).collect();
        let f = auth(&list(&certs));
        let cut = cut.min(f.len());
        prop_assert!(check(Variable::Db, &f[..f.len() - cut]).is_err());
    }

    #[test]
    fn any_good_file_counts_its_certificates(lists in proptest::collection::vec(1_usize..4, 1..4)) {
        let body: Vec<u8> = lists
            .iter()
            .flat_map(|&n| list(&(0..n).map(|i| cert(u8::try_from(i).unwrap())).collect::<Vec<_>>()))
            .collect();
        let total: usize = lists.iter().sum();
        let f = auth(&body);
        prop_assert_eq!(check(Variable::Db, &f).map(|a| a.certificates), Ok(total));
    }
}

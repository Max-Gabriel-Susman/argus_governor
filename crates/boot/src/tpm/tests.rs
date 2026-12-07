//! The commands against the TPM 2.0 specification's layouts, and the
//! replies of a real exchange: swtpm 0.6.3 (libtpms), in the CI image,
//! answering the loader's own commands. The key and the signature come
//! from that run's freshly made TPM state, so they are no secret.

use proptest::prelude::*;

use super::*;

const CREATED: &str = concat!(
    "80020000013800000000800000000000012100580023000b0005007200000010",
    "0018000b0003001000205dda40eac5a149f84884d7802fb3569a61796ff61a09",
    "cafda050db266186c15900207a818d6e26ea22916d2ab09899bcef969a5be4dd",
    "ef58f2e16472efc24f023d900037000000000020e3b0c44298fc1c149afbf4c8",
    "996fb92427ae41e4649b934ca495991b7852b85501001000044000000b000440",
    "00000b0000002028d026fafd749106743e27c4280551585e5d17668eb521835e",
    "d60127effc05d480214000000b00408eda8b67295cdcb9c0fec9e9035e7764af",
    "0a79edf884b02694c3a6348be1d7e602ea4d7a1bb885a8e7cfeadb2f014b7784",
    "305a3765310927d3fa9e25c8c1eaea0022000b3422761388d9c0aa8778f3618a",
    "76b602104b530798daabdcf1792a2c0e5a85d10000010000",
);
const PCRS: &str = concat!(
    "800100000060000000000000001400000001000b038010000000000200200000",
    "0000000000000000000000000000000000000000000000000000000000000020",
    "0000000000000000000000000000000000000000000000000000000000000000",
);
const QUOTED: &str = concat!(
    "8002000000ee00000000000000db0091ff54434780180022000bc0bfd133cd3c",
    "31770b6ed4d311b252fd7504383031201e0da034f5456f7039bc00205a5a5a5a",
    "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a00000000",
    "000003eb000000010000000001201910230016363600000001000b0380100000",
    "20f5a5fd42d16a20302798ef6ed309979b43003d2320d9f0e8ea9831a92759fb",
    "4b0018000b002090f27a141dd15a8266d6fe87bc2008c53d466fad4bc2dcd227",
    "ec7f417b6912910020b37b68677b6c6644cdb443262cebde6c2cba43f29154f0",
    "da8d64d53074049ae00000010000",
);
const POINT: &str = concat!(
    "5dda40eac5a149f84884d7802fb3569a61796ff61a09cafda050db266186c159",
    "7a818d6e26ea22916d2ab09899bcef969a5be4ddef58f2e16472efc24f023d90",
);
const ATTEST: &str = concat!(
    "ff54434780180022000bc0bfd133cd3c31770b6ed4d311b252fd750438303120",
    "1e0da034f5456f7039bc00205a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a",
    "5a5a5a5a5a5a5a5a5a5a5a5a00000000000003eb000000010000000001201910",
    "230016363600000001000b038010000020f5a5fd42d16a20302798ef6ed30997",
    "9b43003d2320d9f0e8ea9831a92759fb4b",
);
const SIGNATURE: &str = concat!(
    "90f27a141dd15a8266d6fe87bc2008c53d466fad4bc2dcd227ec7f417b691291",
    "b37b68677b6c6644cdb443262cebde6c2cba43f29154f0da8d64d53074049ae0",
);

/// The PCR values swtpm read: both still zero, as nothing had extended
/// them.
const ZERO: [u8; 32] = [0; 32];

fn bytes(hex: &str) -> std::vec::Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

/// A reply with `body` after a good header.
fn reply(tag: u16, body: &[u8]) -> std::vec::Vec<u8> {
    let mut v = std::vec::Vec::new();
    v.extend_from_slice(&tag.to_be_bytes());
    v.extend_from_slice(&((10 + body.len()) as u32).to_be_bytes());
    v.extend_from_slice(&0_u32.to_be_bytes());
    v.extend_from_slice(body);
    v
}

/// A quote reply around `attest`, with `r` and `s` as given.
fn quote_reply(attest: &[u8], r: &[u8], s: &[u8]) -> std::vec::Vec<u8> {
    let mut body = std::vec::Vec::new();
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&(attest.len() as u16).to_be_bytes());
    body.extend_from_slice(attest);
    body.extend_from_slice(&[0x00, 0x18, 0x00, 0x0b]);
    for half in [r, s] {
        body.extend_from_slice(&(half.len() as u16).to_be_bytes());
        body.extend_from_slice(half);
    }
    reply(0x8002, &body)
}

#[test]
fn create_primary_is_the_specified_command() {
    // Header: sessions, 65 bytes, TPM2_CreatePrimary. The endorsement
    // hierarchy, a password session with nothing in it, no sensitive data,
    // the 24-byte template, no outside info, no creation PCRs.
    #[rustfmt::skip]
    let want = concat!(
        "8002", "00000041", "00000131",
        "4000000b",
        "00000009", "40000009", "0000", "00", "0000",
        "0004", "0000", "0000",
        "0018", "0023", "000b", "00050072", "0000", "0010", "0018", "000b", "0003", "0010", "0000",
        "0000",
        "0000", "00000000",
    );
    assert_eq!(create_primary().as_bytes(), &bytes(want)[..]);
}

#[test]
fn the_template_has_the_attestation_keys_attributes() {
    // fixedTPM, fixedParent, sensitiveDataOrigin, userWithAuth,
    // restricted, sign; never decrypt (bit 17), never an admin-only key.
    assert_eq!(AK_ATTRIBUTES, 0x0005_0072);
    assert_eq!(AK_ATTRIBUTES & 1 << 17, 0);
    let mut t = [0; 92];
    assert_eq!(ak_template(None, &mut t), 24);
    let point = [7; 64];
    assert_eq!(ak_template(Some(&point), &mut t), 24 - 4 + 2 * 34);
    assert_eq!(&t[20..22], &[0, 32]);
    assert_eq!(&t[22..54], &[7; 32]);
}

#[test]
fn the_other_commands_are_the_specified_ones() {
    assert_eq!(
        pcr_read().as_bytes(),
        &bytes(concat!(
            "8001",
            "00000014",
            "0000017e",
            "00000001000b03801000"
        ))[..]
    );
    let nonce = [0x5a; 32];
    // Header, the key's handle, the password session, the nonce, the NULL
    // scheme (the key's own), the selection: 73 bytes.
    let mut want = bytes(concat!(
        "8002", "00000049", "00000158", "80000000", "00000009", "40000009", "0000", "00", "0000",
        "0020"
    ));
    want.extend_from_slice(&nonce);
    want.extend_from_slice(&bytes("0010"));
    want.extend_from_slice(&SELECTION);
    assert_eq!(quote(0x8000_0000, &nonce).as_bytes(), &want[..]);
    assert_eq!(
        flush(0x8000_0001).as_bytes(),
        &bytes("80010000000e0000016580000001")[..]
    );
}

#[test]
fn the_selection_is_pcrs_7_and_12_in_sha256() {
    assert_eq!(&SELECTION[..], &bytes("00000001000b03801000")[..]);
    assert_eq!(QUOTED_PCRS, [7, 12]);
}

#[test]
fn a_real_exchange_reads_back() {
    let (handle, point) = created(&bytes(CREATED)).unwrap();
    assert_eq!(handle, 0x8000_0000);
    assert_eq!(&point[..], &bytes(POINT)[..]);
    assert_eq!(pcrs(&bytes(PCRS)).unwrap(), [ZERO, ZERO]);
    let signed = quoted(&bytes(QUOTED)).unwrap();
    assert_eq!(signed.attest(), &bytes(ATTEST)[..]);
    assert_eq!(&signed.signature[..], &bytes(SIGNATURE)[..]);
    let q = Quote::parse(signed.attest()).unwrap();
    assert_eq!(q.nonce, &[0x5a; 32][..]);
    assert_eq!(q.selection, &SELECTION[..]);
    assert_eq!(q.signer.len(), 34);
    assert_eq!(&q.signer[..2], &[0x00, 0x0b]);
    assert_eq!(q.resets, 1);
    assert_eq!(q.restarts, 0);
    // The SHA-256 of two zero PCRs, 64 zero bytes.
    assert_eq!(
        q.digest,
        &bytes("f5a5fd42d16a20302798ef6ed309979b43003d2320d9f0e8ea9831a92759fb4b")[..]
    );
    assert_eq!(signed.len, 145);
    flushed(&bytes("80010000000a00000000")).unwrap();
}

#[test]
fn a_refusal_is_the_tpms_code() {
    // TPM_RC_RETRY, as swtpm answered a quote straight after the key was
    // made, and TPM_RC_AUTH_FAIL.
    for rc in [0x922_u32, 0x98e] {
        let mut r = bytes("80010000000a00000000");
        r[6..].copy_from_slice(&rc.to_be_bytes());
        assert_eq!(quoted(&r), Err(Error::Tpm(rc)));
        assert_eq!(created(&r), Err(Error::Tpm(rc)));
        assert_eq!(flushed(&r), Err(Error::Tpm(rc)));
    }
}

#[test]
fn a_size_field_that_isnt_the_length_is_refused() {
    let mut r = bytes(QUOTED);
    r.push(0);
    assert_eq!(quoted(&r), Err(Error::Size));
    let mut r = bytes(PCRS);
    r[5] += 1;
    assert!(pcrs(&r).is_err());
}

#[test]
fn a_key_unlike_the_template_is_refused() {
    let good = bytes(CREATED);
    // The attributes (decrypt added), the curve, the scheme's hash, and a
    // handle outside the transient range.
    for (at, value) in [(25, 0x07), (36, 0x04), (34, 0x0c), (10, 0x81)] {
        let mut r = good.clone();
        r[at] = value;
        assert!(
            matches!(created(&r), Err(Error::Field(_))),
            "byte {at} set to {value:#x}"
        );
    }
}

#[test]
fn a_point_that_isnt_p256_sized_is_refused() {
    // x shortened to 31 bytes: the public area no longer parses as the
    // template's point.
    let good = bytes(CREATED);
    let mut r = good.clone();
    r[41] = 31;
    assert!(created(&r).is_err());
}

#[test]
fn pcr_values_for_another_selection_are_refused() {
    let mut r = bytes(PCRS);
    // PCR 0 instead of PCR 7.
    r[21] = 0x01;
    assert!(matches!(pcrs(&r), Err(Error::Field(_))));
    let mut r = bytes(PCRS);
    // One digest, not two.
    r[27] = 1;
    assert!(pcrs(&r).is_err());
}

#[test]
fn signature_halves_are_padded_to_32_bytes() {
    let attest = bytes(ATTEST);
    let r = [0x11; 31];
    let s = [0x22; 32];
    let signed = quoted(&quote_reply(&attest, &r, &s)).unwrap();
    assert_eq!(signed.signature[0], 0);
    assert_eq!(&signed.signature[1..32], &[0x11; 31]);
    assert_eq!(&signed.signature[32..], &[0x22; 32]);
    assert!(quoted(&quote_reply(&attest, &[1; 33], &s)).is_err());
    assert!(quoted(&quote_reply(&attest, &[], &s)).is_err());
}

#[test]
fn a_quote_in_another_scheme_or_too_long_is_refused() {
    let attest = bytes(ATTEST);
    let mut r = quote_reply(&attest, &[1; 32], &[2; 32]);
    // RSASSA instead of ECDSA.
    let at = 10 + 4 + 2 + attest.len();
    r[at + 1] = 0x14;
    assert!(matches!(quoted(&r), Err(Error::Field(_))));
    let long = [0; ATTEST_MAX + 1];
    assert!(quoted(&quote_reply(&long, &[1; 32], &[2; 32])).is_err());
}

#[test]
fn only_a_tpm_generated_quote_parses() {
    let good = bytes(ATTEST);
    let mut a = good.clone();
    a[0] = 0;
    assert_eq!(Quote::parse(&a), Err(Error::Field(0)));
    let mut a = good.clone();
    // TPM_ST_ATTEST_CERTIFY, not a quote.
    a[5] = 0x17;
    assert_eq!(Quote::parse(&a), Err(Error::Field(4)));
    let mut a = good.clone();
    a.push(0);
    assert!(Quote::parse(&a).is_err());
}

proptest! {
    #[test]
    fn any_cut_reply_is_refused(cut in 0_usize..300) {
        for full in [bytes(CREATED), bytes(PCRS), bytes(QUOTED)] {
            let cut = cut.min(full.len() - 1);
            let part = &full[..cut];
            prop_assert!(created(part).is_err());
            prop_assert!(pcrs(part).is_err());
            prop_assert!(quoted(part).is_err());
        }
        let attest = bytes(ATTEST);
        let cut = cut.min(attest.len() - 1);
        prop_assert!(Quote::parse(&attest[..cut]).is_err());
    }

    #[test]
    fn nothing_panics_on_any_reply(reply in proptest::collection::vec(any::<u8>(), 0..400)) {
        let _ = created(&reply);
        let _ = pcrs(&reply);
        let _ = quoted(&reply);
        let _ = flushed(&reply);
        let _ = Quote::parse(&reply);
    }
}

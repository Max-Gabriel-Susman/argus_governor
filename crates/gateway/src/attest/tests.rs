//! The gateway's check, against a real quote (swtpm 0.6.3 in the CI image,
//! answering the loader's own commands, as in governor_boot's tests) and
//! against quotes made here with a key of the test's own, where each field
//! can be set.

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};

use super::*;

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

fn bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

/// The real quote, as the link would carry it: PCRs 7 and 12 both zero,
/// nonce 0x5a repeated.
fn real() -> Attestation {
    let attest = bytes(ATTEST);
    let mut a = Attestation {
        outcome: Outcome::Quoted,
        key: bytes(POINT).try_into().unwrap(),
        signature: bytes(SIGNATURE).try_into().unwrap(),
        quote_len: attest.len() as u16,
        ..Attestation::NONE
    };
    a.quote[..attest.len()].copy_from_slice(&attest);
    a
}

fn real_expect() -> Expect {
    Expect {
        key: Some(real().key),
        pcr7: Some([0; 32]),
        kernels: vec![("a".into(), [0; 32])],
        nonces: vec![[0x5a; 32]],
    }
}

#[test]
fn a_real_quote_verifies() {
    assert_eq!(
        verify(&real(), &real_expect()),
        Verdict::Verified { slots: "a".into() }
    );
}

#[test]
fn a_real_quote_altered_anywhere_is_refused() {
    let expect = real_expect();
    let mut a = real();
    a.signature[5] ^= 1;
    assert_eq!(verify(&a, &expect), Verdict::Refused(Refusal::Signature));
    let mut a = real();
    a.quote[60] ^= 1;
    assert_eq!(verify(&a, &expect), Verdict::Refused(Refusal::Signature));
    let mut a = real();
    a.pcr12[0] = 1;
    assert_eq!(verify(&a, &expect), Verdict::Refused(Refusal::Digest));
    let mut a = real();
    a.key[3] ^= 1;
    assert_eq!(verify(&a, &expect), Verdict::Refused(Refusal::Key));
}

/// A key of the test's own, standing in for the TPM's.
struct Tpm {
    pair: EcdsaKeyPair,
    point: [u8; 64],
}

impl Tpm {
    fn new() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let point = pair.public_key().as_ref()[1..].try_into().unwrap();
        Self { pair, point }
    }

    /// A quote structure as a TPM lays it out: `signer` as its qualified name.
    fn attest(signer: &[u8], nonce: &[u8], selection: &[u8], digest: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&tpm::GENERATED.to_be_bytes());
        v.extend_from_slice(&tpm::ATTEST_QUOTE.to_be_bytes());
        for field in [signer, nonce] {
            v.extend_from_slice(&(field.len() as u16).to_be_bytes());
            v.extend_from_slice(field);
        }
        v.extend_from_slice(&[0; 17]);
        v.extend_from_slice(&[0; 8]);
        v.extend_from_slice(selection);
        v.extend_from_slice(&(digest.len() as u16).to_be_bytes());
        v.extend_from_slice(digest);
        v
    }

    /// The node's attestation of a start whose PCRs hold `pcr7` and
    /// `pcr12`, quoted over `nonce`, with the quote's bytes passed through
    /// `edit` before they're signed.
    fn quote(
        &self,
        pcr7: [u8; 32],
        pcr12: [u8; 32],
        nonce: [u8; 32],
        edit: impl FnOnce(&mut Vec<u8>),
    ) -> Attestation {
        let mut both = [0; 64];
        both[..32].copy_from_slice(&pcr7);
        both[32..].copy_from_slice(&pcr12);
        let mut attest = Self::attest(
            &qualified_name(&self.point),
            &nonce,
            &tpm::SELECTION,
            &sha256(&both),
        );
        edit(&mut attest);
        let signature = self.pair.sign(&SystemRandom::new(), &attest).unwrap();
        let mut a = Attestation {
            outcome: Outcome::Quoted,
            pcr7,
            pcr12,
            key: self.point,
            signature: signature.as_ref().try_into().unwrap(),
            quote_len: attest.len() as u16,
            ..Attestation::NONE
        };
        a.quote[..attest.len()].copy_from_slice(&attest);
        a
    }
}

const KERNEL_A: &[u8] = b"kernel a";
const KERNEL_B: &[u8] = b"kernel b";
const POLICY: [u8; 32] = [0x77; 32];
const NONCE: [u8; 32] = [0x3c; 32];

fn expect(tpm: &Tpm) -> Expect {
    Expect {
        key: Some(tpm.point),
        pcr7: Some(POLICY),
        kernels: vec![
            ("a".into(), measured(KERNEL_A)),
            ("b".into(), measured(KERNEL_B)),
        ],
        nonces: vec![[0x11; 32], NONCE],
    }
}

#[test]
fn a_measurement_is_the_extend_of_the_kernels_hash_from_zero() {
    // SHA-256("kernel a") extended into 32 zero bytes, worked out apart
    // from the code: sha256(zeros || sha256(data)).
    let inner = sha256(KERNEL_A);
    let mut both = [0; 64];
    both[32..].copy_from_slice(&inner);
    assert_eq!(measured(KERNEL_A), sha256(&both));
    assert_ne!(measured(KERNEL_A), measured(KERNEL_B));
}

#[test]
fn a_good_quote_of_either_slot_verifies() {
    let tpm = Tpm::new();
    let a = tpm.quote(POLICY, measured(KERNEL_B), NONCE, |_| {});
    assert_eq!(
        verify(&a, &expect(&tpm)),
        Verdict::Verified { slots: "b".into() }
    );
    // Identical kernels in both slots, as in QEMU: both named.
    let mut e = expect(&tpm);
    e.kernels[0].1 = measured(KERNEL_B);
    assert_eq!(
        verify(&a, &e),
        Verdict::Verified {
            slots: "a, b".into()
        }
    );
}

#[test]
fn each_check_refuses_what_it_is_for() {
    let tpm = Tpm::new();
    let e = expect(&tpm);
    let good = || tpm.quote(POLICY, measured(KERNEL_A), NONCE, |_| {});
    let refused = |a: &Attestation, e: &Expect| match verify(a, e) {
        Verdict::Refused(r) => r,
        other => panic!("not refused: {other:?}"),
    };
    // Not quoted.
    for outcome in [
        Outcome::NoTpm,
        Outcome::NoNonce,
        Outcome::Failed {
            step: 4,
            code: 0x98e,
        },
    ] {
        let a = Attestation { outcome, ..good() };
        assert_eq!(refused(&a, &e), Refusal::NotQuoted(outcome));
    }
    // Another key, pinned or reported.
    let other = Tpm::new();
    assert_eq!(refused(&good(), &expect(&other)), Refusal::Key);
    let mut a = good();
    a.key = other.point;
    assert_eq!(refused(&a, &e), Refusal::Key);
    // Signed by the key, but naming another signer.
    let a = tpm.quote(POLICY, measured(KERNEL_A), NONCE, |q| q[10] ^= 1);
    assert_eq!(refused(&a, &e), Refusal::Signer);
    // Signed, but not a quote: an attest of type CERTIFY.
    let a = tpm.quote(POLICY, measured(KERNEL_A), NONCE, |q| q[5] = 0x17);
    assert!(matches!(refused(&a, &e), Refusal::NotAQuote(_)));
    // A quote of PCR 0 in place of 7.
    let a = tpm.quote(POLICY, measured(KERNEL_A), NONCE, |q| {
        let at = q.len() - 34 - 3;
        q[at] = 0x01;
    });
    assert_eq!(refused(&a, &e), Refusal::Selection);
    // PCR values other than those quoted.
    let mut a = good();
    a.pcr7[0] ^= 1;
    assert_eq!(refused(&a, &e), Refusal::Digest);
    // An old nonce.
    let a = tpm.quote(POLICY, measured(KERNEL_A), [0x22; 32], |_| {});
    assert_eq!(refused(&a, &e), Refusal::Nonce);
    // A kernel in neither slot.
    let a = tpm.quote(POLICY, measured(b"another"), NONCE, |_| {});
    assert_eq!(refused(&a, &e), Refusal::Kernel);
    // Another Secure Boot state.
    let a = tpm.quote([0x78; 32], measured(KERNEL_A), NONCE, |_| {});
    assert_eq!(refused(&a, &e), Refusal::Policy);
}

#[test]
fn without_pins_a_good_quote_is_unpinned_never_verified() {
    let tpm = Tpm::new();
    let a = tpm.quote(POLICY, measured(KERNEL_A), NONCE, |_| {});
    let mut e = expect(&tpm);
    e.pcr7 = None;
    assert_eq!(
        verify(&a, &e),
        Verdict::Unpinned {
            slots: "a".into(),
            missing: "PCR 7"
        }
    );
    e.key = None;
    assert!(!verify(&a, &e).verified());
    // Without a pinned key, its own key must still sign it.
    let mut bad = a;
    bad.signature[0] ^= 1;
    assert_eq!(verify(&bad, &e), Verdict::Refused(Refusal::Signature));
}

#[test]
fn the_report_says_what_to_pin() {
    let tpm = Tpm::new();
    let a = tpm.quote(POLICY, measured(KERNEL_A), NONCE, |_| {});
    let mut e = expect(&tpm);
    e.pcr7 = None;
    let r = Report::of(BootNonce(0xab), &a, &verify(&a, &e));
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["boot_nonce"], "00000000000000ab");
    assert_eq!(json["verdict"], "unpinned");
    assert_eq!(json["reason"], "PCR 7 not pinned");
    assert_eq!(json["pcr7"], "77".repeat(32));
    assert_eq!(json["key"], hex(&tpm.point));
    let none = Report::of(
        BootNonce(1),
        &Attestation::NONE,
        &verify(&Attestation::NONE, &e),
    );
    assert_eq!(none.verdict, "refused");
    assert_eq!(none.key, "");
    assert_eq!(
        none.reason.as_deref(),
        Some("not quoted: the loader found no TPM")
    );
}

#[test]
fn hex_reads_back() {
    assert_eq!(unhex::<2>(" 0aFf\n"), Some([0x0a, 0xff]));
    assert_eq!(unhex::<2>("0a ff"), None);
    assert_eq!(unhex::<2>("0aF"), None);
    assert_eq!(unhex::<2>("0aFg"), None);
    assert_eq!(hex(&[0x0a, 0xff]), "0aff");
}

#[test]
fn a_new_nonce_for_each_start_and_the_last_one_kept_for_its_start() {
    let dir = tempfile_dir();
    let root = Root(dir.clone());
    assert_eq!(root.nonces(BootNonce(1)), Vec::<[u8; 32]>::new());
    root.ensure().unwrap();
    let first = root.nonce().unwrap();
    root.ensure().unwrap();
    assert_eq!(
        root.nonce(),
        Some(first),
        "ensure leaves a nonce there alone"
    );
    // Start 1 read `first`; once its attestation is read, the next start
    // gets another, and start 1 may still be checked against `first`.
    assert_eq!(root.nonces(BootNonce(1)), vec![first]);
    root.rotate(BootNonce(1)).unwrap();
    let second = root.nonce().unwrap();
    assert_ne!(second, first);
    assert_eq!(root.nonces(BootNonce(1)), vec![second, first]);
    // Rotating again for the same start (a gateway started again) changes
    // nothing.
    root.rotate(BootNonce(1)).unwrap();
    assert_eq!(root.nonce(), Some(second));
    // Start 2 has only `second`.
    assert_eq!(root.nonces(BootNonce(2)), vec![second]);
    root.rotate(BootNonce(2)).unwrap();
    assert_eq!(root.nonces(BootNonce(1)), vec![root.nonce().unwrap()]);
    let text = std::fs::read_to_string(dir.join("nonce")).unwrap();
    assert_eq!(text.len(), 65);
    assert!(!dir.join("nonce.tmp").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_slots_kernels_are_measured_from_the_files() {
    let dir = tempfile_dir();
    std::fs::create_dir_all(dir.join("b")).unwrap();
    std::fs::write(dir.join("b/kernel.elf"), KERNEL_B).unwrap();
    assert_eq!(
        Root(dir.clone()).kernels(),
        vec![("b".to_string(), measured(KERNEL_B))]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

fn tempfile_dir() -> PathBuf {
    let mut random = [0_u8; 8];
    getrandom::fill(&mut random).unwrap();
    let dir = std::env::temp_dir().join(format!("attest-test-{}", hex(&random)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn the_gate_checks_against_its_root_and_a_quote_serves_only_its_own_start() {
    let tpm = Tpm::new();
    let dir = tempfile_dir();
    std::fs::create_dir_all(dir.join("a")).unwrap();
    std::fs::write(dir.join("a").join("kernel.elf"), KERNEL_A).unwrap();
    let key = dir.join("ak.hex");
    std::fs::write(&key, format!("{}\n", hex(&tpm.point))).unwrap();
    let gate = Gate::open(&dir, Some(&key), Some(POLICY), true).unwrap();
    assert_eq!(gate.key, Some(tpm.point));
    let nonce = gate.root.nonce().expect("open leaves a nonce");

    let a = tpm.quote(POLICY, measured(KERNEL_A), nonce, |_| {});
    let (verdict, rotated) = gate.check(BootNonce(7), &a);
    rotated.unwrap();
    assert_eq!(verdict, Verdict::Verified { slots: "a".into() });
    assert_ne!(
        gate.root.nonce(),
        Some(nonce),
        "a fresh nonce for the next start"
    );
    // A gateway started again during the same start reads the same quote.
    let (verdict, _) = gate.check(BootNonce(7), &a);
    assert!(verdict.verified(), "{verdict:?}");
    // Another start that repeats the quote is a replay.
    let (verdict, _) = gate.check(BootNonce(8), &a);
    assert_eq!(verdict, Verdict::Refused(Refusal::Nonce));

    std::fs::write(&key, "not hex").unwrap();
    let e = Gate::open(&dir, Some(&key), None, false).unwrap_err();
    assert!(e.contains("128 hex digits"), "{e}");
    let e = Gate::open(&dir, Some(&dir.join("missing")), None, false).unwrap_err();
    assert!(e.contains("--attest-key"), "{e}");
    std::fs::remove_dir_all(&dir).unwrap();
}

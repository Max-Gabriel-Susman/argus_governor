//! Ed25519 keys (RFC 8032) and SHA-256 (FIPS 180-4), through ring, which the
//! workspace already has for TLS.
//!
//! A key is written in metadata as TUF writes it: its type, its scheme and its
//! public half in hex. Its ID is the SHA-256 of that object's canonical form,
//! so an ID can't be made to name a different key.

use ring::digest::{SHA256, digest};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

use crate::canonical;

/// A public key as metadata lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub keytype: String,
    pub scheme: String,
    pub keyval: KeyVal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyVal {
    /// The 32-byte public key, in hex.
    pub public: String,
}

impl Key {
    pub fn ed25519(public: &[u8]) -> Self {
        Key {
            keytype: "ed25519".into(),
            scheme: "ed25519".into(),
            keyval: KeyVal {
                public: hex(public),
            },
        }
    }

    /// The key's ID: the SHA-256 of its canonical form, in hex.
    pub fn id(&self) -> String {
        let value = serde_json::to_value(self).expect("a key is plain JSON");
        let bytes = canonical::encode(&value).expect("a key holds no numbers");
        sha256_hex(&bytes)
    }

    /// Whether `signature` is this key's over `message`. A key of any other
    /// type or scheme verifies nothing.
    pub fn verifies(&self, message: &[u8], signature: &[u8]) -> bool {
        if self.keytype != "ed25519" || self.scheme != "ed25519" {
            return false;
        }
        let Some(public) = unhex(&self.keyval.public) else {
            return false;
        };
        public.len() == 32
            && UnparsedPublicKey::new(&ED25519, public)
                .verify(message, signature)
                .is_ok()
    }
}

/// A private key, for the build machine and the update server. The file is
/// ring's PKCS#8 v2 document (RFC 5958), which holds the public half too.
pub struct SigningKey {
    pair: Ed25519KeyPair,
}

impl SigningKey {
    /// A new key from the OS's random source, as a PKCS#8 document to keep.
    pub fn generate() -> Result<Vec<u8>, String> {
        let rng = ring::rand::SystemRandom::new();
        Ed25519KeyPair::generate_pkcs8(&rng)
            .map(|doc| doc.as_ref().to_vec())
            .map_err(|_| "can't generate a key".to_string())
    }

    pub fn from_pkcs8(document: &[u8]) -> Result<Self, String> {
        Ed25519KeyPair::from_pkcs8(document)
            .map(|pair| SigningKey { pair })
            .map_err(|e| format!("not an Ed25519 PKCS#8 key: {e}"))
    }

    pub fn public(&self) -> Key {
        Key::ed25519(self.pair.public_key().as_ref())
    }

    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.pair.sign(message).as_ref().to_vec()
    }
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    digest(&SHA256, bytes)
        .as_ref()
        .try_into()
        .expect("SHA-256 is 32 bytes")
}

/// SHA-256 over input given in pieces.
pub struct Sha256(ring::digest::Context);

impl Sha256 {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Sha256 {
        Sha256(ring::digest::Context::new(&SHA256))
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(self) -> [u8; 32] {
        self.0
            .finish()
            .as_ref()
            .try_into()
            .expect("SHA-256 is 32 bytes")
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&sha256(bytes))
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 15)] as char);
    }
    out
}

/// The bytes `text` spells in lower-case hex, or `None`.
pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    text.as_bytes()
        .chunks(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_8032_test_1_verifies_and_a_changed_message_doesnt() {
        // RFC 8032, section 7.1, TEST 1: the empty message.
        let key = Key::ed25519(
            &unhex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a").unwrap(),
        );
        let sig = unhex(concat!(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155",
            "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        ))
        .unwrap();
        assert!(key.verifies(b"", &sig));
        assert!(!key.verifies(b"x", &sig));
    }

    #[test]
    fn a_key_of_another_type_verifies_nothing() {
        let document = SigningKey::generate().unwrap();
        let signer = SigningKey::from_pkcs8(&document).unwrap();
        let mut key = signer.public();
        let sig = signer.sign(b"m");
        assert!(key.verifies(b"m", &sig));
        key.scheme = "rsassa-pss-sha256".into();
        assert!(!key.verifies(b"m", &sig));
    }

    #[test]
    fn hex_round_trips_and_refuses_upper_case() {
        assert_eq!(
            unhex(&hex(&[0, 1, 0xab, 0xff])).unwrap(),
            [0, 1, 0xab, 0xff]
        );
        assert_eq!(unhex("AB"), None);
        assert_eq!(unhex("abc"), None);
    }

    #[test]
    fn the_id_is_the_hash_of_the_canonical_key() {
        let key = Key::ed25519(&[7; 32]);
        let canonical = format!(
            r#"{{"keytype":"ed25519","keyval":{{"public":"{}"}},"scheme":"ed25519"}}"#,
            "07".repeat(32)
        );
        assert_eq!(key.id(), sha256_hex(canonical.as_bytes()));
    }
}

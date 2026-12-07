//! The kernel's detached signature: what a kernel claims to be, and the
//! node release key's Ed25519 signature over that claim and the kernel.
//!
//! The file is 152 bytes, little-endian, beside the kernel as `kernel.sig`:
//!
//! | Offset | Bytes | What |
//! | --- | --- | --- |
//! | 0 | 8 | the magic, `GOVKSIG1` |
//! | 8 | 4 | the format, 1 |
//! | 12 | 4 | the security version |
//! | 16 | 8 | the kernel's length in bytes |
//! | 24 | 32 | the version, UTF-8, padded with zero bytes |
//! | 56 | 32 | the public key that signed it |
//! | 88 | 64 | the signature |
//!
//! The signature is Ed25519 (RFC 8032) over the first 88 bytes followed by
//! the kernel itself, so it covers the claim and every byte of the kernel,
//! and a signature can't be moved onto another kernel, another version or
//! another security version. The public key in the file only says which key
//! signed it, so a refusal can tell "another key" from "a bad signature";
//! the key that counts is the one built into the loader.

use core::fmt;

use ed25519_compact::{PublicKey, Signature};

/// The file's magic.
pub const MAGIC: [u8; 8] = *b"GOVKSIG1";
/// The format this code reads and writes.
pub const FORMAT: u32 = 1;
/// The file's length.
pub const LEN: usize = 152;
/// The part the signature covers, ahead of the kernel.
pub const SIGNED: usize = 88;
/// The longest version, in bytes.
pub const VERSION_LEN: usize = 32;

/// What a signed kernel claims to be.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Manifest {
    pub security_version: u32,
    pub length: u64,
    version: [u8; VERSION_LEN],
}

impl Manifest {
    /// A manifest for a kernel of `length` bytes. None if the version is
    /// empty, longer than 32 bytes or holds a zero byte.
    pub fn new(version: &str, security_version: u32, length: u64) -> Option<Self> {
        let bytes = version.as_bytes();
        if bytes.is_empty() || bytes.len() > VERSION_LEN || bytes.contains(&0) {
            return None;
        }
        let mut padded = [0; VERSION_LEN];
        padded[..bytes.len()].copy_from_slice(bytes);
        Some(Self {
            security_version,
            length,
            version: padded,
        })
    }

    /// The version, as it was signed.
    pub fn version(&self) -> &str {
        let end = self
            .version
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(VERSION_LEN);
        // A Manifest only exists with a version that was checked as UTF-8.
        core::str::from_utf8(&self.version[..end]).unwrap_or("")
    }

    /// The version's 32 bytes, padded, as the link reports them.
    pub fn version_bytes(&self) -> [u8; VERSION_LEN] {
        self.version
    }

    #[cfg(any(feature = "std", test))]
    fn header(&self, key: &[u8; 32]) -> [u8; SIGNED] {
        let mut h = [0; SIGNED];
        h[0..8].copy_from_slice(&MAGIC);
        h[8..12].copy_from_slice(&FORMAT.to_le_bytes());
        h[12..16].copy_from_slice(&self.security_version.to_le_bytes());
        h[16..24].copy_from_slice(&self.length.to_le_bytes());
        h[24..56].copy_from_slice(&self.version);
        h[56..88].copy_from_slice(key);
        h
    }
}

impl fmt::Debug for Manifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Manifest")
            .field("version", &self.version())
            .field("security_version", &self.security_version)
            .field("length", &self.length)
            .finish()
    }
}

/// Why a kernel's signature isn't accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The signature file isn't 152 bytes long.
    Length(usize),
    /// It doesn't start with the magic.
    Magic,
    /// It's in a format this loader doesn't read.
    Format(u32),
    /// Its version is empty, or isn't UTF-8 padded with zero bytes.
    Version,
    /// The kernel isn't as long as the signature says.
    KernelLength { signed: u64, actual: u64 },
    /// It was signed by another key than the one built in.
    OtherKey,
    /// The key matches, but the signature doesn't hold: the kernel or the
    /// claim was changed after signing, or the signature is damaged.
    Signature,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length(n) => write!(f, "the signature file is {n} bytes, not {LEN}"),
            Self::Magic => write!(f, "the signature file doesn't start with GOVKSIG1"),
            Self::Format(n) => write!(f, "the signature file is in format {n}, not {FORMAT}"),
            Self::Version => write!(f, "the signed version isn't text"),
            Self::KernelLength { signed, actual } => write!(
                f,
                "the kernel is {actual} bytes, and the signature is for {signed}"
            ),
            Self::OtherKey => write!(f, "signed by another key than the node release key"),
            Self::Signature => write!(f, "the signature doesn't match the kernel"),
        }
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut w = [0; 4];
    w.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(w)
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut w = [0; 8];
    w.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(w)
}

/// Reads the signature file's claim without checking the signature, for
/// messages and for the updater's report of what it was given. Only
/// [`verify`] says whether to trust it.
pub fn read(file: &[u8]) -> Result<Manifest, Refusal> {
    if file.len() != LEN {
        return Err(Refusal::Length(file.len()));
    }
    if file[0..8] != MAGIC {
        return Err(Refusal::Magic);
    }
    let format = u32_at(file, 8);
    if format != FORMAT {
        return Err(Refusal::Format(format));
    }
    let mut version = [0; VERSION_LEN];
    version.copy_from_slice(&file[24..56]);
    let end = version.iter().position(|&b| b == 0).unwrap_or(VERSION_LEN);
    if end == 0
        || version[end..].iter().any(|&b| b != 0)
        || core::str::from_utf8(&version[..end]).is_err()
    {
        return Err(Refusal::Version);
    }
    Ok(Manifest {
        security_version: u32_at(file, 12),
        length: u64_at(file, 16),
        version,
    })
}

/// Checks `file`, a kernel's detached signature, against `kernel` and the
/// node release key `key`, and returns what the kernel claims to be. The
/// whole kernel is hashed, so this costs a pass over it.
pub fn verify(key: &[u8; 32], file: &[u8], kernel: &[u8]) -> Result<Manifest, Refusal> {
    let manifest = read(file)?;
    let actual = kernel.len() as u64;
    if manifest.length != actual {
        return Err(Refusal::KernelLength {
            signed: manifest.length,
            actual,
        });
    }
    if file[56..88] != key[..] {
        return Err(Refusal::OtherKey);
    }
    let mut sig = [0; 64];
    sig.copy_from_slice(&file[SIGNED..]);
    let public = PublicKey::new(*key);
    let mut state = public
        .verify_incremental(&Signature::new(sig))
        .map_err(|_| Refusal::Signature)?;
    state.absorb(&file[..SIGNED]);
    state.absorb(kernel);
    state.verify().map_err(|_| Refusal::Signature)?;
    Ok(manifest)
}

/// The public key for an Ed25519 secret key's 32-byte seed.
pub fn public_key(seed: &[u8; 32]) -> [u8; 32] {
    let pair = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new(*seed));
    *pair.pk
}

/// Signs `kernel` as `manifest` with the secret key whose seed is `seed`,
/// and returns the signature file. For the build machine and for tests; the
/// loader only verifies. The manifest's length must be the kernel's.
///
/// The header and the kernel are joined and signed as one message with
/// RFC 8032's deterministic signing, whose nonce comes from the key and the
/// message. ed25519-compact's incremental signer isn't used: its nonce comes
/// from the key and a noise value instead, and the same noise for two
/// kernels would give away the key.
#[cfg(any(feature = "std", test))]
pub fn sign(seed: &[u8; 32], manifest: &Manifest, kernel: &[u8]) -> Option<[u8; LEN]> {
    if manifest.length != kernel.len() as u64 {
        return None;
    }
    let pair = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new(*seed));
    let header = manifest.header(&pair.pk);
    let mut message = std::vec::Vec::with_capacity(SIGNED + kernel.len());
    message.extend_from_slice(&header);
    message.extend_from_slice(kernel);
    let sig = pair.sk.sign(&message, None);
    let mut file = [0; LEN];
    file[..SIGNED].copy_from_slice(&header);
    file[SIGNED..].copy_from_slice(sig.as_ref());
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::vec::Vec;

    const SEED: [u8; 32] = [7; 32];
    const OTHER: [u8; 32] = [9; 32];

    fn signed(kernel: &[u8], version: &str, sv: u32) -> [u8; LEN] {
        let m = Manifest::new(version, sv, kernel.len() as u64).unwrap();
        sign(&SEED, &m, kernel).unwrap()
    }

    #[test]
    fn a_signed_kernel_verifies_and_says_what_it_is() {
        let kernel = b"\x7fELF and the rest of a kernel";
        let file = signed(kernel, "0.2.0", 3);
        let m = verify(&public_key(&SEED), &file, kernel).unwrap();
        assert_eq!(m.version(), "0.2.0");
        assert_eq!(m.security_version, 3);
        assert_eq!(m.length, kernel.len() as u64);
    }

    #[test]
    fn the_loaders_incremental_check_agrees_with_a_check_of_the_whole_message() {
        // The loader checks the header and the kernel as two parts; any
        // other Ed25519 verifier sees one message. Both must agree.
        let kernel = b"kernel bytes";
        let file = signed(kernel, "1", 1);
        let mut whole = Vec::from(&file[..SIGNED]);
        whole.extend_from_slice(kernel);
        let pair = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new(SEED));
        let sig = Signature::from_slice(&file[SIGNED..]).unwrap();
        pair.pk.verify(&whole, &sig).unwrap();
    }

    #[test]
    fn signing_is_deterministic() {
        // RFC 8032's nonce comes from the key and the message, so signing
        // the same kernel twice gives the same file, and two kernels never
        // share a nonce.
        assert_eq!(signed(b"a", "1", 1), signed(b"a", "1", 1));
        assert_ne!(
            signed(b"a", "1", 1)[SIGNED..32 + SIGNED],
            signed(b"b", "1", 1)[SIGNED..32 + SIGNED]
        );
    }

    #[test]
    fn rfc_8032_test_1_verifies() {
        // RFC 8032 section 7.1, TEST 1: the empty message. Checked through
        // the same library call the loader makes, so a broken build of it
        // can't pass unnoticed.
        let pk = hex32("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
        let sig = hex64(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        );
        let public = PublicKey::new(pk);
        public.verify([], &Signature::new(sig)).unwrap();
        assert_eq!(
            public_key(&hex32(
                "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
            )),
            pk
        );
    }

    fn hex32(s: &str) -> [u8; 32] {
        let mut out = [0; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }

    fn hex64(s: &str) -> [u8; 64] {
        let mut out = [0; 64];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }

    #[test]
    fn another_key_is_named_as_such() {
        let kernel = b"k";
        let file = signed(kernel, "1", 1);
        assert_eq!(
            verify(&public_key(&OTHER), &file, kernel),
            Err(Refusal::OtherKey)
        );
    }

    #[test]
    fn a_key_field_changed_to_the_built_in_key_still_fails() {
        // Writing the loader's key into the file doesn't make another key's
        // signature pass: the key field is signed too.
        let kernel = b"k";
        let m = Manifest::new("1", 1, 1).unwrap();
        let mut file = sign(&OTHER, &m, kernel).unwrap();
        file[56..88].copy_from_slice(&public_key(&SEED));
        assert_eq!(
            verify(&public_key(&SEED), &file, kernel),
            Err(Refusal::Signature)
        );
    }

    #[test]
    fn the_shape_of_the_file_is_checked_first() {
        let key = public_key(&SEED);
        assert_eq!(verify(&key, &[0; 10], b""), Err(Refusal::Length(10)));
        let mut file = signed(b"k", "1", 1);
        file[0] = b'X';
        assert_eq!(verify(&key, &file, b"k"), Err(Refusal::Magic));
        let mut file = signed(b"k", "1", 1);
        file[8] = 2;
        assert_eq!(verify(&key, &file, b"k"), Err(Refusal::Format(2)));
        let file = signed(b"k", "1", 1);
        assert_eq!(
            verify(&key, &file, b"kk"),
            Err(Refusal::KernelLength {
                signed: 1,
                actual: 2
            })
        );
    }

    #[test]
    fn versions_are_text_padded_with_zeros() {
        assert!(Manifest::new("", 1, 0).is_none());
        assert!(Manifest::new(&"x".repeat(33), 1, 0).is_none());
        assert!(Manifest::new("a\0b", 1, 0).is_none());
        assert_eq!(
            Manifest::new(&"x".repeat(32), 1, 0).unwrap().version(),
            "x".repeat(32)
        );
        let mut file = signed(b"k", "1.0", 1);
        file[24 + 4] = b'z'; // a byte after the padding starts
        assert_eq!(read(&file), Err(Refusal::Version));
        let mut file = signed(b"k", "1.0", 1);
        file[24] = 0xff;
        assert_eq!(read(&file), Err(Refusal::Version));
        let mut file = signed(b"k", "1.0", 1);
        file[24..56].fill(0);
        assert_eq!(read(&file), Err(Refusal::Version));
    }

    proptest! {
        #[test]
        fn any_changed_byte_is_refused(
            kernel in proptest::collection::vec(any::<u8>(), 1..300),
            sv in any::<u32>(),
            at in any::<prop::sample::Index>(),
            flip in 1..=255_u8,
        ) {
            let file = signed(&kernel, "9.9.9", sv);
            let key = public_key(&SEED);
            prop_assert!(verify(&key, &file, &kernel).is_ok());
            // One byte of the signature file or of the kernel changed.
            let total = LEN + kernel.len();
            let i = at.index(total);
            let mut file2 = file;
            let mut kernel2 = kernel.clone();
            if i < LEN { file2[i] ^= flip } else { kernel2[i - LEN] ^= flip }
            prop_assert!(verify(&key, &file2, &kernel2).is_err());
        }

        #[test]
        fn what_verifies_is_what_was_signed(
            kernel in proptest::collection::vec(any::<u8>(), 0..64),
            sv in any::<u32>(),
            version in "[0-9a-z.+-]{1,32}",
        ) {
            let m = Manifest::new(&version, sv, kernel.len() as u64).unwrap();
            let file = sign(&SEED, &m, &kernel).unwrap();
            let got = verify(&public_key(&SEED), &file, &kernel).unwrap();
            prop_assert_eq!(got, m);
            prop_assert_eq!(got.version(), version.as_str());
        }
    }
}

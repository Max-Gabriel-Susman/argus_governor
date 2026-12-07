//! The gateway's check of the node's attestation (docs/attestation.md),
//! with `--attest DIR`: the directory the node boots from, the Level 3
//! host's netboot root's `governor` directory, where the slots are and
//! where the gateway leaves the nonce for the node's next start.
//!
//! At each start the loader measures the kernel it boots into PCR 12 and
//! has the TPM quote PCRs 7 and 12 over the nonce it found in `DIR/nonce`.
//! The gateway reads the quote over the link and checks, in this order:
//!
//! 1. the loader quoted at all;
//! 2. the attestation key is the pinned one (`--attest-key`), and the
//!    quote names it as its signer;
//! 3. the signature holds under that key: ECDSA P-256 with SHA-256;
//! 4. it is a quote, of PCRs 7 and 12 in the SHA-256 bank, whose digest is
//!    the SHA-256 of the two values the node reported;
//! 5. its nonce is the one the gateway left for this start;
//! 6. PCR 12 is what measuring one of the slots' kernels gives, from a
//!    PCR that starts at zero;
//! 7. PCR 7 is the pinned value (`--attest-pcr7`): the Secure Boot state,
//!    our own keys enrolled, that the box boots under.
//!
//! A start that passes all of them is verified. One that passes all but
//! the pins it lacks is unpinned: the health file shows the key and PCR 7
//! to pin. Anything else is refused, with the reason. Then the gateway
//! leaves a fresh nonce for the next start, and keeps the one this start
//! used in `DIR/nonce.used` with its boot nonce, so a gateway started
//! again during the same start still knows it.
//!
//! What it doesn't cover: the quote is taken once, at the start. A node
//! that starts again into something else and repeats the old boot nonce
//! and the old quote isn't seen as a new start; quoting while the node
//! runs needs a TPM driver in the kernel. docs/attestation.md says more.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use governor_boot::tpm::{self, Quote};
use governor_core::lease::BootNonce;
use governor_node::link::{Attestation, Outcome};
use ring::digest::{SHA256, digest};
use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use serde::Serialize;

/// What the gateway checks the node's attestation against.
#[derive(Clone, Debug, Default)]
pub struct Expect {
    /// The attestation key's point, x then y, if pinned.
    pub key: Option<[u8; 64]>,
    /// PCR 7, if pinned.
    pub pcr7: Option<[u8; 32]>,
    /// The values PCR 12 may hold: one for each slot's kernel.
    pub kernels: Vec<(String, [u8; 32])>,
    /// The nonces this start may have been quoted over.
    pub nonces: Vec<[u8; 32]>,
}

/// Why an attestation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The loader didn't quote: no TPM, no nonce, or a step failed.
    NotQuoted(Outcome),
    /// The key isn't the pinned one.
    Key,
    /// The quote's signer isn't the key.
    Signer,
    /// The signature doesn't hold under the key.
    Signature,
    /// The signed bytes aren't a quote the TPM produced.
    NotAQuote(tpm::Error),
    /// A quote of other PCRs.
    Selection,
    /// The digest isn't of the PCR values reported.
    Digest,
    /// The nonce isn't the one left for this start: an old quote.
    Nonce,
    /// PCR 12 matches none of the slots' kernels.
    Kernel,
    /// PCR 7 isn't the pinned value: another Secure Boot state.
    Policy,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotQuoted(Outcome::NoTpm) => f.write_str("not quoted: the loader found no TPM"),
            Self::NotQuoted(Outcome::NoNonce) => {
                f.write_str("not quoted: the loader found no nonce from the gateway")
            }
            Self::NotQuoted(Outcome::Failed { step, code }) => {
                write!(
                    f,
                    "not quoted: the loader's step {step} failed with code {code:#x}"
                )
            }
            Self::NotQuoted(Outcome::Quoted) => f.write_str("quoted"),
            Self::Key => f.write_str("the attestation key isn't the pinned one"),
            Self::Signer => f.write_str("the quote names another key as its signer"),
            Self::Signature => f.write_str("the quote's signature doesn't hold under the key"),
            Self::NotAQuote(e) => write!(f, "the signed bytes aren't a TPM quote: {e}"),
            Self::Selection => f.write_str("the quote is of PCRs other than 7 and 12"),
            Self::Digest => f.write_str("the quote's digest isn't of the PCR values reported"),
            Self::Nonce => f.write_str("the quote's nonce isn't the one left for this start"),
            Self::Kernel => f.write_str("PCR 12 matches none of the slots' kernels"),
            Self::Policy => f.write_str("PCR 7 isn't the pinned value"),
        }
    }
}

/// What the check came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every check passed, against both pins. The slots whose kernel PCR
    /// 12 matches.
    Verified {
        slots: String,
    },
    /// Every check passed but the pins missing: these would need pinning.
    Unpinned {
        slots: String,
        missing: &'static str,
    },
    Refused(Refusal),
}

impl Verdict {
    pub fn verified(&self) -> bool {
        matches!(self, Self::Verified { .. })
    }
}

/// What measuring `kernel` into a PCR that starts at zero leaves in it,
/// in the SHA-256 bank: SHA-256(zero, SHA-256(kernel)).
pub fn measured(kernel: &[u8]) -> [u8; 32] {
    let mut both = [0_u8; 64];
    both[32..].copy_from_slice(digest(&SHA256, kernel).as_ref());
    sha256(&both)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    out.copy_from_slice(digest(&SHA256, bytes).as_ref());
    out
}

/// The endorsement hierarchy's handle, TPM_RH_ENDORSEMENT: the attestation
/// key's parent.
const ENDORSEMENT: u32 = 0x4000_000b;

/// The attestation key's qualified name, as a quote gives its signer: the
/// key's name is SHA-256's algorithm ID then the SHA-256 of its public
/// area, and its qualified name hashes that after its parent's qualified
/// name, for a hierarchy its handle (TPM 2.0 Library Part 1, Names).
pub fn qualified_name(key: &[u8; 64]) -> [u8; 34] {
    let mut area = [0; 92];
    let len = tpm::ak_template(Some(key), &mut area);
    let mut both = [0; 4 + 34];
    both[..4].copy_from_slice(&ENDORSEMENT.to_be_bytes());
    both[4..6].copy_from_slice(&[0x00, 0x0b]);
    both[6..].copy_from_slice(&sha256(&area[..len]));
    let mut out = [0; 34];
    out[..2].copy_from_slice(&[0x00, 0x0b]);
    out[2..].copy_from_slice(&sha256(&both));
    out
}

/// Checks `a` against `expect`.
pub fn verify(a: &Attestation, expect: &Expect) -> Verdict {
    match check(a, expect) {
        Ok(verdict) => verdict,
        Err(refusal) => Verdict::Refused(refusal),
    }
}

fn check(a: &Attestation, expect: &Expect) -> Result<Verdict, Refusal> {
    if a.outcome != Outcome::Quoted {
        return Err(Refusal::NotQuoted(a.outcome));
    }
    if expect.key.is_some_and(|key| key != a.key) {
        return Err(Refusal::Key);
    }
    let mut point = [4_u8; 65];
    point[1..].copy_from_slice(&a.key);
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &point)
        .verify(a.quote(), &a.signature)
        .map_err(|_| Refusal::Signature)?;
    let quote = Quote::parse(a.quote()).map_err(Refusal::NotAQuote)?;
    if quote.signer != qualified_name(&a.key) {
        return Err(Refusal::Signer);
    }
    if quote.selection != tpm::SELECTION {
        return Err(Refusal::Selection);
    }
    let mut both = [0; 64];
    both[..32].copy_from_slice(&a.pcr7);
    both[32..].copy_from_slice(&a.pcr12);
    if quote.digest != sha256(&both) {
        return Err(Refusal::Digest);
    }
    if !expect.nonces.iter().any(|n| quote.nonce == n) {
        return Err(Refusal::Nonce);
    }
    let slots: Vec<&str> = expect
        .kernels
        .iter()
        .filter(|(_, pcr)| *pcr == a.pcr12)
        .map(|(slot, _)| slot.as_str())
        .collect();
    if slots.is_empty() {
        return Err(Refusal::Kernel);
    }
    let slots = slots.join(", ");
    if expect.pcr7.is_some_and(|pcr7| pcr7 != a.pcr7) {
        return Err(Refusal::Policy);
    }
    Ok(match (expect.key.is_some(), expect.pcr7.is_some()) {
        (true, true) => Verdict::Verified { slots },
        (false, true) => Verdict::Unpinned {
            slots,
            missing: "the attestation key",
        },
        (true, false) => Verdict::Unpinned {
            slots,
            missing: "PCR 7",
        },
        (false, false) => Verdict::Unpinned {
            slots,
            missing: "the attestation key and PCR 7",
        },
    })
}

/// Bytes as lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hex digits as `N` bytes, ignoring whitespace around them.
pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let text = text.trim();
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut out = [0; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// The gateway's side of `--attest`: what it checks each start against,
/// read once when the gateway starts.
#[derive(Debug)]
pub struct Gate {
    pub root: Root,
    pub key: Option<[u8; 64]>,
    pub pcr7: Option<[u8; 32]>,
    /// Relay leases only to a verified start.
    pub require: bool,
}

impl Gate {
    /// Reads the pinned key, if there's one, and leaves a nonce for the
    /// node's next start if none is waiting.
    pub fn open(
        root: &Path,
        key: Option<&Path>,
        pcr7: Option<[u8; 32]>,
        require: bool,
    ) -> Result<Self, String> {
        let key = match key {
            None => None,
            Some(path) => {
                let text = std::fs::read_to_string(path)
                    .map_err(|e| format!("--attest-key {}: {e}", path.display()))?;
                Some(unhex::<64>(&text).ok_or(format!(
                    "--attest-key {}: 128 hex digits, x then y",
                    path.display()
                ))?)
            }
        };
        let root = Root(root.to_path_buf());
        root.ensure()
            .map_err(|e| format!("--attest {}: can't leave a nonce: {e}", root.0.display()))?;
        Ok(Self {
            root,
            key,
            pcr7,
            require,
        })
    }

    /// Checks the start `boot`'s attestation, then leaves a fresh nonce for
    /// the next start. The second part can fail on its own: the verdict
    /// stands, and the next start can't be verified until a nonce is left.
    pub fn check(&self, boot: BootNonce, a: &Attestation) -> (Verdict, std::io::Result<()>) {
        let expect = Expect {
            key: self.key,
            pcr7: self.pcr7,
            kernels: self.root.kernels(),
            nonces: self.root.nonces(boot),
        };
        let verdict = verify(a, &expect);
        (verdict, self.root.rotate(boot))
    }
}

/// The directory the node boots from: its slots, and the nonce files.
#[derive(Clone, Debug)]
pub struct Root(pub PathBuf);

impl Root {
    fn nonce_path(&self) -> PathBuf {
        self.0.join("nonce")
    }

    fn used_path(&self) -> PathBuf {
        self.0.join("nonce.used")
    }

    /// The nonce the next start will read, if there is one.
    pub fn nonce(&self) -> Option<[u8; 32]> {
        unhex(&std::fs::read_to_string(self.nonce_path()).ok()?)
    }

    /// The start that last had its attestation read, and the nonce it was
    /// left.
    fn used(&self) -> Option<(BootNonce, [u8; 32])> {
        let text = std::fs::read_to_string(self.used_path()).ok()?;
        let (boot, nonce) = text.trim().split_once(' ')?;
        let boot = u64::from_str_radix(boot, 16).ok()?;
        Some((BootNonce(boot), unhex(nonce)?))
    }

    /// The nonces the start `boot` may have been quoted over: the one
    /// waiting now, and the one it was left if its attestation was read
    /// before (by this gateway, or by one before it).
    pub fn nonces(&self, boot: BootNonce) -> Vec<[u8; 32]> {
        let mut out: Vec<[u8; 32]> = self.nonce().into_iter().collect();
        if let Some((used, nonce)) = self.used()
            && used == boot
        {
            out.push(nonce);
        }
        out
    }

    /// The slots' kernels (`a/kernel.elf` and `b/kernel.elf`, those that are
    /// there), measured.
    pub fn kernels(&self) -> Vec<(String, [u8; 32])> {
        ["a", "b"]
            .iter()
            .filter_map(|slot| {
                let bytes = std::fs::read(self.0.join(slot).join("kernel.elf")).ok()?;
                Some((slot.to_string(), measured(&bytes)))
            })
            .collect()
    }

    /// Writes a fresh nonce for the next start, unless `boot` already has
    /// had one written after it: first records the nonce waiting now as
    /// the one `boot` was left. Both files are replaced whole.
    pub fn rotate(&self, boot: BootNonce) -> std::io::Result<()> {
        if self.used().is_some_and(|(used, _)| used == boot) {
            return Ok(());
        }
        if let Some(waiting) = self.nonce() {
            replace(
                &self.used_path(),
                format!("{:016x} {}\n", boot.0, hex(&waiting)).as_bytes(),
            )?;
        }
        self.fresh()
    }

    /// Writes a fresh nonce if there's none: a start before it can't be
    /// verified, but the next can.
    pub fn ensure(&self) -> std::io::Result<()> {
        if self.nonce().is_some() {
            return Ok(());
        }
        self.fresh()
    }

    fn fresh(&self) -> std::io::Result<()> {
        let mut nonce = [0_u8; 32];
        getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
        replace(&self.nonce_path(), format!("{}\n", hex(&nonce)).as_bytes())
    }
}

/// Writes `path` whole, through a file beside it renamed over it, so the
/// loader's TFTP read never sees half of it.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

/// The attestation's part of the health file.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Report {
    pub boot_nonce: String,
    /// verified, unpinned or refused.
    pub verdict: &'static str,
    /// What was missing or wrong, for anything but verified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The slots whose kernel PCR 12 matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slots: Option<String>,
    /// What the node reported, in hex, for pinning: the key, x then y,
    /// and the two PCRs. Empty when nothing was read.
    pub key: String,
    pub pcr7: String,
    pub pcr12: String,
}

impl Report {
    pub fn of(boot: BootNonce, a: &Attestation, verdict: &Verdict) -> Self {
        let read = |bytes: &[u8]| {
            if bytes.iter().all(|&b| b == 0) {
                String::new()
            } else {
                hex(bytes)
            }
        };
        let (word, reason, slots) = match verdict {
            Verdict::Verified { slots } => ("verified", None, Some(slots.clone())),
            Verdict::Unpinned { slots, missing } => (
                "unpinned",
                Some(format!("{missing} not pinned")),
                Some(slots.clone()),
            ),
            Verdict::Refused(r) => ("refused", Some(r.to_string()), None),
        };
        Self {
            boot_nonce: format!("{:016x}", boot.0),
            verdict: word,
            reason,
            slots,
            key: read(&a.key),
            pcr7: read(&a.pcr7),
            pcr12: read(&a.pcr12),
        }
    }
}

#[cfg(test)]
mod tests;

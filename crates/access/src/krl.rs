//! OpenSSH's key revocation list, read as its specification, PROTOCOL.krl in
//! OpenSSH's sources, lays it out, so the reaper can end a session whose
//! certificate is revoked after it logged in. sshd reads the same file
//! (`RevokedKeys`) for every new login.
//!
//! What's read: certificates revoked by serial (list, range, bitmap) or key
//! ID under a CA, or under any CA; plain keys revoked whole or by SHA-256
//! fingerprint. Two things can't be matched from what sshd logs, and are
//! counted instead of matched: SHA-1 fingerprints (sshd logs SHA-256 ones)
//! and the optional signature section (the list's authenticity comes from the
//! update metadata that named it).

use ring::digest::{SHA256, digest};

const MAGIC: &[u8; 8] = b"SSHKRL\n\0";
const FORMAT_VERSION: u32 = 1;

const SECTION_CERTIFICATES: u8 = 1;
const SECTION_EXPLICIT_KEY: u8 = 2;
const SECTION_FINGERPRINT_SHA1: u8 = 3;
const SECTION_SIGNATURE: u8 = 4;
const SECTION_FINGERPRINT_SHA256: u8 = 5;

const CERT_SERIAL_LIST: u8 = 0x20;
const CERT_SERIAL_RANGE: u8 = 0x21;
const CERT_SERIAL_BITMAP: u8 = 0x22;
const CERT_KEY_ID: u8 = 0x23;

/// The most serials one bitmap may name: a bound on what a list can make
/// the reader allocate.
const BITMAP_LIMIT_BYTES: usize = 1 << 20;

/// A revocation list, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Krl {
    pub version: u64,
    pub certificates: Vec<CertSection>,
    /// SHA-256 fingerprints, `SHA256:` and base64, of revoked plain keys:
    /// those listed whole and those listed by hash.
    pub keys: Vec<String>,
    /// Entries this reader can't match: SHA-1 fingerprints.
    pub unmatched: usize,
}

/// The certificates revoked under one CA.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CertSection {
    /// The CA's fingerprint, or `None` for any CA.
    pub ca: Option<String>,
    /// Inclusive ranges of serials.
    pub serials: Vec<(u64, u64)>,
    pub key_ids: Vec<String>,
}

/// Why a list couldn't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

impl std::fmt::Display for Malformed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not a key revocation list this reader takes: {}", self.0)
    }
}

/// A certificate sshd accepted, as the log names it.
#[derive(Clone, Copy, Debug)]
pub struct Certificate<'a> {
    pub key: &'a str,
    pub id: &'a str,
    pub serial: u64,
    pub ca: &'a str,
}

impl Krl {
    pub fn parse(bytes: &[u8]) -> Result<Krl, Malformed> {
        let mut r = Reader(bytes);
        if r.take(8)? != MAGIC {
            return Err(Malformed("no SSHKRL magic"));
        }
        if r.u32()? != FORMAT_VERSION {
            return Err(Malformed("format version"));
        }
        let mut krl = Krl {
            version: r.u64()?,
            ..Krl::default()
        };
        let _generated = r.u64()?;
        let _flags = r.u64()?;
        let _reserved = r.string()?;
        let _comment = r.string()?;
        while !r.0.is_empty() {
            let kind = r.u8()?;
            let mut data = Reader(r.string()?);
            match kind {
                SECTION_CERTIFICATES => krl.certificates.push(certificates(&mut data)?),
                SECTION_EXPLICIT_KEY => {
                    while !data.0.is_empty() {
                        krl.keys.push(fingerprint(data.string()?));
                    }
                }
                SECTION_FINGERPRINT_SHA256 => {
                    while !data.0.is_empty() {
                        let hash = data.string()?;
                        if hash.len() != 32 {
                            return Err(Malformed("a SHA-256 fingerprint of the wrong length"));
                        }
                        krl.keys.push(format!("SHA256:{}", base64(hash)));
                    }
                }
                SECTION_FINGERPRINT_SHA1 => {
                    while !data.0.is_empty() {
                        data.string()?;
                        krl.unmatched += 1;
                    }
                }
                SECTION_SIGNATURE => {
                    data.string()?;
                    data.string()?;
                }
                _ => return Err(Malformed("an unknown section")),
            }
            if kind != SECTION_CERTIFICATES && !data.0.is_empty() {
                return Err(Malformed("bytes after a section"));
            }
        }
        Ok(krl)
    }

    /// Whether the list revokes the certificate, or the key inside it.
    pub fn revokes(&self, cert: Certificate<'_>) -> bool {
        self.keys.iter().any(|k| k == cert.key)
            || self.certificates.iter().any(|section| {
                section.ca.as_deref().is_none_or(|ca| ca == cert.ca)
                    && (section
                        .serials
                        .iter()
                        .any(|&(lo, hi)| (lo..=hi).contains(&cert.serial))
                        || section.key_ids.iter().any(|id| id == cert.id))
            })
    }

    /// Whether the list revokes a plain key by its fingerprint.
    pub fn revokes_key(&self, key: &str) -> bool {
        self.keys.iter().any(|k| k == key)
    }
}

fn certificates(data: &mut Reader<'_>) -> Result<CertSection, Malformed> {
    let ca = data.string()?;
    let _reserved = data.string()?;
    let mut section = CertSection {
        ca: (!ca.is_empty()).then(|| fingerprint(ca)),
        ..CertSection::default()
    };
    while !data.0.is_empty() {
        let kind = data.u8()?;
        let mut sub = Reader(data.string()?);
        match kind {
            CERT_SERIAL_LIST => {
                while !sub.0.is_empty() {
                    let s = sub.u64()?;
                    section.serials.push((s, s));
                }
            }
            CERT_SERIAL_RANGE => {
                let (lo, hi) = (sub.u64()?, sub.u64()?);
                if lo > hi {
                    return Err(Malformed("a serial range that ends before it starts"));
                }
                section.serials.push((lo, hi));
            }
            CERT_SERIAL_BITMAP => {
                let offset = sub.u64()?;
                let bitmap = sub.string()?;
                if bitmap.len() > BITMAP_LIMIT_BYTES {
                    return Err(Malformed("a serial bitmap too large"));
                }
                if bitmap.first().is_some_and(|b| b & 0x80 != 0) {
                    return Err(Malformed("a negative serial bitmap"));
                }
                // An mpint: big-endian, so bit 0 of the last byte is the
                // serial at the offset.
                for (i, byte) in bitmap.iter().rev().enumerate() {
                    for bit in 0..8 {
                        if byte & (1 << bit) != 0 {
                            let serial = (i as u64 * 8 + bit)
                                .checked_add(offset)
                                .ok_or(Malformed("a serial past the largest"))?;
                            section.serials.push((serial, serial));
                        }
                    }
                }
            }
            CERT_KEY_ID => {
                while !sub.0.is_empty() {
                    let id = sub.string()?;
                    section
                        .key_ids
                        .push(String::from_utf8_lossy(id).into_owned());
                }
            }
            _ => return Err(Malformed("an unknown certificate section")),
        }
        if !sub.0.is_empty() {
            return Err(Malformed("bytes after a certificate section"));
        }
    }
    Ok(section)
}

/// A public key blob's fingerprint, as sshd logs it.
pub fn fingerprint(blob: &[u8]) -> String {
    format!("SHA256:{}", base64(digest(&SHA256, blob).as_ref()))
}

/// Base64 without padding, as OpenSSH writes fingerprints.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if self.0.len() < n {
            return Err(Malformed("cut short"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, Malformed> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, Malformed> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().unwrap_or_default(),
        ))
    }

    fn u64(&mut self) -> Result<u64, Malformed> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().unwrap_or_default(),
        ))
    }

    fn string(&mut self) -> Result<&'a [u8], Malformed> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list `ssh-keygen -k -f krl -s ca.pub spec` wrote (OpenSSH 8.9p1)
    /// for a spec of `serial: 7`, its CA an Ed25519 key.
    const ONE_SERIAL: &str = "53534 84b524c0a00 00000001 0000000000000000 000000006b15e2ce 0000000000000000 00000000 00000000 01 00000048 00000033 0000000b7373682d6564323535313900000020 4680e9238d2930d6a2c86b713e84f767ebdbe16ff5d75f168aa68b6dd28eebf9 00000000 20 00000008 0000000000000007";

    fn hex(text: &str) -> Vec<u8> {
        let digits: String = text.split_whitespace().collect();
        (0..digits.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).unwrap())
            .collect()
    }

    fn ca_blob() -> Vec<u8> {
        hex(
            "0000000b7373682d6564323535313900000020 4680e9238d2930d6a2c86b713e84f767ebdbe16ff5d75f168aa68b6dd28eebf9",
        )
    }

    fn cert<'a>(serial: u64, ca: &'a str) -> Certificate<'a> {
        Certificate {
            key: "SHA256:k",
            id: "grant=7",
            serial,
            ca,
        }
    }

    #[test]
    fn ssh_keygens_list_revokes_serial_7_under_its_ca() {
        let krl = Krl::parse(&hex(ONE_SERIAL)).unwrap();
        let ca = fingerprint(&ca_blob());
        assert_eq!(krl.certificates.len(), 1);
        assert_eq!(krl.certificates[0].ca.as_deref(), Some(ca.as_str()));
        assert!(krl.revokes(cert(7, &ca)));
        assert!(!krl.revokes(cert(8, &ca)));
        assert!(!krl.revokes(cert(7, "SHA256:another")));
    }

    #[test]
    fn base64_as_openssh_writes_it() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg");
        assert_eq!(base64(b"fo"), "Zm8");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg");
    }

    #[test]
    fn cut_short_or_with_junk_is_refused() {
        let good = hex(ONE_SERIAL);
        // The header alone, with its empty comment, is a list that revokes
        // nothing: a list cut at a section's end still reads. That's why a
        // site takes a list only when its length and hash match the update
        // metadata's.
        let header = 8 + 4 + 8 + 8 + 8 + 4 + 4;
        assert_eq!(
            Krl::parse(&good[..header]).map(|k| k.certificates.len()),
            Ok(0)
        );
        for n in (0..good.len()).filter(|&n| n != header) {
            assert!(Krl::parse(&good[..n]).is_err(), "cut at {n}");
        }
        let mut junk = good.clone();
        junk.push(0x09);
        assert!(Krl::parse(&junk).is_err());
        let mut magic = good;
        magic[0] = b'X';
        assert!(Krl::parse(&magic).is_err());
    }
}

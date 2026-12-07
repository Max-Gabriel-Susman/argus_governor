//! The TPM's part in the boot (docs/attestation.md), with no I/O: the TPM
//! 2.0 commands the loader sends through the firmware's EFI_TCG2 protocol,
//! the replies it reads back, and the quote the gateway checks.
//!
//! The loader measures the kernel it is about to boot into [`KERNEL_PCR`],
//! then asks the TPM for a quote: a statement, signed by a key that never
//! leaves the TPM, of what [`QUOTED_PCRS`] hold, with a nonce the gateway
//! chose. A measurement on its own proves nothing, because nothing reads it;
//! the quote is what something checks. The gateway knows the key, the
//! nonce it wrote, the kernels in the slots and the Secure Boot state it
//! expects, so it can tell whether the start it is talking to booted one of
//! them, under that state, since it wrote the nonce.
//!
//! The key is the attestation key (AK): an ECC P-256 signing key, made
//! with TPM2_CreatePrimary in the endorsement hierarchy from the fixed
//! template [`ak_template`], so the same TPM makes the same key at every
//! start and nothing has to be stored in it. It is restricted: the TPM
//! signs with it only what the TPM itself produced (a quote starts with
//! [`GENERATED`]), never an outside digest that could pass for one. ECC,
//! because the box's TPM (an Infineon SLB9665 at firmware 5.51) has the
//! ROCA flaw, which makes the RSA keys it generates factorable; its ECC
//! keys aren't affected.
//!
//! Every structure here is the TPM 2.0 Library Specification's (Part 2,
//! Structures; Part 3, Commands): big endian, with sizes in front of
//! variable-length fields. The commands use a password session with an
//! empty password, the endorsement hierarchy's and the key's as the box
//! ships and as the template sets.

use core::fmt;

/// The PCR the loader extends with the kernel's bytes. 8 to 15 are the
/// operating system's (the TCG PC Client Platform Firmware Profile); the
/// firmware leaves 12 alone.
pub const KERNEL_PCR: u32 = 12;

/// The PCR holding the Secure Boot policy, which the firmware extends with
/// the SecureBoot, PK, KEK, db and dbx variables and with the db entry
/// that let each image through.
pub const POLICY_PCR: u32 = 7;

/// The PCRs quoted, in the order their values are hashed into the quote's
/// digest: the policy, then the kernel.
pub const QUOTED_PCRS: [u32; 2] = [POLICY_PCR, KERNEL_PCR];

/// The length of a SHA-256 digest, a PCR's value in the SHA-256 bank.
pub const DIGEST: usize = 32;

/// The length of the nonce the gateway writes for the next start.
pub const NONCE: usize = 32;

/// TPM_GENERATED_VALUE: the first four bytes of anything the TPM signs as
/// its own statement.
pub const GENERATED: u32 = 0xff54_4347;

/// TPM_ST_ATTEST_QUOTE.
pub const ATTEST_QUOTE: u16 = 0x8018;

/// The longest quote structure the loader keeps. Ours is 145 bytes: the
/// rest is room for a TPM that adds to the firmware version or the name.
pub const ATTEST_MAX: usize = 192;

/// The largest reply the loader reads: CreatePrimary's, with its creation
/// data and ticket, is the longest, at about 300 bytes.
pub const RESPONSE_MAX: usize = 1024;

// Tags, command codes, handles and algorithms (Part 2).
const ST_NO_SESSIONS: u16 = 0x8001;
const ST_SESSIONS: u16 = 0x8002;
const CC_CREATE_PRIMARY: u32 = 0x0000_0131;
const CC_QUOTE: u32 = 0x0000_0158;
const CC_FLUSH_CONTEXT: u32 = 0x0000_0165;
const CC_PCR_READ: u32 = 0x0000_017e;
const RH_ENDORSEMENT: u32 = 0x4000_000b;
const RS_PW: u32 = 0x4000_0009;
const ALG_ECC: u16 = 0x0023;
const ALG_SHA256: u16 = 0x000b;
const ALG_NULL: u16 = 0x0010;
const ALG_ECDSA: u16 = 0x0018;
const ECC_NIST_P256: u16 = 0x0003;
/// The handle range of transient objects, where CreatePrimary's key lands.
const HT_TRANSIENT: u32 = 0x8000_0000;

/// The attestation key's attributes: fixedTPM, fixedParent,
/// sensitiveDataOrigin, userWithAuth, restricted and sign. Not decrypt, so
/// it can't be used to unwrap anything; restricted, so it signs only what
/// the TPM produced.
pub const AK_ATTRIBUTES: u32 = 1 << 1 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 16 | 1 << 18;

/// The PCR selection the loader reads and quotes: the SHA-256 bank, PCRs 7
/// and 12, as a TPML_PCR_SELECTION.
#[rustfmt::skip]
pub const SELECTION: [u8; 10] = [
    0, 0, 0, 1,            // one bank
    0x00, 0x0b,            // SHA-256
    3,                     // three bytes of bitmap, PCRs 0 to 23
    1 << POLICY_PCR,       // PCR 7
    1 << (KERNEL_PCR - 8), // PCR 12
    0,
];

/// Why a reply, or a quote, was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter than its fields say, or than its header.
    Truncated,
    /// The header's size isn't the reply's length.
    Size,
    /// The TPM refused the command: its response code.
    Tpm(u32),
    /// A field holds something the command can't have produced, at this
    /// byte of the reply.
    Field(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("the reply is shorter than its fields"),
            Self::Size => f.write_str("the reply's size field isn't its length"),
            Self::Tpm(rc) => write!(f, "the TPM answered with response code {rc:#x}"),
            Self::Field(at) => write!(f, "the reply holds something unexpected at byte {at}"),
        }
    }
}

/// A command, marshaled into a fixed buffer.
pub struct Command {
    buf: [u8; 128],
    len: usize,
}

impl Command {
    fn new(tag: u16, code: u32) -> Self {
        let mut c = Self {
            buf: [0; 128],
            len: 0,
        };
        c.u16(tag).u32(0).u32(code);
        c
    }

    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
        self
    }

    fn u8(&mut self, v: u8) -> &mut Self {
        self.bytes(&[v])
    }

    fn u16(&mut self, v: u16) -> &mut Self {
        self.bytes(&v.to_be_bytes())
    }

    fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes(&v.to_be_bytes())
    }

    /// The authorization area for one handle: a password session with an
    /// empty password.
    fn password(&mut self) -> &mut Self {
        self.u32(9).u32(RS_PW).u16(0).u8(0).u16(0)
    }

    fn done(mut self) -> Self {
        let len = self.len as u32;
        self.buf[2..6].copy_from_slice(&len.to_be_bytes());
        self
    }

    /// The command's bytes, as the TPM takes them.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// The attestation key's public area template (a TPMT_PUBLIC), with an
/// empty point for CreatePrimary or with the key's point to compute what
/// the TPM computed: ECC, named by SHA-256, [`AK_ATTRIBUTES`], no policy,
/// no symmetric part, ECDSA with SHA-256 on NIST P-256, no KDF.
pub fn ak_template(point: Option<&[u8; 64]>, out: &mut [u8; 92]) -> usize {
    let mut c = Command {
        buf: [0; 128],
        len: 0,
    };
    c.u16(ALG_ECC)
        .u16(ALG_SHA256)
        .u32(AK_ATTRIBUTES)
        .u16(0)
        .u16(ALG_NULL)
        .u16(ALG_ECDSA)
        .u16(ALG_SHA256)
        .u16(ECC_NIST_P256)
        .u16(ALG_NULL);
    match point {
        Some(p) => c.u16(32).bytes(&p[..32]).u16(32).bytes(&p[32..]),
        None => c.u16(0).u16(0),
    };
    out[..c.len].copy_from_slice(&c.buf[..c.len]);
    c.len
}

/// TPM2_CreatePrimary: the attestation key, in the endorsement hierarchy.
pub fn create_primary() -> Command {
    let mut template = [0; 92];
    let len = ak_template(None, &mut template);
    let mut c = Command::new(ST_SESSIONS, CC_CREATE_PRIMARY);
    c.u32(RH_ENDORSEMENT)
        .password()
        // inSensitive: no password for the key, no data.
        .u16(4)
        .u16(0)
        .u16(0)
        .u16(len as u16)
        .bytes(&template[..len])
        // No outsideInfo, no creation PCRs.
        .u16(0)
        .u32(0);
    c.done()
}

/// TPM2_PCR_Read of [`SELECTION`].
pub fn pcr_read() -> Command {
    let mut c = Command::new(ST_NO_SESSIONS, CC_PCR_READ);
    c.bytes(&SELECTION);
    c.done()
}

/// TPM2_Quote of [`SELECTION`] with the key at `handle`, over `nonce`, in
/// the key's own scheme.
pub fn quote(handle: u32, nonce: &[u8; NONCE]) -> Command {
    let mut c = Command::new(ST_SESSIONS, CC_QUOTE);
    c.u32(handle)
        .password()
        .u16(NONCE as u16)
        .bytes(nonce)
        .u16(ALG_NULL)
        .bytes(&SELECTION);
    c.done()
}

/// TPM2_FlushContext of the key at `handle`, so the TPM's few object slots
/// are free for whatever runs after the loader.
pub fn flush(handle: u32) -> Command {
    let mut c = Command::new(ST_NO_SESSIONS, CC_FLUSH_CONTEXT);
    c.u32(handle);
    c.done()
}

/// A reader over a reply, refusing a read past its end.
struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(n).ok_or(Error::Truncated)?;
        let s = self.b.get(self.at..end).ok_or(Error::Truncated)?;
        self.at = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes(
            self.take(2)?.try_into().unwrap_or_default(),
        ))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().unwrap_or_default(),
        ))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().unwrap_or_default(),
        ))
    }

    /// A TPM2B: a 16-bit size, then that many bytes.
    fn sized(&mut self) -> Result<&'a [u8], Error> {
        let n = self.u16()?;
        self.take(usize::from(n))
    }

    /// Checks a field read just now against what it must be.
    fn expect<T: PartialEq>(&self, got: T, want: T, width: usize) -> Result<(), Error> {
        if got == want {
            Ok(())
        } else {
            Err(Error::Field(self.at - width))
        }
    }
}

/// The reply's header: checks the size and the response code, and leaves
/// the reader after it.
fn header(reply: &[u8]) -> Result<Reader<'_>, Error> {
    let mut r = Reader { b: reply, at: 0 };
    let _tag = r.u16()?;
    let size = r.u32()?;
    let rc = r.u32()?;
    if rc != 0 {
        return Err(Error::Tpm(rc));
    }
    if size as usize != reply.len() {
        return Err(Error::Size);
    }
    Ok(r)
}

/// A P-256 coordinate or signature half: at most 32 bytes, padded on the
/// left to 32, since a TPM may leave off leading zero bytes.
fn scalar(r: &mut Reader<'_>) -> Result<[u8; 32], Error> {
    let s = r.sized()?;
    if s.is_empty() || s.len() > 32 {
        return Err(Error::Field(r.at - s.len() - 2));
    }
    let mut out = [0; 32];
    out[32 - s.len()..].copy_from_slice(s);
    Ok(out)
}

/// What CreatePrimary made: the key's handle and its public point, x then
/// y. The public area must be the template's, with a P-256 point.
pub fn created(reply: &[u8]) -> Result<(u32, [u8; 64]), Error> {
    let mut r = header(reply)?;
    let handle = r.u32()?;
    r.expect(handle & 0xff00_0000, HT_TRANSIENT, 4)?;
    let _parameters = r.u32()?;
    let public = r.sized()?;
    let mut p = Reader { b: public, at: 0 };
    let mut template = [0; 92];
    let len = ak_template(None, &mut template);
    // Everything but the point is the template's own bytes.
    let fixed = p.take(len - 4)?;
    if fixed != &template[..len - 4] {
        let at = fixed
            .iter()
            .zip(&template)
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        return Err(Error::Field(r.at - public.len() + at));
    }
    let mut point = [0; 64];
    let x = p.sized()?;
    let y = p.sized()?;
    if x.len() != 32 || y.len() != 32 || p.at != public.len() {
        return Err(Error::Field(r.at - public.len() + len - 4));
    }
    point[..32].copy_from_slice(x);
    point[32..].copy_from_slice(y);
    Ok((handle, point))
}

/// The values of PCRs 7 and 12, from PCR_Read's reply. The selection read
/// must be the one asked for.
pub fn pcrs(reply: &[u8]) -> Result<[[u8; DIGEST]; 2], Error> {
    let mut r = header(reply)?;
    let _update_counter = r.u32()?;
    let selection = r.take(SELECTION.len())?;
    r.expect(selection, &SELECTION[..], SELECTION.len())?;
    let count = r.u32()?;
    r.expect(count, 2, 4)?;
    let mut out = [[0; DIGEST]; 2];
    for value in &mut out {
        let d = r.sized()?;
        r.expect(d.len(), DIGEST, d.len())?;
        value.copy_from_slice(d);
    }
    Ok(out)
}

/// A quote as the TPM returned it: the signed structure and its ECDSA
/// signature, r then s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signed {
    pub attest: [u8; ATTEST_MAX],
    pub len: usize,
    pub signature: [u8; 64],
}

impl Signed {
    /// The signed bytes.
    pub fn attest(&self) -> &[u8] {
        &self.attest[..self.len]
    }
}

/// Quote's reply: the quote structure, at most [`ATTEST_MAX`] bytes, and
/// an ECDSA signature with SHA-256.
pub fn quoted(reply: &[u8]) -> Result<Signed, Error> {
    let mut r = header(reply)?;
    let _parameters = r.u32()?;
    let attest = r.sized()?;
    if attest.len() > ATTEST_MAX {
        return Err(Error::Field(r.at - attest.len() - 2));
    }
    let scheme = r.u16()?;
    r.expect(scheme, ALG_ECDSA, 2)?;
    let hash = r.u16()?;
    r.expect(hash, ALG_SHA256, 2)?;
    let mut signature = [0; 64];
    signature[..32].copy_from_slice(&scalar(&mut r)?);
    signature[32..].copy_from_slice(&scalar(&mut r)?);
    let mut out = Signed {
        attest: [0; ATTEST_MAX],
        len: attest.len(),
        signature,
    };
    out.attest[..attest.len()].copy_from_slice(attest);
    Ok(out)
}

/// FlushContext's reply: nothing but a good header.
pub fn flushed(reply: &[u8]) -> Result<(), Error> {
    header(reply).map(|_| ())
}

/// What a quote says, read from the signed structure (a TPMS_ATTEST of
/// type TPMS_QUOTE_INFO).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quote<'a> {
    /// The signing key's name: its name algorithm, then the digest of its
    /// public area.
    pub signer: &'a [u8],
    /// The nonce the quote was asked for with.
    pub nonce: &'a [u8],
    /// The TPM's clock, in ms, and how often it has been reset and
    /// restarted: a reset count lower than an earlier quote's means the
    /// TPM was cleared.
    pub clock: u64,
    pub resets: u32,
    pub restarts: u32,
    /// The PCR selection quoted, as a TPML_PCR_SELECTION.
    pub selection: &'a [u8],
    /// The SHA-256 of the selected PCRs' values, in order.
    pub digest: &'a [u8],
}

impl<'a> Quote<'a> {
    /// Reads a quote structure, refusing anything that isn't one the TPM
    /// produced, with every field inside the bytes and nothing after them.
    pub fn parse(attest: &'a [u8]) -> Result<Self, Error> {
        let mut r = Reader { b: attest, at: 0 };
        let magic = r.u32()?;
        r.expect(magic, GENERATED, 4)?;
        let kind = r.u16()?;
        r.expect(kind, ATTEST_QUOTE, 2)?;
        let signer = r.sized()?;
        let nonce = r.sized()?;
        let clock = r.u64()?;
        let resets = r.u32()?;
        let restarts = r.u32()?;
        let _safe = r.u8()?;
        let _firmware = r.u64()?;
        let start = r.at;
        let banks = r.u32()?;
        if banks > 4 {
            return Err(Error::Field(r.at - 4));
        }
        for _ in 0..banks {
            let _hash = r.u16()?;
            let n = r.u8()?;
            r.take(usize::from(n))?;
        }
        let selection = &attest[start..r.at];
        let digest = r.sized()?;
        if r.at != attest.len() {
            return Err(Error::Field(r.at));
        }
        Ok(Self {
            signer,
            nonce,
            clock,
            resets,
            restarts,
            selection,
            digest,
        })
    }
}

#[cfg(test)]
mod tests;

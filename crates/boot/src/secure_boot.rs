//! Secure Boot with the project's own keys (docs/secure-boot.md), with no
//! I/O: the state the firmware reports, and the checks the enrolling app
//! makes before it writes the platform key (PK), the key exchange key (KEK)
//! and the signature database (db).
//!
//! The keys are made offline (scripts/secure-boot-keys.sh), and each
//! variable's new value is written to a file as the firmware takes it: an
//! EFI_VARIABLE_AUTHENTICATION_2 header, signed with the time-based
//! authenticated write the UEFI specification describes, then one or more
//! EFI_SIGNATURE_LISTs of X.509 certificates. The app reads the three files,
//! checks every one of them and the firmware's mode before it writes
//! anything, then writes db, KEK and PK in that order. PK goes last because
//! writing it ends setup mode: if db or KEK fails, the firmware is still in
//! setup mode and the enrollment can be run again.
//!
//! The checks are about form, not trust: the firmware checks the PKCS #7
//! signatures itself. They stop the app from writing something the firmware
//! would take but that isn't an enrollment, above all an empty PK, which
//! deletes the platform key instead of setting one.

use core::fmt;

/// A GUID in the byte order UEFI stores it: the first three fields little
/// endian, the last eight bytes as written.
pub type Guid = [u8; 16];

const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> Guid {
    let a = a.to_le_bytes();
    let b = b.to_le_bytes();
    let c = c.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

/// EFI_GLOBAL_VARIABLE: PK, KEK, SecureBoot and SetupMode live under it.
pub const GLOBAL_VARIABLE: Guid = guid(
    0x8be4_df61,
    0x93ca,
    0x11d2,
    [0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c],
);
/// EFI_IMAGE_SECURITY_DATABASE_GUID: db lives under it.
pub const IMAGE_SECURITY_DATABASE: Guid = guid(
    0xd719_b2cb,
    0x3d3a,
    0x4596,
    [0xa3, 0xbc, 0xda, 0xd0, 0x0e, 0x67, 0x65, 0x6f],
);
/// EFI_CERT_TYPE_PKCS7_GUID: the authentication header's certificate type.
pub const CERT_TYPE_PKCS7: Guid = guid(
    0x4aaf_d29d,
    0x68df,
    0x49ee,
    [0x8a, 0xa9, 0x34, 0x7d, 0x37, 0x56, 0x65, 0xa7],
);
/// EFI_CERT_X509_GUID: a signature list of X.509 certificates.
pub const CERT_X509: Guid = guid(
    0xa5c0_59a1,
    0x94e4,
    0x4aa7,
    [0x87, 0xb5, 0xab, 0x15, 0x5c, 0x2b, 0xf0, 0x72],
);

/// EFI_VARIABLE_NON_VOLATILE.
pub const NON_VOLATILE: u32 = 0x1;
/// EFI_VARIABLE_BOOTSERVICE_ACCESS.
pub const BOOTSERVICE_ACCESS: u32 = 0x2;
/// EFI_VARIABLE_RUNTIME_ACCESS.
pub const RUNTIME_ACCESS: u32 = 0x4;
/// EFI_VARIABLE_TIME_BASED_AUTHENTICATED_WRITE_ACCESS.
pub const TIME_BASED_AUTHENTICATED_WRITE_ACCESS: u32 = 0x20;
/// What the specification requires of PK, KEK and db.
pub const ATTRIBUTES: u32 =
    NON_VOLATILE | BOOTSERVICE_ACCESS | RUNTIME_ACCESS | TIME_BASED_AUTHENTICATED_WRITE_ACCESS;

/// WIN_CERT_REVISION_2_0.
const WIN_CERT_REVISION: u16 = 0x0200;
/// WIN_CERT_TYPE_EFI_GUID.
const WIN_CERT_TYPE_EFI_GUID: u16 = 0x0ef1;
/// EFI_TIME's size.
const TIME_LEN: usize = 16;
/// WIN_CERTIFICATE_UEFI_GUID's header: dwLength, wRevision,
/// wCertificateType and CertType.
const WIN_CERT_HEADER_LEN: usize = 4 + 2 + 2 + 16;
/// EFI_SIGNATURE_LIST's header: SignatureType, SignatureListSize,
/// SignatureHeaderSize and SignatureSize.
const LIST_HEADER_LEN: usize = 16 + 4 + 4 + 4;
/// EFI_SIGNATURE_DATA's SignatureOwner.
const OWNER_LEN: usize = 16;

/// The three variables the app writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variable {
    Db,
    Kek,
    Pk,
}

/// The order they're written in: PK last, as the module says.
pub const ORDER: [Variable; 3] = [Variable::Db, Variable::Kek, Variable::Pk];

impl Variable {
    /// The variable's name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Db => "db",
            Self::Kek => "KEK",
            Self::Pk => "PK",
        }
    }

    /// Its vendor GUID.
    pub fn vendor(self) -> Guid {
        match self {
            Self::Db => IMAGE_SECURITY_DATABASE,
            Self::Kek | Self::Pk => GLOBAL_VARIABLE,
        }
    }

    /// The file the app reads its value from, from the medium's root.
    pub fn file(self) -> &'static str {
        match self {
            Self::Db => "governor/secure-boot/db.auth",
            Self::Kek => "governor/secure-boot/KEK.auth",
            Self::Pk => "governor/secure-boot/PK.auth",
        }
    }
}

impl fmt::Display for Variable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What the firmware's SecureBoot and SetupMode variables say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Enforcing: keys enrolled, and the firmware checks every image.
    On,
    /// Setup mode: no platform key, so nothing is checked, and the keys can
    /// be enrolled.
    Setup,
    /// A platform key is enrolled, but the firmware isn't checking images
    /// (turned off in its setup screens, for one).
    Off,
    /// The firmware has neither variable: no Secure Boot at all.
    Unsupported,
    /// They hold something the specification doesn't allow.
    Unknown,
}

/// Reads the state from the two variables: each one byte, 0 or 1, or None
/// if it isn't there.
pub fn state(secure_boot: Option<&[u8]>, setup_mode: Option<&[u8]>) -> State {
    let bit = |v: Option<&[u8]>| match v {
        None => Ok(None),
        Some([0]) => Ok(Some(false)),
        Some([1]) => Ok(Some(true)),
        Some(_) => Err(()),
    };
    match (bit(secure_boot), bit(setup_mode)) {
        (Ok(None), Ok(None)) => State::Unsupported,
        (Ok(Some(false) | None), Ok(Some(true))) => State::Setup,
        (Ok(Some(true)), Ok(Some(false))) => State::On,
        (Ok(Some(false) | None), Ok(Some(false))) => State::Off,
        _ => State::Unknown,
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::On => "on: the firmware checked this image's signature against db",
            Self::Setup => "off: the firmware is in setup mode, with no platform key",
            Self::Off => "off: a platform key is enrolled, but the firmware isn't enforcing it",
            Self::Unsupported => "not offered by this firmware",
            Self::Unknown => "unknown: the firmware's SecureBoot and SetupMode variables are odd",
        })
    }
}

/// Why a variable's file can't be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthError {
    /// Shorter than its own header says.
    Truncated,
    /// The EFI_TIME has a nonzero field the time-based write requires to
    /// be zero (Pad1, Nanosecond, TimeZone, Daylight or Pad2).
    Time,
    /// Not a WIN_CERTIFICATE_UEFI_GUID of revision 2.0.
    Header,
    /// The certificate type isn't PKCS #7.
    NotPkcs7,
    /// The PKCS #7 signature isn't DER.
    Signature,
    /// No signature list after the header: written, that deletes the
    /// variable.
    Empty,
    /// A signature list's sizes don't add up.
    List,
    /// A signature list that isn't X.509 certificates.
    NotX509,
    /// A certificate that isn't DER.
    Certificate,
    /// A PK that isn't exactly one certificate.
    PkCount,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Truncated => "it's shorter than its headers say",
            Self::Time => "its time stamp has fields set that must be zero",
            Self::Header => "it doesn't start with a revision 2.0 UEFI certificate header",
            Self::NotPkcs7 => "its signature isn't PKCS #7",
            Self::Signature => "its PKCS #7 signature isn't DER",
            Self::Empty => "it holds no certificates, so writing it would delete the variable",
            Self::List => "a signature list's sizes don't add up",
            Self::NotX509 => "a signature list holds something other than X.509 certificates",
            Self::Certificate => "a certificate isn't DER",
            Self::PkCount => "a platform key has to be exactly one certificate",
        })
    }
}

/// A checked file: the variable's value, signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Auth<'a> {
    /// The certificates it holds.
    pub certificates: usize,
    /// The whole file, as SetVariable takes it.
    pub bytes: &'a [u8],
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<usize> {
    let v = u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?);
    usize::try_from(v).ok()
}

/// Whether `der` starts like a DER SEQUENCE: the outer form of both an
/// X.509 certificate and a PKCS #7 ContentInfo.
fn der_sequence(der: &[u8]) -> bool {
    der.len() >= 2 && der[0] == 0x30
}

/// Checks `bytes` as the file for `variable`.
pub fn check(variable: Variable, bytes: &[u8]) -> Result<Auth<'_>, AuthError> {
    let time = bytes.get(..TIME_LEN).ok_or(AuthError::Truncated)?;
    // Pad1 at 7, Nanosecond at 8..12, TimeZone at 12..14, Daylight at 14,
    // Pad2 at 15.
    if time[7..].iter().any(|&b| b != 0) {
        return Err(AuthError::Time);
    }
    let length = u32_at(bytes, TIME_LEN).ok_or(AuthError::Truncated)?;
    let revision = u16_at(bytes, TIME_LEN + 4).ok_or(AuthError::Truncated)?;
    let kind = u16_at(bytes, TIME_LEN + 6).ok_or(AuthError::Truncated)?;
    let cert_type = bytes
        .get(TIME_LEN + 8..TIME_LEN + WIN_CERT_HEADER_LEN)
        .ok_or(AuthError::Truncated)?;
    if revision != WIN_CERT_REVISION
        || kind != WIN_CERT_TYPE_EFI_GUID
        || length < WIN_CERT_HEADER_LEN
    {
        return Err(AuthError::Header);
    }
    if cert_type != CERT_TYPE_PKCS7 {
        return Err(AuthError::NotPkcs7);
    }
    let end = TIME_LEN.checked_add(length).ok_or(AuthError::Truncated)?;
    let signature = bytes
        .get(TIME_LEN + WIN_CERT_HEADER_LEN..end)
        .ok_or(AuthError::Truncated)?;
    if !der_sequence(signature) {
        return Err(AuthError::Signature);
    }
    let mut rest = &bytes[end..];
    if rest.is_empty() {
        return Err(AuthError::Empty);
    }
    let mut certificates = 0_usize;
    let mut lists = 0_usize;
    while !rest.is_empty() {
        let kind = rest.get(..16).ok_or(AuthError::List)?;
        let list_size = u32_at(rest, 16).ok_or(AuthError::List)?;
        let header_size = u32_at(rest, 20).ok_or(AuthError::List)?;
        let signature_size = u32_at(rest, 24).ok_or(AuthError::List)?;
        if kind != CERT_X509 {
            return Err(AuthError::NotX509);
        }
        // An X.509 list has no list header, and each entry is its owner and
        // one certificate.
        let entries = list_size
            .checked_sub(LIST_HEADER_LEN)
            .filter(|_| header_size == 0 && signature_size > OWNER_LEN)
            .filter(|n| *n > 0 && n % signature_size == 0)
            .ok_or(AuthError::List)?;
        let list = rest.get(..list_size).ok_or(AuthError::List)?;
        for entry in list[LIST_HEADER_LEN..].chunks_exact(signature_size) {
            if !der_sequence(&entry[OWNER_LEN..]) {
                return Err(AuthError::Certificate);
            }
        }
        certificates += entries / signature_size;
        lists += 1;
        rest = &rest[list_size..];
    }
    if variable == Variable::Pk && (lists != 1 || certificates != 1) {
        return Err(AuthError::PkCount);
    }
    Ok(Auth {
        certificates,
        bytes,
    })
}

/// Why the app enrolls nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The firmware isn't in setup mode: keys are already enrolled (ours or
    /// the vendor's), or it has no Secure Boot. Clearing them is done in
    /// the firmware's own setup screens, by hand.
    NotInSetupMode(State),
    /// A file isn't on the medium, or couldn't be read whole.
    Missing(Variable),
    /// A file is there but isn't fit to write.
    Bad(Variable, AuthError),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInSetupMode(state) => write!(
                f,
                "the firmware isn't in setup mode (Secure Boot is {state}), so nothing was written"
            ),
            Self::Missing(v) => write!(
                f,
                "{} is missing or unreadable, so nothing was written",
                v.file()
            ),
            Self::Bad(v, why) => write!(
                f,
                "{} can't be enrolled: {why}, so nothing was written",
                v.file()
            ),
        }
    }
}

/// Decides whether to enroll: only in setup mode, and only once every file
/// is there and checks out, so nothing is written unless everything can be.
/// `files` holds each variable's file in [`ORDER`], None where it couldn't
/// be read. Returns the checked files, in the order to write them.
pub fn plan<'a>(
    state: State,
    files: [Option<&'a [u8]>; 3],
) -> Result<[(Variable, Auth<'a>); 3], Refusal> {
    if state != State::Setup {
        return Err(Refusal::NotInSetupMode(state));
    }
    let checked = |i: usize| -> Result<(Variable, Auth<'a>), Refusal> {
        let variable = ORDER[i];
        let bytes = files[i].ok_or(Refusal::Missing(variable))?;
        let auth = check(variable, bytes).map_err(|e| Refusal::Bad(variable, e))?;
        Ok((variable, auth))
    };
    Ok([checked(0)?, checked(1)?, checked(2)?])
}

#[cfg(test)]
mod tests;

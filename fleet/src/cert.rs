//! The name in a site's TLS certificate: the subject's common name, read
//! from the certificate's DER (X.509, RFC 5280, encoded per X.690).
//!
//! rustls has already checked the certificate against the client authority
//! by the time this runs, so this reads; it doesn't judge the signature.
//! It reads only as far as the subject, and it's strict: definite lengths in
//! their shortest form, no high tag numbers, and nothing left over where a
//! structure ends. Anything else is `Malformed`, never a guess.
//!
//! A site's name is its certificate's one common name, as
//! scripts/make-certs.sh writes it (`/CN=bench-1`). A certificate with no
//! common name, or more than one, names no site.

/// Why a certificate names no site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unnamed {
    /// The DER doesn't parse as far as the subject.
    Malformed(&'static str),
    /// The subject has no common name.
    NoName,
    /// The subject has more than one common name.
    Several,
    /// The common name isn't UTF-8 or printable text.
    NotText,
}

impl std::fmt::Display for Unnamed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unnamed::Malformed(what) => write!(f, "the certificate doesn't parse: {what}"),
            Unnamed::NoName => f.write_str("the certificate's subject has no common name"),
            Unnamed::Several => {
                f.write_str("the certificate's subject has more than one common name")
            }
            Unnamed::NotText => f.write_str("the certificate's common name isn't text"),
        }
    }
}

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const INTEGER: u8 = 0x02;
const OID: u8 = 0x06;
const VERSION: u8 = 0xa0;
const UTF8_STRING: u8 = 0x0c;
const PRINTABLE_STRING: u8 = 0x13;
/// id-at-commonName, 2.5.4.3.
const COMMON_NAME: [u8; 3] = [0x55, 0x04, 0x03];

/// One tag, length and value from the front of `input`: the tag, the value
/// and what follows it.
fn tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), Unnamed> {
    let (&tag, rest) = input.split_first().ok_or(Unnamed::Malformed("cut short"))?;
    if tag & 0x1f == 0x1f {
        return Err(Unnamed::Malformed("a high tag number"));
    }
    let (&first, rest) = rest.split_first().ok_or(Unnamed::Malformed("cut short"))?;
    let (length, rest) = match first {
        0..=0x7f => (first as usize, rest),
        0x81 => match rest.split_first() {
            Some((&n, rest)) if n >= 0x80 => (n as usize, rest),
            Some(_) => return Err(Unnamed::Malformed("a length not in its shortest form")),
            None => return Err(Unnamed::Malformed("cut short")),
        },
        0x82 => match rest {
            [a, b, rest @ ..] if *a != 0 => (((*a as usize) << 8) | *b as usize, rest),
            [_, _, ..] => return Err(Unnamed::Malformed("a length not in its shortest form")),
            _ => return Err(Unnamed::Malformed("cut short")),
        },
        0x80 => return Err(Unnamed::Malformed("an indefinite length")),
        _ => return Err(Unnamed::Malformed("a length over 64 KiB")),
    };
    if rest.len() < length {
        return Err(Unnamed::Malformed("cut short"));
    }
    let (value, rest) = rest.split_at(length);
    Ok((tag, value, rest))
}

/// The value of the element at the front of `input`, which must have `tag`.
fn expect<'a>(
    input: &'a [u8],
    tag: u8,
    what: &'static str,
) -> Result<(&'a [u8], &'a [u8]), Unnamed> {
    let (found, value, rest) = tlv(input)?;
    if found != tag {
        return Err(Unnamed::Malformed(what));
    }
    Ok((value, rest))
}

/// The subject's common names, in the order the certificate gives them.
pub fn common_names(der: &[u8]) -> Result<Vec<&[u8]>, Unnamed> {
    let (certificate, rest) = expect(der, SEQUENCE, "not a certificate")?;
    if !rest.is_empty() {
        return Err(Unnamed::Malformed("bytes after the certificate"));
    }
    let (tbs, _signature) = expect(certificate, SEQUENCE, "no certificate body")?;
    let mut tbs = tbs;
    if tbs.first() == Some(&VERSION) {
        tbs = tlv(tbs)?.2;
    }
    let (_serial, tbs) = expect(tbs, INTEGER, "no serial number")?;
    let (_algorithm, tbs) = expect(tbs, SEQUENCE, "no signature algorithm")?;
    let (_issuer, tbs) = expect(tbs, SEQUENCE, "no issuer")?;
    let (_validity, tbs) = expect(tbs, SEQUENCE, "no validity")?;
    let (mut subject, _rest) = expect(tbs, SEQUENCE, "no subject")?;
    let mut names = Vec::new();
    while !subject.is_empty() {
        let (mut set, rest) = expect(subject, SET, "a subject part that isn't a set")?;
        subject = rest;
        if set.is_empty() {
            return Err(Unnamed::Malformed("an empty subject part"));
        }
        while !set.is_empty() {
            let (pair, rest) = expect(set, SEQUENCE, "a subject attribute that isn't a pair")?;
            set = rest;
            let (oid, pair) = expect(pair, OID, "a subject attribute with no type")?;
            let (tag, value, after) = tlv(pair)?;
            if !after.is_empty() {
                return Err(Unnamed::Malformed("bytes after a subject attribute"));
            }
            if oid == COMMON_NAME {
                if tag != UTF8_STRING && tag != PRINTABLE_STRING {
                    return Err(Unnamed::NotText);
                }
                names.push(value);
            }
        }
    }
    Ok(names)
}

/// The site a certificate names: its one common name, as text.
pub fn site(der: &[u8]) -> Result<String, Unnamed> {
    match common_names(der)?.as_slice() {
        [] => Err(Unnamed::NoName),
        [one] => std::str::from_utf8(one)
            .map(str::to_string)
            .map_err(|_| Unnamed::NotText),
        _ => Err(Unnamed::Several),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// DER for one element, for building certificates in tests.
    fn der(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match value.len() {
            n @ 0..=0x7f => out.push(n as u8),
            n @ 0x80..=0xff => out.extend([0x81, n as u8]),
            n => out.extend([0x82, (n >> 8) as u8, n as u8]),
        }
        out.extend_from_slice(value);
        out
    }

    fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    fn attribute(oid: &[u8], tag: u8, value: &[u8]) -> Vec<u8> {
        der(SEQUENCE, &cat(&[der(OID, oid), der(tag, value)]))
    }

    /// A certificate shaped as X.509 lays it out, with `subject` as its
    /// subject's sets. The signature isn't real: nothing here checks it.
    fn certificate(subject: &[Vec<u8>]) -> Vec<u8> {
        let algorithm = der(
            SEQUENCE,
            &der(OID, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]),
        );
        let issuer = der(
            SEQUENCE,
            &der(
                SET,
                &attribute(&COMMON_NAME, UTF8_STRING, b"argus_governor bench CA"),
            ),
        );
        let validity = der(
            SEQUENCE,
            &cat(&[der(0x17, b"261206000000Z"), der(0x17, b"271206000000Z")]),
        );
        let tbs = der(
            SEQUENCE,
            &cat(&[
                der(VERSION, &der(INTEGER, &[2])),
                der(INTEGER, &[0x11, 0x22]),
                algorithm.clone(),
                issuer,
                validity,
                der(SEQUENCE, &subject.concat()),
                der(SEQUENCE, &[0u8; 40]),
            ]),
        );
        der(SEQUENCE, &cat(&[tbs, algorithm, der(0x03, &[0u8; 72])]))
    }

    fn cn(name: &[u8]) -> Vec<u8> {
        der(SET, &attribute(&COMMON_NAME, UTF8_STRING, name))
    }

    /// id-at-organizationName, 2.5.4.10.
    fn org(name: &[u8]) -> Vec<u8> {
        der(SET, &attribute(&[0x55, 0x04, 0x0a], UTF8_STRING, name))
    }

    #[test]
    fn the_site_is_the_one_common_name() {
        assert_eq!(site(&certificate(&[cn(b"bench-1")])).unwrap(), "bench-1");
        assert_eq!(
            site(&certificate(&[org(b"bench-2"), cn(b"bench-1")])).unwrap(),
            "bench-1"
        );
        let printable = der(SET, &attribute(&COMMON_NAME, PRINTABLE_STRING, b"bench-1"));
        assert_eq!(site(&certificate(&[printable])).unwrap(), "bench-1");
    }

    #[test]
    fn no_name_or_two_names_is_no_site() {
        assert_eq!(site(&certificate(&[org(b"bench-1")])), Err(Unnamed::NoName));
        assert_eq!(site(&certificate(&[])), Err(Unnamed::NoName));
        assert_eq!(
            site(&certificate(&[cn(b"bench-1"), cn(b"bench-2")])),
            Err(Unnamed::Several)
        );
        // Two in one set (a multi-valued name) count the same.
        let both = der(
            SET,
            &cat(&[
                attribute(&COMMON_NAME, UTF8_STRING, b"bench-1"),
                attribute(&COMMON_NAME, UTF8_STRING, b"bench-2"),
            ]),
        );
        assert_eq!(site(&certificate(&[both])), Err(Unnamed::Several));
        let binary = der(SET, &attribute(&COMMON_NAME, 0x04, b"bench-1"));
        assert_eq!(site(&certificate(&[binary])), Err(Unnamed::NotText));
        assert_eq!(
            site(&certificate(&[cn(&[0xff, 0xfe])])),
            Err(Unnamed::NotText)
        );
    }

    #[test]
    fn long_lengths_read_right() {
        let long = vec![b'a'; 300];
        let name = vec![b'b'; 200];
        let subject = [org(&long), cn(&name)];
        assert_eq!(site(&certificate(&subject)).unwrap().as_bytes(), name);
    }

    #[test]
    fn bad_der_is_malformed() {
        let good = certificate(&[cn(b"bench-1")]);
        let malformed = |bytes: &[u8]| matches!(site(bytes), Err(Unnamed::Malformed(_)));
        assert!(malformed(&good[..good.len() - 1]));
        assert!(malformed(&[good.clone(), vec![0]].concat()));
        assert!(malformed(b""));
        assert!(malformed(&der(SET, &good[2..])));
        let why = |bytes: &[u8]| match tlv(bytes) {
            Err(Unnamed::Malformed(what)) => what,
            other => panic!("{other:?}"),
        };
        assert_eq!(why(&[0x30, 0x80, 0x00, 0x00]), "an indefinite length");
        assert_eq!(
            why(&[0x30, 0x81, 0x05, 1, 2, 3, 4, 5]),
            "a length not in its shortest form"
        );
        assert_eq!(
            why(&[0x30, 0x82, 0x00, 0x05, 1, 2, 3, 4, 5]),
            "a length not in its shortest form"
        );
        assert_eq!(
            why(&[0x30, 0x83, 0x00, 0x00, 0x01, 0]),
            "a length over 64 KiB"
        );
        assert_eq!(why(&[0x3f, 0x01, 0x00]), "a high tag number");
    }

    #[test]
    fn a_name_in_a_long_form_length_is_refused_not_read() {
        // The common name's value with its length as 0x81 0x07, which BER
        // allows and DER doesn't: the name must not come out as bench-1.
        let mut value = vec![UTF8_STRING, 0x81, 0x07];
        value.extend_from_slice(b"bench-1");
        let pair = der(SEQUENCE, &cat(&[der(OID, &COMMON_NAME), value]));
        let bytes = certificate(&[der(SET, &pair)]);
        assert_eq!(
            site(&bytes),
            Err(Unnamed::Malformed("a length not in its shortest form"))
        );
    }

    proptest! {
        /// Whatever the bytes, it answers without panicking.
        #[test]
        fn any_bytes_get_an_answer(bytes in proptest::collection::vec(any::<u8>(), 0..600)) {
            let _ = site(&bytes);
        }

        /// Cutting a certificate anywhere leaves something it refuses.
        #[test]
        fn a_cut_certificate_is_refused(name in "[a-z0-9.-]{1,40}", cut in 0usize..400) {
            let good = certificate(&[cn(name.as_bytes())]);
            prop_assert_eq!(site(&good).unwrap(), name);
            let cut = cut % good.len();
            prop_assert!(site(&good[..cut]).is_err());
        }

        /// Flipping a byte never makes it read a different name than one
        /// the bytes actually hold.
        #[test]
        fn a_flipped_byte_never_invents_a_name(at in 0usize..400, bits in 1u8..=255) {
            let mut bytes = certificate(&[org(b"other"), cn(b"bench-1")]);
            let at = at % bytes.len();
            bytes[at] ^= bits;
            if let Ok(name) = site(&bytes) {
                let haystack = String::from_utf8_lossy(&bytes);
                prop_assert!(haystack.contains(&name), "{} not in the bytes", name);
            }
        }
    }
}

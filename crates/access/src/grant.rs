//! A grant: one operator, one site, one role, until a set time. The access
//! service records the request and its approval, and signs the operator's key
//! into a certificate whose key ID carries the grant, so a gateway can learn
//! everything about a session from the certificate sshd logs.
//!
//! The key ID reads `grant=SERIAL;site=SITE;role=ROLE;end=YYYYMMDDTHHMMSSZ`.
//! It's signed with the rest of the certificate, so the reaper can trust the
//! end time it names.

use std::fmt;

use governor_updater::time;

/// The shortest and longest grants (docs/remote-access.md: 1 hour to start,
/// 8 at most). The shortest is a second, for the drill.
pub const LONGEST_S: i64 = 8 * 3600;
pub const DEFAULT_S: i64 = 3600;

/// How much earlier than the request a certificate becomes valid, so a
/// gateway whose clock is a little behind the access service's still takes
/// it. The end isn't moved.
pub const SKEW_S: i64 = 60;

/// What a grant lets the operator do on the site's gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// A shell on the gateway, and no forwarding.
    Shell,
    /// One forward, to the PLC's Modbus TCP port, and no shell.
    Plc,
}

impl Role {
    pub const ALL: [Role; 2] = [Role::Shell, Role::Plc];

    pub fn name(self) -> &'static str {
        match self {
            Role::Shell => "shell",
            Role::Plc => "plc",
        }
    }

    pub fn parse(text: &str) -> Option<Role> {
        Role::ALL.into_iter().find(|r| r.name() == text)
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Whether `site` can be a site's name in a principal: letters, digits, `_`
/// and `-`, at most 63 of them. No `.`, which separates it from the role.
pub fn site_ok(site: &str) -> bool {
    !site.is_empty()
        && site.len() <= 63
        && !site.starts_with('-')
        && site
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The certificate principal a grant carries, which the gateway's
/// principals file maps to what the session may do.
pub fn principal(site: &str, role: Role) -> String {
    format!("{site}.{role}")
}

/// What a certificate's key ID says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyId {
    pub serial: u64,
    pub site: String,
    pub role: Role,
    /// When the grant ends, in seconds since 1970 (UTC).
    pub end: i64,
}

impl KeyId {
    pub fn format(&self) -> String {
        format!(
            "grant={};site={};role={};end={}",
            self.serial,
            self.site,
            self.role,
            basic_time(self.end)
        )
    }

    /// The key ID in exactly the form [`KeyId::format`] writes, or `None`.
    pub fn parse(text: &str) -> Option<KeyId> {
        let mut fields = text.split(';');
        let mut take = |name: &str| fields.next()?.strip_prefix(name)?.strip_prefix('=');
        let serial = take("grant")?;
        let site = take("site")?;
        let role = take("role")?;
        let end = take("end")?;
        if fields.next().is_some() {
            return None;
        }
        let serial = (!serial.starts_with('0') || serial == "0")
            .then(|| serial.parse().ok())
            .flatten()?;
        let id = KeyId {
            serial,
            site: site.into(),
            role: Role::parse(role)?,
            end: parse_basic_time(end)?,
        };
        (site_ok(site) && id.format() == text).then_some(id)
    }
}

/// `YYYYMMDDTHHMMSSZ`, the key ID's time.
pub fn basic_time(seconds: i64) -> String {
    time::format(seconds).replace(['-', ':'], "")
}

pub fn parse_basic_time(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if !(digits(0..8) && digits(9..15)) {
        return None;
    }
    let t = &text;
    time::parse(&format!(
        "{}-{}-{}T{}:{}:{}Z",
        &t[0..4],
        &t[4..6],
        &t[6..8],
        &t[9..11],
        &t[11..13],
        &t[13..15]
    ))
}

/// `YYYYMMDDHHMMSS`, as `ssh-keygen -V` takes a time when run with `TZ=UTC`.
/// OpenSSH 8.9 has no way to mark a time as UTC itself.
pub fn keygen_time(seconds: i64) -> String {
    basic_time(seconds).replace(['T', 'Z'], "")
}

/// A grant's length from `--length`: `90s`, `30m`, `2h`, or seconds alone.
pub fn parse_length(text: &str) -> Result<i64, String> {
    let (number, unit) = match text.char_indices().last() {
        Some((i, 's')) => (&text[..i], 1),
        Some((i, 'm')) => (&text[..i], 60),
        Some((i, 'h')) => (&text[..i], 3600),
        _ => (text, 1),
    };
    let seconds = number
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(|| format!("{text} isn't a length like 90s, 30m or 2h"))?;
    if seconds > LONGEST_S {
        return Err(format!("{text} is longer than a grant may be (8h)"));
    }
    Ok(seconds)
}

/// The public key types the access service signs: Ed25519 and ECDSA, in
/// software or on a hardware key. No RSA, so the fleet has one kind of key
/// to reason about (`ssh-keygen -t ed25519` makes one).
pub const KEY_TYPES: [&str; 5] = [
    "ssh-ed25519",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// The type and base64 of an OpenSSH public key line, if it's one the
/// access service signs. The comment, if any, is dropped.
pub fn public_key(line: &str) -> Option<(&str, &str)> {
    let mut parts = line.split_whitespace();
    let kind = parts.next()?;
    let data = parts.next()?;
    let base64 = |s: &str| {
        !s.is_empty()
            && s.len() < 4096
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
    };
    (KEY_TYPES.contains(&kind) && base64(data)).then_some((kind, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_id_reads_back_as_written() {
        let id = KeyId {
            serial: 7,
            site: "bench-1".into(),
            role: Role::Plc,
            end: time::parse("2026-12-06T23:00:00Z").unwrap(),
        };
        let text = id.format();
        assert_eq!(text, "grant=7;site=bench-1;role=plc;end=20261206T230000Z");
        assert_eq!(KeyId::parse(&text), Some(id));
    }

    #[test]
    fn a_key_id_in_any_other_form_is_not_a_grant() {
        for text in [
            "",
            "grant=7;site=bench-1;role=plc",
            "grant=7;site=bench-1;role=plc;end=20261206T230000Z;extra=1",
            "grant=07;site=bench-1;role=plc;end=20261206T230000Z",
            "grant=-7;site=bench-1;role=plc;end=20261206T230000Z",
            "grant=7;site=bench.1;role=plc;end=20261206T230000Z",
            "grant=7;site=bench-1;role=root;end=20261206T230000Z",
            "grant=7;site=bench-1;role=plc;end=2026-12-06T23:00:00Z",
            "grant=7;site=bench-1;role=plc;end=20261306T230000Z",
            "site=bench-1;grant=7;role=plc;end=20261206T230000Z",
            "grant=7; site=bench-1;role=plc;end=20261206T230000Z",
        ] {
            assert_eq!(KeyId::parse(text), None, "{text}");
        }
    }

    #[test]
    fn lengths_up_to_8_hours() {
        assert_eq!(parse_length("90s"), Ok(90));
        assert_eq!(parse_length("30m"), Ok(1800));
        assert_eq!(parse_length("8h"), Ok(LONGEST_S));
        assert_eq!(parse_length("20"), Ok(20));
        for bad in ["", "0s", "-1h", "9h", "28801", "1d", "h", "1.5h"] {
            assert!(parse_length(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sites_and_principals() {
        assert!(site_ok("bench-1"));
        assert!(site_ok("site_42"));
        for bad in ["", "bench.1", "-x", "a b", "é", &"x".repeat(64)] {
            assert!(!site_ok(bad), "{bad}");
        }
        assert_eq!(principal("bench-1", Role::Shell), "bench-1.shell");
    }

    #[test]
    fn keygen_takes_the_time_without_its_zone() {
        let t = time::parse("2026-12-06T23:00:00Z").unwrap();
        assert_eq!(keygen_time(t), "20261206230000");
        assert_eq!(parse_basic_time("20261206T230000Z"), Some(t));
    }

    #[test]
    fn only_the_key_types_it_signs() {
        assert_eq!(
            public_key("ssh-ed25519 AAAAC3Nza op@laptop"),
            Some(("ssh-ed25519", "AAAAC3Nza"))
        );
        assert_eq!(public_key("ssh-rsa AAAAB3Nza op@laptop"), None);
        assert_eq!(public_key("ssh-ed25519"), None);
        assert_eq!(public_key("ssh-ed25519 not\"base64"), None);
    }
}

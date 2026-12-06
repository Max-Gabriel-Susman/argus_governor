//! The one line of sshd's log the reaper acts on: a login accepted, with the
//! key it was accepted for. OpenSSH 8.9 logs it at `INFO`:
//!
//! ```text
//! Accepted publickey for USER from ADDRESS port PORT ssh2: ED25519-CERT SHA256:FP ID KEYID (serial N) CA ED25519 SHA256:CAFP
//! Accepted publickey for USER from ADDRESS port PORT ssh2: ED25519 SHA256:FP
//! ```
//!
//! The first is a certificate; the second a plain key, which the gateway's
//! sshd never accepts (`AuthorizedKeysFile none`), so the reaper ends one at
//! once if it ever appears.

/// What sshd accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Accepted {
    pub user: String,
    pub address: String,
    pub port: u16,
    pub key: AcceptedKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcceptedKey {
    Certificate {
        /// The fingerprint of the certificate's key, `SHA256:` and base64.
        key: String,
        /// The certificate's key ID, as sshd logged it.
        id: String,
        serial: u64,
        /// The fingerprint of the CA that signed it.
        ca: String,
    },
    Plain {
        key: String,
    },
}

/// The line as [`Accepted`], or `None` if it's any other line. A trailing
/// carriage return, which sshd writes with `-E`, is ignored, and so is
/// anything before the message, such as the journal's or syslog's time and
/// process (`journalctl -o cat` and `sshd -E` write none).
pub fn accepted(line: &str) -> Option<Accepted> {
    const START: &str = "Accepted publickey for ";
    let line = line.trim_end_matches(['\r', '\n']);
    let rest = &line[line.find(START)? + START.len()..];
    let (user, rest) = rest.split_once(" from ")?;
    let (address, rest) = rest.split_once(" port ")?;
    let (port, rest) = rest.split_once(" ssh2: ")?;
    let port = port.parse().ok()?;
    let (kind, rest) = rest.split_once(' ')?;
    let key = if kind.ends_with("-CERT") {
        let (key, rest) = rest.split_once(" ID ")?;
        // The key ID is the operator's to choose in general, so it's taken
        // up to the last " (serial ", which sshd writes after it.
        let at = rest.rfind(" (serial ")?;
        let id = &rest[..at];
        let (serial, rest) = rest[at + " (serial ".len()..].split_once(") CA ")?;
        let (_, ca) = rest.split_once(' ')?;
        AcceptedKey::Certificate {
            key: fingerprint(key)?.into(),
            id: id.into(),
            serial: serial.parse().ok()?,
            ca: fingerprint(ca)?.into(),
        }
    } else {
        AcceptedKey::Plain {
            key: fingerprint(rest)?.into(),
        }
    };
    Some(Accepted {
        user: user.into(),
        address: address.into(),
        port,
        key,
    })
}

fn fingerprint(text: &str) -> Option<&str> {
    let digest = text.strip_prefix("SHA256:")?;
    (!digest.is_empty()
        && digest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/'))
    .then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lines from OpenSSH 8.9p1 (Ubuntu 22.04), logging with -E.
    const CERT: &str = "Accepted publickey for root from 127.0.0.1 port 41594 ssh2: ED25519-CERT SHA256:hm3uod7D1edbGs37E1PJdfJIeEFYJBqZC9hbUYgUngk ID grant=8;site=bench-1;role=plc;end=20261206T230000Z (serial 8) CA ED25519 SHA256:OZiHrMOTtWnulAMqGBSBSV6qI3eyRyjBKTE/MJSVV7w\r";
    const PLAIN: &str = "Accepted publickey for root from 127.0.0.1 port 34604 ssh2: ED25519 SHA256:jNK0ksPWpDT69gHxt9r138rMWcFmf0+zcnJ8BUmTFG4";

    #[test]
    fn a_certificate_login() {
        assert_eq!(
            accepted(CERT),
            Some(Accepted {
                user: "root".into(),
                address: "127.0.0.1".into(),
                port: 41594,
                key: AcceptedKey::Certificate {
                    key: "SHA256:hm3uod7D1edbGs37E1PJdfJIeEFYJBqZC9hbUYgUngk".into(),
                    id: "grant=8;site=bench-1;role=plc;end=20261206T230000Z".into(),
                    serial: 8,
                    ca: "SHA256:OZiHrMOTtWnulAMqGBSBSV6qI3eyRyjBKTE/MJSVV7w".into(),
                },
            })
        );
    }

    #[test]
    fn a_plain_key_login() {
        let a = accepted(PLAIN).unwrap();
        assert_eq!(a.port, 34604);
        assert_eq!(
            a.key,
            AcceptedKey::Plain {
                key: "SHA256:jNK0ksPWpDT69gHxt9r138rMWcFmf0+zcnJ8BUmTFG4".into()
            }
        );
    }

    #[test]
    fn a_line_with_the_journals_prefix() {
        let line = format!("Dec 06 19:02:11 argus-edge sshd[4242]: {PLAIN}");
        assert_eq!(accepted(&line), accepted(PLAIN));
    }

    #[test]
    fn a_key_id_with_spaces_and_parentheses_is_kept_whole() {
        let line = CERT.replace(
            "grant=8;site=bench-1;role=plc;end=20261206T230000Z",
            "odd (serial 3) id",
        );
        match accepted(&line).unwrap().key {
            AcceptedKey::Certificate { id, serial, .. } => {
                assert_eq!(id, "odd (serial 3) id");
                assert_eq!(serial, 8);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn other_lines_are_nothing() {
        for line in [
            "",
            "Failed publickey for root from 127.0.0.1 port 34604 ssh2: ED25519 SHA256:jNK0",
            "Postponed publickey for root from 127.0.0.1 port 58158 ssh2 [preauth]",
            "Accepted certificate ID \"grant=7\" (serial 7) signed by ED25519 CA SHA256:x via /ca.pub",
            "Accepted publickey for root from 127.0.0.1 port 99999 ssh2: ED25519 SHA256:x",
            "Accepted publickey for root from 127.0.0.1 port 1 ssh2: ED25519-CERT SHA256:x ID y (serial z) CA ED25519 SHA256:c",
        ] {
            assert_eq!(accepted(line), None, "{line}");
        }
    }
}

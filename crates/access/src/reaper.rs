//! The reaper's rules, with no I/O: which sessions to end, and when.
//!
//! OpenSSH 8.9 checks a certificate when a session starts and never again,
//! so the reaper follows sshd's log. For each login it's told about, it
//! keeps the connection and the grant's end, read from the certificate's key
//! ID. A session ends when its grant does, when the revocation list names
//! its certificate, or at once if the login wasn't for a grant at all (a
//! plain key, or a certificate whose key ID isn't one the access service
//! writes). Each session is ended once: the layer around this finds the
//! sshd processes that hold the connection and signals them.

use crate::grant::KeyId;
use crate::krl::{Certificate, Krl};
use crate::sshd_log::{Accepted, AcceptedKey};

/// A connection to the gateway's sshd, by the operator's end of it, as sshd
/// logs it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Conn {
    pub address: String,
    pub port: u16,
}

/// Why a session was ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Its grant ran out.
    Expired,
    /// The revocation list names its certificate or its key.
    Revoked,
    /// It wasn't a grant: a plain key, or a key ID in another form.
    NotAGrant,
}

impl Why {
    pub fn name(self) -> &'static str {
        match self {
            Why::Expired => "expired",
            Why::Revoked => "revoked",
            Why::NotAGrant => "not a grant",
        }
    }
}

/// A session to end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct End {
    pub conn: Conn,
    pub why: Why,
    /// The key ID, or the key's fingerprint for a plain key, for the log.
    pub id: String,
}

#[derive(Clone, Debug)]
struct Session {
    conn: Conn,
    key: String,
    id: String,
    serial: u64,
    ca: String,
    end: i64,
}

impl Session {
    fn revoked(&self, krl: &Krl) -> bool {
        krl.revokes(Certificate {
            key: &self.key,
            id: &self.id,
            serial: self.serial,
            ca: &self.ca,
        })
    }
}

/// The sessions the reaper is watching.
#[derive(Clone, Debug, Default)]
pub struct Reaper {
    sessions: Vec<Session>,
}

impl Reaper {
    pub fn new() -> Reaper {
        Reaper::default()
    }

    /// sshd accepted a login at `now`. Returns the session's end if it's to
    /// end at once; otherwise the reaper watches it. A login on a connection
    /// it already watches replaces that session: the old one's port was
    /// given to a new connection, so the old one is gone.
    pub fn accepted(&mut self, login: &Accepted, now: i64, krl: Option<&Krl>) -> Option<End> {
        let conn = Conn {
            address: login.address.clone(),
            port: login.port,
        };
        self.gone(&conn);
        let (key, id, serial, ca) = match &login.key {
            AcceptedKey::Plain { key } => {
                return Some(End {
                    conn,
                    why: Why::NotAGrant,
                    id: key.clone(),
                });
            }
            AcceptedKey::Certificate {
                key,
                id,
                serial,
                ca,
            } => (key, id, *serial, ca),
        };
        let Some(grant) = KeyId::parse(id).filter(|g| g.serial == serial) else {
            return Some(End {
                conn,
                why: Why::NotAGrant,
                id: id.clone(),
            });
        };
        let session = Session {
            conn,
            key: key.clone(),
            id: id.clone(),
            serial,
            ca: ca.clone(),
            end: grant.end,
        };
        if let Some(why) = due(&session, now, krl) {
            return Some(End {
                conn: session.conn,
                why,
                id: session.id,
            });
        }
        self.sessions.push(session);
        None
    }

    /// The sessions to end at `now`, each once: they're dropped as they're
    /// returned. Revocation is checked first, so a revoked session that has
    /// also expired is logged as revoked.
    pub fn tick(&mut self, now: i64, krl: Option<&Krl>) -> Vec<End> {
        let mut ends = Vec::new();
        self.sessions.retain(|s| match due(s, now, krl) {
            Some(why) => {
                ends.push(End {
                    conn: s.conn.clone(),
                    why,
                    id: s.id.clone(),
                });
                false
            }
            None => true,
        });
        ends
    }

    /// The connection closed on its own.
    pub fn gone(&mut self, conn: &Conn) {
        self.sessions.retain(|s| &s.conn != conn);
    }

    /// When the next session's grant ends: the latest the reaper may sleep
    /// until, if the revocation list doesn't change first.
    pub fn deadline(&self) -> Option<i64> {
        self.sessions.iter().map(|s| s.end).min()
    }

    /// The connections being watched.
    pub fn conns(&self) -> impl Iterator<Item = &Conn> {
        self.sessions.iter().map(|s| &s.conn)
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }
}

fn due(session: &Session, now: i64, krl: Option<&Krl>) -> Option<Why> {
    if krl.is_some_and(|k| session.revoked(k)) {
        Some(Why::Revoked)
    } else if now >= session.end {
        Some(Why::Expired)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grant::Role;
    use crate::krl::CertSection;
    use proptest::prelude::*;

    const CA: &str = "SHA256:ca";

    fn login(port: u16, serial: u64, end: i64) -> Accepted {
        let id = KeyId {
            serial,
            site: "bench-1".into(),
            role: Role::Plc,
            end,
        };
        Accepted {
            user: "operator".into(),
            address: "127.0.0.1".into(),
            port,
            key: AcceptedKey::Certificate {
                key: format!("SHA256:key{serial}"),
                id: id.format(),
                serial,
                ca: CA.into(),
            },
        }
    }

    fn conn(port: u16) -> Conn {
        Conn {
            address: "127.0.0.1".into(),
            port,
        }
    }

    fn revoking(serial: u64) -> Krl {
        Krl {
            certificates: vec![CertSection {
                ca: Some(CA.into()),
                serials: vec![(serial, serial)],
                key_ids: vec![],
            }],
            ..Krl::default()
        }
    }

    #[test]
    fn a_session_ends_when_its_grant_does() {
        let mut r = Reaper::new();
        assert_eq!(r.accepted(&login(40000, 7, 1000), 900, None), None);
        assert_eq!(r.deadline(), Some(1000));
        assert!(r.tick(999, None).is_empty());
        let ends = r.tick(1000, None);
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0].conn, conn(40000));
        assert_eq!(ends[0].why, Why::Expired);
        assert!(r.tick(2000, None).is_empty(), "ended once");
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn a_revoked_certificate_ends_its_session_before_its_grant_does() {
        let mut r = Reaper::new();
        r.accepted(&login(40000, 7, 1000), 900, None);
        r.accepted(&login(40001, 8, 1000), 900, None);
        let ends = r.tick(901, Some(&revoking(7)));
        assert_eq!(ends.len(), 1);
        assert_eq!((ends[0].conn.port, ends[0].why), (40000, Why::Revoked));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn a_revoked_certificate_that_logs_in_is_ended_at_once() {
        let mut r = Reaper::new();
        let end = r.accepted(&login(40000, 7, 1000), 900, Some(&revoking(7)));
        assert_eq!(end.map(|e| e.why), Some(Why::Revoked));
        assert!(r.is_empty());
    }

    #[test]
    fn a_login_after_its_grant_is_ended_at_once() {
        let mut r = Reaper::new();
        let end = r.accepted(&login(40000, 7, 1000), 1000, None);
        assert_eq!(end.map(|e| e.why), Some(Why::Expired));
    }

    #[test]
    fn a_plain_key_or_a_foreign_key_id_is_not_a_grant() {
        let mut r = Reaper::new();
        let plain = Accepted {
            key: AcceptedKey::Plain {
                key: "SHA256:plain".into(),
            },
            ..login(40000, 7, 1000)
        };
        let end = r.accepted(&plain, 900, None).unwrap();
        assert_eq!((end.why, end.id.as_str()), (Why::NotAGrant, "SHA256:plain"));

        let mut foreign = login(40001, 7, 1000);
        if let AcceptedKey::Certificate { id, .. } = &mut foreign.key {
            *id = "laptop".into();
        }
        assert_eq!(
            r.accepted(&foreign, 900, None).map(|e| e.why),
            Some(Why::NotAGrant)
        );

        // The key ID's serial has to be the certificate's.
        let mut mismatched = login(40002, 7, 1000);
        if let AcceptedKey::Certificate { serial, .. } = &mut mismatched.key {
            *serial = 8;
        }
        assert_eq!(
            r.accepted(&mismatched, 900, None).map(|e| e.why),
            Some(Why::NotAGrant)
        );
        assert!(r.is_empty());
    }

    #[test]
    fn a_closed_connection_is_forgotten() {
        let mut r = Reaper::new();
        r.accepted(&login(40000, 7, 1000), 900, None);
        r.gone(&conn(40000));
        assert!(r.tick(1000, None).is_empty());
    }

    #[test]
    fn a_new_login_on_the_same_port_replaces_the_old_session() {
        let mut r = Reaper::new();
        r.accepted(&login(40000, 7, 1000), 900, None);
        r.accepted(&login(40000, 8, 2000), 950, None);
        assert_eq!(r.len(), 1);
        assert!(r.tick(1000, None).is_empty());
        assert_eq!(r.tick(2000, None).len(), 1);
    }

    #[derive(Clone, Debug)]
    enum Step {
        Login { port: u16, serial: u64, length: i64 },
        Close { port: u16 },
        Revoke { serial: u64 },
        Wait { seconds: i64 },
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (0u16..6, 1u64..8, -5i64..200).prop_map(|(port, serial, length)| Step::Login {
                port,
                serial,
                length
            }),
            (0u16..6).prop_map(|port| Step::Close { port }),
            (1u64..8).prop_map(|serial| Step::Revoke { serial }),
            (0i64..120).prop_map(|seconds| Step::Wait { seconds }),
        ]
    }

    proptest! {
        // Against a model of what's open: after every tick, no open session
        // has outlived its grant or is revoked; each one ended was open, is
        // ended once, and for a reason that holds; and none ends early.
        #[test]
        fn no_session_outlives_its_grant_and_each_ends_once(
            steps in proptest::collection::vec(step(), 1..80)
        ) {
            let mut r = Reaper::new();
            let mut now = 1_000_000i64;
            let mut revoked: Vec<u64> = Vec::new();
            // The model: port to (serial, end).
            let mut open: std::collections::BTreeMap<u16, (u64, i64)> = Default::default();
            let krl_of = |revoked: &[u64]| Krl {
                certificates: vec![CertSection {
                    ca: Some(CA.into()),
                    serials: revoked.iter().map(|&s| (s, s)).collect(),
                    key_ids: vec![],
                }],
                ..Krl::default()
            };
            for step in steps {
                let krl = krl_of(&revoked);
                match step {
                    Step::Login { port, serial, length } => {
                        let end = now + length;
                        let ended = r.accepted(&login(port, serial, end), now, Some(&krl));
                        open.remove(&port);
                        match ended {
                            Some(e) => {
                                prop_assert_eq!(e.conn.port, port);
                                let revoked_now = revoked.contains(&serial);
                                prop_assert!(revoked_now || now >= end);
                                prop_assert_eq!(e.why, if revoked_now { Why::Revoked } else { Why::Expired });
                            }
                            None => {
                                prop_assert!(!revoked.contains(&serial) && now < end);
                                open.insert(port, (serial, end));
                            }
                        }
                    }
                    Step::Close { port } => {
                        r.gone(&conn(port));
                        open.remove(&port);
                    }
                    Step::Revoke { serial } => revoked.push(serial),
                    Step::Wait { seconds } => now += seconds,
                }
                let krl = krl_of(&revoked);
                for e in r.tick(now, Some(&krl)) {
                    let model = open.remove(&e.conn.port);
                    prop_assert!(model.is_some(), "ended a session that wasn't open, or twice");
                    let (serial, end) = model.unwrap();
                    let revoked_now = revoked.contains(&serial);
                    prop_assert!(revoked_now || now >= end, "ended a session early");
                    prop_assert_eq!(e.why, if revoked_now { Why::Revoked } else { Why::Expired });
                }
                for &(serial, end) in open.values() {
                    prop_assert!(now < end, "a session outlived its grant");
                    prop_assert!(!revoked.contains(&serial), "a revoked session is still open");
                }
                prop_assert_eq!(r.len(), open.len());
                if let Some(deadline) = r.deadline() {
                    prop_assert_eq!(Some(deadline), open.values().map(|v| v.1).min());
                }
            }
        }
    }
}

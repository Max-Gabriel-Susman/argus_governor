//! The access service's record: one JSON line per event, appended to
//! `grants.jsonl` and never rewritten. A request, its approval and any
//! revocation are separate events, so the record shows who asked, who
//! approved and when, and who revoked. Everything else (the next serial,
//! what's open, what the revocation list holds) is folded from it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::grant::{self, Role};

/// One line of the record. Times are RFC 3339 in UTC, as the update
/// metadata writes them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Event {
    Request {
        serial: u64,
        at: String,
        requester: String,
        site: String,
        role: String,
        length_s: i64,
        /// The operator's public key, type and base64.
        key: String,
        reason: String,
    },
    Approve {
        serial: u64,
        at: String,
        approver: String,
        /// The certificate's validity: from a little before the approval
        /// (grant::SKEW_S), to the grant's end.
        valid_after: String,
        end: String,
    },
    Revoke {
        serial: u64,
        at: String,
        by: String,
        reason: String,
    },
    /// A key revoked whole, whatever certificates carry it: a lost laptop.
    RevokeKey {
        at: String,
        by: String,
        key: String,
        reason: String,
    },
}

/// A grant, as the record has it so far.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub serial: u64,
    pub requested: i64,
    pub requester: String,
    pub site: String,
    pub role: Role,
    pub length_s: i64,
    pub key: String,
    pub reason: String,
    pub approval: Option<Approval>,
    pub revocation: Option<Revocation>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approval {
    pub at: i64,
    pub approver: String,
    pub valid_after: i64,
    pub end: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revocation {
    pub at: i64,
    pub by: String,
    pub reason: String,
}

/// Where a grant stands at a given time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Requested,
    Active,
    Ended,
    Revoked,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Requested => "requested",
            State::Active => "active",
            State::Ended => "ended",
            State::Revoked => "revoked",
        }
    }
}

impl Grant {
    pub fn state(&self, now: i64) -> State {
        match (&self.approval, &self.revocation) {
            (_, Some(_)) => State::Revoked,
            (None, None) => State::Requested,
            (Some(a), None) if now < a.end => State::Active,
            (Some(_), None) => State::Ended,
        }
    }
}

/// The record, folded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ledger {
    pub grants: BTreeMap<u64, Grant>,
    /// Keys revoked whole, type and base64, with when.
    pub revoked_keys: Vec<(String, i64)>,
}

/// Why the record doesn't fold: the line, counted from 1, and what's wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Broken {
    pub line: usize,
    pub what: String,
}

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "grants.jsonl line {}: {}", self.line, self.what)
    }
}

impl Ledger {
    /// The record read from its text. Every line has to make sense after
    /// the ones before it: serials go up by one, an approval or a
    /// revocation names a request that's there, nothing is approved twice
    /// or after it's revoked, and times don't go backwards.
    pub fn fold(text: &str) -> Result<Ledger, Broken> {
        let mut ledger = Ledger::default();
        let mut last = i64::MIN;
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let broken = |what: String| Broken { line: i + 1, what };
            let event: Event = serde_json::from_str(line).map_err(|e| broken(e.to_string()))?;
            let at = ledger.apply(event).map_err(broken)?;
            if at < last {
                return Err(broken("goes back in time".into()));
            }
            last = at;
        }
        Ok(ledger)
    }

    /// Applies one event, returning its time, or why it can't follow the
    /// record so far.
    pub fn apply(&mut self, event: Event) -> Result<i64, String> {
        let time = |text: &str| {
            governor_updater::time::parse(text).ok_or_else(|| format!("{text} isn't a time"))
        };
        match event {
            Event::Request {
                serial,
                at,
                requester,
                site,
                role,
                length_s,
                key,
                reason,
            } => {
                if serial != self.next_serial() {
                    return Err(format!(
                        "request {serial}, where {} was next",
                        self.next_serial()
                    ));
                }
                let role = Role::parse(&role).ok_or_else(|| format!("no role {role}"))?;
                if !grant::site_ok(&site) {
                    return Err(format!("{site:?} isn't a site's name"));
                }
                if !(1..=grant::LONGEST_S).contains(&length_s) {
                    return Err(format!("a grant of {length_s} s"));
                }
                if grant::public_key(&key).is_none() {
                    return Err("a key the access service doesn't sign".into());
                }
                let at = time(&at)?;
                self.grants.insert(
                    serial,
                    Grant {
                        serial,
                        requested: at,
                        requester,
                        site,
                        role,
                        length_s,
                        key,
                        reason,
                        approval: None,
                        revocation: None,
                    },
                );
                Ok(at)
            }
            Event::Approve {
                serial,
                at,
                approver,
                valid_after,
                end,
            } => {
                let at = time(&at)?;
                let (valid_after, end) = (time(&valid_after)?, time(&end)?);
                let grant = self
                    .grants
                    .get_mut(&serial)
                    .ok_or_else(|| format!("approves {serial}, which wasn't requested"))?;
                if grant.approval.is_some() {
                    return Err(format!("approves {serial} again"));
                }
                if grant.revocation.is_some() {
                    return Err(format!("approves {serial} after it was revoked"));
                }
                if end - at != grant.length_s || valid_after != at - grant::SKEW_S {
                    return Err(format!("approves {serial} for other times than it asked"));
                }
                grant.approval = Some(Approval {
                    at,
                    approver,
                    valid_after,
                    end,
                });
                Ok(at)
            }
            Event::Revoke {
                serial,
                at,
                by,
                reason,
            } => {
                let at = time(&at)?;
                let grant = self
                    .grants
                    .get_mut(&serial)
                    .ok_or_else(|| format!("revokes {serial}, which wasn't requested"))?;
                if grant.revocation.is_some() {
                    return Err(format!("revokes {serial} again"));
                }
                grant.revocation = Some(Revocation { at, by, reason });
                Ok(at)
            }
            Event::RevokeKey { at, key, .. } => {
                let at = time(&at)?;
                let (kind, data) = grant::public_key(&key).ok_or("revokes a key it can't read")?;
                let key = format!("{kind} {data}");
                if self.revoked_keys.iter().any(|(k, _)| *k == key) {
                    return Err("revokes a key again".into());
                }
                self.revoked_keys.push((key, at));
                Ok(at)
            }
        }
    }

    pub fn next_serial(&self) -> u64 {
        self.grants.keys().next_back().map_or(1, |s| s + 1)
    }

    /// The revocation list's specification, for `ssh-keygen -k -s CA`: a
    /// line per revoked serial, then a line per revoked key. Every revoked
    /// serial stays listed, even after its certificate expired: a list is
    /// small, and a clock set back would otherwise bring one back.
    pub fn krl_spec(&self) -> String {
        let mut spec = String::new();
        for grant in self.grants.values() {
            if grant.revocation.is_some() && grant.approval.is_some() {
                spec.push_str(&format!("serial: {}\n", grant.serial));
            }
        }
        for (key, _) in &self.revoked_keys {
            spec.push_str(&format!("key: {key}\n"));
        }
        spec
    }
}

/// An event as its line in the record, with the newline.
pub fn line(event: &Event) -> String {
    let mut text = serde_json::to_string(event).expect("events serialize");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use governor_updater::time;
    use proptest::prelude::*;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeFakeFake";

    fn t(seconds: i64) -> String {
        time::format(1_796_000_000 + seconds)
    }

    fn request(serial: u64, at: i64) -> Event {
        Event::Request {
            serial,
            at: t(at),
            requester: "gabe".into(),
            site: "bench-1".into(),
            role: "plc".into(),
            length_s: 3600,
            key: KEY.into(),
            reason: "drill".into(),
        }
    }

    fn approve(serial: u64, at: i64) -> Event {
        Event::Approve {
            serial,
            at: t(at),
            approver: "gabe".into(),
            valid_after: t(at - grant::SKEW_S),
            end: t(at + 3600),
        }
    }

    fn revoke(serial: u64, at: i64) -> Event {
        Event::Revoke {
            serial,
            at: t(at),
            by: "gabe".into(),
            reason: "lost laptop".into(),
        }
    }

    fn record(events: &[Event]) -> String {
        events.iter().map(line).collect()
    }

    #[test]
    fn a_grant_goes_from_requested_to_active_to_ended() {
        let ledger = Ledger::fold(&record(&[request(1, 0), approve(1, 10)])).unwrap();
        let g = &ledger.grants[&1];
        let base = 1_796_000_000;
        assert_eq!(g.state(base + 5), State::Active);
        assert_eq!(g.state(base + 10 + 3599), State::Active);
        assert_eq!(g.state(base + 10 + 3600), State::Ended);
        assert_eq!(ledger.next_serial(), 2);
        assert_eq!(ledger.krl_spec(), "");
    }

    #[test]
    fn revoked_serials_and_keys_make_the_list() {
        let ledger = Ledger::fold(&record(&[
            request(1, 0),
            approve(1, 1),
            request(2, 2),
            revoke(2, 3),
            revoke(1, 4),
            Event::RevokeKey {
                at: t(5),
                by: "gabe".into(),
                key: format!("{KEY} op@laptop"),
                reason: "lost laptop".into(),
            },
        ]))
        .unwrap();
        // 2 was never approved, so no certificate carries its serial.
        assert_eq!(ledger.krl_spec(), format!("serial: 1\nkey: {KEY}\n"));
        assert_eq!(ledger.grants[&2].state(0), State::Revoked);
    }

    #[test]
    fn a_record_that_doesnt_follow_on_is_refused() {
        let cases: Vec<(Vec<Event>, usize)> = vec![
            (vec![request(2, 0)], 1),
            (vec![request(1, 0), request(1, 1)], 2),
            (vec![approve(1, 0)], 1),
            (vec![request(1, 0), approve(1, 1), approve(1, 2)], 3),
            (vec![request(1, 0), revoke(1, 1), approve(1, 2)], 3),
            (vec![request(1, 0), revoke(1, 1), revoke(1, 2)], 3),
            (vec![request(1, 10), approve(1, 5)], 2),
        ];
        for (events, at) in cases {
            let err = Ledger::fold(&record(&events)).unwrap_err();
            assert_eq!(err.line, at, "{events:?}: {err}");
        }
        let mut long = approve(1, 1);
        if let Event::Approve { end, .. } = &mut long {
            *end = t(1 + 7200);
        }
        assert!(Ledger::fold(&record(&[request(1, 0), long])).is_err());
        assert!(Ledger::fold("{\"event\":\"request\"}\n").is_err());
        assert!(Ledger::fold("not json\n").is_err());
    }

    proptest! {
        // Any record the service could write folds, and folds to the same
        // ledger as applying its events one at a time.
        #[test]
        fn what_it_writes_it_reads(ops in proptest::collection::vec(0u8..3, 0..40)) {
            let mut ledger = Ledger::default();
            let mut events = Vec::new();
            let mut now = 0;
            for op in ops {
                now += 1;
                let open: Vec<u64> = ledger.grants.values()
                    .filter(|g| g.revocation.is_none())
                    .map(|g| g.serial).collect();
                let event = match (op, open.first(), open.last()) {
                    (1, Some(&s), _) if ledger.grants[&s].approval.is_none() => approve(s, now),
                    (2, _, Some(&s)) => revoke(s, now),
                    _ => request(ledger.next_serial(), now),
                };
                ledger.apply(event.clone()).unwrap();
                events.push(event);
            }
            prop_assert_eq!(Ledger::fold(&record(&events)).unwrap(), ledger);
        }
    }
}

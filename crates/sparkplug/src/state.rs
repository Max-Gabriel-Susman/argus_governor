//! The primary host's STATE message, Sparkplug 3.0's JSON payload on
//! `spBv1.0/STATE/<host id>`: `{"online": true, "timestamp": 1764500000000}`.
//!
//! The host publishes it retained, online when it connects and offline as
//! its MQTT will, so a node that subscribes always learns the host's last
//! word at once. The timestamp is the host's own (milliseconds since the
//! Unix epoch), and it is what lets a node ignore an old message that
//! arrives after a newer one.

use serde::{Deserialize, Serialize};

/// Other fields are ignored, the way unknown protobuf fields are, so a host
/// that adds one is still understood.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub online: bool,
    pub timestamp: u64,
}

impl State {
    pub fn encode(&self) -> Vec<u8> {
        // A struct of a bool and an integer always serializes.
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Reads a STATE payload. Both fields must be there.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_is_json_with_online_and_a_timestamp() {
        let state = State {
            online: true,
            timestamp: 1_764_500_000_000,
        };
        assert_eq!(
            state.encode(),
            br#"{"online":true,"timestamp":1764500000000}"#
        );
        assert_eq!(
            State::decode(br#" { "timestamp" : 5, "online" : false } "#),
            Some(State {
                online: false,
                timestamp: 5
            })
        );
    }

    #[test]
    fn a_state_payload_missing_a_field_or_of_the_wrong_type_is_not_read() {
        for bad in [
            &b""[..],
            b"{}",
            br#"{"online":true}"#,
            br#"{"timestamp":5}"#,
            br#"{"online":"true","timestamp":5}"#,
            br#"{"online":true,"timestamp":-5}"#,
            br#"{"online":true,"timestamp":5.5}"#,
            b"ONLINE",
            b"\xff",
        ] {
            assert_eq!(State::decode(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn other_fields_in_a_state_payload_are_ignored() {
        assert_eq!(
            State::decode(br#"{"online":true,"timestamp":5,"extra":[1]}"#),
            Some(State {
                online: true,
                timestamp: 5
            })
        );
    }
}

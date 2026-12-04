//! Arbitrary bytes as the start of an MQTT 3.1.1 stream, decoded under the
//! client's default limit. Decoding may not panic, may not claim more bytes
//! than it was given, and a packet it reads must encode, then read back as
//! itself from exactly the bytes encoded.
#![no_main]

use governor_mqtt::packet::Packet;
use libfuzzer_sys::fuzz_target;

/// The client's default limit on an incoming packet (`max_incoming`).
const LIMIT: usize = 1 << 20;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(Some((packet, used))) = Packet::decode(bytes, LIMIT) {
        assert!(used <= bytes.len());
        let encoded = packet.to_bytes().expect("a packet read back encodes");
        assert_eq!(
            Packet::decode(&encoded, LIMIT),
            Ok(Some((packet, encoded.len())))
        );
    }
});

//! Arbitrary bytes as a Sparkplug B payload. Decoding may not panic, and a
//! payload it reads must read back as itself once encoded. The bytes
//! themselves needn't come back: the codec skips fields it doesn't use, and
//! protobuf allows more than one encoding of a value.
#![no_main]

use governor_sparkplug::codec::Payload;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(payload) = Payload::decode(bytes) {
        let encoded = payload.encode();
        assert_eq!(Payload::decode(&encoded), Ok(payload));
    }
});

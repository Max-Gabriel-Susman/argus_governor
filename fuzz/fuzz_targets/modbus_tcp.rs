//! Arbitrary bytes as a Modbus TCP frame, read as a request and as a
//! response. Neither may panic, and a frame either one reads must encode back
//! to exactly its bytes: the decoders take only whole frames, so nothing in a
//! frame they accept is left over or read loosely.
#![no_main]

use governor_modbus::tcp;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|frame: &[u8]| {
    let mut buf = [0u8; tcp::MAX_ADU];
    if let Ok((header, request)) = tcp::decode_request(frame) {
        let n = tcp::encode(&mut buf, header, &request).expect("a request read back encodes");
        assert_eq!(&buf[..n], frame, "{request:?}");
    }
    if let Ok((header, response)) = tcp::decode_response(frame) {
        let n = tcp::encode(&mut buf, header, &response).expect("a response read back encodes");
        assert_eq!(&buf[..n], frame, "{response:?}");
    }
});

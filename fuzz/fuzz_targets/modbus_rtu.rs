//! Arbitrary bytes as a Modbus RTU frame: its CRC checked and split off, the
//! PDU read as a request and as a response, and the lengths a reader would
//! work out from its first bytes. Nothing may panic. A frame read as either
//! must encode back to exactly its bytes, and the length its first bytes
//! give must be the frame's own.
#![no_main]

use governor_modbus::rtu::{self, Length};
use governor_modbus::{Request, Response};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|frame: &[u8]| {
    let request_length = rtu::request_length(frame);
    let response_length = rtu::response_length(frame);
    let Ok((address, pdu)) = rtu::split(frame) else {
        return;
    };
    let mut buf = [0u8; rtu::MAX_ADU];
    if let Ok(request) = Request::decode(pdu) {
        let n = rtu::encode(&mut buf, address, &request).expect("a request read back encodes");
        assert_eq!(&buf[..n], frame, "{request:?}");
        assert_eq!(request_length, Ok(Length::Is(frame.len())), "{request:?}");
    }
    if let Ok(response) = Response::decode(pdu) {
        let n = rtu::encode(&mut buf, address, &response).expect("a response read back encodes");
        assert_eq!(&buf[..n], frame, "{response:?}");
        assert_eq!(response_length, Ok(Length::Is(frame.len())), "{response:?}");
    }
});

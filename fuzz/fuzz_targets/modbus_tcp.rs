//! Arbitrary bytes as a Modbus TCP frame, read as a request and as a
//! response. Neither may panic, and a frame either one reads must encode back
//! to exactly its bytes: the decoders take only whole frames, so nothing in a
//! frame they accept is left over or read loosely. The same bytes also go
//! through a stream (tcp::Stream) in pieces, which may not panic either,
//! and each frame it gives must be one that split reads the same.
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
    let step = usize::from(frame.first().copied().unwrap_or(1).max(1));
    let mut stream = tcp::Stream::new();
    for piece in frame.chunks(step) {
        let mut rest = piece;
        loop {
            let n = stream.push(rest);
            rest = &rest[n..];
            match stream.frame() {
                Some(Ok((header, pdu))) => {
                    let mut whole = [0u8; tcp::MAX_ADU];
                    whole[..2].copy_from_slice(&header.transaction.to_be_bytes());
                    whole[4..6].copy_from_slice(&(pdu.len() as u16 + 1).to_be_bytes());
                    whole[6] = header.unit;
                    whole[7..7 + pdu.len()].copy_from_slice(pdu);
                    assert_eq!(
                        tcp::split(&whole[..7 + pdu.len()]),
                        Ok((header, pdu)),
                        "a frame from the stream"
                    );
                }
                Some(Err(_)) => return,
                None => {}
            }
            if rest.is_empty() {
                break;
            }
        }
    }
});

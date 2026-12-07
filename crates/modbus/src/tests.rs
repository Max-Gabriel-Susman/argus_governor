//! Each frame against bytes worked out from the specifications' examples
//! and field layouts, the limits, and property tests: round trips, and
//! arbitrary bytes never panicking.

use std::string::ToString;
use std::vec;
use std::vec::Vec;

use proptest::prelude::*;

use crate::rtu::{self, Length};
use crate::tcp::{self, Header};
use crate::*;

fn pdu(message: &impl Pdu) -> Vec<u8> {
    let mut buf = [0; MAX_PDU];
    let n = message.encode(&mut buf).unwrap();
    buf[..n].to_vec()
}

// The application protocol specification's examples (section 6.3, 6.6 and
// 6.12): read registers 108 to 110; write 3 to register 2; write 0x000A and
// 0x0102 to registers 2 and 3. Its addresses count from 0 on the wire.

#[test]
fn a_read_of_three_registers_from_108_is_the_specifications_example() {
    let request = Request::ReadHoldingRegisters {
        address: 0x6B,
        quantity: 3,
    };
    let bytes = [0x03, 0x00, 0x6B, 0x00, 0x03];
    assert_eq!(pdu(&request), bytes);
    assert_eq!(Request::decode(&bytes), Ok(request));

    let response = [0x03, 0x06, 0x02, 0x2B, 0x00, 0x00, 0x00, 0x64];
    let decoded = Response::decode(&response).unwrap();
    let Response::ReadHoldingRegisters { values } = decoded else {
        panic!("{decoded:?}");
    };
    assert_eq!(values.iter().collect::<Vec<_>>(), [555, 0, 100]);
    assert_eq!(decoded.answers(&request), Ok(()));
    let words = [555, 0, 100];
    let encoded = Response::ReadHoldingRegisters {
        values: Registers::Words(&words),
    };
    assert_eq!(pdu(&encoded), response);
    assert_eq!(encoded, decoded, "words and bytes compare by value");
}

#[test]
fn a_write_of_one_register_is_echoed_as_the_specifications_example() {
    let request = Request::WriteSingleRegister {
        address: 1,
        value: 3,
    };
    let bytes = [0x06, 0x00, 0x01, 0x00, 0x03];
    assert_eq!(pdu(&request), bytes);
    assert_eq!(Request::decode(&bytes), Ok(request));
    let response = Response::decode(&bytes).unwrap();
    assert_eq!(
        response,
        Response::WriteSingleRegister {
            address: 1,
            value: 3
        }
    );
    assert_eq!(response.answers(&request), Ok(()));
}

#[test]
fn a_write_of_two_registers_is_the_specifications_example() {
    let words = [0x000A, 0x0102];
    let request = Request::WriteMultipleRegisters {
        address: 1,
        values: Registers::Words(&words),
    };
    let bytes = [0x10, 0x00, 0x01, 0x00, 0x02, 0x04, 0x00, 0x0A, 0x01, 0x02];
    assert_eq!(pdu(&request), bytes);
    assert_eq!(Request::decode(&bytes), Ok(request));
    let response = [0x10, 0x00, 0x01, 0x00, 0x02];
    let decoded = Response::decode(&response).unwrap();
    assert_eq!(
        decoded,
        Response::WriteMultipleRegisters {
            address: 1,
            quantity: 2
        }
    );
    assert_eq!(decoded.answers(&request), Ok(()));
    assert_eq!(pdu(&decoded), response);
}

#[test]
fn an_exception_response_sets_the_high_bit_of_the_function_code() {
    // Section 7's example: function code 01 answered with exception 02.
    let bytes = [0x81, 0x02];
    let decoded = Response::decode(&bytes).unwrap();
    let exception = Exception {
        function: 0x01,
        code: ExceptionCode::IllegalDataAddress,
    };
    assert_eq!(decoded, Response::Exception(exception));
    assert_eq!(pdu(&decoded), bytes);
    // For each function code this crate sends, and each listed code.
    for (byte, code) in [
        (0x01, ExceptionCode::IllegalFunction),
        (0x02, ExceptionCode::IllegalDataAddress),
        (0x03, ExceptionCode::IllegalDataValue),
        (0x04, ExceptionCode::ServerDeviceFailure),
        (0x05, ExceptionCode::Acknowledge),
        (0x06, ExceptionCode::ServerDeviceBusy),
        (0x08, ExceptionCode::MemoryParityError),
        (0x0A, ExceptionCode::GatewayPathUnavailable),
        (0x0B, ExceptionCode::GatewayTargetFailedToRespond),
        (0x07, ExceptionCode::Other(0x07)),
    ] {
        for function in [0x03, 0x06, 0x10] {
            let bytes = [function | 0x80, byte];
            let r = Response::decode(&bytes).unwrap();
            assert_eq!(r, Response::Exception(Exception { function, code }));
            assert_eq!(code.byte(), byte);
        }
    }
}

#[test]
fn an_exception_answers_any_request_with_its_function_code_and_no_other() {
    let read = Request::ReadHoldingRegisters {
        address: 0,
        quantity: 1,
    };
    let refused = Response::decode(&[0x83, 0x02]).unwrap();
    assert_eq!(refused.answers(&read), Ok(()));
    let other = Response::decode(&[0x90, 0x02]).unwrap();
    assert_eq!(other.answers(&read), Err(Error::Mismatch));
}

#[test]
fn a_response_that_doesnt_answer_its_request_is_a_mismatch() {
    let read = Request::ReadHoldingRegisters {
        address: 0x6B,
        quantity: 3,
    };
    // Two registers for a read of three.
    let short = Response::decode(&[0x03, 0x04, 0, 1, 0, 2]).unwrap();
    assert_eq!(short.answers(&read), Err(Error::Mismatch));
    let words = [7, 8];
    let write = Request::WriteMultipleRegisters {
        address: 10,
        values: Registers::Words(&words),
    };
    for wrong in [
        Response::WriteMultipleRegisters {
            address: 11,
            quantity: 2,
        },
        Response::WriteMultipleRegisters {
            address: 10,
            quantity: 1,
        },
        Response::WriteSingleRegister {
            address: 10,
            value: 7,
        },
    ] {
        assert_eq!(wrong.answers(&write), Err(Error::Mismatch), "{wrong:?}");
    }
    let single = Request::WriteSingleRegister {
        address: 1,
        value: 3,
    };
    let changed = Response::WriteSingleRegister {
        address: 1,
        value: 4,
    };
    assert_eq!(changed.answers(&single), Err(Error::Mismatch));
}

#[test]
fn quantities_past_the_specifications_limits_are_errors_both_ways() {
    for q in [0, 126, 0xFFFF] {
        let bytes = [0x03, 0x00, 0x00, (q >> 8) as u8, q as u8];
        assert_eq!(Request::decode(&bytes), Err(Error::Quantity(q)));
        let request = Request::ReadHoldingRegisters {
            address: 0,
            quantity: q,
        };
        assert_eq!(request.encode(&mut [0; MAX_PDU]), Err(Error::Quantity(q)));
    }
    let request = Request::ReadHoldingRegisters {
        address: 0,
        quantity: 125,
    };
    assert_eq!(request.encode(&mut [0; MAX_PDU]), Ok(5));

    // 124 registers to write, with a byte count that agrees.
    let mut bytes = vec_of(&[0x10, 0x00, 0x00, 0x00, 124, 248]);
    bytes.extend([0; 248]);
    assert_eq!(Request::decode(&bytes), Err(Error::Quantity(124)));
    let words = [0; 124];
    let too_many = Request::WriteMultipleRegisters {
        address: 0,
        values: Registers::Words(&words),
    };
    assert_eq!(too_many.encode(&mut [0; 300]), Err(Error::Quantity(124)));
    let none = Request::WriteMultipleRegisters {
        address: 0,
        values: Registers::Words(&[]),
    };
    assert_eq!(none.encode(&mut [0; MAX_PDU]), Err(Error::Quantity(0)));
    let words = [0; 123];
    let most = Request::WriteMultipleRegisters {
        address: 0,
        values: Registers::Words(&words),
    };
    assert_eq!(most.encode(&mut [0; MAX_PDU]), Ok(6 + 246));

    // A response that reads 126 registers, or none.
    let mut bytes = vec_of(&[0x03, 252]);
    bytes.extend([0; 252]);
    assert_eq!(Response::decode(&bytes), Err(Error::ByteCount(252)));
    assert_eq!(Response::decode(&[0x03, 0]), Err(Error::ByteCount(0)));
    // And one that reads 125, the most there may be.
    let mut bytes = vec_of(&[0x03, 250]);
    bytes.extend([0; 250]);
    let decoded = Response::decode(&bytes).unwrap();
    let Response::ReadHoldingRegisters { values } = decoded else {
        panic!("{decoded:?}");
    };
    assert_eq!(values.len(), 125);
    let words = [0; 126];
    let response = Response::ReadHoldingRegisters {
        values: Registers::Words(&words),
    };
    assert_eq!(response.encode(&mut [0; 300]), Err(Error::Quantity(126)));
    let response = Response::WriteMultipleRegisters {
        address: 0,
        quantity: 124,
    };
    assert_eq!(response.encode(&mut [0; 300]), Err(Error::Quantity(124)));
}

fn vec_of(bytes: &[u8]) -> Vec<u8> {
    bytes.to_vec()
}

#[test]
fn counts_that_disagree_are_errors() {
    // A byte count of 3 for two registers, and of 4 with only 3 bytes after
    // it, and with 5.
    assert_eq!(
        Request::decode(&[0x10, 0, 1, 0, 2, 3, 0, 0x0A, 1]),
        Err(Error::ByteCount(3))
    );
    assert_eq!(
        Request::decode(&[0x10, 0, 1, 0, 2, 4, 0, 0x0A, 1]),
        Err(Error::TooShort)
    );
    assert_eq!(
        Request::decode(&[0x10, 0, 1, 0, 2, 4, 0, 0x0A, 1, 2, 3]),
        Err(Error::TooLong)
    );
    // A read response with an odd byte count, or fewer bytes than it says.
    assert_eq!(
        Response::decode(&[0x03, 3, 0, 1, 2]),
        Err(Error::ByteCount(3))
    );
    assert_eq!(Response::decode(&[0x03, 4, 0, 1]), Err(Error::TooShort));
    assert_eq!(Response::decode(&[0x03, 2, 0, 1, 9]), Err(Error::TooLong));
    // Fixed-length messages with a byte missing, or one more.
    assert_eq!(Request::decode(&[0x03, 0, 0, 0]), Err(Error::TooShort));
    assert_eq!(Request::decode(&[0x03, 0, 0, 0, 1, 0]), Err(Error::TooLong));
    assert_eq!(Request::decode(&[0x06, 0, 0, 0, 1, 0]), Err(Error::TooLong));
    assert_eq!(Response::decode(&[0x10, 0, 0, 0]), Err(Error::TooShort));
    assert_eq!(Response::decode(&[0x83]), Err(Error::TooShort));
    assert_eq!(Response::decode(&[0x83, 2, 0]), Err(Error::TooLong));
    assert_eq!(Request::decode(&[]), Err(Error::TooShort));
    assert_eq!(Response::decode(&[]), Err(Error::TooShort));
}

#[test]
fn registers_past_65535_are_errors_both_ways() {
    let bytes = [0x03, 0xFF, 0xFF, 0x00, 0x02];
    let past: Result<(), Error> = Err(Error::PastTheEnd {
        address: 0xFFFF,
        quantity: 2,
    });
    assert_eq!(Request::decode(&bytes).map(|_| ()), past);
    let request = Request::ReadHoldingRegisters {
        address: 0xFFFF,
        quantity: 2,
    };
    assert_eq!(request.encode(&mut [0; MAX_PDU]).map(|_| ()), past);
    // The last register alone is fine.
    assert!(Request::decode(&[0x03, 0xFF, 0xFF, 0x00, 0x01]).is_ok());
    let words = [1, 2];
    let write = Request::WriteMultipleRegisters {
        address: 0xFFFF,
        values: Registers::Words(&words),
    };
    assert_eq!(write.encode(&mut [0; MAX_PDU]).map(|_| ()), past);
}

#[test]
fn an_unknown_function_code_is_an_error() {
    assert_eq!(
        Request::decode(&[0x04, 0, 0, 0, 1]),
        Err(Error::UnknownFunction(0x04))
    );
    assert_eq!(
        Response::decode(&[0x04, 2, 0, 1]),
        Err(Error::UnknownFunction(0x04))
    );
    // An exception's function code needs a function code under it.
    assert_eq!(
        Response::decode(&[0x80, 0x01]),
        Err(Error::UnknownFunction(0x80))
    );
    // A request never carries the exception bit.
    assert_eq!(
        Request::decode(&[0x83, 0x02]),
        Err(Error::UnknownFunction(0x83))
    );
    let nested = Response::Exception(Exception {
        function: 0x83,
        code: ExceptionCode::IllegalFunction,
    });
    assert_eq!(
        nested.encode(&mut [0; 2]),
        Err(Error::ExceptionOfException(0x83))
    );
}

#[test]
fn a_server_answers_an_undecodable_request_with_the_specifications_exception() {
    let answer = |bytes: &[u8]| Request::decode(bytes).unwrap_err().exception();
    assert_eq!(answer(&[0x2B, 0x0E]), Some(ExceptionCode::IllegalFunction));
    assert_eq!(
        answer(&[0x03, 0, 0, 0, 126]),
        Some(ExceptionCode::IllegalDataValue)
    );
    assert_eq!(
        answer(&[0x10, 0, 1, 0, 2, 3, 0, 0x0A, 1]),
        Some(ExceptionCode::IllegalDataValue)
    );
    assert_eq!(
        answer(&[0x03, 0xFF, 0xFF, 0, 2]),
        Some(ExceptionCode::IllegalDataAddress)
    );
    // Broken framing gets no answer.
    assert_eq!(
        Error::Crc {
            sent: 0,
            computed: 1
        }
        .exception(),
        None
    );
    assert_eq!(Error::Protocol(1).exception(), None);
}

#[test]
fn encoding_into_a_buffer_too_small_is_an_error() {
    let words = [1, 2, 3];
    let request = Request::WriteMultipleRegisters {
        address: 0,
        values: Registers::Words(&words),
    };
    assert_eq!(request.encode(&mut [0; 11]), Err(Error::NoRoom));
    assert_eq!(request.encode(&mut [0; 12]), Ok(12));
    let mut buf = [0; 18];
    assert_eq!(
        tcp::encode(
            &mut buf,
            Header {
                transaction: 1,
                unit: 1
            },
            &request
        ),
        Err(Error::NoRoom)
    );
    let mut buf = [0; 14];
    assert_eq!(rtu::encode(&mut buf, 1, &request), Err(Error::NoRoom));
    assert_eq!(rtu::encode(&mut [0; 15], 1, &request), Ok(15));
    assert_eq!(rtu::encode(&mut [], 1, &request), Err(Error::NoRoom));
}

#[test]
fn copying_registers_needs_a_slice_as_long() {
    let bytes = [0, 1, 0, 2];
    let values = Registers::Bytes(&bytes);
    let mut out = [0; 2];
    assert_eq!(values.copy_to(&mut out), Ok(&[1, 2][..]));
    assert_eq!(values.copy_to(&mut [0; 3]), Err(Error::NoRoom));
    assert_eq!(values.get(2), None);
    assert!(!values.is_empty());
}

// Modbus TCP: the MBAP header's fields, laid out as section 4.1 of the
// application protocol specification and the TCP/IP implementation guide
// give them, around the read example.

#[test]
fn a_tcp_frame_is_the_mbap_header_then_the_pdu() {
    let request = Request::ReadHoldingRegisters {
        address: 0x6B,
        quantity: 3,
    };
    let header = Header {
        transaction: 0x1501,
        unit: 0x11,
    };
    let frame = [
        0x15, 0x01, 0x00, 0x00, 0x00, 0x06, 0x11, 0x03, 0x00, 0x6B, 0x00, 0x03,
    ];
    let mut buf = [0; tcp::MAX_ADU];
    let n = tcp::encode(&mut buf, header, &request).unwrap();
    assert_eq!(buf[..n], frame);
    assert_eq!(tcp::decode_request(&frame), Ok((header, request)));
    let head: &[u8; 7] = frame[..7].try_into().unwrap();
    assert_eq!(tcp::header(head), Ok((header, 5)));

    let response = [
        0x15, 0x01, 0x00, 0x00, 0x00, 0x09, 0x11, 0x03, 0x06, 0x02, 0x2B, 0x00, 0x00, 0x00, 0x64,
    ];
    let (h, r) = tcp::decode_response(&response).unwrap();
    assert_eq!(h, header);
    assert_eq!(r.answers(&request), Ok(()));
}

#[test]
fn an_mbap_header_that_isnt_modbus_or_whose_length_is_wrong_is_an_error() {
    let header = |protocol: u16, length: u16| {
        let [p0, p1] = protocol.to_be_bytes();
        let [l0, l1] = length.to_be_bytes();
        tcp::header(&[0, 1, p0, p1, l0, l1, 1])
    };
    assert_eq!(header(1, 6), Err(Error::Protocol(1)));
    for bad in [0, 1, 255, 0xFFFF] {
        assert_eq!(header(0, bad), Err(Error::Length(bad)));
    }
    assert_eq!(header(0, 2).map(|(_, n)| n), Ok(1));
    assert_eq!(header(0, 254).map(|(_, n)| n), Ok(253));
    // A whole frame whose length disagrees with its bytes.
    let frame = [0, 1, 0, 0, 0, 7, 0x11, 0x03, 0, 0x6B, 0, 3];
    assert_eq!(tcp::split(&frame), Err(Error::Length(6)));
    assert_eq!(tcp::split(&frame[..6]), Err(Error::TooShort));
}

/// Every frame a stream yields, fed `bytes` in pieces of the given sizes.
fn gathered(bytes: &[u8], pieces: &[usize]) -> Vec<Result<(Header, Vec<u8>), Error>> {
    let mut stream = tcp::Stream::new();
    let mut out = Vec::new();
    let mut rest = bytes;
    let mut sizes = pieces.iter().copied().cycle();
    while !rest.is_empty() {
        let size = sizes.next().unwrap_or(1).clamp(1, rest.len());
        let mut piece = &rest[..size];
        rest = &rest[size..];
        loop {
            let n = stream.push(piece);
            piece = &piece[n..];
            match stream.frame() {
                Some(Ok((h, pdu))) => out.push(Ok((h, pdu.to_vec()))),
                Some(Err(e)) => {
                    out.push(Err(e));
                    return out;
                }
                None => {}
            }
            if piece.is_empty() {
                break;
            }
        }
    }
    out
}

#[test]
fn a_stream_gives_back_frames_split_and_run_together() {
    let read = [0x15, 0x01, 0, 0, 0, 6, 0x11, 0x03, 0, 0x6B, 0, 3];
    let write = [0x15, 0x02, 0, 0, 0, 6, 0x11, 0x06, 0, 1, 0, 3];
    let both: Vec<u8> = read.iter().chain(&write).copied().collect();
    let want = vec![
        Ok((
            Header {
                transaction: 0x1501,
                unit: 0x11,
            },
            read[7..].to_vec(),
        )),
        Ok((
            Header {
                transaction: 0x1502,
                unit: 0x11,
            },
            write[7..].to_vec(),
        )),
    ];
    // Whole, a byte at a time, the header split, and both in one piece.
    for pieces in [&[12][..], &[1], &[3, 9], &[24], &[5, 14, 5]] {
        assert_eq!(gathered(&both, pieces), want, "pieces {pieces:?}");
    }
    // Half a frame is nothing yet.
    assert_eq!(gathered(&read[..11], &[11]), []);
}

#[test]
fn a_bad_header_spoils_the_stream_for_good() {
    let mut stream = tcp::Stream::new();
    assert_eq!(stream.push(&[0, 1, 0, 9, 0, 6, 1, 3]), 7);
    assert_eq!(stream.frame(), Some(Err(Error::Protocol(9))));
    assert_eq!(stream.push(&[0, 1, 0, 0, 0, 2, 1, 3]), 0);
    assert_eq!(stream.frame(), Some(Err(Error::Protocol(9))));
    let mut stream = tcp::Stream::new();
    assert_eq!(stream.push(&[0, 1, 0, 0, 0, 0, 1]), 7);
    assert_eq!(stream.frame(), Some(Err(Error::Length(0))));
}

// Modbus RTU: CRC-16/MODBUS, and the frame around a PDU.

#[test]
fn the_crc_is_crc_16_modbus() {
    // The catalogued check value for CRC-16/MODBUS over the ASCII digits.
    assert_eq!(rtu::crc(b"123456789"), 0x4B37);
    assert_eq!(rtu::crc(&[]), 0xFFFF);
}

#[test]
fn an_rtu_frame_is_the_address_the_pdu_and_the_crc_low_byte_first() {
    let request = Request::ReadHoldingRegisters {
        address: 0x6B,
        quantity: 3,
    };
    let mut buf = [0; rtu::MAX_ADU];
    let n = rtu::encode(&mut buf, 0x11, &request).unwrap();
    assert_eq!(n, 8);
    assert_eq!(buf[..6], [0x11, 0x03, 0x00, 0x6B, 0x00, 0x03]);
    let crc = rtu::crc(&buf[..6]);
    assert_eq!(buf[6..8], [crc as u8, (crc >> 8) as u8]);
    assert_eq!(rtu::split(&buf[..n]), Ok((0x11, &buf[1..6])));
    assert_eq!(rtu::request_length(&buf[..2]), Ok(Length::Is(8)));
}

#[test]
fn an_rtu_frame_with_a_bad_crc_or_the_wrong_size_is_an_error() {
    let mut frame = [0; rtu::MAX_ADU];
    let n = rtu::encode(
        &mut frame,
        1,
        &Request::WriteSingleRegister {
            address: 1,
            value: 3,
        },
    )
    .unwrap();
    let mut bad = frame;
    bad[3] ^= 0x10;
    assert!(matches!(rtu::split(&bad[..n]), Err(Error::Crc { .. })));
    assert_eq!(rtu::split(&frame[..3]), Err(Error::TooShort));
    assert_eq!(rtu::split(&[0; rtu::MAX_ADU + 1]), Err(Error::TooLong));
}

#[test]
fn an_rtu_frames_length_follows_from_its_first_bytes() {
    assert_eq!(rtu::request_length(&[1]), Ok(Length::Needs(2)));
    assert_eq!(rtu::request_length(&[1, 6]), Ok(Length::Is(8)));
    assert_eq!(
        rtu::request_length(&[1, 0x10, 0, 1, 0]),
        Ok(Length::Needs(7))
    );
    assert_eq!(
        rtu::request_length(&[1, 0x10, 0, 1, 0, 2, 4]),
        Ok(Length::Is(13))
    );
    assert_eq!(
        rtu::request_length(&[1, 0x04]),
        Err(Error::UnknownFunction(0x04))
    );
    assert_eq!(rtu::response_length(&[]), Ok(Length::Needs(2)));
    assert_eq!(rtu::response_length(&[1, 3]), Ok(Length::Needs(3)));
    assert_eq!(rtu::response_length(&[1, 3, 6]), Ok(Length::Is(11)));
    assert_eq!(rtu::response_length(&[1, 0x10]), Ok(Length::Is(8)));
    assert_eq!(rtu::response_length(&[1, 0x83]), Ok(Length::Is(5)));
    assert_eq!(
        rtu::response_length(&[1, 0x80]),
        Err(Error::UnknownFunction(0x80))
    );
    assert_eq!(
        rtu::response_length(&[1, 0x05]),
        Err(Error::UnknownFunction(0x05))
    );
}

#[test]
fn frames_run_to_the_specifications_largest_and_no_further() {
    // 256 bytes on a serial line (section 2.5.1), 260 over TCP (section
    // 4.1 of the application protocol specification).
    assert_eq!(rtu::MAX_ADU, 256);
    assert_eq!(tcp::MAX_ADU, 260);
    let with_crc = |len: usize| {
        let mut frame = std::vec![0x11; len - 2];
        let crc = rtu::crc(&frame);
        frame.extend(crc.to_le_bytes());
        frame
    };
    let shortest = with_crc(rtu::MIN_ADU);
    assert_eq!(rtu::split(&shortest), Ok((0x11, &shortest[1..2])));
    let longest = with_crc(rtu::MAX_ADU);
    assert_eq!(rtu::split(&longest), Ok((0x11, &longest[1..254])));
    assert_eq!(rtu::split(&with_crc(rtu::MAX_ADU + 1)), Err(Error::TooLong));
}

#[test]
fn a_request_names_its_first_register_and_a_response_its_function() {
    let values = [1, 2];
    let requests = [
        Request::ReadHoldingRegisters {
            address: 7,
            quantity: 2,
        },
        Request::WriteSingleRegister {
            address: 8,
            value: 1,
        },
        Request::WriteMultipleRegisters {
            address: 9,
            values: Registers::Words(&values),
        },
    ];
    let addresses: Vec<u16> = requests.iter().map(Request::address).collect();
    assert_eq!(addresses, [7, 8, 9]);
    let responses = [
        Response::ReadHoldingRegisters {
            values: Registers::Words(&values),
        },
        Response::WriteSingleRegister {
            address: 8,
            value: 1,
        },
        Response::WriteMultipleRegisters {
            address: 9,
            quantity: 2,
        },
        Response::Exception(Exception {
            function: 0x2B,
            code: ExceptionCode::IllegalFunction,
        }),
    ];
    let functions: Vec<u8> = responses.iter().map(Response::function).collect();
    assert_eq!(functions, [0x03, 0x06, 0x10, 0x2B]);
}

#[test]
fn registers_compare_by_count_and_value() {
    let words = [0x0102, 0x0304];
    let same = [0x01, 0x02, 0x03, 0x04];
    let other = [0x01, 0x02, 0x03, 0x05];
    assert_eq!(Registers::Words(&words), Registers::Bytes(&same));
    assert_ne!(Registers::Words(&words), Registers::Bytes(&other));
    assert_ne!(Registers::Words(&words), Registers::Words(&words[..1]));
    assert_ne!(Registers::Words(&words[..0]), Registers::Words(&words));
    assert!(Registers::Words(&[]).is_empty());
    assert!(
        Registers::Bytes(&[0x01]).is_empty(),
        "half a register is none"
    );
    assert!(!Registers::Bytes(&same).is_empty());
}

#[test]
fn errors_and_exception_codes_say_what_they_are() {
    assert_eq!(
        Error::PastTheEnd {
            address: 65_535,
            quantity: 2
        }
        .to_string(),
        "2 registers from 65535 run past register 65535"
    );
    assert_eq!(
        Error::Crc {
            sent: 0x00AB,
            computed: 0xABCD
        }
        .to_string(),
        "CRC 0x00ab sent, 0xabcd computed"
    );
    assert_eq!(
        ExceptionCode::IllegalDataAddress.to_string(),
        "illegal data address"
    );
    assert_eq!(ExceptionCode::Other(0x0C).to_string(), "exception code 12");
}

// Property tests.

fn any_request() -> impl Strategy<Value = (u8, u16, u16, Vec<u16>)> {
    (
        prop_oneof![Just(0x03u8), Just(0x06), Just(0x10)],
        any::<u16>(),
        any::<u16>(),
        proptest::collection::vec(any::<u16>(), 1..=123),
    )
}

/// A request that fits its limits, from the strategy's parts.
fn request(kind: u8, address: u16, n: u16, words: &[u16]) -> Request<'_> {
    match kind {
        0x03 => {
            let quantity = 1 + n % MAX_READ;
            Request::ReadHoldingRegisters {
                address: address.min((0x1_0000 - u32::from(quantity)) as u16),
                quantity,
            }
        }
        0x06 => Request::WriteSingleRegister { address, value: n },
        _ => Request::WriteMultipleRegisters {
            address: address.min((0x1_0000 - words.len() as u32) as u16),
            values: Registers::Words(words),
        },
    }
}

proptest! {
    #[test]
    fn every_request_comes_back_the_same_through_each_framing(
        (kind, address, n, words) in any_request(),
        transaction in any::<u16>(),
        unit in any::<u8>(),
    ) {
        let request = request(kind, address, n, &words);
        let mut buf = [0; tcp::MAX_ADU];
        let len = request.encode(&mut buf).unwrap();
        prop_assert_eq!(Request::decode(&buf[..len]), Ok(request));
        let header = Header { transaction, unit };
        let len = tcp::encode(&mut buf, header, &request).unwrap();
        prop_assert_eq!(tcp::decode_request(&buf[..len]), Ok((header, request)));
        let len = rtu::encode(&mut buf, unit, &request).unwrap();
        prop_assert_eq!(rtu::request_length(&buf[..len]), Ok(Length::Is(len)));
        let (address, pdu) = rtu::split(&buf[..len]).unwrap();
        prop_assert_eq!(address, unit);
        prop_assert_eq!(Request::decode(pdu), Ok(request));
    }

    #[test]
    fn every_response_comes_back_the_same_and_answers_its_request(
        (kind, address, n, words) in any_request(),
        code in any::<u8>(),
        refuse in any::<bool>(),
    ) {
        let request = request(kind, address, n, &words);
        let read: Vec<u16> = words.iter().copied().cycle().take(usize::from(1 + n % MAX_READ)).collect();
        let response = if refuse {
            Response::Exception(Exception {
                function: request.function(),
                code: ExceptionCode::from_byte(code),
            })
        } else {
            match request {
                Request::ReadHoldingRegisters { quantity, .. } => Response::ReadHoldingRegisters {
                    values: Registers::Words(&read[..usize::from(quantity)]),
                },
                Request::WriteSingleRegister { address, value } => {
                    Response::WriteSingleRegister { address, value }
                }
                Request::WriteMultipleRegisters { address, values } => {
                    Response::WriteMultipleRegisters { address, quantity: values.len() as u16 }
                }
            }
        };
        let mut buf = [0; tcp::MAX_ADU];
        let len = rtu::encode(&mut buf, 1, &response).unwrap();
        prop_assert_eq!(rtu::response_length(&buf[..len]), Ok(Length::Is(len)));
        let (_, pdu) = rtu::split(&buf[..len]).unwrap();
        let decoded = Response::decode(pdu).unwrap();
        prop_assert_eq!(decoded, response);
        prop_assert_eq!(decoded.answers(&request), Ok(()));
        let len = tcp::encode(&mut buf, Header { transaction: 9, unit: 1 }, &response).unwrap();
        prop_assert_eq!(tcp::decode_response(&buf[..len]).map(|(_, r)| r), Ok(response));
    }

    #[test]
    fn a_stream_gives_back_every_frame_however_the_bytes_arrive(
        frames in proptest::collection::vec(
            (any::<u16>(), any::<u8>(), proptest::collection::vec(any::<u8>(), 1..=253)),
            1..6,
        ),
        pieces in proptest::collection::vec(1..300_usize, 1..8),
    ) {
        let mut bytes = Vec::new();
        let mut want = Vec::new();
        for (transaction, unit, pdu) in &frames {
            bytes.extend_from_slice(&transaction.to_be_bytes());
            bytes.extend_from_slice(&[0, 0]);
            bytes.extend_from_slice(&(pdu.len() as u16 + 1).to_be_bytes());
            bytes.push(*unit);
            bytes.extend_from_slice(pdu);
            want.push(Ok((Header { transaction: *transaction, unit: *unit }, pdu.clone())));
        }
        prop_assert_eq!(gathered(&bytes, &pieces), want);
    }

    #[test]
    fn arbitrary_bytes_never_panic_a_stream(
        bytes in proptest::collection::vec(any::<u8>(), 0..600),
        pieces in proptest::collection::vec(1..300_usize, 1..8),
    ) {
        let got = gathered(&bytes, &pieces);
        // Only the last thing it gives can be an error.
        for g in got.iter().rev().skip(1) {
            prop_assert!(g.is_ok());
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic_any_decoder(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
        let _ = Request::decode(&bytes);
        let _ = Response::decode(&bytes);
        let _ = tcp::split(&bytes);
        let _ = tcp::decode_request(&bytes);
        let _ = tcp::decode_response(&bytes);
        if let Some(head) = bytes.first_chunk::<7>() {
            let _ = tcp::header(head);
        }
        let _ = rtu::split(&bytes);
        let _ = rtu::request_length(&bytes);
        let _ = rtu::response_length(&bytes);
        if let Ok(Response::ReadHoldingRegisters { values }) = Response::decode(&bytes) {
            prop_assert_eq!(values.iter().count(), values.len());
        }
    }

    #[test]
    fn a_decoded_request_encodes_to_the_same_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..260)) {
        if let Ok(request) = Request::decode(&bytes) {
            let mut buf = [0; MAX_PDU];
            let n = request.encode(&mut buf).unwrap();
            prop_assert_eq!(&buf[..n], &bytes[..]);
        }
        if let Ok(response) = Response::decode(&bytes) {
            let mut buf = [0; MAX_PDU];
            let n = response.encode(&mut buf).unwrap();
            prop_assert_eq!(&buf[..n], &bytes[..]);
        }
    }

    #[test]
    fn any_one_bit_flipped_in_an_rtu_frame_is_caught(
        (kind, address, n, words) in any_request(),
        bit in any::<prop::sample::Index>(),
    ) {
        let request = request(kind, address, n, &words);
        let mut buf = [0; rtu::MAX_ADU];
        let len = rtu::encode(&mut buf, 1, &request).unwrap();
        let i = bit.index(len * 8);
        buf[i / 8] ^= 1 << (i % 8);
        let caught = matches!(rtu::split(&buf[..len]), Err(Error::Crc { .. }));
        prop_assert!(caught, "bit {} of {:02x?}", i, &buf[..len]);
    }

    #[test]
    fn a_frame_cut_short_is_an_error(
        (kind, address, n, words) in any_request(),
        cut in any::<prop::sample::Index>(),
    ) {
        let request = request(kind, address, n, &words);
        let mut buf = [0; tcp::MAX_ADU];
        let len = tcp::encode(&mut buf, Header { transaction: 1, unit: 1 }, &request).unwrap();
        let keep = cut.index(len);
        prop_assert!(tcp::decode_request(&buf[..keep]).is_err());
        let len = request.encode(&mut buf).unwrap();
        prop_assert!(Request::decode(&buf[..cut.index(len)]).is_err());
    }

    #[test]
    fn a_message_with_bytes_after_its_end_is_an_error(
        (kind, address, n, words) in any_request(),
        extra in proptest::collection::vec(any::<u8>(), 1..4),
    ) {
        let request = request(kind, address, n, &words);
        let mut buf = [0; MAX_PDU + 4];
        let len = request.encode(&mut buf).unwrap();
        buf[len..len + extra.len()].copy_from_slice(&extra);
        prop_assert_eq!(Request::decode(&buf[..len + extra.len()]), Err(Error::TooLong));
    }
}

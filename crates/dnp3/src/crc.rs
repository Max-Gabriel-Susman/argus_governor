//! DNP3's CRC: the 16-bit CRC the link layer puts after its header and after
//! every block of user data. Polynomial 0x3D65, reflected in and out, an
//! initial value of 0 and the result inverted, sent low byte first. In the
//! catalogue of parametrised CRCs (docs/references.md) it's CRC-16/DNP, whose
//! check value over the ASCII digits "123456789" is 0xEA82.

/// The polynomial 0x3D65 with its bits reversed, for a CRC computed low bit
/// first.
const POLY: u16 = 0xA6BC;

const TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u16;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// The CRC of `bytes`.
pub fn crc(bytes: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in bytes {
        crc = (crc >> 8) ^ TABLE[usize::from((crc as u8) ^ b)];
    }
    !crc
}

/// Whether `block` ends with the CRC of the bytes before it, low byte first.
pub fn check(block: &[u8]) -> bool {
    match block.split_last_chunk::<2>() {
        Some((data, sent)) => crc(data) == u16::from_le_bytes(*sent),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// The same CRC a bit at a time, straight from its definition, to check
    /// the table against.
    fn bitwise(bytes: &[u8]) -> u16 {
        let mut crc = 0u16;
        for &b in bytes {
            crc ^= u16::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ POLY
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn the_check_value_is_the_catalogues() {
        assert_eq!(crc(b"123456789"), 0xEA82);
    }

    #[test]
    fn known_headers_have_the_crcs_published_with_them() {
        // Link headers and their CRCs as they appear in the worked frames of
        // opendnp3's tests (docs/references.md): a master at 1024 resetting
        // the link of an outstation at 1, and the ACKs each way.
        let frames: [[u8; 10]; 3] = [
            [0x05, 0x64, 0x05, 0xC0, 0x01, 0x00, 0x00, 0x04, 0xE9, 0x21],
            [0x05, 0x64, 0x05, 0x00, 0x00, 0x04, 0x01, 0x00, 0x19, 0xA6],
            [0x05, 0x64, 0x05, 0x80, 0x01, 0x00, 0x00, 0x04, 0x53, 0x11],
        ];
        for frame in frames {
            assert!(check(&frame), "{frame:02X?}");
            assert_eq!(crc(&frame[..8]), bitwise(&frame[..8]));
        }
    }

    #[test]
    fn a_block_too_short_for_a_crc_fails_the_check() {
        assert!(!check(&[]));
        assert!(!check(&[0x00]));
    }

    proptest! {
        #[test]
        fn the_table_agrees_with_the_definition(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            prop_assert_eq!(crc(&bytes), bitwise(&bytes));
        }

        #[test]
        fn any_single_bit_flip_is_caught(bytes in proptest::collection::vec(any::<u8>(), 1..18), bit in 0usize..(18 * 8)) {
            let mut block = bytes.clone();
            block.extend_from_slice(&crc(&bytes).to_le_bytes());
            let bit = bit % (block.len() * 8);
            block[bit / 8] ^= 1 << (bit % 8);
            prop_assert!(!check(&block));
        }
    }
}

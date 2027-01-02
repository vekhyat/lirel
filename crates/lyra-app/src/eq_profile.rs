//! Bounded reading of equalizer profile files from the app file picker.

use std::io::Read;

use lyra_core::{EQ_PROFILE_MAX_BYTES, EqProfile};
use rune::FileHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EqProfileError {
    TooLarge,
    Io,
    NotProfile,
}

/// Reads at most [`EQ_PROFILE_MAX_BYTES`] plus one byte so oversized files are rejected
/// without ever being fully allocated.
pub fn read_bounded_text(reader: impl Read) -> Result<String, EqProfileError> {
    let mut bytes = Vec::new();
    let mut limited = reader.take((EQ_PROFILE_MAX_BYTES + 1) as u64);
    limited
        .read_to_end(&mut bytes)
        .map_err(|_| EqProfileError::Io)?;
    if bytes.len() > EQ_PROFILE_MAX_BYTES {
        return Err(EqProfileError::TooLarge);
    }
    decode_profile_bytes(bytes)
}

fn decode_profile_bytes(bytes: Vec<u8>) -> Result<String, EqProfileError> {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&bytes[2..], u16::from_le_bytes);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&bytes[2..], u16::from_be_bytes);
    }
    String::from_utf8(bytes).map_err(|_| EqProfileError::NotProfile)
}

fn decode_utf16(bytes: &[u8], decode: fn([u8; 2]) -> u16) -> Result<String, EqProfileError> {
    let (pairs, trailing) = bytes.as_chunks::<2>();
    if !trailing.is_empty() {
        return Err(EqProfileError::NotProfile);
    }
    let units = pairs.iter().copied().map(decode).collect::<Vec<_>>();
    String::from_utf16(&units).map_err(|_| EqProfileError::NotProfile)
}

/// Outcome of importing a profile text: parsed profile, or a typed error.
pub fn parse_bounded_text(text: &str) -> Result<EqProfile, EqProfileError> {
    if text.len() > EQ_PROFILE_MAX_BYTES {
        return Err(EqProfileError::TooLarge);
    }
    EqProfile::parse(text).ok_or(EqProfileError::NotProfile)
}

/// Reads and parses a file selected through Rune's picker. Blocking I/O: call from a worker.
pub fn read_profile_handle(handle: &FileHandle) -> Result<EqProfile, EqProfileError> {
    if handle
        .size()
        .is_some_and(|size| size > EQ_PROFILE_MAX_BYTES as u64)
    {
        return Err(EqProfileError::TooLarge);
    }
    let reader = handle.reader().map_err(|_| EqProfileError::Io)?;
    let text = read_bounded_text(reader)?;
    parse_bounded_text(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_rejects_oversized_profiles_without_reading_the_rest() {
        let at_limit = vec![b'#'; EQ_PROFILE_MAX_BYTES];
        assert!(read_bounded_text(at_limit.as_slice()).is_ok());
        let over_limit = vec![b'#'; EQ_PROFILE_MAX_BYTES + 1];
        assert_eq!(
            read_bounded_text(over_limit.as_slice()),
            Err(EqProfileError::TooLarge)
        );
    }

    #[test]
    fn profile_handles_parse_and_validate_bounded_bytes() {
        let handle = FileHandle::from_bytes(
            "headphone.txt",
            b"Preamp: -5.5 dB\nFilter 1: ON PK Fc 1000 Hz Gain 2 dB Q 1\n".to_vec(),
        );
        let profile = read_profile_handle(&handle).expect("profile");
        assert_eq!(profile.filters.len(), 1);
        assert_eq!(profile.preamp_db, -5.5);

        let empty = FileHandle::from_bytes("empty.txt", b"not a profile\n".to_vec());
        assert_eq!(read_profile_handle(&empty), Err(EqProfileError::NotProfile));

        let huge = FileHandle::from_bytes("huge.txt", vec![b'#'; EQ_PROFILE_MAX_BYTES + 10]);
        assert_eq!(read_profile_handle(&huge), Err(EqProfileError::TooLarge));
    }

    #[test]
    fn profile_handles_accept_autoeq_bom_crlf_and_utf16_text() {
        let mut utf8 = Vec::from(&b"\xEF\xBB\xBF"[..]);
        utf8.extend_from_slice(b"# AutoEq\r\nPreamp: -6.2 dB\r\n");
        utf8.extend_from_slice(b"Filter 1: ON PK Fc 105 Hz Gain -3.1 dB Q 0.70\r\n");
        utf8.extend_from_slice(b"Filter 2: OFF LSC Fc 105 Hz Gain 5.5 dB Q 0.70\r\n");
        let profile = read_profile_handle(&FileHandle::from_bytes("autoeq.txt", utf8))
            .expect("UTF-8 BOM profile");
        assert_eq!(profile.preamp_db, -6.2);
        assert_eq!(profile.skipped, 0);
        assert_eq!(profile.filters.len(), 2);
        assert_eq!(profile.filters.get(0).expect("filter").frequency, 105.0);
        assert!(!profile.filters.get(1).expect("filter").enabled);

        let text = "// Squiglink\r\nPreamp: -6.2 dB\r\n\
            Filter 1: ON PK Fc 105 Hz Gain -3.1 dB Q 0.70\r\n";
        let mut utf16_le: Vec<u8> = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            utf16_le.extend_from_slice(&unit.to_le_bytes());
        }
        let profile = read_profile_handle(&FileHandle::from_bytes("squiglink.txt", utf16_le))
            .expect("UTF-16LE profile");
        assert_eq!(profile.preamp_db, -6.2);
        assert_eq!(profile.filters.len(), 1);

        let mut utf16_be: Vec<u8> = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            utf16_be.extend_from_slice(&unit.to_be_bytes());
        }
        let profile = read_profile_handle(&FileHandle::from_bytes("squiglink-be.txt", utf16_be))
            .expect("UTF-16BE profile");
        assert_eq!(profile.preamp_db, -6.2);
        assert_eq!(profile.filters.len(), 1);
    }

    #[test]
    fn bounded_parsing_rejects_oversized_and_non_text_profiles() {
        let oversized = "#".repeat(EQ_PROFILE_MAX_BYTES + 1);
        assert_eq!(
            parse_bounded_text(&oversized),
            Err(EqProfileError::TooLarge)
        );
        let invalid = FileHandle::from_bytes("binary.txt", vec![0xFF, 0x00, 0xFE]);
        assert_eq!(
            read_profile_handle(&invalid),
            Err(EqProfileError::NotProfile)
        );
        let odd_utf16 = FileHandle::from_bytes("odd.txt", vec![0xFF, 0xFE, b'A']);
        assert_eq!(
            read_profile_handle(&odd_utf16),
            Err(EqProfileError::NotProfile)
        );
    }
}

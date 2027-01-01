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
    String::from_utf8(bytes).map_err(|_| EqProfileError::NotProfile)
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
}

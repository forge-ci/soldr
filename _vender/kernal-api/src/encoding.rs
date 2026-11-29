//! Standard padded Base64 encoding and decoding.

use base64::{engine::general_purpose::STANDARD, Engine as _};

/// Invalid standard Base64 input.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct Base64DecodeError(base64::DecodeError);

/// Encode bytes using the standard Base64 alphabet with padding.
pub fn base64_encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Decode canonical padded Base64 using the standard alphabet.
///
/// # Errors
/// Returns an error for invalid characters, padding, or trailing bits.
pub fn base64_decode(text: &str) -> Result<Vec<u8>, Base64DecodeError> {
    STANDARD.decode(text).map_err(Base64DecodeError)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_base64_requires_canonical_padding() {
        assert_eq!(base64_encode(&[0xfb, 0xff]), "+/8=");
        assert_eq!(base64_decode("+/8=").unwrap(), [0xfb, 0xff]);
        assert!(base64_decode("+/8").is_err());
        assert!(base64_decode("-_8=").is_err());
        assert!(base64_decode("+/9=").is_err());
    }
}

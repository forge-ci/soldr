//! HMAC-SHA-256 signing and constant-time tag verification.

use ring::hmac;

/// A reusable HMAC-SHA-256 key.
#[derive(Clone)]
pub struct Sha256Key(hmac::Key);

impl Sha256Key {
    /// Prepare a key from caller-supplied secret bytes.
    pub fn new(secret: &[u8]) -> Self {
        Self(hmac::Key::new(hmac::HMAC_SHA256, secret))
    }

    /// Compute the full 32-byte authentication tag for a message.
    pub fn sign(&self, message: &[u8]) -> [u8; 32] {
        let mut tag = [0; 32];
        tag.copy_from_slice(hmac::sign(&self.0, message).as_ref());
        tag
    }

    /// Verify a full authentication tag using a constant-time comparison.
    pub fn verify(&self, message: &[u8], tag: &[u8; 32]) -> bool {
        hmac::verify(&self.0, message, tag).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::Sha256Key;

    #[test]
    fn rfc4231_hmac_sha256() {
        let key = Sha256Key::new(&[0x0b; 20]);
        let tag = [
            0xb0, 0x34, 0x4c, 0x61, 0xd8, 0xdb, 0x38, 0x53, 0x5c, 0xa8, 0xaf, 0xce, 0xaf, 0x0b,
            0xf1, 0x2b, 0x88, 0x1d, 0xc2, 0x00, 0xc9, 0x83, 0x3d, 0xa7, 0x26, 0xe9, 0x37, 0x6c,
            0x2e, 0x32, 0xcf, 0xf7,
        ];
        assert_eq!(key.sign(b"Hi There"), tag);
        assert!(key.verify(b"Hi There", &tag));
        assert!(!key.verify(b"Bye", &tag));
    }
}

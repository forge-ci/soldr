//! Streaming verification of prehashed Minisign signatures.

/// A Minisign parse or verification failure.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct Error(minisign_verify::Error);

/// A parsed Minisign public key.
pub struct PublicKey(minisign_verify::PublicKey);

impl PublicKey {
    /// Parse the Base64 payload of a Minisign public key.
    ///
    /// # Errors
    /// Returns an error if the payload is malformed or uses an unsupported algorithm.
    pub fn from_base64(text: &str) -> Result<Self, Error> {
        minisign_verify::PublicKey::from_base64(text)
            .map(Self)
            .map_err(Error)
    }

    /// Start verifying a prehashed signature against this key.
    ///
    /// # Errors
    /// Returns an error if the key ID does not match or the signature uses legacy mode.
    pub fn verify_stream<'a>(
        &'a self,
        signature: &'a Signature,
    ) -> Result<StreamVerifier<'a>, Error> {
        self.0
            .verify_stream(&signature.0)
            .map(StreamVerifier)
            .map_err(Error)
    }
}

/// A parsed Minisign signature file.
pub struct Signature(minisign_verify::Signature);

impl Signature {
    /// Decode the contents of a Minisign signature file.
    ///
    /// # Errors
    /// Returns an error if the signature file is malformed or uses an unsupported algorithm.
    pub fn decode(text: &str) -> Result<Self, Error> {
        minisign_verify::Signature::decode(text)
            .map(Self)
            .map_err(Error)
    }
}

/// A verifier that consumes message bytes in chunks.
pub struct StreamVerifier<'a>(minisign_verify::StreamVerifier<'a>);

impl StreamVerifier<'_> {
    /// Feed the next chunk of the signed message.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// Validate the signature after receiving the entire message.
    ///
    /// # Errors
    /// Returns an error if verification fails.
    pub fn finalize(mut self) -> Result<(), Error> {
        self.0.finalize().map_err(Error)
    }
}

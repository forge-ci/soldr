//! Ed25519 signatures using raw 32-byte seeds and 64-byte signatures.

use ed25519_dalek::Signer as _;

use crate::random::{RandomError, SecureRandom};

/// An Ed25519 signing key containing private key material.
pub struct SigningKey(ed25519_dalek::SigningKey);

impl SigningKey {
    /// Restore a signing key from its raw 32-byte seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self(ed25519_dalek::SigningKey::from_bytes(seed))
    }

    /// Generate a signing key from operating-system entropy.
    ///
    /// # Errors
    /// Returns an error if the operating system cannot supply entropy.
    pub fn generate() -> Result<Self, RandomError> {
        let mut seed = [0; 32];
        SecureRandom::fill(&mut seed)?;
        Ok(Self::from_seed(&seed))
    }

    /// Export the raw private seed. The caller owns its storage and lifetime.
    pub fn to_seed(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    /// Return the compressed 32-byte public key.
    pub fn public_key(&self) -> [u8; 32] {
        self.0.verifying_key().to_bytes()
    }

    /// Sign a message and return the raw 64-byte signature.
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.0.sign(message).to_bytes()
    }
}

/// An invalid public key or signature.
#[derive(Debug, thiserror::Error)]
#[error("invalid Ed25519 public key or signature")]
pub struct VerificationError;

/// Verify an Ed25519 signature with strict point validation.
///
/// # Errors
/// Returns an error for a malformed public key or an invalid signature.
pub fn verify_strict(
    public_key: &[u8; 32],
    message: &[u8],
    signature: &[u8; 64],
) -> Result<(), VerificationError> {
    let key = ed25519_dalek::VerifyingKey::from_bytes(public_key).map_err(|_| VerificationError)?;
    let signature = ed25519_dalek::Signature::from_bytes(signature);
    key.verify_strict(message, &signature)
        .map_err(|_| VerificationError)
}

//! Validated [`SnapshotKeyId`] newtype for [`super`] (soldr#5753).

use std::fmt;
use std::path::{Component, Path};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};
use soldr_core::core::Sha256Hex;
use thiserror::Error;

/// Maximum byte length of a [`SnapshotKeyId`].
pub const MAX_SNAPSHOT_KEY_ID_LEN: usize = 128;

/// Validation error returned when parsing a [`SnapshotKeyId`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid snapshot key id {raw:?}: must be a single safe path segment without `/`, `\\`, `..`, NUL, or whitespace")]
pub struct InvalidSnapshotKeyId {
    pub raw: String,
}

/// Validated snapshot base identifier guaranteed safe to join beneath
/// `<cache>/snapshots/bases/` (soldr#5753).
///
/// Rejects empty strings, whitespace, NUL, path separators (`/`, `\`), parent
/// traversal (`..`), leading `.`, drive prefixes, and overly long keys so
/// [`super::snapshot_base_dir`] can never escape `bases/`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SnapshotKeyId(String);

impl SnapshotKeyId {
    /// Parse and validate a snapshot key identifier.
    pub fn parse(raw: &str) -> Result<Self, InvalidSnapshotKeyId> {
        let invalid = || InvalidSnapshotKeyId {
            raw: raw.to_owned(),
        };
        if raw.is_empty()
            || raw.len() > MAX_SNAPSHOT_KEY_ID_LEN
            || raw.starts_with('.')
            || raw.contains("..")
            || !raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(invalid());
        }
        let mut components = Path::new(raw).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(segment)), None) if segment == raw => Ok(Self(raw.to_owned())),
            _ => Err(invalid()),
        }
    }

    /// Construct a [`SnapshotKeyId`] directly from a validated [`Sha256Hex`].
    #[must_use]
    pub fn from_sha256(digest: Sha256Hex) -> Self {
        Self(digest.to_hex())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<Sha256Hex> for SnapshotKeyId {
    fn from(digest: Sha256Hex) -> Self {
        Self::from_sha256(digest)
    }
}

impl AsRef<str> for SnapshotKeyId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<Path> for SnapshotKeyId {
    fn as_ref(&self) -> &Path {
        Path::new(self.as_str())
    }
}

impl fmt::Display for SnapshotKeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SnapshotKeyId {
    type Err = InvalidSnapshotKeyId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl PartialEq<&str> for SnapshotKeyId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<str> for SnapshotKeyId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<String> for SnapshotKeyId {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

impl<'de> Deserialize<'de> for SnapshotKeyId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

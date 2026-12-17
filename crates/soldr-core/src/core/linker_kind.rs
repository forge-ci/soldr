//! Typed linker choice shared by `SoldrConfig` and CLI linker resolution
//! (soldr#5136).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

/// Linker backend selection for Cargo builds (`SOLDR_LINKER` and `config.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkerKind {
    /// Leave rustc's default linker untouched.
    Default,
    /// Explicit system `ld` / `cc`.
    Ld,
    /// `mold` (Linux).
    Mold,
    /// `rust-lld` / `lld`.
    RustLld,
    /// `reld` (soldr-managed fast linker).
    Reld,
    /// Fastest available linker for this host (resolves to `reld` where supported).
    Fast,
}

/// Error returned when parsing an unrecognized [`LinkerKind`] string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown linker {raw:?}; expected one of: default, ld, mold, rust-lld, reld, fast")]
pub struct InvalidLinkerKind {
    pub raw: String,
}

impl LinkerKind {
    /// Canonical lowercase values accepted by `SOLDR_LINKER` and `config.toml`.
    pub const ALLOWED_VALUES: &'static [&'static str] = &[
        "", "default", "ld", "mold", "rust-lld", "rustlld", "rust_lld", "lld", "reld", "fast",
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Ld => "ld",
            Self::Mold => "mold",
            Self::RustLld => "rust-lld",
            Self::Reld => "reld",
            Self::Fast => "fast",
        }
    }
}

impl fmt::Display for LinkerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LinkerKind {
    type Err = InvalidLinkerKind;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "default" => Ok(Self::Default),
            "ld" => Ok(Self::Ld),
            "mold" => Ok(Self::Mold),
            "rust-lld" | "rustlld" | "rust_lld" | "lld" => Ok(Self::RustLld),
            "reld" => Ok(Self::Reld),
            "fast" => Ok(Self::Fast),
            _ => Err(InvalidLinkerKind {
                raw: raw.to_owned(),
            }),
        }
    }
}

impl Serialize for LinkerKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for LinkerKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

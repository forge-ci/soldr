//! Parsed, validated Rust toolchain channel specification (soldr#5135).
//!
//! Replaces divergent string checks (`rustup_archive_store.rs`,
//! `verdict/key.rs`, `toolchain_lower_cache.rs`, `system_toolchain_pin.rs`)
//! with one parsed enum and one `.is_immutable()` method.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use thiserror::Error;

/// Why a raw toolchain channel string could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolchainChannelError {
    #[error("toolchain channel cannot be empty")]
    Empty,
    #[error("toolchain channel cannot contain NUL or whitespace: {0:?}")]
    InvalidCharacters(String),
}

/// A parsed Rust toolchain channel specification.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolchainChannel {
    /// Exact three-part semver release (`1.98.1` or `1.98.1-x86_64-unknown-linux-gnu`).
    PinnedSemver {
        version: String,
        host: Option<String>,
    },
    /// Dated nightly release (`nightly-2026-08-15` or
    /// `nightly-2026-08-15-x86_64-unknown-linux-gnu`).
    DatedNightly { date: String, host: Option<String> },
    /// Dated beta release (`beta-2026-08-15` or
    /// `beta-2026-08-15-x86_64-unknown-linux-gnu`).
    DatedBeta { date: String, host: Option<String> },
    /// Dated stable release (`stable-2026-08-15` or
    /// `stable-2026-08-15-x86_64-unknown-linux-gnu`).
    DatedStable { date: String, host: Option<String> },
    /// Moving channel (`stable`, `beta`, `nightly`, `1.89`, or host-qualified
    /// forms like `nightly-x86_64-unknown-linux-gnu` and
    /// `stable-aarch64-apple-darwin`).
    Moving { track: String, host: Option<String> },
    /// Filesystem path to a custom local toolchain (contains `/` or `\` or
    /// starts with `.`).
    CustomPath(PathBuf),
    /// Any other custom linked toolchain name (e.g. `stage1`, `my-local`).
    CustomName(String),
}

impl ToolchainChannel {
    /// Parse a raw channel string into a structured [`ToolchainChannel`].
    pub fn parse(raw: &str) -> Result<Self, ToolchainChannelError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ToolchainChannelError::Empty);
        }
        if trimmed.contains('\0') {
            return Err(ToolchainChannelError::InvalidCharacters(raw.to_string()));
        }
        if trimmed.contains('/') || trimmed.contains('\\') || trimmed.starts_with('.') {
            return Ok(Self::CustomPath(PathBuf::from(trimmed)));
        }
        if trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(ToolchainChannelError::InvalidCharacters(raw.to_string()));
        }

        // Dated or moving named tracks: stable, beta, nightly.
        for track in ["nightly", "beta", "stable"] {
            if trimmed == track {
                return Ok(Self::Moving {
                    track: track.to_string(),
                    host: None,
                });
            }
            if let Some(rest) = trimmed
                .strip_prefix(track)
                .and_then(|s| s.strip_prefix('-'))
            {
                if let Some((date, host)) = parse_date_and_optional_host(rest) {
                    return Ok(match track {
                        "nightly" => Self::DatedNightly { date, host },
                        "beta" => Self::DatedBeta { date, host },
                        _ => Self::DatedStable { date, host },
                    });
                }
                if looks_like_host_triple(rest) {
                    return Ok(Self::Moving {
                        track: track.to_string(),
                        host: Some(rest.to_string()),
                    });
                }
                return Ok(Self::CustomName(trimmed.to_string()));
            }
        }

        // Exact semver `X.Y.Z[-<host>]` or moving minor `X.Y[-<host>]`.
        let (head, tail) = match trimmed.split_once('-') {
            Some((head, tail)) => (head, Some(tail)),
            None => (trimmed, None),
        };
        if is_three_part_semver(head) {
            match tail {
                None => {
                    return Ok(Self::PinnedSemver {
                        version: head.to_string(),
                        host: None,
                    });
                }
                Some(host) if looks_like_host_triple(host) => {
                    return Ok(Self::PinnedSemver {
                        version: head.to_string(),
                        host: Some(host.to_string()),
                    });
                }
                Some(_) => {
                    return Ok(Self::CustomName(trimmed.to_string()));
                }
            }
        }
        if is_two_part_minor(head) {
            match tail {
                None => {
                    return Ok(Self::Moving {
                        track: head.to_string(),
                        host: None,
                    });
                }
                Some(host) if looks_like_host_triple(host) => {
                    return Ok(Self::Moving {
                        track: head.to_string(),
                        host: Some(host.to_string()),
                    });
                }
                Some(_) => {
                    return Ok(Self::CustomName(trimmed.to_string()));
                }
            }
        }

        Ok(Self::CustomName(trimmed.to_string()))
    }

    /// Whether this channel always names the exact same compiler/manifest
    /// bytes forever.
    ///
    /// Moving tracks (`stable`, `beta`, `nightly`, `1.89`, including
    /// host-qualified variants like `nightly-x86_64-unknown-linux-gnu`),
    /// custom paths, and custom linked names are never immutable.
    #[must_use]
    pub fn is_immutable(&self) -> bool {
        matches!(
            self,
            Self::PinnedSemver { .. }
                | Self::DatedNightly { .. }
                | Self::DatedBeta { .. }
                | Self::DatedStable { .. }
        )
    }

    /// True only for a bare three-part semver pin (`1.98.1`, no host suffix).
    #[must_use]
    pub fn is_bare_pinned_semver(&self) -> bool {
        matches!(self, Self::PinnedSemver { host: None, .. })
    }

    /// The host suffix, if present.
    #[must_use]
    pub fn host(&self) -> Option<&str> {
        match self {
            Self::PinnedSemver { host, .. }
            | Self::DatedNightly { host, .. }
            | Self::DatedBeta { host, .. }
            | Self::DatedStable { host, .. }
            | Self::Moving { host, .. } => host.as_deref(),
            Self::CustomPath(_) | Self::CustomName(_) => None,
        }
    }

    /// Safe filename stem for caching an immutable channel manifest, or `None`
    /// for moving/custom channels.
    #[must_use]
    pub fn immutable_manifest_stem(&self) -> Option<String> {
        if !self.is_immutable() {
            return None;
        }
        Some(self.to_string())
    }
}

impl FromStr for ToolchainChannel {
    type Err = ToolchainChannelError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ToolchainChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PinnedSemver { version, host } => match host {
                Some(host) => write!(f, "{version}-{host}"),
                None => f.write_str(version),
            },
            Self::DatedNightly { date, host } => match host {
                Some(host) => write!(f, "nightly-{date}-{host}"),
                None => write!(f, "nightly-{date}"),
            },
            Self::DatedBeta { date, host } => match host {
                Some(host) => write!(f, "beta-{date}-{host}"),
                None => write!(f, "beta-{date}"),
            },
            Self::DatedStable { date, host } => match host {
                Some(host) => write!(f, "stable-{date}-{host}"),
                None => write!(f, "stable-{date}"),
            },
            Self::Moving { track, host } => match host {
                Some(host) => write!(f, "{track}-{host}"),
                None => f.write_str(track),
            },
            Self::CustomPath(path) => write!(f, "{}", path.display()),
            Self::CustomName(name) => f.write_str(name),
        }
    }
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_three_part_semver(s: &str) -> bool {
    let mut parts = s.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    is_digits(a) && is_digits(b) && is_digits(c)
}

fn is_two_part_minor(s: &str) -> bool {
    let mut parts = s.split('.');
    let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    is_digits(a) && is_digits(b)
}

fn parse_date_and_optional_host(rest: &str) -> Option<(String, Option<String>)> {
    let (date_part, after) = rest.split_at_checked(10)?;
    let mut parts = date_part.split('-');
    let (Some(y), Some(m), Some(d), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if y.len() != 4
        || m.len() != 2
        || d.len() != 2
        || !is_digits(y)
        || !is_digits(m)
        || !is_digits(d)
    {
        return None;
    }
    let month: u8 = m.parse().ok()?;
    let day: u8 = d.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if after.is_empty() {
        return Some((date_part.to_string(), None));
    }
    let host = after.strip_prefix('-')?;
    if looks_like_host_triple(host) {
        Some((date_part.to_string(), Some(host.to_string())))
    } else {
        None
    }
}

fn looks_like_host_triple(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() >= 3
        && parts.iter().all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_qualified_moving_channels_are_moving_and_not_immutable() {
        for raw in [
            "stable",
            "beta",
            "nightly",
            "1.89",
            "nightly-x86_64-unknown-linux-gnu",
            "stable-aarch64-apple-darwin",
            "beta-x86_64-pc-windows-msvc",
            "1.89-x86_64-unknown-linux-gnu",
        ] {
            let parsed = ToolchainChannel::parse(raw).expect(raw);
            assert!(
                matches!(parsed, ToolchainChannel::Moving { .. }),
                "expected Moving for {raw}, got {parsed:?}"
            );
            assert!(!parsed.is_immutable(), "{raw} must not be immutable");
            assert_eq!(parsed.to_string(), raw);
        }
    }

    #[test]
    fn pinned_semver_and_dated_channels_are_immutable() {
        for raw in [
            "1.89.0",
            "1.98.1-x86_64-unknown-linux-gnu",
            "nightly-2026-08-15",
            "nightly-2026-08-15-x86_64-unknown-linux-gnu",
            "beta-2026-01-02",
            "beta-2026-01-02-aarch64-apple-darwin",
            "stable-2026-05-01",
        ] {
            let parsed = ToolchainChannel::parse(raw).expect(raw);
            assert!(parsed.is_immutable(), "{raw} must be immutable");
            assert_eq!(parsed.to_string(), raw);
        }
        assert!(ToolchainChannel::parse("1.98.1")
            .unwrap()
            .is_bare_pinned_semver());
        assert!(!ToolchainChannel::parse("1.98.1-x86_64-unknown-linux-gnu")
            .unwrap()
            .is_bare_pinned_semver());
        assert!(!ToolchainChannel::parse("nightly-2026-08-15")
            .unwrap()
            .is_bare_pinned_semver());
    }

    #[test]
    fn rejects_empty_and_classifies_custom_paths_and_names_as_mutable() {
        assert!(ToolchainChannel::parse("").is_err());
        assert!(ToolchainChannel::parse("   ").is_err());
        assert!(ToolchainChannel::parse("1.90.0\0").is_err());
        assert!(ToolchainChannel::parse("1.90.0 extra").is_err());

        let path = ToolchainChannel::parse("/opt/rust-stage1").unwrap();
        assert!(matches!(path, ToolchainChannel::CustomPath(_)));
        assert!(!path.is_immutable());

        for custom in [
            "1.95.0-beta",
            "my-custom",
            "nightly-9999-99-99",
            "nightly-aééééé",
        ] {
            let parsed = ToolchainChannel::parse(custom).unwrap();
            assert!(!parsed.is_immutable(), "{custom} must not be immutable");
        }
    }
}

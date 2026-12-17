//! Strongly typed broker route, digest, version, session, and concurrency tokens
//! (soldr#5136).

use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::num::NonZeroUsize;
use std::str::FromStr;

/// Prefix required for every validated soldr-daemon broker route name.
pub const BROKER_SERVICE_NAME_PREFIX: &str = "soldr-daemon-";
/// Exact lowercase-hex suffix length on a [`BrokerServiceName`].
pub const BROKER_SERVICE_NAME_HEX_LEN: usize = 32;
/// Maximum byte length of a portable [`SessionId`].
pub const MAX_SESSION_ID_LEN: usize = 128;

/// Validation error returned by [`BrokerServiceName::parse`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid broker service name {raw:?}: expected `soldr-daemon-<32 lowercase hex chars>`")]
pub struct InvalidBrokerServiceName {
    pub raw: String,
}

/// Validated broker service route name of the form `soldr-daemon-<32 lowercase hex>`.
///
/// Prevents empty strings, path traversal (`../`), or `"legacy"` from entering
/// `soldr-daemon/generations/<key>` paths (soldr#5136).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct BrokerServiceName(String);

impl BrokerServiceName {
    /// Parse and validate a broker service route name.
    pub fn parse(raw: &str) -> Result<Self, InvalidBrokerServiceName> {
        let Some(hex) = raw.strip_prefix(BROKER_SERVICE_NAME_PREFIX) else {
            return Err(InvalidBrokerServiceName {
                raw: raw.to_owned(),
            });
        };
        if hex.len() != BROKER_SERVICE_NAME_HEX_LEN
            || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(InvalidBrokerServiceName {
                raw: raw.to_owned(),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Construct a validated route name from a 32-char lowercase hex prefix.
    pub fn from_hex_suffix(hex_32: &str) -> Result<Self, InvalidBrokerServiceName> {
        let candidate = format!("{BROKER_SERVICE_NAME_PREFIX}{hex_32}");
        Self::parse(&candidate)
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

impl AsRef<str> for BrokerServiceName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for BrokerServiceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for BrokerServiceName {
    type Err = InvalidBrokerServiceName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for BrokerServiceName {
    type Error = InvalidBrokerServiceName;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl<'de> Deserialize<'de> for BrokerServiceName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Validation error returned by [`Blake3Digest::parse_hex`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid blake3 hex digest {raw:?}: expected 64 lowercase hex characters")]
pub struct InvalidBlake3Digest {
    pub raw: String,
}

/// Fixed-width 32-byte BLAKE3 digest (soldr#5136).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Blake3Digest([u8; 32]);

impl Blake3Digest {
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn parse_hex(raw: &str) -> Result<Self, InvalidBlake3Digest> {
        if raw.len() != 64 {
            return Err(InvalidBlake3Digest {
                raw: raw.to_owned(),
            });
        }
        let mut out = [0u8; 32];
        let bytes = raw.as_bytes();
        for (idx, slot) in out.iter_mut().enumerate() {
            let hi =
                decode_lower_hex_nibble(bytes[idx * 2]).ok_or_else(|| InvalidBlake3Digest {
                    raw: raw.to_owned(),
                })?;
            let lo =
                decode_lower_hex_nibble(bytes[idx * 2 + 1]).ok_or_else(|| InvalidBlake3Digest {
                    raw: raw.to_owned(),
                })?;
            *slot = (hi << 4) | lo;
        }
        Ok(Self(out))
    }

    #[must_use]
    pub fn to_hex(&self) -> String {
        super::hex_lower(&self.0)
    }
}

const fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

impl fmt::Display for Blake3Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Blake3Digest {
    type Err = InvalidBlake3Digest;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(s)
    }
}

impl Serialize for Blake3Digest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Blake3Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse_hex(&raw).map_err(serde::de::Error::custom)
    }
}

/// Validation error returned when parsing [`BrokerVersion`] or [`ServiceVersion`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid version string {raw:?}: expected non-empty ASCII SemVer-compatible token")]
pub struct InvalidVersionToken {
    pub raw: String,
}

fn validate_version_token(raw: &str) -> Result<String, InvalidVersionToken> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || !trimmed.bytes().next().is_some_and(|b| b.is_ascii_digit())
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        || !trimmed.contains('.')
    {
        return Err(InvalidVersionToken {
            raw: raw.to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

/// Version of the running broker process itself (distinct from [`ServiceVersion`],
/// soldr#5050 / soldr#5136).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct BrokerVersion(String);

impl BrokerVersion {
    pub fn parse(raw: &str) -> Result<Self, InvalidVersionToken> {
        validate_version_token(raw).map(Self)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for BrokerVersion {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for BrokerVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for BrokerVersion {
    type Err = InvalidVersionToken;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl<'de> Deserialize<'de> for BrokerVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Version of a routed backend service requested or installed in a service
/// definition (distinct from [`BrokerVersion`], soldr#5050 / soldr#5136).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ServiceVersion(String);

impl ServiceVersion {
    pub fn parse(raw: &str) -> Result<Self, InvalidVersionToken> {
        validate_version_token(raw).map(Self)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for ServiceVersion {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ServiceVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ServiceVersion {
    type Err = InvalidVersionToken;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl<'de> Deserialize<'de> for ServiceVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Validation error returned by [`SessionId::parse`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid session id {raw:?}: use 1-{MAX_SESSION_ID_LEN} ASCII letters, \
     digits, '.', '_', or '-', excluding '.' and '..'"
)]
pub struct InvalidSessionId {
    pub raw: String,
}

/// Validated, path-safe cache session identifier (soldr#4615 / soldr#5136).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    pub fn parse(raw: &str) -> Result<Self, InvalidSessionId> {
        let valid = !raw.is_empty()
            && raw.len() <= MAX_SESSION_ID_LEN
            && raw != "."
            && raw != ".."
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(InvalidSessionId {
                raw: raw.to_owned(),
            })
        }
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

impl AsRef<str> for SessionId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SessionId {
    type Err = InvalidSessionId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl<'de> Deserialize<'de> for SessionId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Compile-concurrency envelope guaranteeing `1 <= floor <= current <= ceiling`
/// across every increment, decrement, and ceiling cap (soldr#4968 / soldr#5136).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundedConcurrency {
    floor: NonZeroUsize,
    ceiling: NonZeroUsize,
    current: NonZeroUsize,
}

impl BoundedConcurrency {
    /// Create a bounded concurrency state, normalizing `ceiling >= floor` and
    /// clamping `current` into `[floor, ceiling]`.
    #[must_use]
    pub fn new(floor: NonZeroUsize, ceiling: NonZeroUsize, current: NonZeroUsize) -> Self {
        let ceiling = ceiling.max(floor);
        let current = current.clamp(floor, ceiling);
        Self {
            floor,
            ceiling,
            current,
        }
    }

    /// Create a bounded concurrency state starting at `floor`.
    #[must_use]
    pub fn at_floor(floor: NonZeroUsize, ceiling: NonZeroUsize) -> Self {
        Self::new(floor, ceiling, floor)
    }

    #[must_use]
    pub const fn floor(self) -> NonZeroUsize {
        self.floor
    }

    #[must_use]
    pub const fn ceiling(self) -> NonZeroUsize {
        self.ceiling
    }

    #[must_use]
    pub const fn current(self) -> NonZeroUsize {
        self.current
    }

    #[must_use]
    pub const fn is_adaptive(self) -> bool {
        self.ceiling.get() > self.floor.get()
    }

    /// Set `current` to `target`, clamped into `[floor, ceiling]`.
    #[must_use]
    pub fn set(self, target: usize) -> Self {
        let clamped = target.clamp(self.floor.get(), self.ceiling.get());
        let current = NonZeroUsize::new(clamped).unwrap_or(self.floor);
        Self { current, ..self }
    }

    /// Decrement `current` by `delta`, never dropping below `floor`.
    #[must_use]
    pub fn decrement(self, delta: usize) -> Self {
        self.set(self.current.get().saturating_sub(delta))
    }

    /// Increment `current` by `delta`, never exceeding `ceiling`.
    #[must_use]
    pub fn increment(self, delta: usize) -> Self {
        self.set(self.current.get().saturating_add(delta))
    }

    /// Lower `ceiling` to at most `cap` while preserving `floor <= current <= ceiling`.
    #[must_use]
    pub fn cap_ceiling(self, cap: usize) -> Self {
        let new_ceiling_val = cap.min(self.ceiling.get()).max(self.floor.get());
        let ceiling = NonZeroUsize::new(new_ceiling_val).unwrap_or(self.floor);
        let current = self.current.clamp(self.floor, ceiling);
        Self {
            floor: self.floor,
            ceiling,
            current,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_service_name_rejects_empty_traversal_and_legacy() {
        assert!(BrokerServiceName::parse("").is_err());
        assert!(BrokerServiceName::parse("../escape").is_err());
        assert!(BrokerServiceName::parse("legacy").is_err());
        assert!(BrokerServiceName::parse("soldr-daemon-../escape").is_err());
        assert!(BrokerServiceName::parse("soldr-daemon-ZZZZ").is_err());
        assert!(BrokerServiceName::parse("soldr-daemon-0123456789abcdef").is_err());
        assert!(BrokerServiceName::parse("soldr-daemon-0123456789ABCDEF0123456789abcdef").is_err());

        let valid = "soldr-daemon-0123456789abcdef0123456789abcdef";
        let parsed = BrokerServiceName::parse(valid).expect("valid route name");
        assert_eq!(parsed.as_str(), valid);
    }

    #[test]
    fn blake3_digest_round_trips_hex() {
        let hex = "0123456789abcdef".repeat(4);
        let digest = Blake3Digest::parse_hex(&hex).expect("valid blake3 digest");
        assert_eq!(digest.to_hex(), hex);
        assert!(Blake3Digest::parse_hex("short").is_err());
        assert!(Blake3Digest::parse_hex(&"G".repeat(64)).is_err());
    }

    #[test]
    fn broker_and_service_versions_validate_semver_tokens() {
        let broker = BrokerVersion::parse("1.2.3").expect("broker version");
        let service = ServiceVersion::parse("1.2.4-rc.1+build").expect("service version");
        assert_eq!(broker.as_str(), "1.2.3");
        assert_eq!(service.as_str(), "1.2.4-rc.1+build");
        assert!(BrokerVersion::parse("").is_err());
        assert!(BrokerVersion::parse(".").is_err());
        assert!(BrokerVersion::parse("..").is_err());
        assert!(ServiceVersion::parse("invalid").is_err());
        assert!(ServiceVersion::parse("../1.0.0").is_err());
    }

    #[test]
    fn session_id_rejects_traversal_and_empty() {
        assert!(SessionId::parse("").is_err());
        assert!(SessionId::parse(".").is_err());
        assert!(SessionId::parse("..").is_err());
        assert!(SessionId::parse("a/b").is_err());
        assert!(SessionId::parse(&"x".repeat(MAX_SESSION_ID_LEN + 1)).is_err());
        assert_eq!(
            SessionId::parse("ci-run_42.a").expect("valid").as_str(),
            "ci-run_42.a"
        );
    }

    #[test]
    fn bounded_concurrency_preserves_floor_le_current_le_ceiling_across_all_decrements() {
        for floor_val in 1..=8 {
            for ceiling_val in floor_val..=16 {
                let floor = NonZeroUsize::new(floor_val).expect("non-zero");
                let ceiling = NonZeroUsize::new(ceiling_val).expect("non-zero");
                let mut state = BoundedConcurrency::new(floor, ceiling, ceiling);
                assert!(state.floor() <= state.current());
                assert!(state.current() <= state.ceiling());

                for delta in [0usize, 1, 2, 5, 100, usize::MAX] {
                    let shrunk = state.decrement(delta);
                    assert!(shrunk.floor() <= shrunk.current());
                    assert!(shrunk.current() <= shrunk.ceiling());
                    assert_eq!(shrunk.floor(), floor);
                    assert_eq!(shrunk.ceiling(), ceiling);
                }

                for _ in 0..=ceiling_val + 4 {
                    state = state.decrement(1);
                    assert!(state.floor() <= state.current());
                    assert!(state.current() <= state.ceiling());
                }
                assert_eq!(state.current(), floor);

                for delta in [1usize, 3, 50, usize::MAX] {
                    state = state.increment(delta);
                    assert!(state.floor() <= state.current());
                    assert!(state.current() <= state.ceiling());
                }
                assert_eq!(state.current(), ceiling);

                for cap in [0usize, 1, floor_val, ceiling_val, ceiling_val + 10] {
                    let capped = state.cap_ceiling(cap);
                    assert!(capped.floor() <= capped.current());
                    assert!(capped.current() <= capped.ceiling());
                    assert_eq!(capped.floor(), floor);
                }
            }
        }
    }
}

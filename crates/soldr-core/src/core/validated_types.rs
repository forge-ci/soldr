//! Validated domain value types replacing raw `String` and `PathBuf`
//! sentinels across soldr (soldr#5135).
//!
//! - [`NonEmptyString`]: non-empty, non-whitespace-only UTF-8 string.
//! - [`RustcVersionLine`]: non-empty single-line `rustc -V` output (prevents
//!   empty-string `"" == ""` cook marker false hits).
//! - [`Sha256Hex`]: 32-byte SHA-256 digest validated from 64 lowercase hex
//!   digits at parse time (safe to join into paths).
//! - [`TargetSpec`]: known [`TargetTriple`] or validated custom triple.
//! - [`WorkspaceRoot`] and [`WorkspaceRelPath`]: validated workspace anchor
//!   and portable relative path rejecting `..`, absolute paths, and NUL.

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use super::target_triple::TargetTriple;

/// Validation error returned when constructing a validated domain value type.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValidationError {
    #[error("value cannot be empty or whitespace-only")]
    Empty,
    #[error("value contains NUL byte")]
    ContainsNul,
    #[error("invalid sha256 hex digest (expected 64 lowercase hex digits): {0:?}")]
    InvalidSha256(String),
    #[error("invalid workspace root path (must be an absolute directory): {0}")]
    InvalidWorkspaceRoot(String),
    #[error("invalid workspace-relative path (must be relative without `..` or NUL): {0}")]
    InvalidWorkspaceRelPath(String),
    #[error("invalid target specification: {0:?}")]
    InvalidTargetSpec(String),
}

// ---------------------------------------------------------------------------
// NonEmptyString
// ---------------------------------------------------------------------------

/// A UTF-8 string guaranteed to contain at least one non-whitespace character
/// and no NUL bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NonEmptyString(String);

impl NonEmptyString {
    /// Validate and wrap `raw`, rejecting empty, whitespace-only, or
    /// NUL-containing values.
    pub fn new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.contains('\0') {
            return Err(ValidationError::ContainsNul);
        }
        if value.trim().is_empty() {
            return Err(ValidationError::Empty);
        }
        Ok(Self(value))
    }

    /// Trim surrounding whitespace and validate non-emptiness.
    pub fn parse_trimmed(raw: &str) -> Result<Self, ValidationError> {
        Self::new(raw.trim())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for NonEmptyString {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NonEmptyString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for NonEmptyString {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl Serialize for NonEmptyString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for NonEmptyString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

// ---------------------------------------------------------------------------
// RustcVersionLine
// ---------------------------------------------------------------------------

/// Validated non-empty first line of `rustc -V` output (soldr#5135).
///
/// Wrapping [`NonEmptyString`] makes an empty fallback unrepresentable, so
/// warm-cook markers can never match `"" == ""` when `rustc -V` failed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct RustcVersionLine(NonEmptyString);

impl<'de> Deserialize<'de> for RustcVersionLine {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw.contains('\n') || raw.contains('\r') {
            return Err(serde::de::Error::custom(
                "rustc version line must be a single line",
            ));
        }
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

impl RustcVersionLine {
    /// Parse the first line of `rustc -V` output, trimming whitespace and
    /// rejecting empty or NUL-containing lines.
    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        if raw.contains('\0') {
            return Err(ValidationError::ContainsNul);
        }
        let first = raw.lines().next().unwrap_or_default().trim();
        NonEmptyString::new(first).map(Self)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    #[must_use]
    pub fn into_inner(self) -> String {
        self.0.into_inner()
    }
}

impl AsRef<str> for RustcVersionLine {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for RustcVersionLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RustcVersionLine {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

// ---------------------------------------------------------------------------
// Sha256Hex
// ---------------------------------------------------------------------------

/// A validated 256-bit SHA-256 digest (32 raw bytes, formatted as 64
/// lowercase hexadecimal characters).
///
/// Safe to embed directly in cache filenames because every byte formats strictly
/// to `[0-9a-f]`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Hex([u8; 32]);

impl Sha256Hex {
    /// Construct from raw 32-byte digest.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Strictly parse 64 lowercase ASCII hexadecimal digits (`[0-9a-f]`).
    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        Self::parse_inner(raw, false)
    }

    /// Parse 64 ASCII hexadecimal digits, accepting uppercase letters and
    /// normalizing to lowercase bytes (for external manifests/sidecars).
    pub fn parse_ascii_case_insensitive(raw: &str) -> Result<Self, ValidationError> {
        Self::parse_inner(raw, true)
    }

    fn parse_inner(raw: &str, allow_upper: bool) -> Result<Self, ValidationError> {
        let bytes = raw.as_bytes();
        if bytes.len() != 64 {
            return Err(ValidationError::InvalidSha256(raw.to_string()));
        }
        let mut out = [0u8; 32];
        for (index, &[hi_byte, lo_byte]) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let hi = decode_nibble(hi_byte, allow_upper)
                .ok_or_else(|| ValidationError::InvalidSha256(raw.to_string()))?;
            let lo = decode_nibble(lo_byte, allow_upper)
                .ok_or_else(|| ValidationError::InvalidSha256(raw.to_string()))?;
            out[index] = (hi << 4) | lo;
        }
        Ok(Self(out))
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Format as 64 lowercase hexadecimal characters.
    #[must_use]
    pub fn to_hex(&self) -> String {
        super::hex_lower(&self.0)
    }
}

fn decode_nibble(byte: u8, allow_upper: bool) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' if allow_upper => Some(byte - b'A' + 10),
        _ => None,
    }
}

impl fmt::Debug for Sha256Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Sha256Hex").field(&self.to_hex()).finish()
    }
}

impl fmt::Display for Sha256Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Sha256Hex {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for Sha256Hex {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Sha256Hex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

// ---------------------------------------------------------------------------
// TargetSpec
// ---------------------------------------------------------------------------

/// A validated Rust target specification: either one of soldr's structured
/// [`TargetTriple`]s or a non-empty custom triple (e.g. `wasm32-unknown-unknown`,
/// `riscv64gc-unknown-none-elf`, or a custom JSON target spec).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TargetSpec {
    Known(TargetTriple),
    Custom(NonEmptyString),
}

impl TargetSpec {
    /// Parse a target triple string. Rejects empty strings, embedded NUL, and
    /// internal whitespace.
    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ValidationError::Empty);
        }
        if trimmed.contains('\0') || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(ValidationError::InvalidTargetSpec(raw.to_string()));
        }
        if let Ok(known) = TargetTriple::from_triple(trimmed) {
            return Ok(Self::Known(known));
        }
        Ok(Self::Custom(NonEmptyString::new(trimmed)?))
    }

    /// Parse a persisted/external target triple string, falling back to a
    /// `"unknown"` custom spec only if a legacy row is empty or malformed.
    #[must_use]
    pub fn from_stored(raw: &str) -> Self {
        Self::parse(raw).unwrap_or_else(|_| {
            Self::Custom(NonEmptyString::new("unknown").expect("non-empty fallback"))
        })
    }

    /// Borrow the Rust target triple string (e.g. `"x86_64-unknown-linux-gnu"`).
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Known(triple) => triple.as_str(),
            Self::Custom(raw) => raw.as_str(),
        }
    }

    /// Full Rust target triple string (e.g. `x86_64-unknown-linux-gnu`).
    #[must_use]
    pub fn triple(&self) -> String {
        self.as_str().to_owned()
    }

    /// Borrow the underlying [`TargetTriple`] when this is a known platform.
    #[must_use]
    pub fn as_known(&self) -> Option<&TargetTriple> {
        match self {
            Self::Known(triple) => Some(triple),
            Self::Custom(_) => None,
        }
    }
}

impl AsRef<str> for TargetSpec {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::ops::Deref for TargetSpec {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl From<TargetTriple> for TargetSpec {
    fn from(triple: TargetTriple) -> Self {
        Self::Known(triple)
    }
}

impl fmt::Display for TargetSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(triple) => write!(f, "{triple}"),
            Self::Custom(raw) => f.write_str(raw.as_str()),
        }
    }
}

impl FromStr for TargetSpec {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl PartialEq<&str> for TargetSpec {
    fn eq(&self, other: &&str) -> bool {
        self.triple() == *other
    }
}

impl PartialEq<str> for TargetSpec {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<String> for TargetSpec {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<TargetSpec> for String {
    fn eq(&self, other: &TargetSpec) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Serialize for TargetSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.triple())
    }
}

impl<'de> Deserialize<'de> for TargetSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

// ---------------------------------------------------------------------------
// WorkspaceRoot & WorkspaceRelPath
// ---------------------------------------------------------------------------

/// A validated absolute workspace root directory (never a `Cargo.toml` file
/// path, never relative, never containing NUL).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceRoot(PathBuf);

impl WorkspaceRoot {
    /// Wrap an absolute directory path as a [`WorkspaceRoot`].
    pub fn new(path: PathBuf) -> Result<Self, ValidationError> {
        let raw = path.to_string_lossy();
        if raw.is_empty() || raw.contains('\0') {
            return Err(ValidationError::InvalidWorkspaceRoot(raw.into_owned()));
        }
        if !path.is_absolute() {
            return Err(ValidationError::InvalidWorkspaceRoot(
                path.display().to_string(),
            ));
        }
        if path.file_name().is_some_and(|name| name == "Cargo.toml") {
            return Err(ValidationError::InvalidWorkspaceRoot(
                path.display().to_string(),
            ));
        }
        Ok(Self(path))
    }

    /// Derive the [`WorkspaceRoot`] directory from an absolute manifest path
    /// (e.g. `/repo/Cargo.toml` -> `/repo`).
    pub fn from_manifest_path(manifest: &Path) -> Result<Self, ValidationError> {
        let abs = std::path::absolute(manifest)
            .map_err(|_| ValidationError::InvalidWorkspaceRoot(manifest.display().to_string()))?;
        let dir = abs
            .parent()
            .ok_or_else(|| ValidationError::InvalidWorkspaceRoot(abs.display().to_string()))?;
        Self::new(dir.to_path_buf())
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }

    /// Join a validated workspace-relative path beneath this root.
    #[must_use]
    pub fn join_rel(&self, rel: &WorkspaceRelPath) -> PathBuf {
        self.0.join(rel.as_path())
    }

    /// Express `path` (which must live strictly inside this workspace) as a
    /// portable [`WorkspaceRelPath`].
    pub fn relative_path(&self, path: &Path) -> Result<WorkspaceRelPath, ValidationError> {
        let stripped = path
            .strip_prefix(&self.0)
            .map_err(|_| ValidationError::InvalidWorkspaceRelPath(path.display().to_string()))?;
        WorkspaceRelPath::parse(stripped)
    }
}

impl AsRef<Path> for WorkspaceRoot {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// A validated relative path inside a workspace: rejects empty paths, absolute
/// paths, parent-directory traversal (`..`), non-UTF-8 bytes, embedded NUL
/// bytes, and Unix literal backslashes inside a component (soldr#4238,
/// soldr#5600).
///
/// Portable cache hashers accept `&WorkspaceRelPath` rather than arbitrary
/// `&Path` so checkout-absolute paths, lossy UTF-8 replacement collisions, and
/// `a\b` vs `a/b` ambiguities cannot enter shared cache keys.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceRelPath {
    path: PathBuf,
    portable: String,
}

impl WorkspaceRelPath {
    /// Parse and validate a workspace-relative path.
    pub fn parse(raw: impl AsRef<Path>) -> Result<Self, ValidationError> {
        let path = raw.as_ref();
        // soldr#5600: reject non-UTF-8 inputs rather than silently collapsing
        // distinct byte sequences into U+FFFD replacement characters.
        let Some(text) = path.to_str() else {
            return Err(ValidationError::InvalidWorkspaceRelPath(
                path.display().to_string(),
            ));
        };
        if text.is_empty() || text.contains('\0') {
            return Err(ValidationError::InvalidWorkspaceRelPath(text.to_owned()));
        }
        if path.is_absolute() {
            return Err(ValidationError::InvalidWorkspaceRelPath(text.to_owned()));
        }
        let mut normalized = PathBuf::new();
        let mut segments: Vec<&str> = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => {
                    let Some(segment) = part.to_str() else {
                        return Err(ValidationError::InvalidWorkspaceRelPath(text.to_owned()));
                    };
                    // soldr#5600: on Unix, a filename containing a literal `\`
                    // is one component (`a\b`), whereas on Windows `\` is a
                    // separator (`a/b`). Reject literal backslashes inside
                    // normal components so portable keys are unambiguous.
                    if segment.contains('\\') {
                        return Err(ValidationError::InvalidWorkspaceRelPath(text.to_owned()));
                    }
                    normalized.push(part);
                    segments.push(segment);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(ValidationError::InvalidWorkspaceRelPath(text.to_owned()));
                }
            }
        }
        if segments.is_empty() {
            return Err(ValidationError::InvalidWorkspaceRelPath(text.to_owned()));
        }
        let portable = segments.join("/");
        Ok(Self {
            path: normalized,
            portable,
        })
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    /// Exact, non-lossy forward-slash-normalized UTF-8 representation suitable
    /// for cross-platform cache hashing.
    #[must_use]
    pub fn as_portable_str(&self) -> &str {
        &self.portable
    }

    /// Forward-slash-normalized UTF-8 representation suitable for cross-platform
    /// cache hashing.
    #[must_use]
    pub fn to_portable_string(&self) -> String {
        self.portable.clone()
    }

    /// Hash this portable relative path with explicit length-prefixed framing.
    pub fn hash_portable_key(&self, hasher: &mut kernal_api::hash::Sha256Hasher) {
        let bytes = self.portable.as_bytes();
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
}

impl AsRef<Path> for WorkspaceRelPath {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl fmt::Display for WorkspaceRelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.portable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_empty_string_and_rustc_version_line_reject_empty_and_nul() {
        assert!(NonEmptyString::new("").is_err());
        assert!(NonEmptyString::new("   \t\n").is_err());
        assert!(NonEmptyString::new("ok\0bad").is_err());
        assert_eq!(NonEmptyString::new("ok").unwrap().as_str(), "ok");

        assert!(RustcVersionLine::parse("").is_err());
        assert!(RustcVersionLine::parse("   \nrustc 1.98.1").is_err());
        assert!(RustcVersionLine::parse("rustc 1.98.1\0").is_err());
        let line = RustcVersionLine::parse("rustc 1.98.1 (abc 2026-01-01)\nsecond line").unwrap();
        assert_eq!(line.as_str(), "rustc 1.98.1 (abc 2026-01-01)");

        // Deserializing an empty or multi-line string into RustcVersionLine must fail.
        assert!(serde_json::from_str::<RustcVersionLine>("\"\"").is_err());
        assert!(serde_json::from_str::<RustcVersionLine>("\"   \\nrustc 1.98.1\"").is_err());
        assert!(serde_json::from_str::<RustcVersionLine>("\"rustc 1.98.1\\nextra\"").is_err());
        assert_eq!(
            serde_json::from_str::<RustcVersionLine>("\"rustc 1.98.1\"")
                .unwrap()
                .as_str(),
            "rustc 1.98.1"
        );
    }

    #[test]
    fn sha256_hex_enforces_64_lowercase_hex_digits() {
        let valid = "0123456789abcdef".repeat(4);
        let parsed = Sha256Hex::parse(&valid).unwrap();
        assert_eq!(parsed.to_hex(), valid);
        assert_eq!(parsed.to_string(), valid);

        // Reject uppercase, wrong length, path traversal, non-hex.
        assert!(Sha256Hex::parse(&valid.to_ascii_uppercase()).is_err());
        assert!(Sha256Hex::parse_ascii_case_insensitive(&valid.to_ascii_uppercase()).is_ok());
        assert!(Sha256Hex::parse("abcd").is_err());
        assert!(Sha256Hex::parse("../etc/passwd").is_err());
        assert!(Sha256Hex::parse(&format!("{}z", "a".repeat(63))).is_err());
    }

    #[test]
    fn target_spec_distinguishes_known_and_custom_triples() {
        let known = TargetSpec::parse("x86_64-unknown-linux-gnu").unwrap();
        assert!(matches!(known, TargetSpec::Known(_)));
        assert_eq!(known, "x86_64-unknown-linux-gnu");

        let custom = TargetSpec::parse("wasm32-unknown-unknown").unwrap();
        assert!(matches!(custom, TargetSpec::Custom(_)));
        assert_eq!(custom, "wasm32-unknown-unknown");

        assert!(TargetSpec::parse("").is_err());
        assert!(TargetSpec::parse("  ").is_err());
        assert!(TargetSpec::parse("x86_64 unknown").is_err());
        assert!(TargetSpec::parse("x86_64\0linux").is_err());
    }

    #[test]
    fn workspace_root_and_rel_path_enforce_invariants() {
        assert!(WorkspaceRoot::new(PathBuf::from("relative/dir")).is_err());
        assert!(WorkspaceRoot::new(PathBuf::from("/repo/Cargo.toml")).is_err());
        assert!(WorkspaceRoot::new(PathBuf::from("/repo\0bad")).is_err());

        let root = WorkspaceRoot::new(PathBuf::from("/repo/worktree")).unwrap();
        let rel = WorkspaceRelPath::parse("dylints/one").unwrap();
        assert_eq!(rel.to_portable_string(), "dylints/one");
        assert_eq!(
            root.join_rel(&rel),
            PathBuf::from("/repo/worktree/dylints/one")
        );
        assert_eq!(
            root.relative_path(Path::new("/repo/worktree/dylints/one"))
                .unwrap(),
            rel
        );
        assert!(root
            .relative_path(Path::new("/other/worktree/dylints/one"))
            .is_err());

        for bad in ["", ".", "..", "../escape", "a/../b", "/absolute", "a\0b"] {
            assert!(
                WorkspaceRelPath::parse(bad).is_err(),
                "{bad:?} must be rejected as WorkspaceRelPath"
            );
        }
    }

    #[test]
    fn workspace_rel_path_rejects_non_utf8_and_literal_backslash() {
        // soldr#5600: non-UTF-8 Unix filenames must be rejected rather than
        // colliding through lossy U+FFFD replacement.
        if let Some(raw_a) = crate::platform::fs::os_string_from_unix_bytes(b"src/\xff.rs") {
            let raw_b = crate::platform::fs::os_string_from_unix_bytes(b"src/\xfe.rs").unwrap();
            assert!(WorkspaceRelPath::parse(&raw_a).is_err());
            assert!(WorkspaceRelPath::parse(&raw_b).is_err());

            // soldr#5600: a Unix filename containing a literal backslash must not
            // collide with a slash-separated nested path.
            assert!(WorkspaceRelPath::parse(r"src/a\b.rs").is_err());
        }
    }
}

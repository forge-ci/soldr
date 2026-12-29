//! Dependency-neutral normalized path primitive for portable and host-keyed
//! cache boundaries (soldr#5600).
//!
//! Preserves the native `PathBuf` for filesystem I/O (never globally
//! lowercasing, resolving symlinks, or requiring existence) while computing an
//! unambiguous cache-key byte representation:
//!
//! - Lexically collapses `.` and safe `..` segments without touching the FS.
//! - Strips Windows extended-length verbatim prefixes (`\\?\` and `\\?\UNC\`).
//! - On Windows, normalizes `\` separators to `/` and optionally folds ASCII
//!   case for host-local lease/cache keys.
//! - On Unix, preserves case AND preserves literal `\` inside path components
//!   distinct from `/` separators (preventing `a\b` vs `a/b` collisions).
//! - For non-UTF-8 Unix paths, hashes raw encoded OS bytes rather than lossy
//!   U+FFFD replacement text (preventing collisions between distinct non-UTF-8
//!   names).

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};

use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::validated_types::{ValidationError, WorkspaceRelPath, WorkspaceRoot};
use crate::platform::host::facts::{os, HostOs};

/// A lexically normalized path paired with its unambiguous cache-key bytes
/// (soldr#5600).
///
/// Use [`WorkspaceRelPath`] for workspace-relative portable cache keys; use
/// [`NormalizedPath`] for absolute/host-scoped cache, lease, and report keys
/// where raw `PathBuf`/`String` hashing would otherwise split or collide across
/// separators, Windows verbatim prefixes, or lossy UTF-8 conversions.
#[derive(Debug, Clone)]
pub struct NormalizedPath {
    /// Lexically normalized native path preserving original casing for I/O.
    path: PathBuf,
    /// Unambiguous canonical key bytes for equality, ordering, and hashing.
    key_bytes: Vec<u8>,
}

impl NormalizedPath {
    /// Lexically normalize `path` using the current host OS conventions.
    #[must_use]
    pub fn new(path: impl AsRef<Path>) -> Self {
        let is_windows = os() == HostOs::Windows;
        let fold_case = matches!(os(), HostOs::Windows | HostOs::MacOs);
        Self::with_platform(path.as_ref(), is_windows, fold_case)
    }

    /// Validate that `path` is non-empty and NUL-free, then normalize it.
    pub fn try_new(path: impl AsRef<Path>) -> Result<Self, ValidationError> {
        let raw = path.as_ref();
        if raw.as_os_str().is_empty() {
            return Err(ValidationError::Empty);
        }
        if raw.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(ValidationError::ContainsNul);
        }
        Ok(Self::new(raw))
    }

    /// Normalize `path` with explicit platform flags (used by cross-OS tests
    /// and deterministic key builders).
    #[must_use]
    pub fn with_platform(path: &Path, is_windows: bool, fold_case: bool) -> Self {
        let normalized = lexical_normalize(path);
        let key_bytes = canonical_key_bytes(&normalized, is_windows, fold_case);
        Self {
            path: normalized,
            key_bytes,
        }
    }

    /// Native lexically normalized path suitable for filesystem I/O.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    /// Owned native path.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.path
    }

    /// Unambiguous canonical bytes for cache/lease hashing.
    #[must_use]
    pub fn key_bytes(&self) -> &[u8] {
        &self.key_bytes
    }

    /// Canonical UTF-8 key string when the underlying path is valid UTF-8.
    #[must_use]
    pub fn key_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.key_bytes).ok()
    }

    /// Join a relative segment onto this normalized path.
    #[must_use]
    pub fn join(&self, segment: impl AsRef<Path>) -> Self {
        Self::new(self.path.join(segment))
    }

    /// Canonicalize `path` on disk when possible, falling back to lexical
    /// normalization when the path does not exist or cannot be canonicalized.
    #[must_use]
    pub fn canonicalize_or_new(path: impl AsRef<Path>) -> Self {
        let raw = path.as_ref();
        match std::fs::canonicalize(raw) {
            Ok(canonical) => Self::new(canonical),
            Err(_) => Self::new(raw),
        }
    }

    /// Canonicalize `path` on disk, returning an I/O error if it fails.
    pub fn try_canonicalize(path: impl AsRef<Path>) -> std::io::Result<Self> {
        std::fs::canonicalize(path).map(Self::new)
    }

    /// Read a symbolic link target as a [`NormalizedPath`].
    pub fn read_link(path: impl AsRef<Path>) -> std::io::Result<Self> {
        std::fs::read_link(path).map(Self::new)
    }

    /// Return the current working directory as a [`NormalizedPath`].
    pub fn current_dir() -> std::io::Result<Self> {
        std::env::current_dir().map(Self::new)
    }

    /// Strip `base` prefix from this normalized path.
    pub fn strip_prefix(
        &self,
        base: impl AsRef<Path>,
    ) -> Result<Self, std::path::StripPrefixError> {
        self.path.strip_prefix(base).map(Self::new)
    }

    /// Return the current user's home directory as a [`NormalizedPath`].
    pub fn user_home_dir() -> Result<Self, crate::core::SoldrError> {
        crate::core::user_home_dir().map(Self::from)
    }

    /// Derive a strictly validated [`WorkspaceRelPath`] relative to `root`.
    pub fn relative_to(&self, root: &WorkspaceRoot) -> Result<WorkspaceRelPath, ValidationError> {
        root.relative_path(&self.path)
    }

    /// Hash this normalized path into `hasher` with length-prefixed framing.
    pub fn hash_into_sha256(&self, hasher: &mut Sha256Hasher) {
        hasher.update((self.key_bytes.len() as u64).to_le_bytes());
        hasher.update(&self.key_bytes);
    }
}

/// Lexically normalize `.` and safe `..` components without touching the
/// filesystem (never resolves symlinks or requires existence).
#[must_use]
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(components.last(), Some(Component::Normal(_))) {
                    components.pop();
                } else {
                    components.push(component);
                }
            }
            other @ Component::Prefix(_)
            | other @ Component::RootDir
            | other @ Component::Normal(_) => components.push(other),
        }
    }
    if components.is_empty() && !path.as_os_str().is_empty() {
        return PathBuf::from(".");
    }
    components.iter().collect()
}

/// Strip Windows extended-length verbatim prefixes (`\\?\` and `\\?\UNC\`).
#[must_use]
pub fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if let Some(unc) = rest
            .strip_prefix("UNC\\")
            .or_else(|| rest.strip_prefix("unc\\"))
        {
            format!(r"\\{unc}")
        } else {
            rest.to_string()
        }
    } else {
        raw.to_string()
    }
}

/// Compute unambiguous key bytes for an already lexically-normalized path.
///
/// On Windows (`is_windows = true`), strips `\\?\` / `\\?\UNC\`, normalizes
/// `\` to `/`, and folds case when `fold_case` is set.
/// On Unix (`is_windows = false`), keeps literal `\` distinct from `/` (by
/// hashing component boundaries with `/` only between OS components and never
/// replacing `\` inside a `Component::Normal`), preserves exact raw bytes for
/// non-UTF-8 paths (zero U+FFFD collision), and optionally folds case on macOS.
fn canonical_key_bytes(path: &Path, is_windows: bool, fold_case: bool) -> Vec<u8> {
    let Some(text) = path.to_str() else {
        // Non-UTF-8 OS bytes: prefix with a tag byte (0x00) so raw encoded
        // bytes can never collide with valid UTF-8 key bytes.
        let raw = path.as_os_str().as_encoded_bytes();
        let mut out = Vec::with_capacity(raw.len() + 1);
        out.push(0);
        out.extend_from_slice(raw);
        return out;
    };

    let stripped = strip_windows_verbatim_prefix(text);
    if is_windows {
        let slashes = stripped.replace('\\', "/");
        if fold_case {
            slashes.to_ascii_lowercase().into_bytes()
        } else {
            slashes.into_bytes()
        }
    } else if fold_case {
        stripped.to_lowercase().into_bytes()
    } else {
        stripped.into_bytes()
    }
}

impl PartialEq for NormalizedPath {
    fn eq(&self, other: &Self) -> bool {
        self.key_bytes == other.key_bytes
    }
}

impl Eq for NormalizedPath {}

impl Hash for NormalizedPath {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_bytes.hash(state);
    }
}

impl PartialOrd for NormalizedPath {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for NormalizedPath {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key_bytes.cmp(&other.key_bytes)
    }
}

impl AsRef<Path> for NormalizedPath {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<OsStr> for NormalizedPath {
    fn as_ref(&self) -> &OsStr {
        self.path.as_os_str()
    }
}

impl From<PathBuf> for NormalizedPath {
    fn from(path: PathBuf) -> Self {
        Self::new(path)
    }
}

impl From<&Path> for NormalizedPath {
    fn from(path: &Path) -> Self {
        Self::new(path)
    }
}

impl From<&PathBuf> for NormalizedPath {
    fn from(path: &PathBuf) -> Self {
        Self::new(path)
    }
}

impl fmt::Display for NormalizedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path.display())
    }
}

impl Serialize for NormalizedPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.path.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for NormalizedPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        PathBuf::deserialize(deserializer).map(Self::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_normalization_handles_dot_and_dotdot_without_fs_access() {
        let p = NormalizedPath::with_platform(
            Path::new("/nonexistent/repo/a/./b/../src/lib.rs"),
            false,
            false,
        );
        assert_eq!(p.as_path(), Path::new("/nonexistent/repo/a/src/lib.rs"));
        assert_eq!(p.key_str(), Some("/nonexistent/repo/a/src/lib.rs"));
    }

    #[test]
    fn windows_verbatim_unc_separators_and_case_normalize_equivalently() {
        let a =
            NormalizedPath::with_platform(Path::new(r"\\?\C:\Work\Repo\src\lib.rs"), true, true);
        let b = NormalizedPath::with_platform(Path::new("c:/work/repo/src/lib.rs"), true, true);
        assert_eq!(a, b);
        assert_eq!(a.key_str(), Some("c:/work/repo/src/lib.rs"));

        let unc_a =
            NormalizedPath::with_platform(Path::new(r"\\?\UNC\server\share\Repo"), true, true);
        let unc_b = NormalizedPath::with_platform(Path::new(r"\\SERVER\SHARE\repo"), true, true);
        assert_eq!(unc_a, unc_b);
        assert_eq!(unc_a.key_str(), Some("//server/share/repo"));
    }

    #[test]
    fn unix_literal_backslash_stays_distinct_from_path_separator() {
        let literal_backslash =
            NormalizedPath::with_platform(Path::new(r"dylints/a\b.rs"), false, false);
        let nested_dir = NormalizedPath::with_platform(Path::new("dylints/a/b.rs"), false, false);
        assert_ne!(
            literal_backslash, nested_dir,
            "Unix literal backslash must never collide with a path separator"
        );
    }

    #[test]
    fn try_new_rejects_empty_and_nul() {
        assert_eq!(NormalizedPath::try_new(""), Err(ValidationError::Empty));
        assert_eq!(
            NormalizedPath::try_new("a\0b"),
            Err(ValidationError::ContainsNul)
        );
        assert!(NormalizedPath::try_new("src/lib.rs").is_ok());
    }

    #[test]
    fn distinct_non_utf8_unix_names_do_not_collide() {
        let Some(raw_a) = crate::platform::fs::os_string_from_unix_bytes(b"/repo/src/\xff.rs")
        else {
            return;
        };
        let raw_b = crate::platform::fs::os_string_from_unix_bytes(b"/repo/src/\xfe.rs").unwrap();
        let a = NormalizedPath::with_platform(Path::new(&raw_a), false, false);
        let b = NormalizedPath::with_platform(Path::new(&raw_b), false, false);
        assert_ne!(
            a, b,
            "two distinct non-UTF-8 Unix filenames must never collapse into one cache key"
        );
        assert_ne!(a.key_bytes(), b.key_bytes());
    }
}

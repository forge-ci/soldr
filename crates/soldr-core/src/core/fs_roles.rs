//! Typed filesystem-role newtypes distinguishing read-only lower layers from
//! writable managed directories (soldr#5135).
//!
//! Conflating read-only `SOLDR_TOOLCHAIN_LOWER` paths with writable `RUSTUP_HOME`
//! or managed SDK paths caused speculative writes into read-only layers
//! (soldr#4890, soldr#4886) and swappable `(home: &Path, lower: &Path)` helper
//! signatures. These newtypes make the role explicit in the type system.

use std::path::{Path, PathBuf};

/// A directory located inside a read-only lower layer (`SOLDR_TOOLCHAIN_LOWER`
/// or a host-shared read-only tools root).
///
/// Soldr must NEVER write into a [`ReadOnlyLowerDir`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReadOnlyLowerDir(PathBuf);

impl ReadOnlyLowerDir {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }

    /// Derive a child directory that stays tagged as read-only.
    #[must_use]
    pub fn child(&self, rel: impl AsRef<Path>) -> Self {
        Self(self.0.join(rel))
    }
}

impl AsRef<Path> for ReadOnlyLowerDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// A writable `RUSTUP_HOME` directory managed or targeted for mutation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WritableRustupHome(PathBuf);

impl WritableRustupHome {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for WritableRustupHome {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// A writable managed SDK / tool directory under soldr's active root.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WritableManagedDir(PathBuf);

impl WritableManagedDir {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for WritableManagedDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// Provenance of a resolved SDK or tool bundle: either served in place from a
/// read-only lower layer, or materialized in soldr's writable managed root.
///
/// Consumers such as `xwin_case_overlay` match on [`BundleLocation`] and route
/// [`BundleLocation::ReadOnlyLower`] straight to a writable cache directory
/// without ever attempting a speculative write into the lower (even when
/// running as root or on Windows where read-only bits do not block writes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleLocation {
    /// Served in place from a read-only lower layer; never write here.
    ReadOnlyLower(ReadOnlyLowerDir),
    /// Materialized inside this invocation's writable managed root.
    WritableManaged(PathBuf),
}

impl BundleLocation {
    /// The underlying directory path for read-only consumers (include/lib flags,
    /// env vars, diagnostics).
    #[must_use]
    pub fn as_path(&self) -> &Path {
        match self {
            Self::ReadOnlyLower(dir) => dir.as_path(),
            Self::WritableManaged(dir) => dir.as_path(),
        }
    }

    /// Consume into the underlying [`PathBuf`].
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        match self {
            Self::ReadOnlyLower(dir) => dir.into_path_buf(),
            Self::WritableManaged(dir) => dir,
        }
    }

    /// Return a [`WritableManagedDir`] only when this bundle is writable.
    #[must_use]
    pub fn as_writable(&self) -> Option<WritableManagedDir> {
        match self {
            Self::ReadOnlyLower(_) => None,
            Self::WritableManaged(dir) => Some(WritableManagedDir::new(dir.clone())),
        }
    }

    /// True when this bundle comes from a read-only lower layer.
    #[must_use]
    pub fn is_read_only_lower(&self) -> bool {
        matches!(self, Self::ReadOnlyLower(_))
    }
}

impl AsRef<Path> for BundleLocation {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_location_preserves_read_only_vs_writable_role() {
        let lower = BundleLocation::ReadOnlyLower(ReadOnlyLowerDir::new(PathBuf::from("/ro/xwin")));
        assert!(lower.is_read_only_lower());
        assert!(lower.as_writable().is_none());
        assert_eq!(lower.as_path(), Path::new("/ro/xwin"));

        let writable = BundleLocation::WritableManaged(PathBuf::from("/rw/xwin"));
        assert!(!writable.is_read_only_lower());
        assert_eq!(
            writable.as_writable().unwrap().as_path(),
            Path::new("/rw/xwin")
        );
        assert_eq!(writable.into_path_buf(), PathBuf::from("/rw/xwin"));
    }
}

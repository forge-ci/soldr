//! Typed Dylint driver identity: the driver cache is keyed by the Dylint
//! version, so a driver for one cargo-dylint can never be found by another.
//!
//! cargo-dylint's own contract is `$DYLINT_DRIVER_PATH/<nightly>-<host>/dylint-driver`.
//! It carries no version. Two soldr builds that pin different cargo-dylint versions
//! but share a home (a remote-gate home, a developer's `~/.soldr` across an upgrade)
//! used to write the same directory. Each one then found the other's driver, rejected
//! it with "driver version is Some(\"6.8.0\"), expected \"6.2.0\"", and fell into a
//! minutes-long source build (gh-runner remote gate on dell-jw22zc3, 2026-12-19).
//!
//! Soldr now hands cargo-dylint a version-scoped root,
//! `<soldr root>/dylint/drivers/v<major>.<minor>.<patch>/`, built only from a
//! [`DylintDriverVersion`]. The `<nightly>-<host>` layout below it is unchanged,
//! so cargo-dylint and `dylint_testing` resolve drivers exactly as before.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::core::SoldrError;

/// A parsed Dylint release version (`major.minor.patch`), the identity that a
/// `dylint-driver -V` reports and a cargo-dylint expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DylintDriverVersion {
    major: u32,
    minor: u32,
    patch: u32,
}

impl DylintDriverVersion {
    /// The first Dylint whose `dylint_driver` build script can still check out
    /// rust-clippy: 6.2.x and older run `revparse_ext("master")`. rust-clippy's
    /// default branch is now `main`, so their source build fails with
    /// "revspec 'master' not found" for every nightly since 2025-05-14
    /// (the build script returns early for older nightlies). 6.3.2 checks out
    /// `main`.
    pub const FIRST_SOURCE_BUILDABLE: Self = Self::new(6, 3, 2);

    /// A version from its components.
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parse `6.8.0` or `v6.8.0`. Anything else (pre-release suffixes,
    /// missing components, a driver banner) is an error, not a guess.
    pub fn parse(text: &str) -> Result<Self, SoldrError> {
        let trimmed = text.trim();
        let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
        let mut parts = bare.split('.');
        let mut next = || -> Option<u32> {
            let part = parts.next()?;
            (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        };
        match (next(), next(), next(), parts.next()) {
            (Some(major), Some(minor), Some(patch), None) => Ok(Self::new(major, minor, patch)),
            _ => Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "invalid Dylint version `{text}`: expected `<major>.<minor>.<patch>`"
                ),
            }),
        }
    }

    /// The version this soldr's cargo-dylint registry pin names.
    pub fn pinned() -> Result<Self, SoldrError> {
        let pin = crate::fetch::known_tools::lookup_by_crate("cargo-dylint")
            .and_then(|spec| spec.pinned_version)
            .ok_or_else(|| SoldrError::InvalidConfiguration {
                message: "cargo-dylint must have a registry pin".into(),
            })?;
        Self::parse(pin)
    }

    /// The version a `dylint-driver -V` banner reports (its last word, for
    /// example `dylint-driver 6.8.0`), or `None` when it names none.
    pub fn from_driver_banner(stdout: &str) -> Option<Self> {
        stdout
            .split_whitespace()
            .last()
            .and_then(|word| Self::parse(word).ok())
    }

    /// The first nightly whose `dylint_driver` build script clones
    /// rust-clippy (`#[rustversion::since(2025-05-14)]` in its `build/main.rs`).
    const CLIPPY_CLONE_SINCE: (u32, u32, u32) = (2025, 5, 14);

    /// Whether `dylint_driver` at this version can still be built from
    /// source for `channel` (a dated nightly, optionally host-qualified).
    /// Older Dylint builds fine for a nightly before 2025-05-14, because its
    /// build script skips the clippy clone there; an undated `nightly` is
    /// today's, so it needs the clone.
    pub fn source_buildable_for(self, channel: &str) -> bool {
        if self >= Self::FIRST_SOURCE_BUILDABLE {
            return true;
        }
        nightly_date(channel).is_some_and(|date| date < Self::CLIPPY_CLONE_SINCE)
    }

    /// The directory name that scopes this version's drivers: `v6.8.0`.
    pub fn directory_name(self) -> String {
        format!("v{self}")
    }
}

/// `nightly-YYYY-MM-DD[-<host>]` -> `(YYYY, MM, DD)`.
fn nightly_date(channel: &str) -> Option<(u32, u32, u32)> {
    let date = channel.strip_prefix("nightly-")?.get(..10)?;
    let mut parts = date.split('-').map(|part| part.parse::<u32>().ok());
    match (parts.next()??, parts.next()??, parts.next()??) {
        (year, month, day) if date.as_bytes()[4] == b'-' && date.as_bytes()[7] == b'-' => {
            Some((year, month, day))
        }
        _ => None,
    }
}

impl fmt::Display for DylintDriverVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The `$DYLINT_DRIVER_PATH` root that cargo-dylint searches for
/// `<nightly>-<host>/dylint-driver`.
///
/// Soldr's own root can only be built from a [`DylintDriverVersion`]
/// ([`DylintDriverRoot::soldr_owned`]), so a driver staged for one version is
/// invisible to every other. A caller-set `DYLINT_DRIVER_PATH` is taken as-is
/// ([`DylintDriverRoot::caller_override`]); the `-V` probe still checks the
/// version a driver found there reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DylintDriverRoot {
    path: PathBuf,
    version: Option<DylintDriverVersion>,
}

impl DylintDriverRoot {
    /// `<soldr root>/dylint/drivers/v<version>`.
    pub fn soldr_owned(soldr_root: &Path, version: DylintDriverVersion) -> Self {
        Self {
            path: soldr_root
                .join("dylint")
                .join("drivers")
                .join(version.directory_name()),
            version: Some(version),
        }
    }

    /// A directory the caller chose. Soldr reads it and never writes there:
    /// [`ensure_dylint_driver`](super::ensure_dylint_driver) refuses it.
    pub fn caller_override(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            version: None,
        }
    }

    /// The root directory itself.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The version this root is scoped to, or `None` for a caller override.
    pub fn version(&self) -> Option<DylintDriverVersion> {
        self.version
    }

    /// cargo-dylint's per-toolchain directory under this root.
    pub fn toolchain_dir(&self, toolchain: &str) -> PathBuf {
        self.path.join(toolchain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_v_prefixed_versions() {
        assert_eq!(
            DylintDriverVersion::parse("6.8.0").unwrap(),
            DylintDriverVersion::new(6, 8, 0)
        );
        assert_eq!(
            DylintDriverVersion::parse(" v6.2.0\n").unwrap(),
            DylintDriverVersion::new(6, 2, 0)
        );
    }

    #[test]
    fn rejects_anything_but_three_numeric_components() {
        for bad in [
            "",
            "6",
            "6.6",
            "6.8.0.1",
            "6.8.0-rc1",
            "6..0",
            "x.y.z",
            "dylint-driver",
        ] {
            assert!(DylintDriverVersion::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn driver_banner_yields_its_version() {
        assert_eq!(
            DylintDriverVersion::from_driver_banner("dylint-driver 6.8.0\n"),
            Some(DylintDriverVersion::new(6, 8, 0))
        );
        assert_eq!(DylintDriverVersion::from_driver_banner(""), None);
        assert_eq!(DylintDriverVersion::from_driver_banner("garbage"), None);
    }

    #[test]
    fn soldr_owned_roots_differ_per_version() {
        let base = Path::new("/home/u/.soldr");
        let old = DylintDriverRoot::soldr_owned(base, DylintDriverVersion::new(6, 2, 0));
        let new = DylintDriverRoot::soldr_owned(base, DylintDriverVersion::new(6, 8, 0));
        assert_eq!(
            old.path(),
            Path::new("/home/u/.soldr/dylint/drivers/v6.2.0")
        );
        assert_eq!(
            new.path(),
            Path::new("/home/u/.soldr/dylint/drivers/v6.8.0")
        );
        assert_ne!(
            old.toolchain_dir("nightly-2026-11-13-x86_64-unknown-linux-gnu"),
            new.toolchain_dir("nightly-2026-11-13-x86_64-unknown-linux-gnu")
        );
        assert_eq!(new.version(), Some(DylintDriverVersion::new(6, 8, 0)));
    }

    #[test]
    fn caller_override_is_unscoped_and_verbatim() {
        let root = DylintDriverRoot::caller_override("/opt/drivers");
        assert_eq!(root.path(), Path::new("/opt/drivers"));
        assert_eq!(root.version(), None);
    }

    #[test]
    fn dylint_6_2_cannot_be_source_built_for_a_clippy_cloning_nightly() {
        let old = DylintDriverVersion::new(6, 2, 0);
        assert!(!old.source_buildable_for("nightly-2026-11-13"));
        assert!(!old.source_buildable_for("nightly-2026-11-13-x86_64-unknown-linux-gnu"));
        assert!(!old.source_buildable_for("nightly-2025-05-14"));
        assert!(!old.source_buildable_for("nightly"));
        assert!(old.source_buildable_for("nightly-2025-05-13"));
        assert!(old.source_buildable_for("nightly-2024-12-01-aarch64-apple-darwin"));
        for new in [
            DylintDriverVersion::new(6, 3, 2),
            DylintDriverVersion::new(6, 8, 0),
        ] {
            assert!(new.source_buildable_for("nightly-2026-11-13"), "{new}");
            assert!(new.source_buildable_for("nightly"), "{new}");
        }
    }

    #[test]
    fn the_registry_pin_parses_and_can_source_build() {
        let pinned = DylintDriverVersion::pinned().unwrap();
        assert!(
            pinned.source_buildable_for("nightly-2026-11-13"),
            "{pinned}"
        );
    }
}

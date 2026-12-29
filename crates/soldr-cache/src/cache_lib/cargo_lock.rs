//! Real Cargo lock probing for target cleanup (soldr#5356).

use kernal_api::platform::fs::{try_lock_exclusive_owned, OwnedFileLock};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Cargo's advisory flock sentinel files inside target and split build
/// directories (`CARGO_BUILD_BUILD_DIR`, soldr#5356).
///
/// Current Cargo acquires:
/// - [`Self::TargetLock`] (`.cargo-lock`): shared lock on target root/profile.
/// - [`Self::BuildLock`] (`.cargo-build-lock`): exclusive lock in the build dir.
/// - [`Self::ArtifactLock`] (`.cargo-artifact-lock`): exclusive lock during
///   artifact emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CargoLockKind {
    TargetLock,
    BuildLock,
    ArtifactLock,
}

impl CargoLockKind {
    /// Every Cargo lock sentinel filename recognized by soldr.
    pub const ALL: [Self; 3] = [Self::TargetLock, Self::BuildLock, Self::ArtifactLock];

    /// Raw filenames for every [`CargoLockKind`] in canonical order.
    pub const ALL_FILE_NAMES: [&'static str; 3] = [
        Self::TargetLock.file_name(),
        Self::BuildLock.file_name(),
        Self::ArtifactLock.file_name(),
    ];

    /// On-disk filename of this Cargo lock sentinel.
    #[must_use]
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::TargetLock => ".cargo-lock",
            Self::BuildLock => ".cargo-build-lock",
            Self::ArtifactLock => ".cargo-artifact-lock",
        }
    }

    /// Classify an entry filename as one of Cargo's known lock sentinels.
    #[must_use]
    pub fn from_file_name(name: &OsStr) -> Option<Self> {
        match name.to_str()? {
            ".cargo-lock" => Some(Self::TargetLock),
            ".cargo-build-lock" => Some(Self::BuildLock),
            ".cargo-artifact-lock" => Some(Self::ArtifactLock),
            _ => None,
        }
    }
}

impl fmt::Display for CargoLockKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.file_name())
    }
}

/// Classify a directory entry filename as one of Cargo's lock sentinels.
#[must_use]
pub fn is_cargo_lock_file_name(name: &OsStr) -> Option<CargoLockKind> {
    CargoLockKind::from_file_name(name)
}

/// Whether `dir` directly contains any Cargo lock sentinel file.
#[must_use]
pub fn dir_has_any_cargo_lock(dir: &Path) -> bool {
    CargoLockKind::ALL
        .iter()
        .any(|kind| dir.join(kind.file_name()).exists())
}

pub enum CargoLockProbe {
    Idle(CargoLockGuard),
    Active(PathBuf),
}

/// File handles whose exclusive locks remain held until the protected
/// operation completes.
pub struct CargoLockGuard {
    _files: Vec<OwnedFileLock>,
}

/// Whether an error means another process already holds the file lock.
///
/// Windows can reject the second open itself with ERROR_SHARING_VIOLATION
/// (32) or ERROR_LOCK_VIOLATION (33). Unix reports WouldBlock when
/// the lock is held.
pub fn lock_is_held(error: &io::Error) -> bool {
    crate::platform::fs::contention::is_lock_contention(error)
}

/// Probe and exclusively lock every Cargo lock sentinel directly inside `dir`
/// (non-recursive). Missing sentinel files are ignored; any lock currently held
/// by another process returns [`CargoLockProbe::Active`].
pub fn probe_dir_shallow(dir: &Path) -> io::Result<CargoLockProbe> {
    let mut lock_paths = Vec::new();
    for kind in CargoLockKind::ALL {
        let path = dir.join(kind.file_name());
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                lock_paths.push(path);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    lock_paths.sort();
    acquire_lock_paths(lock_paths)
}

/// Recursively discover Cargo's lock sentinels ([`CargoLockKind::ALL`]) and try
/// to acquire all of them. Existence alone is not activity: Cargo leaves these
/// files behind after builds. An unreadable directory or lock probe error is
/// returned so callers can fail closed.
pub fn probe(target_dir: &Path) -> io::Result<CargoLockProbe> {
    let mut lock_paths = Vec::new();
    let mut pending = vec![target_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = fs::read_dir(&dir)?;
        for entry in entries {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                pending.push(path);
            } else if file_type.is_file()
                && path.file_name().and_then(is_cargo_lock_file_name).is_some()
            {
                lock_paths.push(path);
            }
        }
    }
    lock_paths.sort();
    acquire_lock_paths(lock_paths)
}

fn acquire_lock_paths(lock_paths: Vec<PathBuf>) -> io::Result<CargoLockProbe> {
    let mut files: Vec<OwnedFileLock> = Vec::with_capacity(lock_paths.len());
    for path in lock_paths {
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) if lock_is_held(&error) => {
                return Ok(CargoLockProbe::Active(path));
            }
            Err(error) => return Err(error),
        };
        match try_lock_exclusive_owned(file) {
            Ok(guard) => files.push(guard),
            Err(error) if lock_is_held(&error) => {
                return Ok(CargoLockProbe::Active(path));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(CargoLockProbe::Idle(CargoLockGuard { _files: files }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_lock_kind_classifies_all_three_sentinels() {
        assert_eq!(
            is_cargo_lock_file_name(OsStr::new(".cargo-lock")),
            Some(CargoLockKind::TargetLock)
        );
        assert_eq!(
            is_cargo_lock_file_name(OsStr::new(".cargo-build-lock")),
            Some(CargoLockKind::BuildLock)
        );
        assert_eq!(
            is_cargo_lock_file_name(OsStr::new(".cargo-artifact-lock")),
            Some(CargoLockKind::ArtifactLock)
        );
        assert_eq!(is_cargo_lock_file_name(OsStr::new("Cargo.lock")), None);
        assert_eq!(is_cargo_lock_file_name(OsStr::new(".lock")), None);
        assert_eq!(CargoLockKind::ALL.len(), 3);
    }

    #[test]
    fn persistent_unlocked_lock_is_idle() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        for kind in CargoLockKind::ALL {
            let lock = temp.path().join(kind.file_name());
            fs::File::create(&lock).unwrap();
        }
        assert!(dir_has_any_cargo_lock(temp.path()));
        assert!(matches!(
            probe(temp.path()).unwrap(),
            CargoLockProbe::Idle(_)
        ));
    }

    #[test]
    fn held_lock_is_active() {
        for kind in CargoLockKind::ALL {
            let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let lock = temp.path().join(kind.file_name());
            let holder = fs::File::create(&lock).unwrap();
            let _guard = kernal_api::platform::fs::try_lock_exclusive(&holder).unwrap();
            assert!(
                matches!(
                    probe(temp.path()).unwrap(),
                    CargoLockProbe::Active(ref path) if path == &lock
                ),
                "probe must report Active for held {kind}"
            );
            assert!(
                matches!(
                    probe_dir_shallow(temp.path()).unwrap(),
                    CargoLockProbe::Active(ref path) if path == &lock
                ),
                "probe_dir_shallow must report Active for held {kind}"
            );
        }
    }

    #[test]
    fn nested_triple_profile_held_lock_is_active_and_unlocked_is_idle() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let nested = temp
            .path()
            .join("x86_64-unknown-linux-gnu")
            .join("debug")
            .join(CargoLockKind::TargetLock.file_name());
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        let holder = fs::File::create(&nested).unwrap();
        let guard = kernal_api::platform::fs::try_lock_exclusive(&holder).unwrap();
        assert!(matches!(
            probe(temp.path()).unwrap(),
            CargoLockProbe::Active(path) if path == nested
        ));
        drop(guard);
        drop(holder);
        assert!(matches!(
            probe(temp.path()).unwrap(),
            CargoLockProbe::Idle(_)
        ));
    }

    /// RED -> GREEN (soldr#5356): a split build dir or Cargo 1.99+ target holding
    /// only `debug/.cargo-build-lock` or `debug/.cargo-artifact-lock` (with NO
    /// `.cargo-lock`) must still report Active while locked and Idle once released.
    #[test]
    fn held_build_lock_and_artifact_lock_without_target_lock_are_active() {
        for kind in [CargoLockKind::BuildLock, CargoLockKind::ArtifactLock] {
            let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let nested = temp.path().join("debug").join(kind.file_name());
            fs::create_dir_all(nested.parent().unwrap()).unwrap();
            let holder = fs::File::create(&nested).unwrap();
            let guard = kernal_api::platform::fs::try_lock_exclusive(&holder).unwrap();
            assert!(
                matches!(
                    probe(temp.path()).unwrap(),
                    CargoLockProbe::Active(path) if path == nested
                ),
                "probe must detect held {kind} even when .cargo-lock is absent"
            );
            drop(guard);
            drop(holder);
            assert!(
                matches!(probe(temp.path()).unwrap(), CargoLockProbe::Idle(_)),
                "probe must report Idle once {kind} is released"
            );
        }
    }
}

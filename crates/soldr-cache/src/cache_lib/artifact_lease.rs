//! One host-wide lease per build artifact, and one guarded delete
//! (soldr#5326, meta soldr#5325). The on-disk protocol, which scripts join
//! with `flock`, is specified in `docs/ARTIFACT_LEASES.md`; change the two
//! together.
//!
//! - A **user** holds a shared OS lock ([`acquire_use`]) for as long as it
//!   uses the artifact. The OS releases it when the process dies.
//! - **Lease first, then look.** A user takes the lease and only then checks
//!   for, creates or opens the artifact ([`ArtifactUse::state`]). Anything it
//!   saw before may have been renamed away since.
//! - **A user that cannot register gets [`Unprotected`].** It must fail unless
//!   something else also says "in use" to every deleter, as Cargo's lock does
//!   for a compile in a `target/`. Roots, shims, toolchains and services have
//!   no such second signal.
//! - A **deleter** calls [`delete_artifact`]: exclusive lock without waiting,
//!   re-check under it, rename to a sibling, release, remove the renamed tree.
//!   A `target/` goes through [`super::target_lease::delete_target`], which
//!   has Cargo's check built in.
//! - **Unknown means in use.** Any error before the rename keeps the artifact.
//!
//! Lock files live in one directory per user, outside every cache root
//! (`SOLDR_ARTIFACT_LEASE_DIR`, default `~/.soldr-leases`). A lock file is
//! **never unlinked**: unlinking one that a process has open would give that
//! process and the next one different locks. The directory is bounded instead,
//! because a lock file is named by the first [`STRIPE_HEX`] hex digits of the
//! artifact's hash, so there are at most 65,536 empty files. Two artifacts
//! that share a name share a lock, which can only make a deleter skip (or a
//! user wait out another deletion); it never lets one delete a used artifact.
//!
//! A lease covers exactly the path it names. A user of something inside a
//! deletable directory (a `target/` inside a private root) also leases that
//! directory.

use crate::cache_lib::cargo_lock::lock_is_held;
use crate::cache_lib::path_safety::is_link_or_reparse;
use crate::core::{EnvKey, NormalizedPath};
use crate::platform::fs::identity::file_identity;
use crate::platform::fs::permissions::{mode, restore_mode};
use crate::platform::host::facts::{os, HostOs};
use kernal_api::hash::Sha256Hasher;
use kernal_api::platform::fs::{
    lock_shared_owned_for, try_lock_exclusive_owned, try_lock_shared_owned, OwnedFileLock,
};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Directory under the user's home that holds the lease files by default.
pub const DEFAULT_LEASE_DIR_NAME: &str = ".soldr-leases";
/// Protocol version subdirectory.
pub const PROTOCOL_DIR: &str = "v1";
/// Hex digits of the artifact hash that name its lock file.
pub const STRIPE_HEX: usize = 4;
/// Prefix of a tree that was renamed aside and is being removed.
pub const STAGING_PREFIX: &str = ".soldr-deleting-";
/// Subdirectory recording renamed trees that are still to be removed.
const PENDING_DIR: &str = "pending";

const WAIT_SLICE: Duration = Duration::from_millis(50);
const WAIT_REPORT_AFTER: Duration = Duration::from_secs(5);
const STAGING_ATTEMPTS: usize = 16;
const MAX_LINK_HOPS: usize = 40;
static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Absolute, symlink-resolved form of `path`, which need not exist: every
/// existing component is canonicalized and the missing tail is appended as
/// written. Fails when a component cannot be inspected.
pub fn resolve_artifact_path(path: &Path) -> io::Result<PathBuf> {
    resolve_hops(&std::path::absolute(path)?, 0)
}

fn resolve_hops(path: &Path, hops: usize) -> io::Result<PathBuf> {
    // The usual case, a path that exists, costs one call.
    match fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        whole => return whole,
    }
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component),
            Component::CurDir => {}
            // `resolved` holds no symlinks, so popping is what the kernel does.
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                let next = resolved.join(name);
                resolved = match fs::canonicalize(&next) {
                    Ok(canonical) => canonical,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        match fs::read_link(&next) {
                            // A dangling link: key on what it will name.
                            Ok(link) if hops < MAX_LINK_HOPS => {
                                resolve_hops(&resolved.join(link), hops + 1)?
                            }
                            Ok(_) => return Err(io::Error::other("too many symbolic links")),
                            Err(_) => next,
                        }
                    }
                    Err(error) => return Err(error),
                };
            }
        }
    }
    Ok(resolved)
}

/// Whether the current host's usual filesystem ignores path case.
pub(crate) fn host_folds_case() -> bool {
    matches!(os(), HostOs::Windows | HostOs::MacOs)
}

/// The bytes that are hashed for an already-resolved path. `fold_case` is set
/// on Windows and macOS, whose usual volumes ignore case. Routed through
/// [`NormalizedPath`] so verbatim-prefix stripping, case-folding, and lossless
/// non-UTF-8 encoding live in one place (soldr#5600).
pub(crate) fn hash_input(resolved: &Path, fold_case: bool) -> Vec<u8> {
    NormalizedPath::with_platform(resolved, false, fold_case)
        .key_bytes()
        .to_vec()
}

fn lock_file_name_for(resolved: &Path, fold_case: bool) -> String {
    let digest = Sha256Hasher::digest(hash_input(resolved, fold_case)).to_hex();
    format!("{}.lock", &digest[..STRIPE_HEX])
}

/// The lease directory: the books that users and deleters share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseDirectory {
    dir: PathBuf,
}

/// What a user finds at the artifact's path once it holds the lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactState {
    /// There, and the same one as when the lease was asked for, or new.
    Present,
    /// Not there, and was not when the lease was asked for.
    Absent,
    /// Was there when the lease was asked for; a deleter has since taken it.
    /// Create it again; nothing seen before the lease still holds.
    RenamedAway,
}

/// What can be seen of a path: absent, or present with its identity if the
/// host can tell it (Windows cannot for directories).
type Sighting = Option<Option<(Option<u64>, Option<u64>)>>;

fn sight(path: &Path) -> Sighting {
    fs::symlink_metadata(path).ok()?;
    Some(
        file_identity(path)
            .map(|id| (id.dev.or(id.volume_serial_number), id.ino.or(id.file_index))),
    )
}

fn state_between(before: Sighting, after: Sighting, waited: bool) -> ArtifactState {
    match (before, after) {
        (None, None) => ArtifactState::Absent,
        (None, Some(_)) => ArtifactState::Present,
        (Some(_), None) => ArtifactState::RenamedAway,
        (Some(Some(old)), Some(new)) if new != Some(old) => ArtifactState::RenamedAway,
        // Unidentifiable and we had to wait: assume the worst.
        (Some(None), Some(_)) if waited => ArtifactState::RenamedAway,
        (Some(_), Some(_)) => ArtifactState::Present,
    }
}

/// A held shared lease on one artifact.
#[must_use = "the artifact is only protected while the lease is held"]
#[derive(Debug)]
pub struct ArtifactUse {
    _lock: OwnedFileLock,
    lock_path: PathBuf,
    state: ArtifactState,
}

impl ArtifactUse {
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Whether the artifact is there, looked at under the lease.
    pub fn state(&self) -> ArtifactState {
        self.state
    }
}

/// The lease could not be taken, so a deleter may remove the artifact while it
/// is in use. Deliberately not an [`io::Error`]: `?` in an `io::Result`
/// function does not compile, and the caller has to decide. Fail, unless
/// another signal that every deleter honours also marks the artifact in use.
#[derive(Debug)]
#[must_use = "an unprotected artifact must not be used silently"]
pub struct Unprotected {
    artifact: PathBuf,
    cause: io::Error,
}

impl Unprotected {
    fn new(artifact: &Path, cause: io::Error) -> Self {
        Self {
            artifact: artifact.to_path_buf(),
            cause,
        }
    }

    pub fn cause(&self) -> &io::Error {
        &self.cause
    }
}

impl fmt::Display for Unprotected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "could not lease {}, so a cleanup may remove it while in use: {}",
            self.artifact.display(),
            self.cause
        )
    }
}

impl std::error::Error for Unprotected {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// A held exclusive lease: no user holds the artifact and none can start.
#[must_use = "the artifact is only reserved while the lease is held"]
#[derive(Debug)]
pub struct ArtifactExclusive {
    _lock: OwnedFileLock,
    lock_path: PathBuf,
}

/// Unforgeable, lifetime-bound proof that the caller holds a live exclusive
/// lease or OS lock authorizing recursive directory removal (soldr#5753).
///
/// Mirrors `StateDbOwnerProof<'a>`: private fields prevent forging a proof
/// without holding a live exclusive lease guard, and the `'a` lifetime ties
/// the proof to the guard so it cannot outlive the lock.
#[derive(Clone, Copy)]
pub struct DeletionLeaseProof<'a> {
    _lifetime: std::marker::PhantomData<&'a ()>,
}

impl ArtifactExclusive {
    /// Mint a [`DeletionLeaseProof`] tied to the lifetime of this exclusive
    /// artifact lease.
    pub fn deletion_proof(&self) -> DeletionLeaseProof<'_> {
        DeletionLeaseProof {
            _lifetime: std::marker::PhantomData,
        }
    }
}

impl crate::cache_lib::target_lease::TargetGcLease {
    /// Mint a [`DeletionLeaseProof`] tied to the lifetime of this exclusive
    /// per-target GC lease.
    pub fn deletion_proof(&self) -> DeletionLeaseProof<'_> {
        DeletionLeaseProof {
            _lifetime: std::marker::PhantomData,
        }
    }
}

impl crate::cache_lib::cargo_lock::CargoLockGuard {
    /// Mint a [`DeletionLeaseProof`] tied to the lifetime of this held
    /// exclusive Cargo `.cargo-lock` guard.
    pub fn deletion_proof(&self) -> DeletionLeaseProof<'_> {
        DeletionLeaseProof {
            _lifetime: std::marker::PhantomData,
        }
    }
}

impl crate::cache_lib::build_active::MaintenanceLease {
    /// Mint a [`DeletionLeaseProof`] tied to the lifetime of this exclusive
    /// root-maintenance lease.
    pub fn deletion_proof(&self) -> DeletionLeaseProof<'_> {
        DeletionLeaseProof {
            _lifetime: std::marker::PhantomData,
        }
    }
}

impl<'a> DeletionLeaseProof<'a> {
    /// Mint a [`DeletionLeaseProof`] from an exclusive OS file lock owned by a
    /// `soldr-cache` subsystem (such as `trash-reclaim.lock`).
    pub(crate) fn from_exclusive_file_lock(_lock: &'a OwnedFileLock) -> Self {
        Self {
            _lifetime: std::marker::PhantomData,
        }
    }
}

/// What [`delete_artifact`]'s re-check decided while the exclusive lock was
/// held. `Delete` carries whatever must stay held until the artifact has been
/// renamed aside (Cargo's own locks, a root's lease), or `()`.
pub enum Recheck<G> {
    Delete(G),
    Keep(String),
}

/// Why an artifact was kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepReason {
    /// A lease is held on it.
    InUse,
    /// The re-check said no.
    Recheck(String),
    /// Something could not be read or done, so it counts as in use.
    Unknown(String),
    /// The path is not something this function may remove.
    Unsafe(String),
}

impl fmt::Display for KeepReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("in use"),
            Self::Recheck(why) => write!(f, "kept by re-check: {why}"),
            Self::Unknown(why) => write!(f, "cannot tell, so in use: {why}"),
            Self::Unsafe(why) => write!(f, "refused: {why}"),
        }
    }
}

/// Result of [`delete_artifact`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    /// Gone from its path, but the renamed tree could not be fully removed. A
    /// later deletion beside it, or [`LeaseDirectory::reap_leftovers`],
    /// finishes the job.
    DeletedWithLeftover {
        leftover: PathBuf,
        error: String,
    },
    Missing,
    Kept(KeepReason),
}

/// How [`LeaseDirectory::try_delete`] reacts when renaming `resolved` to its
/// sibling staging path fails with `EXDEV` (`io::ErrorKind::CrossesDevices`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExdevPolicy {
    /// Never delete in place (default for [`delete_artifact`] and `target/`).
    KeepArtifact,
    /// On Linux overlayfs (`redirect_dir=off`), renaming a lower-layer
    /// directory to a sibling always returns `EXDEV`, whereas removing it
    /// creates an upper-layer whiteout (soldr#5572). Remove in place while
    /// keeping both the exclusive host lease and the caller's re-check guard
    /// held.
    RemoveInPlaceWhileLeased,
}

pub(crate) type RenameHook<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

/// Injected interleavings for tests.
#[derive(Default)]
pub(crate) struct DeleteHooks<'a> {
    pub before_lock: Option<&'a dyn Fn()>,
    pub after_release: Option<&'a dyn Fn(&Path)>,
    pub rename: Option<RenameHook<'a>>,
}

impl LeaseDirectory {
    /// The host-and-user-wide directory: `$SOLDR_ARTIFACT_LEASE_DIR`, else
    /// `~/.soldr-leases`, plus the protocol version.
    pub fn host() -> io::Result<Self> {
        match EnvKey::SoldrArtifactLeaseDir.get_os() {
            Some(value) if !value.is_empty() => Self::at(PathBuf::from(value)),
            _ => Self::at(
                crate::core::user_home_dir()
                    .map_err(io::Error::other)?
                    .join(DEFAULT_LEASE_DIR_NAME),
            ),
        }
    }

    /// The lease directory under `base`, which must be absolute so that every
    /// process means the same one.
    pub fn at(base: impl Into<PathBuf>) -> io::Result<Self> {
        let base = base.into();
        if !base.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("lease directory {} is not absolute", base.display()),
            ));
        }
        Ok(Self {
            dir: base.join(PROTOCOL_DIR),
        })
    }

    /// The directory holding the lock files.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// The lock file that stands for `artifact`.
    pub fn lock_path(&self, artifact: &Path) -> io::Result<PathBuf> {
        let resolved = resolve_artifact_path(artifact)?;
        Ok(self
            .dir
            .join(lock_file_name_for(&resolved, host_folds_case())))
    }

    /// Open a lock file for locking. Read access is all a lock needs, so a
    /// file another user created does not shut anyone out.
    fn open(&self, lock_path: &Path) -> io::Result<File> {
        match File::open(lock_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            opened => return opened,
        }
        self.create_books()?;
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            // Whatever the creator's umask, others can lock it.
            Ok(_) => add_mode(lock_path, 0o644),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        File::open(lock_path)
    }

    fn create_books(&self) -> io::Result<()> {
        if self.dir.is_dir() {
            return Ok(());
        }
        let base = self.dir.parent().filter(|base| !base.is_dir());
        fs::create_dir_all(&self.dir)?;
        base.into_iter()
            .chain([self.dir.as_path()])
            .for_each(|dir| add_mode(dir, 0o755));
        Ok(())
    }

    /// Take the shared lease, waiting while a deleter holds the artifact.
    pub fn acquire_use(&self, artifact: &Path) -> Result<ArtifactUse, Unprotected> {
        self.acquire_use_announcing(artifact, || ())
    }

    /// [`Self::acquire_use`], calling `on_wait` once before the first wait and
    /// holding its value until the lease is taken.
    pub(crate) fn acquire_use_announcing<W>(
        &self,
        artifact: &Path,
        on_wait: impl FnOnce() -> W,
    ) -> Result<ArtifactUse, Unprotected> {
        let before = sight(artifact);
        let (lock, lock_path, waited) = self
            .lock_shared(artifact, on_wait)
            .map_err(|error| Unprotected::new(artifact, error))?;
        Ok(ArtifactUse {
            _lock: lock,
            lock_path,
            state: state_between(before, sight(artifact), waited),
        })
    }

    /// The shared lock, its path, and whether a deleter had to be waited out.
    fn lock_shared<W>(
        &self,
        artifact: &Path,
        on_wait: impl FnOnce() -> W,
    ) -> io::Result<(OwnedFileLock, PathBuf, bool)> {
        let lock_path = self.lock_path(artifact)?;
        match try_lock_shared_owned(self.open(&lock_path)?) {
            Ok(lock) => return Ok((lock, lock_path, false)),
            Err(error) if is_retryable(&error) => {}
            Err(error) => return Err(error),
        }
        let _announced = on_wait();
        let started = Instant::now();
        let mut reported = false;
        loop {
            match lock_shared_owned_for(self.open(&lock_path)?, WAIT_SLICE) {
                Ok(lock) => return Ok((lock, lock_path, true)),
                Err(error) if is_retryable(&error) => {}
                Err(error) => return Err(error),
            }
            if !reported && started.elapsed() >= WAIT_REPORT_AFTER {
                reported = true;
                kernal_api::log::tracing::warn!(
                    artifact = %artifact.display(),
                    lock = %lock_path.display(),
                    "waiting for a cleanup to release this artifact"
                );
            }
        }
    }

    /// Take the exclusive lease without waiting. `Ok(None)` means in use.
    pub fn try_exclusive(&self, artifact: &Path) -> io::Result<Option<ArtifactExclusive>> {
        let lock_path = self.lock_path(artifact)?;
        match try_lock_exclusive_owned(self.open(&lock_path)?) {
            Ok(lock) => Ok(Some(ArtifactExclusive {
                _lock: lock,
                lock_path,
            })),
            Err(error) if lock_is_held(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// See [`delete_artifact`].
    pub fn delete_artifact<G>(
        &self,
        artifact: &Path,
        recheck: impl FnOnce(&Path) -> io::Result<Recheck<G>>,
    ) -> DeleteOutcome {
        self.delete_artifact_with_policy(
            artifact,
            &DeleteHooks::default(),
            ExdevPolicy::KeepArtifact,
            recheck,
        )
    }

    /// See [`delete_artifact_allowing_exdev_in_place`].
    pub fn delete_artifact_allowing_exdev_in_place<G>(
        &self,
        artifact: &Path,
        recheck: impl FnOnce(&Path) -> io::Result<Recheck<G>>,
    ) -> DeleteOutcome {
        self.delete_artifact_with_policy(
            artifact,
            &DeleteHooks::default(),
            ExdevPolicy::RemoveInPlaceWhileLeased,
            recheck,
        )
    }

    #[cfg(test)]
    pub(crate) fn delete_artifact_hooked<G>(
        &self,
        artifact: &Path,
        hooks: &DeleteHooks<'_>,
        recheck: impl FnOnce(&Path) -> io::Result<Recheck<G>>,
    ) -> DeleteOutcome {
        self.delete_artifact_with_policy(artifact, hooks, ExdevPolicy::KeepArtifact, recheck)
    }

    pub(crate) fn delete_artifact_with_policy<G>(
        &self,
        artifact: &Path,
        hooks: &DeleteHooks<'_>,
        exdev_policy: ExdevPolicy,
        recheck: impl FnOnce(&Path) -> io::Result<Recheck<G>>,
    ) -> DeleteOutcome {
        let outcome = self
            .try_delete(artifact, hooks, exdev_policy, recheck)
            .unwrap_or_else(DeleteOutcome::Kept);
        match &outcome {
            DeleteOutcome::Deleted
            | DeleteOutcome::Missing
            | DeleteOutcome::Kept(KeepReason::Recheck(_)) => {}
            DeleteOutcome::Kept(reason) => kernal_api::log::tracing::warn!(
                artifact = %artifact.display(),
                %reason,
                "artifact not deleted"
            ),
            DeleteOutcome::DeletedWithLeftover { leftover, error } => {
                kernal_api::log::tracing::warn!(
                    leftover = %leftover.display(),
                    %error,
                    "renamed artifact not fully removed"
                )
            }
        }
        outcome
    }

    fn try_delete<G>(
        &self,
        artifact: &Path,
        hooks: &DeleteHooks<'_>,
        exdev_policy: ExdevPolicy,
        recheck: impl FnOnce(&Path) -> io::Result<Recheck<G>>,
    ) -> Result<DeleteOutcome, KeepReason> {
        let unknown =
            |what: &str, error: io::Error| KeepReason::Unknown(format!("{what}: {error}"));
        match fs::symlink_metadata(artifact) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(DeleteOutcome::Missing)
            }
            Err(error) => return Err(unknown("inspect", error)),
            Ok(metadata) if is_link_or_reparse(&metadata) => {
                return Err(KeepReason::Unsafe("a symbolic link or junction".into()))
            }
            Ok(_) => {}
        }
        let resolved = resolve_artifact_path(artifact).map_err(|e| unknown("resolve", e))?;
        let books = resolve_artifact_path(&self.dir).map_err(|e| unknown("lease directory", e))?;
        let Some(parent) = resolved.parent().map(Path::to_path_buf) else {
            return Err(KeepReason::Unsafe("a filesystem root".into()));
        };
        if books.starts_with(&resolved) || resolved.starts_with(&books) {
            return Err(KeepReason::Unsafe("holds the lease directory".into()));
        }
        if let Some(hook) = hooks.before_lock {
            hook();
        }
        let Some(exclusive) = self
            .try_exclusive(&resolved)
            .map_err(|e| unknown("lease", e))?
        else {
            return Err(KeepReason::InUse);
        };
        let keep = match recheck(&resolved).map_err(|e| unknown("re-check", e))? {
            Recheck::Delete(keep) => keep,
            Recheck::Keep(why) => return Err(KeepReason::Recheck(why)),
        };
        // The staging lease is held until the tree is gone, so a concurrent
        // reaper leaves it alone and reaps it only if this process dies.
        let (staging, staging_lease) = self.reserve_staging(&parent, &exclusive)?;
        // A renamed tree beside a `target/` must not dirty the checkout, and
        // must be findable if this process dies.
        let hidden = HiddenFromGit::hide(&resolved);
        let record = self.record_pending(&staging);
        let renamed = hooks.rename.map_or_else(
            || fs::rename(&resolved, &staging),
            |f| f(&resolved, &staging),
        );
        if let Err(error) = renamed {
            hidden.into_iter().for_each(HiddenFromGit::undo);
            record.iter().for_each(|record| forget(record));
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(DeleteOutcome::Missing);
            }
            if exdev_policy == ExdevPolicy::RemoveInPlaceWhileLeased
                && error.kind() == io::ErrorKind::CrossesDevices
            {
                let removed = remove_tree(&resolved, &exclusive.deletion_proof());
                drop((keep, exclusive, staging_lease));
                self.reap_leftovers(&parent);
                return removed
                    .map(|()| DeleteOutcome::Deleted)
                    .map_err(|e| unknown("remove after cross-device rename", e));
            }
            return Err(unknown("rename aside", error));
        }
        drop(keep);
        drop(exclusive);
        if let Some(hook) = hooks.after_release {
            hook(&staging);
        }
        let removed = remove_tree(&staging, &staging_lease.deletion_proof());
        if removed.is_ok() {
            record.iter().for_each(|record| forget(record));
        }
        drop(staging_lease);
        self.reap_leftovers(&parent);
        Ok(match removed {
            Ok(()) => DeleteOutcome::Deleted,
            Err(error) => DeleteOutcome::DeletedWithLeftover {
                leftover: staging,
                error: error.to_string(),
            },
        })
    }

    fn reserve_staging(
        &self,
        parent: &Path,
        source: &ArtifactExclusive,
    ) -> Result<(PathBuf, ArtifactExclusive), KeepReason> {
        for _ in 0..STAGING_ATTEMPTS {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let staging = parent.join(format!(
                "{STAGING_PREFIX}{}-{nanos:x}-{}",
                std::process::id(),
                STAGING_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let lock_path = self
                .lock_path(&staging)
                .map_err(|e| KeepReason::Unknown(format!("lease: {e}")))?;
            if lock_path == source.lock_path {
                continue;
            }
            if let Some(lease) = self
                .try_exclusive(&staging)
                .map_err(|e| KeepReason::Unknown(format!("lease: {e}")))?
            {
                return Ok((staging, lease));
            }
        }
        Err(KeepReason::Unknown("no free staging name".into()))
    }

    fn record_pending(&self, staging: &Path) -> Option<PathBuf> {
        let pending = self.dir.join(PENDING_DIR);
        let record = pending.join(staging.file_name()?);
        fs::create_dir_all(&pending).ok()?;
        fs::write(&record, staging.to_str()?).ok()?;
        Some(record)
    }

    /// Remove every renamed tree, wherever it is, that these books record and
    /// whose deleter is gone. Daemon maintenance runs this, so a killed
    /// deleter's tree does not wait for another deletion beside it. Returns
    /// how many were removed.
    pub fn reap_pending(&self) -> usize {
        self.reap_pending_with(remove_tree)
    }

    fn reap_pending_with<F>(&self, mut remover: F) -> usize
    where
        F: FnMut(&Path, &DeletionLeaseProof<'_>) -> io::Result<()>,
    {
        let Ok(records) = fs::read_dir(self.dir.join(PENDING_DIR)) else {
            return 0;
        };
        let mut reaped = 0;
        for record in records.flatten() {
            let Ok(text) = fs::read_to_string(record.path()) else {
                continue;
            };
            let path = PathBuf::from(text);
            // Only ever remove the tree the record is named after.
            let named =
                path.file_name() == Some(record.file_name().as_os_str()) && is_staging_name(&path);
            if !named {
                continue;
            }
            let Ok(Some(lease)) = self.try_exclusive(&path) else {
                continue;
            };
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(metadata) if !is_link_or_reparse(&metadata) => {
                    match remover(&path, &lease.deletion_proof()) {
                        Ok(()) => reaped += 1,
                        Err(error) => {
                            if is_readonly_fs_error(&error) {
                                kernal_api::log::tracing::warn!(
                                    leftover = %path.display(),
                                    %error,
                                    "pending tree hit EROFS (read-only mount or subvolume); skipping until writable"
                                );
                            } else {
                                warn_leftover(&path, &error);
                            }
                            continue;
                        }
                    }
                }
                _ => continue,
            }
            forget(&record.path());
        }
        reaped
    }

    /// Remove renamed trees in `parent` whose deleter died. One that is still
    /// being removed is leased by its deleter and skipped. Returns how many
    /// were removed.
    pub fn reap_leftovers(&self, parent: &Path) -> usize {
        let Ok(entries) = fs::read_dir(parent) else {
            return 0;
        };
        let mut reaped = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_staging_name(&path)
                || !fs::symlink_metadata(&path).is_ok_and(|m| !is_link_or_reparse(&m))
            {
                continue;
            }
            if let Ok(Some(lease)) = self.try_exclusive(&path) {
                match remove_tree(&path, &lease.deletion_proof()) {
                    Ok(()) => reaped += 1,
                    Err(error) => warn_leftover(&path, &error),
                }
            }
        }
        reaped
    }
}

/// Add permission bits to something just created; never take any away.
fn add_mode(path: &Path, bits: u32) {
    let Some(current) = mode(path) else { return };
    let wanted = (current & 0o7777) | bits;
    if let Err(error) = restore_mode(path, Some(wanted)) {
        kernal_api::log::tracing::warn!(path = %path.display(), %error, "could not open up mode");
    }
}

fn is_staging_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(STAGING_PREFIX))
}

fn forget(record: &Path) {
    if let Err(error) = fs::remove_file(record) {
        warn_leftover(record, &error);
    }
}

fn warn_leftover(path: &Path, error: &io::Error) {
    kernal_api::log::tracing::warn!(
        leftover = %path.display(),
        %error,
        "could not remove a leftover of a deletion"
    );
}

/// A `.gitignore` with `*` written into a tree that is about to be renamed, so
/// that git never sees the renamed tree. Undone if the rename fails.
struct HiddenFromGit {
    file: PathBuf,
    previous: Option<Vec<u8>>,
}

impl HiddenFromGit {
    /// `None` when there is nothing to hide or it cannot be done. A full disk
    /// must not stop the deletion that would free it. Skips btrfs subvolumes
    /// so read-only snapshots do not incur pointless EROFS writes before rename.
    fn hide(tree: &Path) -> Option<Self> {
        if !fs::symlink_metadata(tree).ok()?.is_dir() {
            return None;
        }
        if crate::platform::fs::volume::is_btrfs_subvolume(tree) {
            return None;
        }
        let file = tree.join(".gitignore");
        let previous = match fs::symlink_metadata(&file) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Ok(metadata) if metadata.is_file() && !is_link_or_reparse(&metadata) => {
                Some(fs::read(&file).ok()?)
            }
            _ => return None,
        };
        let mut contents = previous.clone().unwrap_or_default();
        contents.extend_from_slice(b"\n*\n");
        let hidden = Self { file, previous };
        match fs::write(&hidden.file, contents) {
            Ok(()) => Some(hidden),
            Err(_) => {
                hidden.undo();
                None
            }
        }
    }

    fn undo(self) {
        let undone = match &self.previous {
            Some(contents) => fs::write(&self.file, contents),
            None => fs::remove_file(&self.file),
        };
        if let Err(error) = undone {
            kernal_api::log::tracing::warn!(
                file = %self.file.display(),
                %error,
                "could not restore after a failed deletion"
            );
        }
    }
}

fn is_retryable(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::TimedOut || lock_is_held(error)
}

fn is_readonly_fs_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::ReadOnlyFilesystem
}

/// Remove `path` using the supplied plain-directory and btrfs-subvolume
/// deleters, dispatching confirmed btrfs subvolumes (and `EROFS` fallbacks
/// on btrfs) to the subvolume deleter so read-only btrfs snapshots never loop
/// `EROFS` forever in `reap_pending` (ADV1-12, soldr#5828).
fn remove_dir_topology_aware<P, B, I>(
    path: &Path,
    is_subvol: I,
    mut remove_plain: P,
    mut delete_btrfs_subvol: B,
) -> io::Result<()>
where
    I: Fn(&Path) -> bool,
    P: FnMut(&Path) -> io::Result<()>,
    B: FnMut(&Path) -> io::Result<()>,
{
    if is_subvol(path) {
        return delete_btrfs_subvol(path);
    }
    match remove_plain(path) {
        Ok(()) => Ok(()),
        Err(err)
            if (is_readonly_fs_error(&err) || err.kind() == io::ErrorKind::PermissionDenied)
                && is_subvol(path) =>
        {
            delete_btrfs_subvol(path)
        }
        Err(err) if is_readonly_fs_error(&err) => {
            // A plain directory on btrfs may contain nested read-only
            // subvolumes (e.g. a worktree or snapshot root) that cause
            // `remove_dir_all` to fail with EROFS. Clear and delete any
            // nested subvolumes bottom-up, then retry plain removal once.
            if clear_nested_btrfs_subvolumes(path, &is_subvol, &mut delete_btrfs_subvol)? > 0 {
                remove_plain(path)
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

fn clear_nested_btrfs_subvolumes<I, B>(
    root: &Path,
    is_subvol: &I,
    delete_btrfs_subvol: &mut B,
) -> io::Result<usize>
where
    I: Fn(&Path) -> bool,
    B: FnMut(&Path) -> io::Result<()>,
{
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(0);
    };
    let mut deleted = 0usize;
    for entry in entries.flatten() {
        let child = entry.path();
        let Ok(meta) = fs::symlink_metadata(&child) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        if is_subvol(&child) {
            delete_btrfs_subvol(&child)?;
            deleted += 1;
        } else {
            deleted += clear_nested_btrfs_subvolumes(&child, is_subvol, delete_btrfs_subvol)?;
        }
    }
    Ok(deleted)
}

/// Recursively remove `path` while holding a live [`DeletionLeaseProof`]
/// (soldr#5753, soldr#5828). This is the sole production owner helper permitted
/// to call `std::fs::remove_dir_all` under `ban_unleased_remove_dir_all`.
///
/// Confirmed Btrfs subvolumes (including read-only snapshots) and trees
/// containing nested read-only Btrfs subvolumes are dispatched to
/// [`crate::platform::fs::volume::delete_btrfs_subvolume_sync`] so read-only
/// subvolumes never trap `reap_pending` in an infinite `EROFS` loop.
pub fn remove_dir_all_with_lease(path: &Path, _proof: &DeletionLeaseProof<'_>) -> io::Result<()> {
    remove_dir_topology_aware(
        path,
        crate::platform::fs::volume::is_btrfs_subvolume,
        |p| fs::remove_dir_all(p),
        crate::platform::fs::volume::delete_btrfs_subvolume_sync,
    )
}

/// Take the exclusive host-wide lease on `artifact` without waiting.
pub fn try_acquire_exclusive(artifact: &Path) -> io::Result<Option<ArtifactExclusive>> {
    LeaseDirectory::host()?.try_exclusive(artifact)
}

/// Acquire a host-wide exclusive lease on `path` (non-blocking) and
/// recursively remove it while holding [`DeletionLeaseProof`] (soldr#5753).
/// Returns `NotFound` if `path` is absent and `WouldBlock` if leased.
pub fn remove_dir_all_exclusive(path: &Path) -> io::Result<()> {
    let _ = fs::symlink_metadata(path)?;
    let Some(lease) = try_acquire_exclusive(path)? else {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("artifact lease is held for {}", path.display()),
        ));
    };
    remove_dir_all_with_lease(path, &lease.deletion_proof())
}

fn remove_tree(path: &Path, proof: &DeletionLeaseProof<'_>) -> io::Result<()> {
    let removed = if fs::symlink_metadata(path)?.is_dir() {
        remove_dir_all_with_lease(path, proof)
    } else {
        fs::remove_file(path)
    };
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Take the shared lease on `artifact` in [`LeaseDirectory::host`]. Do this
/// before looking for the artifact; see [`ArtifactUse::state`].
pub fn acquire_use(artifact: &Path) -> Result<ArtifactUse, Unprotected> {
    LeaseDirectory::host()
        .map_err(|error| Unprotected::new(artifact, error))?
        .acquire_use(artifact)
}

/// Remove `artifact` if nothing is using it.
///
/// Takes the exclusive lease without waiting, runs `recheck` under it, renames
/// the artifact to a sibling, releases, and removes the renamed tree. Every
/// failure before the rename keeps the artifact. There is no in-place
/// fallback. Cargo takes no lease, so a `target/` goes through
/// [`super::target_lease::delete_target`], never through this directly.
pub fn delete_artifact<G>(
    artifact: &Path,
    recheck: impl FnOnce(&Path) -> io::Result<Recheck<G>>,
) -> DeleteOutcome {
    match LeaseDirectory::host() {
        Ok(directory) => directory.delete_artifact(artifact, recheck),
        Err(error) => {
            kernal_api::log::tracing::warn!(
                artifact = %artifact.display(),
                %error,
                "artifact not deleted: no lease directory"
            );
            DeleteOutcome::Kept(KeepReason::Unknown(format!("lease directory: {error}")))
        }
    }
}

/// Remove `artifact` if nothing is using it, allowing an in-place removal
/// under the held exclusive lease and re-check guard if the sibling rename
/// hits `EXDEV` (`ErrorKind::CrossesDevices`, e.g. Linux overlayfs lower-layer
/// directories with `redirect_dir=off`, soldr#5572). Never call this for a
/// Cargo `target/` directory; use [`super::target_lease::delete_target`].
pub fn delete_artifact_allowing_exdev_in_place<G>(
    artifact: &Path,
    recheck: impl FnOnce(&Path) -> io::Result<Recheck<G>>,
) -> DeleteOutcome {
    match LeaseDirectory::host() {
        Ok(directory) => directory.delete_artifact_allowing_exdev_in_place(artifact, recheck),
        Err(error) => {
            kernal_api::log::tracing::warn!(
                artifact = %artifact.display(),
                %error,
                "artifact not deleted: no lease directory"
            );
            DeleteOutcome::Kept(KeepReason::Unknown(format!("lease directory: {error}")))
        }
    }
}

#[cfg(test)]
#[path = "artifact_lease_tests.rs"]
mod tests;

#[cfg(test)]
mod btrfs_reap_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn readonly_btrfs_subvolume_is_dispatched_to_subvol_deleter_instead_of_erofs_loop() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let subvol = temp.path().join("ro-snap");
        fs::create_dir_all(&subvol).unwrap();
        fs::write(subvol.join("payload"), b"immutable").unwrap();

        let plain_calls = AtomicUsize::new(0);
        let btrfs_calls = AtomicUsize::new(0);
        remove_dir_topology_aware(
            &subvol,
            |p| p == subvol,
            |_p| {
                plain_calls.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::from(io::ErrorKind::ReadOnlyFilesystem))
            },
            |p| {
                btrfs_calls.fetch_add(1, Ordering::SeqCst);
                fs::remove_dir_all(p)
            },
        )
        .expect("btrfs subvolume handler must clear ro and delete subvolume");

        assert_eq!(plain_calls.load(Ordering::SeqCst), 0);
        assert_eq!(btrfs_calls.load(Ordering::SeqCst), 1);
        assert!(!subvol.exists());
    }

    #[test]
    fn nested_readonly_btrfs_subvolume_recovers_after_erofs_and_clears_pending_record() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let books = LeaseDirectory::at(temp.path().join("books")).unwrap();
        let staging = temp.path().join(format!("{STAGING_PREFIX}999-abc-1"));
        let nested_subvol = staging.join("base-snap");
        fs::create_dir_all(&nested_subvol).unwrap();
        fs::write(nested_subvol.join("file"), b"ro").unwrap();

        let record = books.record_pending(&staging).expect("record pending");
        assert!(record.is_file());

        let btrfs_deleted = AtomicUsize::new(0);
        let reaped = books.reap_pending_with(|path, _proof| {
            remove_dir_topology_aware(
                path,
                |p| p == nested_subvol,
                |p| {
                    if nested_subvol.exists() {
                        Err(io::Error::from(io::ErrorKind::ReadOnlyFilesystem))
                    } else {
                        fs::remove_dir_all(p)
                    }
                },
                |p| {
                    btrfs_deleted.fetch_add(1, Ordering::SeqCst);
                    fs::remove_dir_all(p)
                },
            )
        });

        assert_eq!(reaped, 1);
        assert_eq!(btrfs_deleted.load(Ordering::SeqCst), 1);
        assert!(!staging.exists());
        assert!(
            !record.exists(),
            "pending record must be removed after btrfs subvolume cleanup"
        );
    }
}

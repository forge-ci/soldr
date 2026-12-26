//! Build activity tracking for cleanup coordination.
//!
//! The atomic flag is retained for cheap same-process checks, but the
//! cross-process authority is an OS-held lease file. A detached GC process can
//! therefore see a build owned by a different soldr process, and overlapping
//! sessions cannot clear one another's activity.

use crate::cache_lib::artifact_lease::{acquire_use, ArtifactUse};
use crate::cache_lib::cargo_lock::lock_is_held;
pub use crate::cache_lib::target_lease::{
    target_has_waiting_build, target_lease_key, target_lease_lock_path, try_lock_target_for_gc,
    TargetBuildLease, TargetBusyReason, TargetGcLease, TargetGcLockOutcome,
};
use crate::core::SoldrPaths;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static IS_BUILD_ACTIVE: AtomicBool = AtomicBool::new(false);
static WAITER_SEQ: AtomicU64 = AtomicU64::new(0);

/// Bounded wait slice used while polling `root-maintenance.lock` so a build
/// never fails on lock contention (soldr#4280).
const LEASE_WAIT_SLICE: Duration = Duration::from_secs(1);
/// Emit the first contention diagnostic once a build has waited at least 1s.
const LEASE_FIRST_REPORT_AFTER: Duration = Duration::from_secs(1);
/// Re-emit progress while contention persists so long waits stay visible.
const LEASE_REPORT_INTERVAL: Duration = Duration::from_secs(5);

pub fn set(active: bool) {
    IS_BUILD_ACTIVE.store(active, Ordering::Release);
}

pub fn is_active() -> bool {
    IS_BUILD_ACTIVE.load(Ordering::Acquire)
}

fn lease_dir(paths: &SoldrPaths) -> PathBuf {
    paths.root.join("build-leases")
}

fn waiters_dir(paths: &SoldrPaths) -> PathBuf {
    lease_dir(paths).join("waiters")
}

const MAINTENANCE_LOCK_NAME: &str = "root-maintenance.lock";
const MAINTENANCE_HOLDER_NAME: &str = "root-maintenance.holder";

fn maintenance_lock_path(paths: &SoldrPaths) -> PathBuf {
    lease_dir(paths).join(MAINTENANCE_LOCK_NAME)
}

fn maintenance_holder_path(paths: &SoldrPaths) -> PathBuf {
    lease_dir(paths).join(MAINTENANCE_HOLDER_NAME)
}

/// Whether the build holding a lease also holds a `target/` lease on what it
/// writes. Stale and pressure GC defer only to builds that do not (soldr#5327).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TargetLeases {
    Taken,
    #[default]
    NotDeclared,
}

/// The typed field as written to `build-leases/declared/<session>`. Any other
/// content, and no file (an older soldr), mean [`TargetLeases::NotDeclared`].
const TARGET_LEASES_TAKEN: &str = "target_leases=taken\n";

fn declaration_path(session_lock: &Path) -> Option<PathBuf> {
    Some(
        session_lock
            .parent()?
            .join("declared")
            .join(session_lock.file_stem()?),
    )
}

fn declaration(session_lock: &Path) -> TargetLeases {
    match declaration_path(session_lock).map(fs::read_to_string) {
        Some(Ok(text)) if text == TARGET_LEASES_TAKEN => TargetLeases::Taken,
        _ => TargetLeases::NotDeclared,
    }
}

fn forget_declaration(session_lock: &Path) {
    if let Some(path) = declaration_path(session_lock) {
        let _ = fs::remove_file(path);
    }
}

/// A held build lease that does not declare target leases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndeclaredBuild {
    /// The lease file, or the folder when that cannot be read.
    pub lease: PathBuf,
    /// How long ago the lease file was written; `None` when unknown.
    pub held_for: Option<Duration>,
}

impl UndeclaredBuild {
    fn at(lease: PathBuf) -> Self {
        let held_for = fs::metadata(&lease)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|since| since.elapsed().ok());
        Self { lease, held_for }
    }
}

/// The first held build lease in the root that does not declare target leases.
/// A lease that cannot be read or probed counts as one.
pub fn undeclared_build(paths: &SoldrPaths) -> Option<UndeclaredBuild> {
    let dir = lease_dir(paths);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(UndeclaredBuild::at(dir)),
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return Some(UndeclaredBuild::at(dir));
        };
        let name = entry.file_name();
        if name == MAINTENANCE_LOCK_NAME
            || name == MAINTENANCE_HOLDER_NAME
            || entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let path = entry.path();
        if lease_is_held(&path) && declaration(&path) == TargetLeases::NotDeclared {
            return Some(UndeclaredBuild::at(path));
        }
    }
    None
}

/// Unreadable state counts as held.
pub(crate) fn lease_is_held(path: &Path) -> bool {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) => return error.kind() != io::ErrorKind::NotFound,
    };
    match kernal_api::fs_try_lock_exclusive(&file) {
        Ok(()) => {
            let _ = kernal_api::fs_unlock(&file);
            false
        }
        Err(_) => true,
    }
}

/// An OS-held lease that marks one build session active across processes.
pub struct BuildActivityLease {
    /// The host-wide lease on the soldr root this build uses.
    _root_artifact: Option<ArtifactUse>,
    _root_lease: BuildRootLease,
    file: File,
    path: PathBuf,
}

impl BuildActivityLease {
    /// A lease of a build that takes no `target/` lease.
    pub fn acquire(paths: &SoldrPaths, session_id: u64) -> io::Result<Self> {
        Self::acquire_declaring(paths, session_id, TargetLeases::NotDeclared)
    }

    pub fn acquire_declaring(
        paths: &SoldrPaths,
        session_id: u64,
        target_leases: TargetLeases,
    ) -> io::Result<Self> {
        // Lease first, then create: a root deleter may be renaming it now. The
        // build lease below is the second signal every root deleter checks, so
        // a build without this one goes on.
        let root_artifact = match acquire_use(&paths.root) {
            Ok(lease) => Some(lease),
            Err(unprotected) => {
                kernal_api::log::tracing::warn!(
                    %unprotected,
                    "building with only the build lease to protect the soldr root"
                );
                None
            }
        };
        let dir = lease_dir(paths);
        fs::create_dir_all(&dir)?;
        let root_lease = BuildRootLease::acquire(paths)?;
        let path = dir.join(format!("{session_id:016x}.lock"));
        // Written before the lease can be seen as held. A failure only makes
        // this build count as one without target leases.
        if target_leases == TargetLeases::Taken {
            if let Some(declared) = declaration_path(&path) {
                let _ = fs::create_dir_all(dir.join("declared"))
                    .and_then(|()| fs::write(declared, TARGET_LEASES_TAKEN));
            }
        } else {
            forget_declaration(&path);
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        kernal_api::fs_try_lock_exclusive(&file)?;
        Ok(Self {
            _root_artifact: root_artifact,
            _root_lease: root_lease,
            file,
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BuildActivityLease {
    fn drop(&mut self) {
        let _ = kernal_api::fs_unlock(&self.file);
        let _ = fs::remove_file(&self.path);
        forget_declaration(&self.path);
    }
}

/// Metadata describing the current exclusive holder of `root-maintenance.lock`
/// (soldr#4280). Stored in a sidecar file so waiting builds on Windows as well
/// as Unix can read holder diagnostics without hitting byte-range lock conflicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceHolderInfo {
    pub pid: u32,
    pub reason: String,
    pub command: String,
    pub acquired_unix_ms: u64,
}

impl MaintenanceHolderInfo {
    fn for_current_process(reason: &str) -> Self {
        let command = std::env::args().collect::<Vec<_>>().join(" ");
        let acquired_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            pid: std::process::id(),
            reason: reason.to_string(),
            command,
            acquired_unix_ms,
        }
    }

    fn format_file(&self) -> String {
        format!(
            "pid={}\nreason={}\ncommand={}\nacquired_unix_ms={}\n",
            self.pid,
            self.reason.replace(['\r', '\n'], " "),
            self.command.replace(['\r', '\n'], " "),
            self.acquired_unix_ms
        )
    }

    fn parse_file(text: &str) -> Option<Self> {
        let mut pid = None;
        let mut reason = String::new();
        let mut command = String::new();
        let mut acquired_unix_ms = 0u64;
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("pid=") {
                pid = v.trim().parse().ok();
            } else if let Some(v) = line.strip_prefix("reason=") {
                reason = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("command=") {
                command = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("acquired_unix_ms=") {
                acquired_unix_ms = v.trim().parse().unwrap_or(0);
            }
        }
        Some(Self {
            pid: pid?,
            reason,
            command,
            acquired_unix_ms,
        })
    }

    fn describe(&self) -> String {
        let mut parts = vec![format!("pid={}", self.pid)];
        if !self.reason.is_empty() {
            parts.push(format!("reason={}", self.reason));
        }
        if !self.command.is_empty() {
            parts.push(format!("cmd={}", self.command));
        }
        parts.join(", ")
    }
}

/// Read metadata about the process currently holding `root-maintenance.lock`,
/// if recorded.
pub fn maintenance_holder(paths: &SoldrPaths) -> Option<MaintenanceHolderInfo> {
    let text = fs::read_to_string(maintenance_holder_path(paths)).ok()?;
    MaintenanceHolderInfo::parse_file(&text)
}

/// OS-flocked sentinel file created while a build is waiting for
/// `root-maintenance.lock` so maintenance passes see the waiting build and
/// yield immediately instead of starving it (soldr#4280).
struct BuildWaiterGuard {
    file: File,
    path: PathBuf,
}

impl BuildWaiterGuard {
    fn register(paths: &SoldrPaths) -> Option<Self> {
        let dir = waiters_dir(paths);
        fs::create_dir_all(&dir).ok()?;
        let seq = WAITER_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{}-{seq:016x}.wait", std::process::id()));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        if kernal_api::fs_try_lock_exclusive(&file).is_err() {
            let _ = fs::remove_file(&path);
            return None;
        }
        Some(Self { file, path })
    }
}

impl Drop for BuildWaiterGuard {
    fn drop(&mut self) {
        let _ = kernal_api::fs_unlock(&self.file);
        let _ = fs::remove_file(&self.path);
    }
}

/// Shared side of the root-wide maintenance lease. The daemon uses this for
/// session clients that did not enter through `soldr cargo`; the front door's
/// [`BuildActivityLease`] adds the per-session diagnostic lock on top.
pub struct BuildRootLease {
    _lock: kernal_api::platform::fs::OwnedFileLock,
}

impl BuildRootLease {
    /// Acquire the shared build lease without ever failing on contention
    /// timeout (soldr#4280). When maintenance currently holds
    /// `root-maintenance.lock`, this registers a waiter sentinel (so
    /// maintenance yields) and waits in bounded slices while emitting holder
    /// and elapsed-wait diagnostics to stderr until the lease is acquired.
    pub fn acquire(paths: &SoldrPaths) -> io::Result<Self> {
        Self::acquire_with_intervals(
            paths,
            LEASE_WAIT_SLICE,
            LEASE_FIRST_REPORT_AFTER,
            LEASE_REPORT_INTERVAL,
            |line| eprintln!("{line}"),
        )
    }
}

fn open_lease_file_resilient(
    dir: &Path,
    lock_path: &Path,
) -> io::Result<(File, Option<soldr_platform::fs::identity::HardlinkIdentity>)> {
    let file = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(lock_path)?
        }
        Err(error) => return Err(error),
    };
    let identity = file
        .metadata()
        .ok()
        .and_then(|meta| soldr_platform::fs::identity::hardlink_identity(&meta));
    Ok((file, identity))
}

fn lock_matches_current_path(
    opened_id: Option<soldr_platform::fs::identity::HardlinkIdentity>,
    lock_path: &Path,
) -> bool {
    let Some(opened) = opened_id else {
        return true;
    };
    let Ok(meta) = fs::metadata(lock_path) else {
        return false;
    };
    let Some(current) = soldr_platform::fs::identity::hardlink_identity(&meta) else {
        return true;
    };
    opened.dev == current.dev && opened.index == current.index
}

impl BuildRootLease {
    fn acquire_with_intervals(
        paths: &SoldrPaths,
        wait_slice: Duration,
        first_report_after: Duration,
        report_interval: Duration,
        mut on_diagnostic: impl FnMut(&str),
    ) -> io::Result<Self> {
        let dir = lease_dir(paths);
        fs::create_dir_all(&dir)?;
        let lock_path = maintenance_lock_path(paths);

        // Fast path: uncontended acquisition creates no waiter files.
        for _ in 0..4 {
            let (file, opened_id) = open_lease_file_resilient(&dir, &lock_path)?;
            match kernal_api::platform::fs::try_lock_shared_owned(file) {
                Ok(lock) if lock_matches_current_path(opened_id, &lock_path) => {
                    return Ok(Self { _lock: lock });
                }
                Ok(_) => continue,
                Err(error) if is_retryable_lease_contention(&error) => break,
                Err(error) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "could not acquire the build lease at {}: {error}",
                            lock_path.display()
                        ),
                    ));
                }
            }
        }

        // Contended path: advertise that a build is waiting so maintenance
        // yields at its next boundary, and keep waiting across bounded slices
        // until the exclusive holder releases the lock. Re-open on every slice
        // and verify `(dev, ino)` so an unlinked lock file or wiped lease dir
        // never traps the waiter on a ghost inode (soldr#4287).
        let mut waiter = BuildWaiterGuard::register(paths);
        let started = Instant::now();
        let mut last_report: Option<Instant> = None;

        loop {
            if !waiter.as_ref().is_some_and(|w| w.path.exists()) {
                waiter = BuildWaiterGuard::register(paths);
            }
            let (file, opened_id) = open_lease_file_resilient(&dir, &lock_path)?;
            match kernal_api::platform::fs::lock_shared_owned_for(file, wait_slice) {
                Ok(lock) if lock_matches_current_path(opened_id, &lock_path) => {
                    if last_report.is_some() {
                        on_diagnostic(&format!(
                            "soldr: acquired build lease at {} after {:.1}s",
                            lock_path.display(),
                            started.elapsed().as_secs_f64()
                        ));
                    }
                    return Ok(Self { _lock: lock });
                }
                Ok(_) => continue,
                Err(error) if is_retryable_lease_contention(&error) => {
                    let now = Instant::now();
                    let elapsed = now.saturating_duration_since(started);
                    let due = match last_report {
                        None => elapsed >= first_report_after,
                        Some(prev) => now.saturating_duration_since(prev) >= report_interval,
                    };
                    if due {
                        let holder = maintenance_holder(paths)
                            .map(|info| info.describe())
                            .unwrap_or_else(|| "holder unknown".to_string());
                        on_diagnostic(&format!(
                            "soldr: waiting for build lease at {} ({:.1}s elapsed; held by {holder})",
                            lock_path.display(),
                            elapsed.as_secs_f64()
                        ));
                        last_report = Some(now);
                    }
                }
                Err(error) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "could not acquire the build lease at {}: {error}",
                            lock_path.display()
                        ),
                    ));
                }
            }
        }
    }
}

fn is_retryable_lease_contention(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::TimedOut || lock_is_held(error)
}

/// Exclusive root-wide lease held for the complete destructive maintenance
/// pass. Acquiring this lock blocks new build leases and fails while any build
/// already owns its shared side (or is actively waiting for it), closing the
/// probe-then-delete race without starving builds.
pub struct MaintenanceLease {
    holder_path: PathBuf,
    _lock: kernal_api::platform::fs::OwnedFileLock,
}

/// When a lease file was last created or removed under `paths`: the trace a
/// build leaves of having used the root. `None` when it never had one.
pub fn last_lease_change(paths: &SoldrPaths) -> Option<std::time::SystemTime> {
    fs::metadata(lease_dir(paths)).ok()?.modified().ok()
}

impl MaintenanceLease {
    /// [`Self::try_acquire`] without the holder record, so that taking it does
    /// not itself show in [`last_lease_change`].
    pub fn try_acquire_unrecorded(paths: &SoldrPaths) -> io::Result<Option<Self>> {
        Self::try_lock(paths, None)
    }

    pub fn try_acquire(paths: &SoldrPaths) -> io::Result<Option<Self>> {
        Self::try_acquire_with_reason(paths, "maintenance")
    }

    pub fn try_acquire_with_reason(paths: &SoldrPaths, reason: &str) -> io::Result<Option<Self>> {
        Self::try_lock(paths, Some(reason))
    }

    /// Whether this is the lease of `paths`' root.
    #[must_use]
    pub fn is_for(&self, paths: &SoldrPaths) -> bool {
        self.holder_path == maintenance_holder_path(paths)
    }

    fn try_lock(paths: &SoldrPaths, reason: Option<&str>) -> io::Result<Option<Self>> {
        // Yield immediately if any build is already waiting on the lease so
        // maintenance never starves builds (soldr#4280).
        if any_waiting(paths) {
            return Ok(None);
        }
        let dir = lease_dir(paths);
        fs::create_dir_all(&dir)?;
        let lock_path = maintenance_lock_path(paths);
        for _ in 0..4 {
            let (file, opened_id) = open_lease_file_resilient(&dir, &lock_path)?;
            match kernal_api::platform::fs::try_lock_exclusive_owned(file) {
                Ok(lock) if lock_matches_current_path(opened_id, &lock_path) => {
                    let holder_path = maintenance_holder_path(paths);
                    if let Some(reason) = reason {
                        let info = MaintenanceHolderInfo::for_current_process(reason);
                        let _ = fs::write(&holder_path, info.format_file());
                    }
                    return Ok(Some(Self {
                        holder_path,
                        _lock: lock,
                    }));
                }
                Ok(_) => continue,
                Err(error) if lock_is_held(&error) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }
}

impl Drop for MaintenanceLease {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.holder_path);
    }
}

/// Return whether any build is currently waiting to acquire
/// `root-maintenance.lock`. Stale, unlocked waiter sentinels are cleaned up.
pub fn any_waiting(paths: &SoldrPaths) -> bool {
    let dir = waiters_dir(paths);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) if lock_is_held(&error) => return true,
            Err(_) => continue,
        };
        match kernal_api::fs_try_lock_exclusive(&file) {
            Ok(()) => {
                let _ = kernal_api::fs_unlock(&file);
                let _ = fs::remove_file(&path);
            }
            Err(error) if lock_is_held(&error) => return true,
            Err(_) => {}
        }
    }
    false
}

/// Return whether any other process currently holds a build lease.
///
/// Unreadable state fails closed as active. Stale, unlocked lease files are
/// removed after successfully acquiring their lock.
pub fn any_active(paths: &SoldrPaths) -> io::Result<bool> {
    if any_waiting(paths) {
        return Ok(true);
    }
    let dir = lease_dir(paths);
    fs::create_dir_all(&dir)?;
    let root_lock = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(maintenance_lock_path(paths))
    {
        Ok(file) => file,
        Err(error) if lock_is_held(&error) => return Ok(true),
        Err(error) => return Err(error),
    };
    match kernal_api::fs_try_lock_exclusive(&root_lock) {
        Ok(()) => {
            let _ = kernal_api::fs_unlock(&root_lock);
        }
        Err(error) if lock_is_held(&error) => return Ok(true),
        Err(error) => return Err(error),
    }
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if path
            .file_name()
            .is_some_and(|name| name == MAINTENANCE_LOCK_NAME || name == MAINTENANCE_HOLDER_NAME)
        {
            continue;
        }
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if lock_is_held(&error) => return Ok(true),
            Err(error) => return Err(error),
        };
        match kernal_api::fs_try_lock_exclusive(&file) {
            Ok(()) => {
                let _ = kernal_api::fs_unlock(&file);
                forget_declaration(&path);
                let _ = fs::remove_file(path);
            }
            Err(error) if lock_is_held(&error) => return Ok(true),
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use soldr_core::core::CommandEnvExt as _;

    #[test]
    fn set_clear_round_trip() {
        set(true);
        assert!(is_active());
        set(false);
        assert!(!is_active());
    }

    #[test]
    fn leases_coordinate_and_cleanup_stale_files() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let first = BuildActivityLease::acquire(&paths, 1).unwrap();
        let second = BuildActivityLease::acquire(&paths, 2).unwrap();
        assert!(any_active(&paths).unwrap());
        drop(first);
        assert!(any_active(&paths).unwrap());
        drop(second);
        assert!(!any_active(&paths).unwrap());
    }

    #[test]
    fn maintenance_defers_for_an_existing_build() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let build = BuildActivityLease::acquire(&paths, 1).unwrap();
        assert!(MaintenanceLease::try_acquire(&paths).unwrap().is_none());
        drop(build);
        MaintenanceLease::try_acquire(&paths)
            .unwrap()
            .expect("maintenance resumes after build");
    }

    #[test]
    fn root_only_daemon_session_is_visible_to_legacy_gc() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let lease = BuildRootLease::acquire(&paths).unwrap();
        assert!(any_active(&paths).unwrap());
        drop(lease);
        assert!(!any_active(&paths).unwrap());
    }

    #[test]
    #[ignore = "subprocess helper"]
    fn subprocess_probe_build_lease() {
        let root = soldr_core::core::EnvKey::SoldrTestBuildLeaseRoot
            .get_os()
            .expect("test root");
        let ready = soldr_core::core::EnvKey::SoldrTestBuildLeaseReady
            .get_os()
            .expect("ready path");
        let mode = soldr_core::core::EnvKey::SoldrTestBuildLeaseMode
            .var()
            .expect("mode");
        let paths = SoldrPaths::with_root(PathBuf::from(root));
        std::fs::write(&ready, b"waiting").unwrap();
        let lease = BuildActivityLease::acquire(&paths, std::process::id() as u64).unwrap();
        std::fs::write(&ready, b"acquired").unwrap();
        if mode == "abrupt" {
            std::process::exit(0);
        }
        drop(lease);
    }

    fn wait_for_file(path: &Path, expected: &[u8]) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if std::fs::read(path).is_ok_and(|value| value == expected) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn build_waits_for_maintenance_then_proceeds() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("owned"));
        let ready = temp.path().join("ready");
        let maintenance = MaintenanceLease::try_acquire(&paths).unwrap().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "cache_lib::build_active::tests::subprocess_probe_build_lease",
                "--nocapture",
            ])
            .env_key(
                soldr_core::core::EnvKey::SoldrTestBuildLeaseRoot,
                &paths.root,
            )
            .env_key(soldr_core::core::EnvKey::SoldrTestBuildLeaseReady, &ready)
            .env_key(soldr_core::core::EnvKey::SoldrTestBuildLeaseMode, "normal")
            .spawn()
            .unwrap();
        wait_for_file(&ready, b"waiting");
        assert!(
            child.try_wait().unwrap().is_none(),
            "build must wait for maintenance"
        );
        drop(maintenance);
        assert!(child.wait().unwrap().success());
        assert_eq!(std::fs::read(&ready).unwrap(), b"acquired");
    }

    #[test]
    fn abrupt_build_process_exit_releases_root_lease() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("owned"));
        let ready = temp.path().join("ready");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "cache_lib::build_active::tests::subprocess_probe_build_lease",
                "--nocapture",
            ])
            .env_key(
                soldr_core::core::EnvKey::SoldrTestBuildLeaseRoot,
                &paths.root,
            )
            .env_key(soldr_core::core::EnvKey::SoldrTestBuildLeaseReady, &ready)
            .env_key(soldr_core::core::EnvKey::SoldrTestBuildLeaseMode, "abrupt")
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read(&ready).unwrap(), b"acquired");
        MaintenanceLease::try_acquire(&paths)
            .unwrap()
            .expect("OS releases the crashed client's build lease");
    }

    /// soldr#4280: a build waiting on `root-maintenance.lock` past the first
    /// bounded wait interval must never fail with a timeout; it keeps waiting,
    /// advertises itself so maintenance yields, reports holder PID + reason
    /// diagnostics, and succeeds cleanly once maintenance releases the lock.
    #[test]
    fn build_lease_keeps_waiting_past_first_interval_and_emits_holder_diagnostics() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("owned"));
        let maintenance = MaintenanceLease::try_acquire_with_reason(&paths, "auto-gc target purge")
            .unwrap()
            .expect("initial maintenance lease");
        let holder = maintenance_holder(&paths).expect("holder metadata recorded");
        assert_eq!(holder.pid, std::process::id());
        assert_eq!(holder.reason, "auto-gc target purge");

        let waiter_paths = paths.clone();
        let saw_holder_diag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_holder_diag_waiter = std::sync::Arc::clone(&saw_holder_diag);
        let expected_pid = format!("pid={}", std::process::id());
        let waiter = std::thread::spawn(move || {
            let mut diagnostics = Vec::new();
            let lease = BuildRootLease::acquire_with_intervals(
                &waiter_paths,
                Duration::from_millis(40),
                Duration::from_millis(60),
                Duration::from_millis(60),
                |line| {
                    if line.contains("waiting for build lease")
                        && line.contains(&expected_pid)
                        && line.contains("auto-gc target purge")
                    {
                        saw_holder_diag_waiter.store(true, std::sync::atomic::Ordering::Release);
                    }
                    diagnostics.push(line.to_string());
                },
            )
            .expect("build lease must never fail on contention timeout");
            drop(lease);
            diagnostics
        });

        // Wait until the build has registered its waiter sentinel and emitted
        // at least one holder diagnostic before releasing maintenance (which
        // deletes the holder metadata file).
        let deadline = Instant::now() + Duration::from_secs(10);
        while !any_waiting(&paths) || !saw_holder_diag.load(std::sync::atomic::Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "waiter sentinel or holder diagnostic never appeared"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !waiter.is_finished(),
            "build must remain waiting while maintenance holds the lock"
        );
        // Another maintenance attempt must yield while a build is waiting.
        assert!(
            MaintenanceLease::try_acquire(&paths).unwrap().is_none(),
            "maintenance must yield to a waiting build"
        );

        drop(maintenance);
        assert!(
            maintenance_holder(&paths).is_none(),
            "holder metadata is removed when maintenance releases the lock"
        );

        let diagnostics = waiter.join().unwrap();
        assert!(
            diagnostics.iter().any(|line| {
                line.contains("waiting for build lease")
                    && line.contains(&format!("pid={}", std::process::id()))
                    && line.contains("auto-gc target purge")
            }),
            "expected holder/wait diagnostic, got: {diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("acquired build lease")),
            "expected acquisition completion diagnostic, got: {diagnostics:?}"
        );
        assert!(
            !any_waiting(&paths),
            "waiter sentinel cleaned up on acquire"
        );
    }

    /// soldr#4280: a live waiter sentinel causes `MaintenanceLease::try_acquire`
    /// to yield even when `root-maintenance.lock` itself is currently unlocked,
    /// while a stale unlocked waiter file is cleaned up and never starves GC.
    #[test]
    fn maintenance_yields_to_live_waiter_and_cleans_stale_waiters() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("owned"));

        let waiter = BuildWaiterGuard::register(&paths).expect("register waiter");
        assert!(any_waiting(&paths));
        assert!(any_active(&paths).unwrap());
        assert!(
            MaintenanceLease::try_acquire(&paths).unwrap().is_none(),
            "maintenance must yield while a build is waiting"
        );
        drop(waiter);
        assert!(!any_waiting(&paths));

        // Leave a stale unlocked waiter file behind (simulating a hard kill).
        let stale = waiters_dir(&paths).join("stale.wait");
        fs::create_dir_all(waiters_dir(&paths)).unwrap();
        fs::write(&stale, b"").unwrap();
        assert!(
            !any_waiting(&paths),
            "stale unlocked waiter must be ignored"
        );
        assert!(!stale.exists(), "stale waiter file must be cleaned up");
        assert!(
            MaintenanceLease::try_acquire(&paths).unwrap().is_some(),
            "maintenance resumes once no live waiter exists"
        );
    }

    /// soldr#4287: if `build-leases/` or `root-maintenance.lock` is removed
    /// while a build is contending for the lease, the waiter recreates the
    /// directory/lock and acquires the live inode instead of failing ENOENT
    /// or locking an unlinked ghost inode.
    #[test]
    fn build_lease_recovers_when_lease_dir_removed_during_contention() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("owned"));

        let maint = MaintenanceLease::try_acquire_with_reason(&paths, "wipe test")
            .unwrap()
            .expect("acquire maintenance");
        let paths_clone = paths.clone();
        let waiter = std::thread::spawn(move || {
            BuildRootLease::acquire_with_intervals(
                &paths_clone,
                Duration::from_millis(20),
                Duration::from_millis(10),
                Duration::from_millis(50),
                |_| {},
            )
        });
        std::thread::sleep(Duration::from_millis(40));
        // Simulate a concurrent slot wipe removing `build-leases/` while
        // maintenance holds the original inode and a build is waiting.
        let _ = fs::remove_dir_all(lease_dir(&paths));
        drop(maint);

        let lease = waiter
            .join()
            .expect("waiter thread")
            .expect("build lease must recover from removed lease dir");
        assert!(
            maintenance_lock_path(&paths).exists(),
            "recovered lease must recreate root-maintenance.lock on disk"
        );
        drop(lease);
    }
}

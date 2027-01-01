//! One cross-process lock per `RUSTUP_HOME` (soldr#4834, plan soldr#4833).
//!
//! rustup does not protect a home against concurrent mutation: two installs
//! race in the shared `downloads/` and `tmp/` directories and leave a
//! toolchain half-installed (soldr#4829). Every soldr path that installs,
//! removes or repairs anything inside a rustup home takes this lock first.
//!
//! The lock file always lives inside the home, so every root, scope and alias
//! sharing that home takes the same file. Callers probe readiness lock-free and
//! lock only when a mutation is needed, so a read-only home that needs no
//! change never has the file created.
//!
//! Waiting is never silent and never unbounded (soldr#3815): the holder
//! records who it is, and its installer watchdog refreshes a heartbeat while
//! the install makes progress. A waiter announces the holder periodically and
//! fails loudly once the heartbeat is older than the stall timeout. A
//! progressing install is never cut off, and there is no unlocked fallback.
//!
//! Background work that only reads or relinks a home takes the lock shared,
//! and a shared hold can last as long as hashing a whole toolchain. Mutations
//! come first: while one waits it holds [`WAITING_FILE`] locked, and shared
//! work asks [`MutationWaitProbe`] often and lets go as soon as it is.

use super::WritableRustupHome;
use soldr_platform::sync::Mutex;
use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The lock file, directly inside the rustup home.
pub const RUSTUP_HOME_LOCK_FILE: &str = ".soldr-rustup-home.lock";
/// Holder identity and heartbeat (mtime), beside the lock file.
const HOLDER_FILE: &str = ".soldr-rustup-home.holder";
/// Locked by a waiting mutation, so shared holders know to let go. A lock
/// rather than a marker: the kernel drops it if the waiter dies.
const WAITING_FILE: &str = ".soldr-rustup-home.waiting";
/// How long a waiter that could not announce itself yet waits for the home
/// lock before it tries to announce again.
const ANNOUNCE_RETRY: Duration = Duration::from_millis(500);
/// Minimum spacing between heartbeat writes from the installer watchdog.
const BEAT_MIN_INTERVAL_SECS: u64 = 5;

/// Lock files (canonical) this process currently holds, for the heartbeat.
static HELD_HOLDER_FILES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static LAST_BEAT_SECS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Homes locked by this thread: the lock is not reentrant, so a nested
    /// call on the same home passes through instead of deadlocking.
    static HELD_ON_THREAD: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// Why the home lock could not be taken.
#[derive(Debug, thiserror::Error)]
pub enum RustupHomeLockError {
    /// The home or its lock file cannot be created or opened (for example a
    /// read-only home that needs a mutation).
    #[error(
        "cannot lock the rustup home: {path} cannot be created or opened ({source}). \
         soldr never mutates a rustup home without this lock. Make the home writable, \
         or point RUSTUP_HOME at a writable directory."
    )]
    Unavailable { path: PathBuf, source: io::Error },
    /// Another process holds the lock and has shown no progress for `stall`.
    #[error(
        "the rustup home lock {path} is held by {holder} with no progress for {idle_secs}s \
         (limit {stall_secs}s). The holder looks hung. Inspect it, stop it if it is stuck, \
         then retry; `soldr daemon status` and `soldr logs paths` show soldr's own state."
    )]
    Stalled {
        path: PathBuf,
        holder: String,
        idle_secs: u64,
        stall_secs: u64,
    },
    /// Another process holds the lock and the caller asked not to wait.
    #[error(
        "the rustup home at {home} is busy: its lock is held by {holder}. \
         Nothing was changed; retry when that work finishes."
    )]
    Busy { home: PathBuf, holder: String },
    /// The lock call itself failed.
    #[error("locking the rustup home at {path} failed: {source}")]
    Io { path: PathBuf, source: io::Error },
}

/// Wait behaviour; tests inject short durations.
#[derive(Debug, Clone, Copy)]
pub struct RustupHomeLockPolicy {
    /// A holder whose heartbeat is older than this is treated as hung.
    pub stall: Duration,
    /// How often a waiter re-checks the holder and announces the wait.
    pub announce: Duration,
}

impl RustupHomeLockPolicy {
    /// Stall limit from the installer watchdog (`SOLDR_INSTALLER_STALL_TIMEOUT_SECS`
    /// family), plus one announce interval of slack so a holder whose watchdog
    /// is about to kill a stalled installer reports first.
    pub fn from_env() -> Self {
        let announce = Duration::from_secs(60);
        Self {
            stall: super::installer_watchdog::installer_stall_timeout() + announce,
            announce,
        }
    }
}

/// Proof that the current thread holds the lock on [`Self::home`]. Functions
/// that mutate a rustup home take `&RustupHomeGuard`, so they cannot be called
/// unlocked.
///
/// The guard is `!Send` and `!Sync` because lock reentrancy is tracked per
/// thread (`HELD_ON_THREAD`) and the lock is released when the locking frame
/// returns:
///
/// Enforced by `soldr-daemon/tests/daemon_integration/compile_boundaries.rs`.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<soldr_core::core::rustup_home_lock::RustupHomeGuard>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<soldr_core::core::rustup_home_lock::RustupHomeGuard>();
/// ```
#[derive(Debug)]
pub struct RustupHomeGuard {
    home: PathBuf,
    _not_send_sync: PhantomData<*const ()>,
}

impl RustupHomeGuard {
    /// The locked home (canonical).
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The locked home as a typed writable rustup home directory.
    pub fn writable_home(&self) -> WritableRustupHome {
        WritableRustupHome::new(self.home.clone())
    }
}

/// The lock file for `home`.
pub fn rustup_home_lock_path(home: &Path) -> PathBuf {
    home.join(RUSTUP_HOME_LOCK_FILE)
}

/// Run `operation` holding the exclusive lock on `home`, creating the home if
/// it does not exist. `what` names the work for other processes' wait lines.
pub fn with_rustup_home_lock<T, E, F>(home: &Path, what: &str, operation: F) -> Result<T, E>
where
    E: From<RustupHomeLockError>,
    F: FnOnce(&RustupHomeGuard) -> Result<T, E>,
{
    with_rustup_home_lock_policy(home, what, RustupHomeLockPolicy::from_env(), operation)
}

/// [`with_rustup_home_lock`] with an explicit wait policy.
pub fn with_rustup_home_lock_policy<T, E, F>(
    home: &Path,
    what: &str,
    policy: RustupHomeLockPolicy,
    operation: F,
) -> Result<T, E>
where
    E: From<RustupHomeLockError>,
    F: FnOnce(&RustupHomeGuard) -> Result<T, E>,
{
    lock_and_run(home, what, Some(policy), operation)
}

/// Like [`with_rustup_home_lock`], but never waits: when another process
/// holds the lock this returns [`RustupHomeLockError::Busy`] naming the
/// holder and `operation` does not run. For maintenance (GC) that must not
/// queue behind, or remove a toolchain out from under, a running install.
pub fn try_with_rustup_home_lock<T, E, F>(home: &Path, what: &str, operation: F) -> Result<T, E>
where
    E: From<RustupHomeLockError>,
    F: FnOnce(&RustupHomeGuard) -> Result<T, E>,
{
    lock_and_run(home, what, None, operation)
}

/// Run `operation` under a shared, non-waiting hold on `home`'s lock, for
/// work that reads or relinks installed toolchain files and must not overlap
/// an install (soldr#4839). Shared holders do not exclude each other. While
/// a mutation holds the lock this returns [`RustupHomeLockError::Busy`] and
/// `operation` does not run. A thread that already holds the exclusive lock
/// passes through. The home is never created.
pub fn try_with_rustup_home_shared_lock<T>(
    home: &Path,
    operation: impl FnOnce() -> T,
) -> Result<T, RustupHomeLockError> {
    let unavailable = |path: &Path, source| RustupHomeLockError::Unavailable {
        path: path.to_path_buf(),
        source,
    };
    let home = std::fs::canonicalize(home).map_err(|source| unavailable(home, source))?;
    if HELD_ON_THREAD.with(|held| held.borrow().contains(&home)) {
        return Ok(operation());
    }
    let lock_path = rustup_home_lock_path(&home);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| unavailable(&lock_path, source))?;
    let Ok(_shared) = kernal_api::platform::fs::try_lock_shared(&file) else {
        if inherited_lock_matches(&home) {
            return Ok(operation());
        }
        return Err(RustupHomeLockError::Busy {
            holder: describe_holder(&home.join(HOLDER_FILE)),
            home,
        });
    };
    Ok(operation())
}

/// Tells shared work on a home that a mutation is waiting for it to let go.
pub struct MutationWaitProbe {
    /// `None` when this thread holds the home exclusively: it is the install
    /// that others wait for, and finishes its own work.
    waiting_file: Option<PathBuf>,
}

impl MutationWaitProbe {
    /// A probe for `home`. Nothing is created.
    pub fn new(home: &Path) -> Self {
        let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        let exclusive = HELD_ON_THREAD.with(|held| held.borrow().contains(&home));
        Self {
            waiting_file: (!exclusive).then(|| home.join(WAITING_FILE)),
        }
    }

    /// Whether a mutation is waiting now. Cheap: one open and one lock attempt.
    pub fn is_waiting(&self) -> bool {
        // Probes lock shared, so two of them never mistake each other for a waiter.
        self.waiting_file
            .as_ref()
            .and_then(|path| File::open(path).ok())
            .is_some_and(|file| kernal_api::platform::fs::try_lock_shared(&file).is_err())
    }
}

/// A waiter's hold on [`WAITING_FILE`]. Best effort: without it the waiter
/// still gets the lock, only later.
struct WaitAnnouncement {
    file: Option<File>,
    announced: bool,
}

impl WaitAnnouncement {
    fn new(waiting_path: &Path) -> Self {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(waiting_path)
            .ok();
        Self {
            file,
            announced: false,
        }
    }

    /// Wait for the home lock for at most `bound`, announcing the wait. Another
    /// waiter may hold the announcement, so a failed attempt is repeated.
    fn lock_exclusive_for(&mut self, lock: &File, bound: Duration) -> io::Result<()> {
        let deadline = Instant::now() + bound;
        loop {
            if let Some(file) = self.file.as_ref().filter(|_| !self.announced) {
                self.announced = kernal_api::fs_try_lock_exclusive(file).is_ok();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let slice = if self.announced || self.file.is_none() {
                left
            } else {
                left.min(ANNOUNCE_RETRY)
            };
            match crate::platform::wait::lock_exclusive_for(lock, slice) {
                Err(error) if error.kind() == io::ErrorKind::TimedOut && slice < left => {}
                result => return result,
            }
        }
    }
}

impl Drop for WaitAnnouncement {
    fn drop(&mut self) {
        if let Some(file) = self.file.as_ref().filter(|_| self.announced) {
            let _ = kernal_api::fs_unlock(file);
        }
    }
}

fn lock_and_run<T, E, F>(
    home: &Path,
    what: &str,
    wait: Option<RustupHomeLockPolicy>,
    operation: F,
) -> Result<T, E>
where
    E: From<RustupHomeLockError>,
    F: FnOnce(&RustupHomeGuard) -> Result<T, E>,
{
    lock_and_run_inner(home, what, wait, inherited_lock_matches, operation)
}

fn lock_and_run_inner<T, E, F>(
    home: &Path,
    what: &str,
    wait: Option<RustupHomeLockPolicy>,
    inherited_check: impl FnOnce(&Path) -> bool,
    operation: F,
) -> Result<T, E>
where
    E: From<RustupHomeLockError>,
    F: FnOnce(&RustupHomeGuard) -> Result<T, E>,
{
    let unavailable = |path: &Path, source| RustupHomeLockError::Unavailable {
        path: path.to_path_buf(),
        source,
    };
    std::fs::create_dir_all(home).map_err(|source| unavailable(home, source))?;
    let home = std::fs::canonicalize(home).map_err(|source| unavailable(home, source))?;
    let guard = RustupHomeGuard {
        home: home.clone(),
        _not_send_sync: PhantomData,
    };
    if HELD_ON_THREAD.with(|held| held.borrow().contains(&home)) {
        return operation(&guard);
    }

    let lock_path = rustup_home_lock_path(&home);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| unavailable(&lock_path, source))?;
    let holder_path = home.join(HOLDER_FILE);
    // soldr#4836: when an ancestor soldr process holds the home lock and
    // spawned this child with `SOLDR_RUSTUP_HOME_LOCK_HELD`, pass through only
    // when the lock is genuinely held by another process; if the env var is
    // stale (lock is free), take the real lock normally so we never run unlocked.
    if inherited_check(&home) {
        if kernal_api::fs_try_lock_exclusive(&file).is_err() {
            return operation(&guard);
        }
        let _held = Held::enter(file, home, holder_path, what);
        return operation(&guard);
    }
    match wait {
        Some(policy) => acquire(&file, &lock_path, &holder_path, what, policy)?,
        None => {
            if kernal_api::fs_try_lock_exclusive(&file).is_err() {
                return Err(RustupHomeLockError::Busy {
                    home,
                    holder: describe_holder(&holder_path),
                }
                .into());
            }
        }
    }

    let _held = Held::enter(file, home, holder_path, what);
    operation(&guard)
}

fn acquire(
    file: &File,
    lock_path: &Path,
    holder_path: &Path,
    what: &str,
    policy: RustupHomeLockPolicy,
) -> Result<(), RustupHomeLockError> {
    if kernal_api::fs_try_lock_exclusive(file).is_ok() {
        return Ok(());
    }
    let mut announcement = WaitAnnouncement::new(&lock_path.with_file_name(WAITING_FILE));
    let started = Instant::now();
    let mut last_activity = started;
    loop {
        match announcement.lock_exclusive_for(file, policy.announce) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            Err(source) => {
                return Err(RustupHomeLockError::Io {
                    path: lock_path.to_path_buf(),
                    source,
                })
            }
        }
        let idle = match heartbeat_age(holder_path) {
            Some(age) => {
                let observed = Instant::now().checked_sub(age).unwrap_or(started);
                if observed > last_activity {
                    last_activity = observed;
                }
                age
            }
            None => {
                // Missing holder record: either the holder just deleted it in
                // `Held::drop` right before unlocking, or a holder has never
                // written one. Retry non-blocking first so a finished release
                // acquires immediately; otherwise measure idle time from the
                // last observed heartbeat rather than jumping back to `started`.
                if kernal_api::fs_try_lock_exclusive(file).is_ok() {
                    return Ok(());
                }
                last_activity.elapsed()
            }
        };
        if idle >= policy.stall {
            if kernal_api::fs_try_lock_exclusive(file).is_ok() {
                return Ok(());
            }
            return Err(RustupHomeLockError::Stalled {
                path: lock_path.to_path_buf(),
                holder: describe_holder(holder_path),
                idle_secs: idle.as_secs(),
                stall_secs: policy.stall.as_secs(),
            });
        }
        let holder = describe_holder(holder_path);
        eprintln!(
            "soldr: waiting for the rustup home lock to {what} -- held by {holder} \
             ({}s so far, last progress {}s ago)",
            started.elapsed().as_secs(),
            idle.as_secs(),
        );
    }
}

fn describe_holder(holder_path: &Path) -> String {
    std::fs::read_to_string(holder_path)
        .ok()
        .map(|text| text.trim().replace('\n', ", "))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "an unidentified process".to_string())
}

fn heartbeat_age(holder_path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(holder_path).ok()?.modified().ok()?;
    Some(
        SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default(),
    )
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn write_holder_record_atomic(holder_path: &Path, record: &str) {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_path =
        holder_path.with_file_name(format!("{HOLDER_FILE}.tmp-{}-{seq}", std::process::id()));
    if std::fs::write(&temp_path, record).is_err() {
        let _ = std::fs::remove_file(&temp_path);
        return;
    }
    if std::fs::rename(&temp_path, holder_path).is_err() {
        let _ = std::fs::remove_file(&temp_path);
        let _ = std::fs::write(holder_path, record);
    }
}

/// Held-lock bookkeeping; released on drop so a panic in the operation still
/// unlocks and unregisters.
struct Held {
    file: File,
    home: PathBuf,
    holder_path: PathBuf,
}

impl Held {
    fn enter(file: File, home: PathBuf, holder_path: PathBuf, what: &str) -> Self {
        // Best effort: the record is diagnostics for waiters, never a gate.
        // Write to a sibling temp file and rename so concurrent readers never
        // observe a truncated empty file during `O_TRUNC`.
        let record = format!(
            "pid {}\n{what}\nsince unix {}\n",
            std::process::id(),
            unix_now_secs()
        );
        write_holder_record_atomic(&holder_path, &record);
        HELD_ON_THREAD.with(|held| held.borrow_mut().push(home.clone()));
        HELD_HOLDER_FILES.lock().push(holder_path.clone());
        Self {
            file,
            home,
            holder_path,
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        HELD_ON_THREAD.with(|held| held.borrow_mut().retain(|home| home != &self.home));
        HELD_HOLDER_FILES
            .lock()
            .retain(|path| path != &self.holder_path);
        let _ = std::fs::remove_file(&self.holder_path);
        let _ = kernal_api::fs_unlock(&self.file);
    }
}

/// Propagate every rustup home lock held by this thread (or inherited from an
/// ancestor) onto `command` via `SOLDR_RUSTUP_HOME_LOCK_HELD` so nested child
/// `soldr` processes do not self-deadlock on the parent's lock (soldr#4836).
pub fn apply_held_lock_env(command: &mut std::process::Command) {
    use super::CommandEnvExt as _;
    let mut held: Vec<PathBuf> = HELD_ON_THREAD.with(|slot| slot.borrow().clone());
    if let Some(inherited) = super::EnvKey::SoldrRustupHomeLockHeld.get_os() {
        for path in std::env::split_paths(&inherited) {
            if !path.as_os_str().is_empty() && !held.contains(&path) {
                held.push(path);
            }
        }
    }
    if held.is_empty() {
        return;
    }
    if let Ok(joined) = std::env::join_paths(&held) {
        command.env_key(super::EnvKey::SoldrRustupHomeLockHeld, joined);
    }
}

fn inherited_lock_matches(canonical_home: &Path) -> bool {
    let Some(raw) = super::EnvKey::SoldrRustupHomeLockHeld.get_os() else {
        return false;
    };
    inherited_env_value_matches(&raw, canonical_home)
}

fn inherited_env_value_matches(raw: &std::ffi::OsStr, canonical_home: &Path) -> bool {
    std::env::split_paths(raw).any(|entry| {
        if entry == canonical_home {
            return true;
        }
        std::fs::canonicalize(&entry).is_ok_and(|resolved| resolved == canonical_home)
    })
}

/// Refresh the heartbeat of every home lock this process holds. Called by the
/// installer watchdog whenever the installer makes progress; rate-limited.
pub fn beat_held_rustup_home_locks() {
    let now = unix_now_secs();
    let last = LAST_BEAT_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < BEAT_MIN_INTERVAL_SECS {
        return;
    }
    LAST_BEAT_SECS.store(now, Ordering::Relaxed);
    let held = HELD_HOLDER_FILES.lock().clone();
    for path in held {
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
            let _ = file.set_modified(SystemTime::now());
        }
    }
}

#[cfg(test)]
#[path = "rustup_home_lock_tests.rs"]
mod tests;

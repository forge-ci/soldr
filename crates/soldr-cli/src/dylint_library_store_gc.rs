//! Bounded pruning with backlinks to every target directory Soldr has linked.
use crate::core::{SoldrError, SoldrPaths};
use kernal_api::hash::Sha256Hasher;
use std::path::{Path, PathBuf};

/// Maximum open -> flock -> inode-verify retries when a concurrent external
/// process unlinks a lock file while we are acquiring it (`ADV5-01`).
const MAX_LOCK_INODE_VERIFY_ATTEMPTS: usize = 64;

fn open_lock_with_identity(
    path: &Path,
) -> std::io::Result<(
    std::fs::File,
    Option<soldr_platform::fs::identity::HardlinkIdentity>,
)> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .truncate(false)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .truncate(false)
                .write(true)
                .open(path)?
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
    opened: Option<soldr_platform::fs::identity::HardlinkIdentity>,
    path: &Path,
) -> bool {
    let Some(opened) = opened else {
        return true;
    };
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let Some(current) = soldr_platform::fs::identity::hardlink_identity(&meta) else {
        return true;
    };
    opened.dev == current.dev && opened.index == current.index
}

fn unlock_and_drop(file: std::fs::File) {
    let _ = kernal_api::fs_unlock(&file);
    drop(file);
}

fn acquire_verified_lock<F>(path: &Path, mut acquire: F) -> std::io::Result<std::fs::File>
where
    F: FnMut(&std::fs::File) -> std::io::Result<()>,
{
    for _ in 0..MAX_LOCK_INODE_VERIFY_ATTEMPTS {
        let (file, opened_id) = open_lock_with_identity(path)?;
        acquire(&file)?;
        if lock_matches_current_path(opened_id, path) {
            return Ok(file);
        }
        unlock_and_drop(file);
    }
    Err(std::io::Error::other(format!(
        "lock file {} was unlinked repeatedly during inode verification",
        path.display()
    )))
}

fn try_acquire_verified_lock<F>(
    path: &Path,
    mut try_acquire: F,
) -> std::io::Result<Option<std::fs::File>>
where
    F: FnMut(&std::fs::File) -> std::io::Result<()>,
{
    for _ in 0..MAX_LOCK_INODE_VERIFY_ATTEMPTS {
        let (file, opened_id) = open_lock_with_identity(path)?;
        match try_acquire(&file) {
            Ok(()) => {
                if lock_matches_current_path(opened_id, path) {
                    return Ok(Some(file));
                }
                unlock_and_drop(file);
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || kernal_api::platform::fs::is_lock_conflict(&error) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Exclusive per-key advisory lock proof (`ST-14`).
///
/// Explicitly unlocks before closing so a concurrent `fork()`/`exec()` in
/// another thread cannot momentarily keep the `flock` alive after drop.
/// Lock files under `.locks/` are NEVER unlinked while live so concurrent
/// waiters cannot split-brain onto an unlinked ghost inode (`ADV5-01`).
#[must_use]
pub(super) struct ExclusiveKeyLock {
    file: Option<std::fs::File>,
    lock_path: PathBuf,
}

impl ExclusiveKeyLock {
    /// Atomically downgrade this exclusive lock into a [`SharedKeyLock`]
    /// without dropping the lock in between (`ADV5-04`).
    ///
    /// On Unix `flock(LOCK_SH)` on the already-open file descriptor performs
    /// the downgrade atomically with zero unlocked window. On non-Unix hosts
    /// it falls back to unlock + shared re-lock with inode re-verification.
    pub(super) fn downgrade_shared(mut self) -> std::io::Result<SharedKeyLock> {
        let file = self
            .file
            .take()
            .expect("ExclusiveKeyLock holds a live file until drop/downgrade");
        let lock_path = self.lock_path.clone();
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
            if let Err(error) = kernal_api::fs_lock_shared(&file) {
                unlock_and_drop(file);
                return Err(error);
            }
            let opened_id = file
                .metadata()
                .ok()
                .and_then(|meta| soldr_platform::fs::identity::hardlink_identity(&meta));
            if lock_matches_current_path(opened_id, &lock_path) {
                return Ok(SharedKeyLock {
                    file: Some(file),
                    _lock_path: lock_path,
                });
            }
            unlock_and_drop(file);
            return lock_shared_path(&lock_path, &lock_path.display().to_string());
        }
        unlock_and_drop(file);
        lock_shared_path(&lock_path, &lock_path.display().to_string())
    }

    #[cfg(test)]
    pub(super) fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for ExclusiveKeyLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            unlock_and_drop(file);
        }
    }
}

/// Shared per-key advisory lock proof for `--no-build` readers, hand-off
/// published libraries, and `seed_store` donor snapshots (`ST-14`).
#[must_use]
pub(super) struct SharedKeyLock {
    file: Option<std::fs::File>,
    _lock_path: PathBuf,
}

impl Drop for SharedKeyLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            unlock_and_drop(file);
        }
    }
}

/// Store-wide exclusive GC lock proof (`ST-14`), taken only by `prune` and
/// never by linkers.
#[must_use]
pub(super) struct ExclusiveStoreLock {
    file: Option<std::fs::File>,
}

impl Drop for ExclusiveStoreLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            unlock_and_drop(file);
        }
    }
}

/// Dedicated nested-build serialization lock proof (`ADV5-04`).
///
/// Acquired by nested `cargo build` children when their parent `soldr cargo
/// dylint` already holds the parent [`ExclusiveKeyLock`] via `LeaseHandoff`.
/// Using a separate `.locks/<key>.nested-build.lock` file prevents self-deadlock
/// with the parent while serializing concurrent nested builds on `<store>/shared`.
#[must_use]
pub(super) struct NestedBuildLock {
    file: Option<std::fs::File>,
}

impl Drop for NestedBuildLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            unlock_and_drop(file);
        }
    }
}

/// Explicit GC execution mode replacing raw `dry_run: bool` (`ST-14`/`ST-15`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GcMode {
    DryRun,
    Apply,
}

impl GcMode {
    pub(super) const fn from_dry_run(dry_run: bool) -> Self {
        if dry_run {
            Self::DryRun
        } else {
            Self::Apply
        }
    }

    pub(super) const fn is_dry_run(self) -> bool {
        matches!(self, Self::DryRun)
    }
}

/// Per-key lock file. It lives in `<root>/.locks`, outside the key
/// directory, so prune can remove the key while holding its lock and a
/// linker blocked on it then recreates the key (soldr#4318).
pub(super) fn key_lock_path(store: &Path) -> PathBuf {
    let root = store.parent().unwrap_or(store);
    let name = store
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    root.join(".locks").join(format!("{name}.lock"))
}

fn nested_build_lock_path(store: &Path) -> PathBuf {
    let root = store.parent().unwrap_or(store);
    let name = store
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    root.join(".locks")
        .join(format!("{name}.nested-build.lock"))
}

/// Serialize link + register + publication for one store key only. Different
/// keys never contend, and contention waits (announced) instead of failing over
/// to a full local rebuild: waiting is always cheaper than rebuilding.
pub(super) fn lock_key(store: &Path) -> std::io::Result<ExclusiveKeyLock> {
    let lock_path = key_lock_path(store);
    let description = format!("the shared Dylint library store entry {}", store.display());
    let file = acquire_verified_lock(&lock_path, |f| {
        crate::platform::wait::lock_exclusive_announced(
            f,
            crate::platform::wait::LONG_LOCK,
            &description,
        )
    })?;
    Ok(ExclusiveKeyLock {
        file: Some(file),
        lock_path,
    })
}

/// Serialize concurrent nested `cargo build` children under a parent that
/// already holds [`ExclusiveKeyLock`] for `store` (`ADV5-04`).
pub(super) fn lock_nested_build(store: &Path) -> std::io::Result<NestedBuildLock> {
    let lock_path = nested_build_lock_path(store);
    let description = format!(
        "nested Dylint library build for store entry {}",
        store.display()
    );
    let file = acquire_verified_lock(&lock_path, |f| {
        crate::platform::wait::lock_exclusive_announced(
            f,
            crate::platform::wait::LONG_LOCK,
            &description,
        )
    })?;
    Ok(NestedBuildLock { file: Some(file) })
}

fn lock_shared_path(lock_path: &Path, label: &str) -> std::io::Result<SharedKeyLock> {
    let file = acquire_verified_lock(lock_path, |f| {
        if kernal_api::fs_try_lock_shared(f).is_ok() {
            return Ok(());
        }
        eprintln!(
            "soldr: waiting up to {:?} for shared access to the Dylint library store entry {} -- another process holds it",
            crate::platform::wait::LONG_LOCK,
            label
        );
        crate::platform::wait::lock_shared_for(f, crate::platform::wait::LONG_LOCK)
    })?;
    Ok(SharedKeyLock {
        file: Some(file),
        _lock_path: lock_path.to_path_buf(),
    })
}

/// Shared per-key lock for load-only (`--no-build`) Dylint invocations
/// (soldr#4488). Concurrent readers on the same key proceed together while
/// excluding publishers and `gc::prune` on that key.
pub(super) fn lock_key_shared(store: &Path) -> std::io::Result<SharedKeyLock> {
    let lock_path = key_lock_path(store);
    lock_shared_path(&lock_path, &store.display().to_string())
}

/// Non-blocking shared per-key lock used by `seed_store` so seeding never
/// races with `gc::prune` or `reconcile_store_libraries` (`ADV5-02`).
pub(super) fn try_lock_key_shared(store: &Path) -> std::io::Result<Option<SharedKeyLock>> {
    let lock_path = key_lock_path(store);
    let Some(file) = try_acquire_verified_lock(&lock_path, kernal_api::fs_try_lock_shared)? else {
        return Ok(None);
    };
    Ok(Some(SharedKeyLock {
        file: Some(file),
        _lock_path: lock_path,
    }))
}

/// Clean up only while no publisher can replace the link. Check again after
/// locking: the first lookup just avoids creating lock files for absent targets.
pub(super) fn remove_dangling_link(link: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(link) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(meta) if !crate::platform::fs::links::is_link_or_reparse(&meta) => return Ok(()),
        Ok(_) => {}
    }
    let Some(_publication) = try_lock_key(link)? else {
        return Ok(());
    };
    if std::fs::symlink_metadata(link)
        .is_ok_and(|meta| crate::platform::fs::links::is_link_or_reparse(&meta))
        && std::fs::metadata(link).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        crate::platform::fs::links::remove_if_exists(link)?;
    }
    Ok(())
}

pub(super) fn try_lock_key(store: &Path) -> std::io::Result<Option<ExclusiveKeyLock>> {
    let lock_path = key_lock_path(store);
    let Some(file) = try_acquire_verified_lock(&lock_path, kernal_api::fs_try_lock_exclusive)?
    else {
        return Ok(None);
    };
    Ok(Some(ExclusiveKeyLock {
        file: Some(file),
        lock_path,
    }))
}

/// Store-wide lock, taken only by prune and never by linkers.
fn try_lock_store(root: &Path) -> std::io::Result<Option<ExclusiveStoreLock>> {
    std::fs::create_dir_all(root)?;
    let lock_path = root.join(".lock");
    let Some(file) = try_acquire_verified_lock(&lock_path, kernal_api::fs_try_lock_exclusive)?
    else {
        return Ok(None);
    };
    Ok(Some(ExclusiveStoreLock { file: Some(file) }))
}

pub(super) fn register_link(
    target: &Path,
    store: &Path,
    _lock: &ExclusiveKeyLock,
) -> std::io::Result<()> {
    let target = target.canonicalize()?;
    let links = store.join(".soldr-links");
    std::fs::create_dir_all(&links)?;
    let normalized = crate::core::NormalizedPath::new(&target);
    let digest = Sha256Hasher::digest(normalized.key_bytes());
    let name: String = digest
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    // soldr#4308: the backlink is a record file naming the target directory,
    // not a symlink: a link from the soldr root into a workspace would point
    // outside the root it lives in.
    let backlink = links.join(name);
    if std::fs::symlink_metadata(&backlink).is_err() {
        std::fs::write(&backlink, target.to_string_lossy().as_bytes())?;
    }
    std::fs::write(store.join(".last-used"), [])
}

/// The target directory a backlink names: a record file (current) or a
/// legacy symlink to the target directory itself.
fn backlink_target(backlink: &Path) -> std::io::Result<PathBuf> {
    let metadata = std::fs::symlink_metadata(backlink)?;
    if metadata.is_file() {
        return Ok(PathBuf::from(std::fs::read_to_string(backlink)?.trim_end()));
    }
    Ok(backlink.to_path_buf())
}

fn in_use(store: &Path) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(store.join(".soldr-links"))? {
        let target = backlink_target(&entry?.path())?.join("dylint/libraries");
        match target.canonicalize() {
            Ok(current) if current == store => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

/// A key used this recently may still be read by a run whose target
/// directory has since been relinked to another key (soldr#4400): no
/// backlink proves it live any more, so only its age can. One run never
/// outlasts the longest child bound.
const RECENT_USE_GRACE: std::time::Duration = crate::platform::wait::LONG_CHILD;

/// Retain the N newest keys, every live key, and every key used within
/// [`RECENT_USE_GRACE`]. Unknown legacy entries are
/// retained: without backlinks we cannot establish that they are unused.
///
/// Returns `Ok(None)` without doing anything when another prune holds the
/// store-wide lock: GC is opportunistic and never blocks linking. Each key is
/// only removed while prune holds that key's lock (try-lock; busy keys are
/// skipped), so a linker is either finished (its backlink makes `in_use`
/// true) or has not started (it recreates the key after prune releases it).
pub(super) fn prune(
    root: &Path,
    keep: usize,
    dry_run: bool,
) -> std::io::Result<Option<Vec<PathBuf>>> {
    prune_with_mode(root, keep, GcMode::from_dry_run(dry_run), |_, _| {})
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PruneDecision {
    MissingMarker,
    Busy,
    Linked,
}

#[cfg(test)]
pub(super) fn prune_with_decisions(
    root: &Path,
    keep: usize,
    dry_run: bool,
    skipped: impl FnMut(&Path, PruneDecision),
) -> std::io::Result<Option<Vec<PathBuf>>> {
    prune_with_mode(root, keep, GcMode::from_dry_run(dry_run), skipped)
}

pub(super) fn prune_with_mode(
    root: &Path,
    keep: usize,
    mode: GcMode,
    mut skipped: impl FnMut(&Path, PruneDecision),
) -> std::io::Result<Option<Vec<PathBuf>>> {
    let Some(_lock) = try_lock_store(root)? else {
        return Ok(None);
    };
    let mut keys = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || crate::platform::fs::links::is_link_or_reparse(&meta) {
            continue;
        }
        let marker = path.join(".last-used");
        if marker.is_file() {
            let Ok(modified) = marker.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            keys.push((modified, canonical));
        } else {
            skipped(&path, PruneDecision::MissingMarker);
        }
    }
    keys.sort_by(|a, b| b.cmp(a));
    let mut removed = Vec::new();
    let mut surviving = Vec::new();
    let now = std::time::SystemTime::now();
    for (index, (used, key)) in keys.into_iter().enumerate() {
        if index < keep {
            surviving.push(key);
            continue;
        }
        let recent = now
            .duration_since(used)
            .map_or(true, |age| age < RECENT_USE_GRACE);
        if recent {
            surviving.push(key);
            continue;
        }
        let Some(_key_lock) = try_lock_key(&key)? else {
            skipped(&key, PruneDecision::Busy);
            surviving.push(key);
            continue;
        };
        // ADV5-02: also verify no Cargo build/artifact lock inside `key` is held
        // before evicting the closure directory.
        let cargo_guard = match crate::cache_lib::cargo_lock::probe(&key) {
            Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Idle(guard)) => guard,
            Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Active(_)) | Err(_) => {
                skipped(&key, PruneDecision::Busy);
                surviving.push(key);
                continue;
            }
        };
        if in_use(&key)? {
            skipped(&key, PruneDecision::Linked);
            surviving.push(key);
            continue;
        }
        if !mode.is_dry_run() {
            // On Windows, open file handles inside `key` prevent recursive
            // deletion; release Cargo lock handles while still holding the
            // exclusive per-key lock before removing `key`. On Unix, hold
            // `cargo_guard` across the removal.
            let release_before_remove =
                crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows;
            let mut cargo_guard = Some(cargo_guard);
            if release_before_remove {
                drop(cargo_guard.take());
            }
            crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&key)?;
            drop(cargo_guard);
        }
        removed.push(key);
    }
    // soldr#5243: also prune excess/stale inner `<lint-crate>-<16-hex>`
    // variants inside surviving closures under each closure's per-key lock.
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let keep_variants =
        crate::cache_lib::dylint_libraries_gc::DEFAULT_KEEP_VARIANTS_PER_CRATE.min(keep.max(1));
    for key in surviving {
        let inner = crate::cache_lib::dylint_libraries_gc::prune_closure_inner_variants(
            &canonical_root,
            &key,
            now,
            crate::cache_lib::dylint_libraries_gc::DEFAULT_MAX_AGE,
            keep_variants,
            mode.is_dry_run(),
        );
        removed.extend(inner.removed_paths);
    }
    Ok(Some(removed))
}

#[derive(clap::Parser)]
#[command(
    name = "soldr dylint store",
    about = "Manage shared Dylint library builds"
)]
struct StoreCli {
    #[command(subcommand)]
    command: StoreCommand,
}
#[derive(clap::Subcommand)]
enum StoreCommand {
    /// Keep the newest keys and all keys linked by live target directories
    Gc {
        #[arg(long, default_value_t = super::DEFAULT_STORE_KEEP)]
        keep: usize,
        #[arg(long)]
        dry_run: bool,
    },
}
pub(crate) fn run(args: &[String]) -> Result<i32, SoldrError> {
    use clap::Parser;
    let cli = match StoreCli::try_parse_from(
        std::iter::once("soldr dylint store".to_string()).chain(args.iter().cloned()),
    ) {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            error.print()?;
            return Ok(code);
        }
    };
    let StoreCommand::Gc { keep, dry_run } = cli.command;
    let mode = GcMode::from_dry_run(dry_run);
    let root = SoldrPaths::new()?.root.join("dylint/libraries");
    let Some(removed) = prune_with_mode(&root, keep, mode, |_, _| {})? else {
        println!("Another process is pruning the Dylint library store; skipped");
        return Ok(0);
    };
    for key in removed {
        println!(
            "{} {}",
            if mode.is_dry_run() {
                "Would remove"
            } else {
                "Removed"
            },
            key.display()
        );
    }
    Ok(0)
}

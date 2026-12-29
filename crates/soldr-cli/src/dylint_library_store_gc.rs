//! Bounded pruning with backlinks to every target directory Soldr has linked.
use crate::core::{SoldrError, SoldrPaths};
use kernal_api::hash::Sha256Hasher;
use std::path::{Path, PathBuf};

fn open_lock(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

/// Advisory lock guard that explicitly unlocks before closing so a concurrent
/// `fork()`/`exec()` in another thread cannot momentarily keep the `flock` alive
/// after this guard drops.
pub(super) struct LockFile(std::fs::File);

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = kernal_api::fs_unlock(&self.0);
    }
}

/// Take `file`'s exclusive lock without waiting. `Ok(None)` means another
/// process holds it.
fn try_lock(file: std::fs::File) -> std::io::Result<Option<LockFile>> {
    match kernal_api::fs_try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(LockFile(file))),
        Err(error)
            if error.kind() == std::io::ErrorKind::WouldBlock
                || kernal_api::platform::fs::is_lock_conflict(&error) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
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

/// Serialize link + register + publication for one store key only. Different
/// keys never contend, and contention waits (announced) instead of failing over
/// to a full local rebuild: waiting is always cheaper than rebuilding.
pub(super) fn lock_key(store: &Path) -> std::io::Result<LockFile> {
    let file = open_lock(&key_lock_path(store))?;
    crate::platform::wait::lock_exclusive_announced(
        &file,
        crate::platform::wait::LONG_LOCK,
        &format!("the shared Dylint library store entry {}", store.display()),
    )?;
    Ok(LockFile(file))
}

/// Shared per-key lock for load-only (`--no-build`) Dylint invocations
/// (soldr#4488). Concurrent readers on the same key proceed together while
/// excluding publishers and `gc::prune` on that key.
pub(super) fn lock_key_shared(store: &Path) -> std::io::Result<LockFile> {
    let file = open_lock(&key_lock_path(store))?;
    if kernal_api::fs_try_lock_shared(&file).is_ok() {
        return Ok(LockFile(file));
    }
    eprintln!(
        "soldr: waiting up to {:?} for shared access to the Dylint library store entry {} -- another process holds it",
        crate::platform::wait::LONG_LOCK,
        store.display()
    );
    crate::platform::wait::lock_shared_for(&file, crate::platform::wait::LONG_LOCK)?;
    Ok(LockFile(file))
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

pub(super) fn try_lock_key(store: &Path) -> std::io::Result<Option<LockFile>> {
    try_lock(open_lock(&key_lock_path(store))?)
}

/// Store-wide lock, taken only by prune and never by linkers.
fn try_lock_store(root: &Path) -> std::io::Result<Option<LockFile>> {
    std::fs::create_dir_all(root)?;
    try_lock(open_lock(&root.join(".lock"))?)
}

pub(super) fn register_link(target: &Path, store: &Path) -> std::io::Result<()> {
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
    prune_with_decisions(root, keep, dry_run, |_, _| {})
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PruneDecision {
    MissingMarker,
    Busy,
    Linked,
}

pub(super) fn prune_with_decisions(
    root: &Path,
    keep: usize,
    dry_run: bool,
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
            keys.push((marker.metadata()?.modified()?, path.canonicalize()?));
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
        if in_use(&key)? {
            skipped(&key, PruneDecision::Linked);
            surviving.push(key);
            continue;
        }
        if !dry_run {
            crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&key)?;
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
            dry_run,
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
            error
                .print()
                .map_err(|e| SoldrError::Other(e.to_string()))?;
            return Ok(code);
        }
    };
    let StoreCommand::Gc { keep, dry_run } = cli.command;
    let root = SoldrPaths::new()?.root.join("dylint/libraries");
    let Some(removed) =
        prune(&root, keep, dry_run).map_err(|e| SoldrError::Other(e.to_string()))?
    else {
        println!("Another process is pruning the Dylint library store; skipped");
        return Ok(0);
    };
    for key in removed {
        println!(
            "{} {}",
            if dry_run { "Would remove" } else { "Removed" },
            key.display()
        );
    }
    Ok(0)
}

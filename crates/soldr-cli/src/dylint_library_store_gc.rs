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

/// Take `file`'s exclusive lock without waiting. `Ok(None)` means another
/// process holds it.
fn try_lock(file: std::fs::File) -> std::io::Result<Option<std::fs::File>> {
    match kernal_api::fs_try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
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

/// Serialize link + register for one store key only. Different keys never
/// contend, and contention waits (announced) instead of failing over to a
/// full local rebuild: waiting is always cheaper than rebuilding.
pub(super) fn lock_key(store: &Path) -> std::io::Result<std::fs::File> {
    let file = open_lock(&key_lock_path(store))?;
    crate::platform::wait::lock_exclusive_announced(
        &file,
        crate::platform::wait::LONG_LOCK,
        &format!("the shared Dylint library store entry {}", store.display()),
    )?;
    Ok(file)
}

fn try_lock_key(store: &Path) -> std::io::Result<Option<std::fs::File>> {
    try_lock(open_lock(&key_lock_path(store))?)
}

/// Store-wide lock, taken only by prune and never by linkers.
fn try_lock_store(root: &Path) -> std::io::Result<Option<std::fs::File>> {
    std::fs::create_dir_all(root)?;
    try_lock(open_lock(&root.join(".lock"))?)
}

pub(super) fn register_link(target: &Path, store: &Path) -> std::io::Result<()> {
    let target = target.canonicalize()?;
    let links = store.join(".soldr-links");
    std::fs::create_dir_all(&links)?;
    let digest = Sha256Hasher::digest(target.to_string_lossy().as_bytes());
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
    let Some(_lock) = try_lock_store(root)? else {
        return Ok(None);
    };
    let mut keys = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let marker = entry.path().join(".last-used");
        if marker.is_file() {
            keys.push((marker.metadata()?.modified()?, entry.path().canonicalize()?));
        }
    }
    keys.sort_by(|a, b| b.cmp(a));
    let mut removed = Vec::new();
    let now = std::time::SystemTime::now();
    for (used, key) in keys.into_iter().skip(keep) {
        let recent = now
            .duration_since(used)
            .map_or(true, |age| age < RECENT_USE_GRACE);
        if recent {
            continue;
        }
        let Some(_key_lock) = try_lock_key(&key)? else {
            continue;
        };
        if in_use(&key)? {
            continue;
        }
        if !dry_run {
            std::fs::remove_dir_all(&key)?;
        }
        removed.push(key);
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
        #[arg(long, default_value_t = 4)]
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

//! Central content-addressed toolchain store (soldr#4027, soldr#4516).
//!
//! The same Rust toolchain used to sit on disk as full copies in several
//! places: the caller's `~/.rustup/toolchains`, soldr's managed
//! `<root>/rustup/toolchains`, and sometimes twice inside one home (a bare
//! `nightly-2026-08-15` next to `nightly-2026-08-15-<triple>`). Every copy
//! is gigabytes.
//!
//! The store keeps one copy of every distinct file under
//! `<store>/objects/<aa>/<blake3>[-x]` and makes each toolchain file a
//! hardlink to it. rustup still sees ordinary files in ordinary directories,
//! so nothing that reads a toolchain changes; only the duplicate bytes go
//! away. A file on another filesystem cannot be hardlinked and is left as it
//! is, and counted.
//!
//! A toolchain on overlayfs or a read-only volume is never linked
//! (soldr#5193): `link(2)` on an overlay file still in a lower layer copies
//! the whole file up into the upper first, and on a Forge Dell that upper is
//! the job's RAM tmpfs. Linking the runner-home base's shared rustup
//! toolchain duplicated 615 MiB into RAM on every job. [`LinkSource`] makes
//! the walk impossible to reach without a [`VolumeKind::Writable`] verdict.
//!
//! Hardlinks are safe for a toolchain's payload: install, update and
//! uninstall create or remove those files whole, which leaves the other
//! links untouched. rustup's own records are the exception (soldr#4848):
//! `components`, `multirust-config.toml`, `multirust-channel-manifest.toml`
//! and `rust-installer-version`, directly under `lib/rustlib/`, are
//! rewritten through the existing inode by `target add` and `component add`.
//! A hardlinked copy would carry one home's component list into another, so
//! every file directly under `lib/rustlib/` stays a private copy, and one
//! that an earlier soldr linked is given its own inode again.
//!
//! The store also keeps a last-use stamp per toolchain under
//! `<store>/used/<name>`, which
//! `soldr gc purge --kind rustup_toolchain --unused-days N` reads to pick
//! only toolchains no pin has used within N days. An object whose only
//! remaining link is the store's own is unreferenced and
//! [`gc_unreferenced_objects`] deletes it.

use serde::Serialize;
use std::collections::HashSet;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::core::rustup_home_lock::MutationWaitProbe;
use crate::core::SoldrPaths;
use crate::platform::fs::volume::VolumeKind;

/// Monotonic per-process sequence counter disambiguating sibling temp files
/// created concurrently by threads in the same process (soldr#5571).
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Stamps newer than this are not rewritten, so recording use on every
/// cargo invocation costs a `stat`, not a write.
const USE_STAMP_REFRESH: Duration = Duration::from_secs(60 * 60);

/// Bytes hashed between two checks for an interruption.
const HASH_CHUNK_BYTES: u64 = 1024 * 1024;

/// `(dev, index)` pair identifying a filesystem inode independently of its
/// current hardlink count (which changes as new links are created).
type InodeKey = (u64, u64);

/// The store root for a soldr home.
pub fn store_root(paths: &SoldrPaths) -> PathBuf {
    paths.toolchain_store.clone()
}

/// What linking one or more toolchain directories into the store did.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct LinkStats {
    /// Regular files examined.
    pub files: u64,
    /// Files that were replaced by a link to an existing object.
    pub deduplicated_files: u64,
    /// Bytes those replaced files held, now freed.
    pub deduplicated_bytes: u64,
    /// Files that became new objects in the store.
    pub new_objects: u64,
    /// Files that could not be linked (another filesystem, a file in use).
    pub skipped_files: u64,
    /// Toolchain directories left untouched, or left unfinished, because a
    /// rustup mutation held their home's lock (soldr#4839) or was waiting for
    /// it. They are linked on a later pass.
    pub busy_toolchains: u64,
    /// rustup record files that shared an inode with another home and were
    /// given a private copy again (soldr#4848).
    pub detached_records: u64,
    /// Toolchain directories left untouched because they sit on overlayfs or
    /// a read-only volume, where a hard link would copy them up (soldr#5193).
    pub read_only_toolchains: u64,
}

impl LinkStats {
    pub fn add(&mut self, other: &LinkStats) {
        self.files += other.files;
        self.deduplicated_files += other.deduplicated_files;
        self.deduplicated_bytes += other.deduplicated_bytes;
        self.new_objects += other.new_objects;
        self.skipped_files += other.skipped_files;
        self.busy_toolchains += other.busy_toolchains;
        self.detached_records += other.detached_records;
        self.read_only_toolchains += other.read_only_toolchains;
    }
}

/// Link every real toolchain directory of `rustup_home` into the store.
/// Symlinked entries (`rustup toolchain link`) are not rustup's copies and
/// are left alone.
pub fn link_rustup_home(store: &Path, rustup_home: &Path) -> LinkStats {
    link_rustup_home_with_hasher(store, rustup_home, hash_file)
}

/// Like [`link_rustup_home`], but stops cooperatively as soon as `should_stop`
/// returns `true`. Returns `(stats, completed)` where `completed` is `false`
/// when interrupted early (for example by daemon shutdown).
pub fn link_rustup_home_until(
    store: &Path,
    rustup_home: &Path,
    should_stop: &dyn Fn() -> bool,
) -> (LinkStats, bool) {
    link_rustup_home_with_hasher_until(store, rustup_home, hash_file, should_stop)
}

fn link_rustup_home_with_hasher<F>(store: &Path, rustup_home: &Path, hasher: F) -> LinkStats
where
    F: FnMut(&Path, &dyn Fn() -> bool) -> io::Result<String>,
{
    link_rustup_home_with_hasher_until(store, rustup_home, hasher, &|| false).0
}

fn link_rustup_home_with_hasher_until<F>(
    store: &Path,
    rustup_home: &Path,
    mut hasher: F,
    should_stop: &dyn Fn() -> bool,
) -> (LinkStats, bool)
where
    F: FnMut(&Path, &dyn Fn() -> bool) -> io::Result<String>,
{
    let mut stats = LinkStats::default();
    if should_stop() {
        return (stats, false);
    }
    let toolchains = rustup_home.join("toolchains");
    let Ok(entries) = std::fs::read_dir(&toolchains) else {
        return (stats, true);
    };
    if !may_share_hardlink_volume(store, &toolchains) {
        return (stats, true);
    }
    let mut known_inodes = collect_store_inodes(store);
    for entry in entries.flatten() {
        if should_stop() {
            return (stats, false);
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let path = entry.path();
            let (dir_stats, completed) = link_toolchain_dir_with_inodes(
                store,
                &path,
                volume_kind(&path),
                &mut known_inodes,
                &mut hasher,
                should_stop,
            );
            stats.add(&dir_stats);
            if !completed {
                return (stats, false);
            }
        }
    }
    (stats, true)
}

/// Link every regular file under `toolchain_dir` into the store.
pub fn link_toolchain_dir(store: &Path, toolchain_dir: &Path) -> LinkStats {
    link_toolchain_dir_on(store, toolchain_dir, volume_kind(toolchain_dir))
}

fn link_toolchain_dir_on(store: &Path, toolchain_dir: &Path, kind: VolumeKind) -> LinkStats {
    let mut known_inodes = collect_store_inodes(store);
    let mut hasher = hash_file;
    link_toolchain_dir_with_inodes(
        store,
        toolchain_dir,
        kind,
        &mut known_inodes,
        &mut hasher,
        &|| false,
    )
    .0
}

#[cfg(not(test))]
fn volume_kind(path: &Path) -> VolumeKind {
    #[cfg(debug_assertions)]
    if let Some(kind) = test_support::ASSUMED_SOURCE_VOLUME.get() {
        return *kind;
    }
    crate::platform::fs::volume::kind(path)
}

/// Lets downstream crates' tests (soldr-cli, soldr-daemon) pick the source
/// volume verdict, like the `#[cfg(test)]` override below does for this
/// crate's own unit tests (soldr#5208). Without it their temp dirs are probed
/// for real, and a disk-tier overlay workspace on a Forge Dell makes every
/// store-linking test see a read-only source. Gated on `debug_assertions`
/// (soldr#5472) rather than a Cargo feature so dev/test builds share one
/// `-C metadata=` hash while `--release` production binaries always probe.
#[doc(hidden)]
#[cfg(any(test, debug_assertions))]
pub mod test_support {
    use super::VolumeKind;
    use std::sync::OnceLock;

    pub(super) static ASSUMED_SOURCE_VOLUME: OnceLock<VolumeKind> = OnceLock::new();

    /// Treat every toolchain source in this process as an ordinary writable
    /// volume. Process-wide (the daemon links from worker threads); nextest
    /// runs each test in its own process.
    pub fn assume_writable_sources() {
        assume_source_volume(VolumeKind::Writable);
    }

    /// Pin the verdict every toolchain source gets in this process.
    ///
    /// # Panics
    /// When an earlier call in this process pinned a different verdict.
    pub fn assume_source_volume(kind: VolumeKind) {
        let pinned = *ASSUMED_SOURCE_VOLUME.get_or_init(|| kind);
        assert_eq!(pinned, kind, "source volume verdict already pinned");
    }
}

// Unit tests must not depend on the filesystem the test temp dir happens to
// sit on (a Dell CI workspace is overlayfs): they pick the verdict.
#[cfg(test)]
thread_local! {
    static TEST_VOLUME_KIND: std::cell::Cell<VolumeKind> =
        const { std::cell::Cell::new(VolumeKind::Writable) };
}

#[cfg(test)]
fn volume_kind(_path: &Path) -> VolumeKind {
    TEST_VOLUME_KIND.with(std::cell::Cell::get)
}

/// A toolchain directory the store may hardlink from. Only
/// [`LinkSource::classify`] builds one, and only for a writable volume.
#[derive(Clone, Copy)]
struct WritableSource<'a>(&'a Path);

/// A toolchain directory the store must never `link()` from (soldr#5193).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReadOnlySource(VolumeKind);

enum LinkSource<'a> {
    Writable(WritableSource<'a>),
    ReadOnly(ReadOnlySource),
}

impl<'a> LinkSource<'a> {
    fn classify(dir: &'a Path, kind: VolumeKind) -> Self {
        match kind {
            VolumeKind::Writable => Self::Writable(WritableSource(dir)),
            VolumeKind::CopyOnWriteOverlay | VolumeKind::ReadOnly => {
                Self::ReadOnly(ReadOnlySource(kind))
            }
        }
    }
}

fn link_toolchain_dir_with_inodes<F>(
    store: &Path,
    toolchain_dir: &Path,
    kind: VolumeKind,
    known_inodes: &mut HashSet<InodeKey>,
    hasher: &mut F,
    should_stop: &dyn Fn() -> bool,
) -> (LinkStats, bool)
where
    F: FnMut(&Path, &dyn Fn() -> bool) -> io::Result<String>,
{
    let mut stats = LinkStats::default();
    // Never follow symlinked toolchain dirs (`rustup toolchain link` or mounted
    // lowers) and never touch stamped read-only lower toolchains (soldr#4308).
    if !std::fs::symlink_metadata(toolchain_dir).is_ok_and(|meta| meta.is_dir())
        || toolchain_dir
            .join(crate::core::scope::LOWER_TOOLCHAIN_STAMP)
            .is_file()
        || !may_share_hardlink_volume(store, toolchain_dir)
    {
        return (stats, true);
    }
    let source = match LinkSource::classify(toolchain_dir, kind) {
        LinkSource::Writable(source) => source,
        LinkSource::ReadOnly(ReadOnlySource(_)) => {
            stats.read_only_toolchains += 1;
            return (stats, true);
        }
    };
    // soldr#4839: never relink files under a running rustup mutation. A
    // directory outside a `<home>/toolchains/` layout has no home to lock.
    let home = toolchain_dir
        .parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "toolchains"))
        .and_then(Path::parent);
    let Some(home) = home else {
        return walk_toolchain_dir(store, source, known_inodes, hasher, should_stop, &|| false);
    };
    // Hashing a toolchain reads over a gigabyte. A build that needs the home
    // must not wait for that, so the walk lets go when one is waiting.
    let probe = MutationWaitProbe::new(home);
    let walked = crate::core::rustup_home_lock::try_with_rustup_home_shared_lock(home, || {
        walk_toolchain_dir(store, source, known_inodes, hasher, should_stop, &|| {
            probe.is_waiting()
        })
    });
    match walked {
        Ok(result) => result,
        Err(error) => {
            eprintln!(
                "soldr: toolchain store: skipping {}: {error}",
                toolchain_dir.display()
            );
            stats.busy_toolchains += 1;
            (stats, true)
        }
    }
}

fn walk_toolchain_dir<F>(
    store: &Path,
    source: WritableSource<'_>,
    known_inodes: &mut HashSet<InodeKey>,
    hasher: &mut F,
    should_stop: &dyn Fn() -> bool,
    mutation_waiting: &dyn Fn() -> bool,
) -> (LinkStats, bool)
where
    F: FnMut(&Path, &dyn Fn() -> bool) -> io::Result<String>,
{
    let toolchain_dir = source.0;
    let interrupted = || should_stop() || mutation_waiting();
    let mut stats = LinkStats::default();
    let mut pending = vec![toolchain_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if should_stop() {
            return (stats, false);
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if interrupted() {
                return leave_unfinished(stats, should_stop);
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() && is_rustup_record(toolchain_dir, &path) {
                match detach_shared_record(&path) {
                    Ok(true) => stats.detached_records += 1,
                    Ok(false) => {}
                    Err(error) => {
                        kernal_api::log::tracing::warn!(
                            path = %path.display(),
                            %error,
                            "toolchain store: failed to detach shared rustup record"
                        );
                        stats.skipped_files += 1;
                    }
                }
            } else if kind.is_file() {
                stats.files += 1;
                match link_file_with_hasher(store, &path, known_inodes, hasher, &interrupted) {
                    Ok(LinkOutcome::Deduplicated(bytes)) => {
                        stats.deduplicated_files += 1;
                        stats.deduplicated_bytes += bytes;
                    }
                    Ok(LinkOutcome::NewObject) => stats.new_objects += 1,
                    Ok(LinkOutcome::AlreadyLinked) => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        return leave_unfinished(stats, should_stop);
                    }
                    Err(error) if is_cross_device_error(&error) => {
                        stats.skipped_files += 1;
                        // Hardlinks cannot cross filesystems/drives; stop
                        // walking this toolchain rather than hashing thousands
                        // of files that will all fail with EXDEV/ERROR_NOT_SAME_DEVICE.
                        return (stats, true);
                    }
                    Err(_) => stats.skipped_files += 1,
                }
            }
        }
    }
    (stats, true)
}

/// End a walk early: for good when the caller stops, or only for this
/// toolchain, counted busy so a later pass finishes it.
fn leave_unfinished(mut stats: LinkStats, should_stop: &dyn Fn() -> bool) -> (LinkStats, bool) {
    if should_stop() {
        return (stats, false);
    }
    stats.busy_toolchains += 1;
    (stats, true)
}

fn is_cross_device_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::CrossesDevices
        || (crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows
            && error.raw_os_error() == Some(17))
}

/// Fast pre-check so a toolchain on a different volume/filesystem (for example
/// `C:\Users\...\.rustup` vs a `D:\...` store on Windows) is skipped before
/// hashing gigabytes of files that can never be hardlinked.
fn may_share_hardlink_volume(store: &Path, target: &Path) -> bool {
    if let (Ok(store_abs), Ok(target_abs)) =
        (std::path::absolute(store), std::path::absolute(target))
    {
        if let (Some(std::path::Component::Prefix(a)), Some(std::path::Component::Prefix(b))) = (
            store_abs.components().next(),
            target_abs.components().next(),
        ) {
            if !a.as_os_str().eq_ignore_ascii_case(b.as_os_str()) {
                return false;
            }
        }
    }
    let store_dev = existing_ancestor_dev(store);
    let target_dev = existing_ancestor_dev(target);
    match (store_dev, target_dev) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

fn existing_ancestor_dev(path: &Path) -> Option<u64> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if let Ok(meta) = std::fs::metadata(candidate) {
            return inode_key(&meta).map(|(dev, _)| dev);
        }
        current = candidate.parent();
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
enum LinkOutcome {
    AlreadyLinked,
    NewObject,
    Deduplicated(u64),
}

fn inode_key(metadata: &std::fs::Metadata) -> Option<InodeKey> {
    crate::platform::fs::identity::hardlink_identity(metadata).map(|id| (id.dev, id.index))
}

/// Collect the `(dev, index)` of every existing object under
/// `<store>/objects/<aa>/*` via stat-only `metadata()` calls (no file reads).
fn collect_store_inodes(store: &Path) -> HashSet<InodeKey> {
    let mut inodes = HashSet::new();
    let Ok(shards) = std::fs::read_dir(store.join("objects")) else {
        return inodes;
    };
    for shard in shards.flatten() {
        let Ok(objects) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for object in objects.flatten() {
            let Ok(metadata) = object.metadata() else {
                continue;
            };
            if let Some(key) = inode_key(&metadata) {
                inodes.insert(key);
            }
        }
    }
    inodes
}

fn link_file_with_hasher<F>(
    store: &Path,
    file: &Path,
    known_inodes: &mut HashSet<InodeKey>,
    hasher: &mut F,
    interrupted: &dyn Fn() -> bool,
) -> io::Result<LinkOutcome>
where
    F: FnMut(&Path, &dyn Fn() -> bool) -> io::Result<String>,
{
    let metadata = std::fs::metadata(file)?;
    let key = inode_key(&metadata);
    if let Some(key) = key {
        if known_inodes.contains(&key) {
            return Ok(LinkOutcome::AlreadyLinked);
        }
    }
    let object = object_path(store, &hasher(file, interrupted)?, is_executable(file));
    if let Some(parent) = object.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::metadata(&object) {
        Ok(existing) => {
            deduplicate_against_existing(file, &metadata, &object, &existing, known_inodes)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match std::fs::hard_link(file, &object) {
                Ok(()) => {
                    if let Some(key) = key {
                        known_inodes.insert(key);
                    }
                    Ok(LinkOutcome::NewObject)
                }
                Err(link_err) if link_err.kind() == io::ErrorKind::AlreadyExists => {
                    let existing = std::fs::metadata(&object)?;
                    deduplicate_against_existing(file, &metadata, &object, &existing, known_inodes)
                }
                Err(link_err) => Err(link_err),
            }
        }
        Err(error) => Err(error),
    }
}

fn deduplicate_against_existing(
    file: &Path,
    metadata: &std::fs::Metadata,
    object: &Path,
    existing: &std::fs::Metadata,
    known_inodes: &mut HashSet<InodeKey>,
) -> io::Result<LinkOutcome> {
    if let Some(existing_key) = inode_key(existing) {
        known_inodes.insert(existing_key);
    }
    if same_inode(metadata, existing) {
        return Ok(LinkOutcome::AlreadyLinked);
    }
    replace_with_hardlink(object, file)?;
    Ok(LinkOutcome::Deduplicated(metadata.len()))
}

fn sibling_temp_path(file: &Path, tag: &str) -> PathBuf {
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    file.with_file_name(format!(
        ".{}.{tag}-{}-{seq}",
        file.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id(),
    ))
}

/// Link `object` next to `file`, then rename over `file` so the path is never
/// missing.
/// rustup's own records: the files directly under `<toolchain>/lib/rustlib/`
/// (`components`, `manifest-*`, `multirust-*`, `rust-installer-version`).
/// rustup rewrites several of them in place, so they are never hardlinked
/// (soldr#4848). Matched by location rather than by name so a record a
/// later rustup adds is covered too.
fn is_rustup_record(toolchain_dir: &Path, file: &Path) -> bool {
    file.parent() == Some(toolchain_dir.join("lib").join("rustlib").as_path())
}

/// Give `file` an inode of its own when it shares one (an earlier soldr
/// hardlinked it into the store). Returns whether it was shared. The copy is
/// renamed over the original, so a reader sees the old or the new file.
fn detach_shared_record(file: &Path) -> io::Result<bool> {
    if link_count(file)? <= 1 {
        return Ok(false);
    }
    let temp = sibling_temp_path(file, "soldr-detach");
    let _ = std::fs::remove_file(&temp);
    if let Err(error) = std::fs::copy(file, &temp) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp, file) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(true)
}

fn replace_with_hardlink(object: &Path, file: &Path) -> io::Result<()> {
    let temp = sibling_temp_path(file, "soldr-store");
    let _ = std::fs::remove_file(&temp);
    std::fs::hard_link(object, &temp)?;
    if let Err(error) = std::fs::rename(&temp, file) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn object_path(store: &Path, hash: &str, executable: bool) -> PathBuf {
    let name = if executable {
        format!("{hash}-x")
    } else {
        hash.to_string()
    };
    store.join("objects").join(&hash[..2]).join(name)
}

/// Hash `file`, giving up with [`io::ErrorKind::Interrupted`] once
/// `interrupted` says so. The compiler's own library is over 100 MB, so
/// checking only between files could still hold a build up for many seconds.
fn hash_file(file: &Path, interrupted: &dyn Fn() -> bool) -> io::Result<String> {
    let mut hasher = kernal_api::hash::Blake3Hasher::new();
    let mut file = std::fs::File::open(file)?;
    while io::copy(&mut (&mut file).take(HASH_CHUNK_BYTES), &mut hasher)? == HASH_CHUNK_BYTES {
        if interrupted() {
            return Err(io::ErrorKind::Interrupted.into());
        }
    }
    Ok(hasher.finalize().to_hex())
}

/// The executable bit is part of the object key: hardlinks share
/// permissions, so a script and a data file with the same bytes must not
/// become one inode. Hosts without mode bits never set it.
fn is_executable(path: &Path) -> bool {
    crate::platform::fs::permissions::mode(path).is_some_and(|mode| mode & 0o111 != 0)
}

fn same_inode(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    match (inode_key(a), inode_key(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Delete objects nothing links to any more. Returns `(objects, bytes)`.
pub fn gc_unreferenced_objects(store: &Path) -> (u64, u64) {
    let mut removed = (0, 0);
    let Ok(shards) = std::fs::read_dir(store.join("objects")) else {
        return removed;
    };
    for shard in shards.flatten() {
        let Ok(objects) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for object in objects.flatten() {
            let Ok(metadata) = object.metadata() else {
                continue;
            };
            if matches!(link_count(&object.path()), Ok(1))
                && std::fs::remove_file(object.path()).is_ok()
            {
                removed.0 += 1;
                removed.1 += metadata.len();
            }
        }
        let _ = std::fs::remove_dir(shard.path());
    }
    removed
}

fn link_count(path: &Path) -> io::Result<u64> {
    let file = std::fs::File::open(path)?;
    crate::platform::fs::links::hard_link_count(&file)
}

/// The stamp name for a toolchain: the channel without a host-triple
/// suffix, so `nightly-2026-08-15` and `nightly-2026-08-15-<triple>`
/// share one stamp.
fn stamp_name(toolchain: &str) -> String {
    let host = crate::platform::host::facts::triple();
    let stripped = if host.is_empty() {
        None
    } else {
        toolchain
            .strip_suffix(host)
            .and_then(|rest| rest.strip_suffix('-'))
    };
    stripped.unwrap_or(toolchain).replace(['/', '\\'], "_")
}

/// Record a use of `toolchain` in the soldr home's store and return the
/// store root.
pub fn note_use(paths: &SoldrPaths, toolchain: &str) -> PathBuf {
    let store = store_root(paths);
    record_use(&store, toolchain);
    store
}

/// Link a freshly installed toolchain into the store so a copy already on
/// disk under another rustup home is shared. No-op when not `fresh`.
pub fn link_fresh(store: &Path, fresh: bool, toolchain_dir: &Path) {
    if fresh {
        link_toolchain_dir(store, toolchain_dir);
    }
}

/// Record that `toolchain` was used now. Best effort.
pub fn record_use(store: &Path, toolchain: &str) {
    if toolchain.is_empty() {
        return;
    }
    touch_stamp(&store.join("used").join(stamp_name(toolchain)));
}

/// Directory inside a rustup home holding its toolchains' use stamps.
pub const HOME_USE_DIR: &str = ".soldr-used";

/// Record, **inside `rustup_home`**, that `toolchain` was used now
/// (soldr#4849). The store's stamps belong to one soldr root; a home shared
/// by several roots, worktrees or soldr versions needs a record all of them
/// see, or one root's purge deletes a toolchain another used an hour ago.
/// Best effort: a read-only home is simply not stamped.
pub fn record_home_use(rustup_home: &Path, toolchain: &str) {
    if toolchain.is_empty() || !rustup_home.join("toolchains").is_dir() {
        return;
    }
    touch_stamp(&rustup_home.join(HOME_USE_DIR).join(stamp_name(toolchain)));
}

/// When any soldr sharing `rustup_home` last used `toolchain`, if recorded.
pub fn home_last_used(rustup_home: &Path, toolchain: &str) -> Option<SystemTime> {
    std::fs::metadata(rustup_home.join(HOME_USE_DIR).join(stamp_name(toolchain)))
        .and_then(|metadata| metadata.modified())
        .ok()
}

/// Whether `toolchain` in `rustup_home` was used within `min_idle` of `now`
/// by any soldr sharing the home. Purge keeps such a toolchain.
pub fn home_used_within(
    rustup_home: &Path,
    toolchain: &str,
    min_idle: Duration,
    now: SystemTime,
) -> bool {
    home_last_used(rustup_home, toolchain)
        .is_some_and(|used| now.duration_since(used).map_or(true, |age| age < min_idle))
}

fn touch_stamp(stamp: &Path) {
    let fresh = std::fs::metadata(stamp)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < USE_STAMP_REFRESH);
    if fresh {
        return;
    }
    if let Some(parent) = stamp.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(stamp, []);
}

/// When `toolchain` was last used: its stamp, or, for a toolchain installed
/// before stamps existed, the modification time of its directory.
pub fn last_used(store: &Path, toolchain: &str, toolchain_dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(store.join("used").join(stamp_name(toolchain)))
        .or_else(|_| std::fs::metadata(toolchain_dir))
        .and_then(|metadata| metadata.modified())
        .ok()
}

/// Whether a toolchain last used at `last_used` is older than `days`.
/// An unknown time counts as unused.
pub fn unused_for(last_used: Option<SystemTime>, days: u64, now: SystemTime) -> bool {
    let window = Duration::from_secs(days.saturating_mul(24 * 60 * 60));
    match last_used {
        Some(time) => now.duration_since(time).is_ok_and(|age| age >= window),
        None => true,
    }
}

#[cfg(test)]
#[path = "toolchain_store_tests.rs"]
mod tests;

//! The v1 extracted-tree store shared by verified public catalogue assets.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::ops::AsyncFnOnce;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::core::{SoldrError, SoldrPaths};
use crate::platform::fs::{links, permissions};
use crate::platform::host::facts::{os, HostOs};

use super::manifest_lookup::{materialize_catalogue_entry, sha256_file, ManifestEntry};
use super::trust::sha256_of;

mod maintenance;
mod profiles;
pub mod rustup;
pub use maintenance::{gc, lease_tree, stats, TreeLease};
pub(super) use profiles::profiles;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Profile {
    archive_sha256: String,
    extractor: String,
    options: String,
}

impl Profile {
    pub(super) fn new(digest: &str, extractor: &str, options: impl Into<String>) -> Self {
        Self {
            archive_sha256: digest.to_ascii_lowercase(),
            extractor: extractor.into(),
            options: options.into(),
        }
    }

    pub(super) fn key(&self) -> String {
        sha256_of(
            format!(
                "{}\n{}\n{}",
                self.archive_sha256, self.extractor, self.options
            )
            .as_bytes(),
        )
    }
}

#[derive(Serialize, Deserialize)]
struct Stamp {
    #[serde(flatten)]
    profile: Profile,
    bytes: u64,
    files: u64,
    manifest: Vec<(String, u64, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree_sha256: Option<String>,
    created_at: u64,
    last_access: u64,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Stats {
    extract_hits: u64,
    extract_misses: u64,
    bytes_materialized: u64,
    quarantined: u64,
}

/// Resolve the configured extraction root using the caller's default.
pub fn root(default: PathBuf) -> Option<PathBuf> {
    match soldr_core::core::EnvKey::SoldrExtractCacheDir
        .get_os()
        .filter(|value| !value.is_empty())
    {
        Some(value) if value == "off" || value == "0" => None,
        Some(value) => Some(value.into()),
        None => Some(default),
    }
}

/// Explicit tree store used as a leased read-only source in read-through mode.
pub fn read_through_root() -> Option<PathBuf> {
    if !super::stream_download::download_mirror::store_read_through() {
        return None;
    }
    soldr_core::core::EnvKey::SoldrExtractCacheDir
        .get_os()
        .filter(|value| !value.is_empty() && value != "off" && value != "0")
        .map(PathBuf::from)
}

/// Windows tar extraction can materialize archive symlinks as copies.
pub(super) fn tar_options() -> &'static str {
    if os() == HostOs::Windows {
        "windows-links"
    } else {
        ""
    }
}

/// The catalogue supplies the public content identity. The archive transport
/// verifies the bytes on a miss before the extractor gets to open them.
pub(super) async fn catalogue(
    paths: &SoldrPaths,
    entry: &ManifestEntry,
    extractor: &str,
    options: &str,
    dest: &Path,
    extract: impl FnOnce(&Path, &Path) -> Result<(), SoldrError>,
) -> Result<(), SoldrError> {
    let shared_root = read_through_root();
    let cache_root = if let Some(shared_root) = shared_root {
        let profile = Profile::new(&entry.sha256, extractor, options);
        if !is_digest(&profile.archive_sha256) {
            return Err(invalid("catalogue archive SHA-256 is malformed").into());
        }
        let key = profile.key();
        let dest = dest.to_owned();
        let hit = kernal_api::rt::tokio::task::spawn_blocking(move || {
            let Ok(lease) = maintenance::try_lease_tree(&shared_root, &key, None) else {
                return Ok::<_, SoldrError>(None);
            };
            copy_tree(lease.path(), &dest, true)?;
            Ok(Some(key))
        })
        .await
        .map_err(|error| io::Error::other(format!("extracted-tree read task: {error}")))??;
        if let Some(key) = hit {
            report_hit(&key).await;
            return Ok(());
        }
        // The proxy populates the shared tree store. A slot only materializes
        // the destination when the tree is absent or busy.
        None
    } else {
        root(paths.default_extract_cache_dir())
    };
    catalogue_at(
        cache_root.as_deref(),
        paths,
        entry,
        extractor,
        options,
        dest,
        extract,
    )
    .await
}

/// Materialize a pinned, verified archive through the host-shared extracted-tree
/// store when `sha256` is a valid 64-hex digest and read-through mode is off.
pub(super) async fn pinned(
    paths: &SoldrPaths,
    sha256: &str,
    extractor: &str,
    options: &str,
    dest: &Path,
    extract: impl AsyncFnOnce(&Path) -> Result<(), SoldrError>,
) -> Result<(), SoldrError> {
    let profile = Profile::new(sha256.trim(), extractor, options);
    let cache_root = if !is_digest(&profile.archive_sha256) || read_through_root().is_some() {
        None
    } else {
        root(paths.default_extract_cache_dir())
    };
    materialize(cache_root.as_deref(), profile, dest, extract)
        .await
        .map(|_| ())
}

pub(super) async fn catalogue_at(
    cache_root: Option<&Path>,
    paths: &SoldrPaths,
    entry: &ManifestEntry,
    extractor: &str,
    options: &str,
    dest: &Path,
    extract: impl FnOnce(&Path, &Path) -> Result<(), SoldrError>,
) -> Result<(), SoldrError> {
    let profile = Profile::new(&entry.sha256, extractor, options);
    if !is_digest(&profile.archive_sha256) {
        return Err(invalid("catalogue archive SHA-256 is malformed").into());
    }
    let read_only_hit = materialize(cache_root, profile, dest, async |tree| {
        let asset = materialize_catalogue_entry(paths, entry).await?;
        let result = extract(asset.path(), tree);
        if result.is_ok() && !crate::core::quiet::diagnostics_suppressed() {
            eprintln!(
                "soldr: trust: verified {} sha256={}",
                entry.asset,
                asset.sha256()
            );
        }
        result
    })
    .await?;
    if let Some(key) = read_only_hit {
        report_hit(&key).await;
    }
    Ok(())
}

async fn report_hit(key: &str) {
    use super::stream_download::{
        asset_http_client_no_redirect, download_mirror, post_request, send_asset_request,
    };
    let Ok(Some(mirror)) = download_mirror::configured_mirror() else {
        return;
    };
    let Ok(client) = asset_http_client_no_redirect("extracted-tree hit report") else {
        return;
    };
    let url = format!("{mirror}/_soldr/tree-hit/{key}");
    let _ = send_asset_request(
        post_request(&client, &url),
        &url,
        std::time::Duration::from_secs(2),
    )
    .await;
}

pub(super) async fn materialize(
    root: Option<&Path>,
    profile: Profile,
    dest: &Path,
    extract: impl AsyncFnOnce(&Path) -> Result<(), SoldrError>,
) -> Result<Option<String>, SoldrError> {
    let Some(root) = root else {
        extract(dest).await?;
        return Ok(None);
    };
    let key = profile.key();
    let entry = root.join("v1").join(&key);
    let lock = lock_path(root, &key);
    let access = match prepare(root) {
        Ok(()) => kernal_api::rt::tokio::task::spawn_blocking(move || acquire(&lock))
            .await
            .map_err(|error| io::Error::other(format!("extracted-tree lock task: {error}")))?,
        Err(error) => Err(error),
    };
    let _guard = match access {
        Ok(guard) => guard,
        Err(error) if error.kind() == io::ErrorKind::TimedOut => return Err(error.into()),
        Err(error) => {
            // A read-only mount can consume atomically published entries
            // without opening a writable lock or updating the stamp.
            if let Ok(lease) = lease_tree(root, &key) {
                copy_tree(lease.path(), dest, false)?;
                return Ok(Some(key));
            }
            eprintln!(
                "soldr: extracted-tree cache unavailable at {}: {error}",
                root.display()
            );
            extract(dest).await?;
            return Ok(None);
        }
    };
    let stamp = existing(root, &entry, &key, &profile, false)?;
    let hit = stamp.is_some();
    let mut stamp = match stamp {
        Some(stamp) => stamp,
        None => match publish(root, &entry, profile, dest, extract).await? {
            Some(stamp) => stamp,
            None => return Ok(None),
        },
    };
    copy_tree(&entry.join("tree"), dest, false)?;
    if hit {
        stamp.last_access = stamp.last_access.max(now());
        write_json(&entry.join("stamp.json"), &stamp)?;
    }
    update_stats(root, |stats| {
        stats.extract_hits = stats.extract_hits.saturating_add(u64::from(hit));
        stats.extract_misses = stats.extract_misses.saturating_add(u64::from(!hit));
        stats.bytes_materialized = stats.bytes_materialized.saturating_add(stamp.bytes);
    });
    Ok(None)
}

/// Publish a verified archive without materializing a second copy of its tree.
/// Runs on the proxy's dedicated worker thread.
pub(super) fn populate(
    root: &Path,
    profile: Profile,
    extract: impl FnOnce(&Path) -> Result<(), SoldrError>,
) -> Result<bool, SoldrError> {
    prepare(root)?;
    let key = profile.key();
    let _guard = acquire(&lock_path(root, &key))?;
    let entry = root.join("v1").join(&key);
    if existing(root, &entry, &key, &profile, false)?.is_some() {
        update_stats(root, |stats| {
            stats.extract_hits = stats.extract_hits.saturating_add(1)
        });
        return Ok(false);
    }
    let _staging_lease = super::proxy::quota::lease_blocking(root)?;
    let staging = stage(root)?;
    extract(&staging.path().join("tree"))?;
    seal_tree(staging.path(), profile)?;
    fs::rename(staging.path(), &entry)?;
    update_stats(root, |stats| {
        stats.extract_misses = stats.extract_misses.saturating_add(1)
    });
    Ok(true)
}

fn lock_path(root: &Path, key: &str) -> PathBuf {
    root.join("locks").join(format!("{key}.lock"))
}

fn existing(
    root: &Path,
    entry: &Path,
    key: &str,
    profile: &Profile,
    hash: bool,
) -> Result<Option<Stamp>, SoldrError> {
    match fs::symlink_metadata(entry) {
        Ok(_) => match read_valid_stamp(entry, key, Some(profile), hash) {
            Ok(stamp) => Ok(Some(stamp)),
            Err(error) => {
                quarantine(root, entry, &error)?;
                Ok(None)
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn prepare(root: &Path) -> io::Result<()> {
    for name in ["v1", "tmp", "locks"] {
        fs::create_dir_all(root.join(name))?;
    }
    Ok(())
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

struct FileLock(File);

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = kernal_api::fs_unlock(&self.0);
    }
}

fn acquire(path: &Path) -> io::Result<FileLock> {
    let file = open_lock(path)?;
    crate::platform::wait::lock_exclusive_announced(
        &file,
        crate::platform::wait::LONG_LOCK,
        &format!("the extracted-tree cache lock {}", path.display()),
    )?;
    Ok(FileLock(file))
}

async fn publish(
    root: &Path,
    entry: &Path,
    profile: Profile,
    dest: &Path,
    extract: impl AsyncFnOnce(&Path) -> Result<(), SoldrError>,
) -> Result<Option<Stamp>, SoldrError> {
    let _staging_lease = super::proxy::quota::lease_blocking(root)?;
    let staging = stage(root)?;
    let tree = staging.path().join("tree");
    extract(&tree).await?;
    let stamp = seal_tree(staging.path(), profile)?;
    if try_publish(staging.path(), entry)? {
        return Ok(Some(stamp));
    }
    copy_tree(&tree, dest, false)?;
    Ok(None)
}

fn stage(root: &Path) -> io::Result<kernal_api::fs::TemporaryDirectory> {
    let staging = kernal_api::fs::TemporaryDirectory::in_directory(root.join("tmp"), "tree-")?;
    fs::create_dir_all(staging.path().join("tree"))?;
    Ok(staging)
}

fn try_publish(staging: &Path, entry: &Path) -> io::Result<bool> {
    match fs::rename(staging, entry) {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported
            ) =>
        {
            eprintln!(
                "soldr: cannot publish extracted tree at {}: {error}",
                entry.display()
            );
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn seal_tree(staging: &Path, profile: Profile) -> Result<Stamp, SoldrError> {
    let tree = staging.join("tree");
    let mut manifest = Vec::new();
    walk(&tree, &tree, &mut |relative, path, metadata| {
        if links::is_link_or_reparse(metadata) || metadata.is_dir() {
            return Ok(());
        }
        if metadata.is_file() {
            let (digest, size) = sha256_file(path)?;
            let mut mode = metadata.permissions();
            mode.set_readonly(true);
            fs::set_permissions(path, mode)?;
            manifest.push((manifest_path(relative)?, size, digest));
            Ok(())
        } else {
            Err(invalid("unsupported archive member type").into())
        }
    })?;
    manifest.sort_unstable();
    let digest = tree_sha256(&tree, &manifest)?;
    let timestamp = now();
    let stamp = Stamp {
        profile,
        bytes: manifest.iter().map(|row| row.1).sum(),
        files: manifest.len() as u64,
        manifest,
        tree_sha256: Some(digest),
        created_at: timestamp,
        last_access: timestamp,
    };
    write_json(&staging.join("stamp.json"), &stamp)?;
    permissions::restore_mode(staging, Some(0o755))?;
    Ok(stamp)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing cache entry parent"))?;
    let mut staged = kernal_api::fs::TemporaryFile::new_in(parent)?;
    serde_json::to_writer(staged.as_file_mut(), value)?;
    permissions::restore_mode(staged.path(), Some(0o644))?;
    staged.persist(path)?;
    Ok(())
}

fn update_stats(root: &Path, update: impl FnOnce(&mut Stats)) {
    let result = (|| -> io::Result<()> {
        let _guard = acquire(&root.join("locks/stats.lock"))?;
        let path = root.join("stats.json");
        let mut stats = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        update(&mut stats);
        write_json(&path, &stats)
    })();
    if let Err(error) = result {
        eprintln!(
            "soldr: could not update extracted-tree stats at {}: {error}",
            root.display()
        );
    }
}

fn manifest_path(path: &Path) -> io::Result<String> {
    path.to_str()
        .map(|text| text.replace(std::path::MAIN_SEPARATOR, "/"))
        .ok_or_else(|| invalid("non-UTF-8 archive member"))
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum TreeMember {
    Directory(Option<u32>),
    File(Option<u32>, String),
    Symlink(String),
}

/// Hash the sorted JSON list of (relative path, member) pairs. Ignore timestamps,
/// inode numbers and the root directory, whose permissions come from staging.
fn tree_sha256(tree: &Path, manifest: &[(String, u64, String)]) -> Result<String, SoldrError> {
    let mut members = Vec::new();
    walk(tree, tree, &mut |relative, path, metadata| {
        let name = manifest_path(relative)?;
        let member = if links::is_link_or_reparse(metadata) {
            TreeMember::Symlink(manifest_path(&fs::read_link(path)?)?)
        } else if metadata.is_dir() {
            TreeMember::Directory(permissions::mode(path).map(|mode| mode & 0o7777))
        } else if metadata.is_file() {
            let index = manifest
                .binary_search_by(|row| row.0.cmp(&name))
                .map_err(|_| invalid("file missing from cache manifest"))?;
            TreeMember::File(
                permissions::mode(path).map(|mode| mode & 0o7777),
                manifest[index].2.clone(),
            )
        } else {
            return Err(invalid("unsupported archive member type").into());
        };
        members.push((name, member));
        Ok(())
    })?;
    members.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let bytes = serde_json::to_vec(&members).map_err(io::Error::from)?;
    Ok(sha256_of(&bytes))
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn invalid(detail: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}

fn read_valid_stamp(
    entry: &Path,
    key: &str,
    expected: Option<&Profile>,
    hash: bool,
) -> Result<Stamp, SoldrError> {
    let stamp_path = entry.join("stamp.json");
    let tree = entry.join("tree");
    for (path, is_dir) in [
        (entry, true),
        (stamp_path.as_path(), false),
        (tree.as_path(), true),
    ] {
        let metadata = fs::symlink_metadata(path)?;
        if links::is_link_or_reparse(&metadata)
            || if is_dir {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err(invalid("cache entry has an invalid tree or stamp type").into());
        }
    }
    let mut stamp: Stamp =
        serde_json::from_reader(File::open(stamp_path)?).map_err(io::Error::from)?;
    if stamp.profile.key() != key || expected.is_some_and(|profile| *profile != stamp.profile) {
        return Err(invalid("cache stamp does not match the key").into());
    }
    let mut actual = Vec::new();
    walk(&tree, &tree, &mut |relative, path, metadata| {
        if metadata.is_file() && !links::is_link_or_reparse(metadata) {
            if !metadata.permissions().readonly() {
                return Err(invalid("cache file is writable").into());
            }
            let digest = if hash {
                sha256_file(path)?.0
            } else {
                String::new()
            };
            actual.push((manifest_path(relative)?, metadata.len(), digest));
        }
        Ok(())
    })?;
    actual.sort_unstable();
    stamp.manifest.sort_unstable();
    if stamp.files != actual.len() as u64
        || stamp.bytes != actual.iter().map(|row| row.1).sum::<u64>()
        || actual.len() != stamp.manifest.len()
        || actual.iter().zip(&stamp.manifest).any(|(found, row)| {
            found.0 != row.0 || found.1 != row.1 || !is_digest(&row.2) || (hash && found.2 != row.2)
        })
    {
        return Err(invalid("cache manifest does not match the extracted tree").into());
    }
    match &stamp.tree_sha256 {
        Some(expected) if hash && tree_sha256(&tree, &actual)? != *expected => {
            Err(invalid("cache tree digest does not match the extracted tree").into())
        }
        _ => Ok(stamp),
    }
}

fn walk(
    root: &Path,
    dir: &Path,
    visit: &mut impl FnMut(&Path, &Path, &Metadata) -> Result<(), SoldrError>,
) -> Result<(), SoldrError> {
    for child in fs::read_dir(dir)? {
        let child = child?;
        let path = child.path();
        let metadata = child.metadata()?;
        visit(
            path.strip_prefix(root).expect("read_dir child below root"),
            &path,
            &metadata,
        )?;
        if metadata.is_dir() && !links::is_link_or_reparse(&metadata) {
            walk(root, &path, visit)?;
        }
    }
    Ok(())
}

fn copy_tree(tree: &Path, dest: &Path, independent: bool) -> Result<(), SoldrError> {
    let mut copied = false;
    walk(tree, tree, &mut |relative, source, metadata| {
        let target = dest.join(relative);
        let source_link = links::is_link_or_reparse(metadata);
        if metadata.is_dir() && !source_link {
            match fs::symlink_metadata(&target) {
                Ok(existing) if existing.is_dir() && !links::is_link_or_reparse(&existing) => {
                    return Ok(())
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    #[expect(
                        clippy::create_dir,
                        reason = "anti-symlink single-component mkdir; handles AlreadyExists by verifying the existing entry is a real non-symlink directory"
                    )]
                    match fs::create_dir(&target) {
                        Ok(()) => return Ok(()),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            let existing = fs::symlink_metadata(&target)?;
                            if existing.is_dir() && !links::is_link_or_reparse(&existing) {
                                return Ok(());
                            }
                            return Err(invalid("cache directory overlaps a non-directory").into());
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                Ok(_) => return Err(invalid("cache directory overlaps a non-directory").into()),
                Err(error) => return Err(error.into()),
            }
        }
        // An overlay may replace an existing file, including a hardlinked
        // one. Remove the directory entry before creating its replacement,
        // tolerating concurrent sibling removals (`NotFound`) and matching
        // link creations (`AlreadyExists`, soldr#4686 / soldr#4694).
        match fs::symlink_metadata(&target) {
            // A matching symlink is already the desired result. Leaving it in
            // place (rather than unlinking and re-creating it) keeps
            // concurrent overlays from flipping the entry between absent and
            // present until a bounded `create_idempotent` retry gives up.
            Ok(existing)
                if source_link
                    && links::is_link_or_reparse(&existing)
                    && fs::read_link(&target).is_ok_and(|current| {
                        fs::read_link(source).is_ok_and(|wanted| current == wanted)
                    }) =>
            {
                return Ok(());
            }
            Ok(existing) if links::is_link_or_reparse(&existing) => {
                links::remove_if_exists(&target)?;
            }
            Ok(_) => match fs::remove_file(&target) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if source_link {
            let link = fs::read_link(source)?;
            let link = link
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 symlink target"))?;
            links::create_idempotent(
                link,
                &target,
                fs::metadata(source).is_ok_and(|meta| meta.is_dir()),
            )?;
        } else if !metadata.is_file() {
            return Err(invalid("unsupported archive member type").into());
        } else if independent {
            let outcome = kernal_api::platform::fs::copy_file(source, &target)?;
            fs::set_permissions(target, metadata.permissions())?;
            copied |= matches!(
                outcome,
                kernal_api::platform::fs::CopyOutcome::Copied { .. }
            );
        } else if os() == HostOs::Windows {
            copy_into_dest(source, &target)?;
            copied = true;
        } else {
            copied |= place_hard_link(source, &target)?;
        }
        Ok(())
    })?;
    if copied && !crate::core::quiet::diagnostics_suppressed() {
        eprintln!("soldr: copied extracted-tree files into {}", dest.display());
    }
    Ok(())
}

/// Hard-link `source` at `target`, falling back to a copy when linking is
/// unavailable. Returns whether a copy was made.
///
/// A concurrent sibling overlay removes and re-places `target`, so it can
/// vanish between our `AlreadyExists` and the follow-up check; place it again
/// instead of failing the overlay.
fn place_hard_link(source: &Path, target: &Path) -> Result<bool, SoldrError> {
    const PLACE_ATTEMPTS: usize = 64;
    for attempt in 0..PLACE_ATTEMPTS {
        match fs::hard_link(source, target) {
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                // A concurrent sibling already placed `target`. Never fall
                // through to `fs::copy(source, target)` because truncating a
                // hardlink to `source` would corrupt the cached file.
                match fs::symlink_metadata(target) {
                    Ok(meta) if meta.is_file() => return Ok(false),
                    Err(gone)
                        if gone.kind() == io::ErrorKind::NotFound
                            && attempt + 1 < PLACE_ATTEMPTS =>
                    {
                        std::thread::yield_now();
                    }
                    _ => return Err(error.into()),
                }
            }
            Err(_) => {
                copy_into_dest(source, target)?;
                return Ok(true);
            }
        }
    }
    unreachable!("the final attempt returns")
}

fn copy_into_dest(source: &Path, target: &Path) -> io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("copy target has no parent"))?;
    let staged = kernal_api::fs::TemporaryFileBuilder::new()
        .prefix(".soldr-copy-")
        .in_directory(parent)?;
    fs::copy(source, staged.path())?;
    staged.persist(target).map_err(|error| error.error)?;
    Ok(())
}

fn quarantine(root: &Path, entry: &Path, error: &SoldrError) -> Result<(), SoldrError> {
    let staging =
        kernal_api::fs::TemporaryDirectory::in_directory(root.join("tmp"), "quarantine-")?;
    fs::rename(entry, staging.path().join("entry"))?;
    eprintln!(
        "soldr: quarantined corrupt extracted tree {}: {error}",
        entry.display()
    );
    update_stats(root, |stats| {
        stats.quarantined = stats.quarantined.saturating_add(1)
    });
    Ok(())
}

/// Re-hash and quarantine corrupt entries in a proxy store's tree tier.
pub fn verify(root: &Path) -> Result<Vec<String>, SoldrError> {
    let entries = match fs::read_dir(root.join("v1")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    prepare(root)?;
    let mut removed = Vec::new();
    for entry in entries {
        let entry = entry?;
        let key = entry.file_name().to_string_lossy().into_owned();
        if !is_digest(&key) {
            continue;
        }
        let _guard = acquire(&root.join("locks").join(format!("{key}.lock")))?;
        let path = entry.path();
        if fs::symlink_metadata(&path).is_ok() {
            if let Err(error) = read_valid_stamp(&path, &key, None, true) {
                quarantine(root, &path, &error)?;
                removed.push(key);
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn profile(options: &str) -> Profile {
        Profile {
            archive_sha256: sha256_of(b"test archive"),
            extractor: "fixture/1".into(),
            options: options.into(),
        }
    }

    async fn install(root: Option<&Path>, dest: &Path, count: &AtomicUsize) {
        materialize(root, profile(""), dest, async |dir| {
            count.fetch_add(1, Ordering::Relaxed);
            fs::write(dir.join("payload"), b"content")?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(fs::read(dest.join("payload")).unwrap(), b"content");
    }

    #[test]
    fn proxy_tree_quota_is_independent_and_skips_live_entries() {
        use crate::fetch::proxy::{quota, routes::Routes, store};

        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let root = dir.path().join("trees");
        let add_tree = |name: &str, used| {
            let profile = profile(name);
            let key = profile.key();
            populate(&root, profile, |tree| {
                fs::write(tree.join("payload"), name)?;
                Ok(())
            })
            .unwrap();
            let path = root.join("v1").join(&key);
            let mut stamp = read_valid_stamp(&path, &key, None, false).unwrap();
            stamp.last_access = used;
            write_json(&path.join("stamp.json"), &stamp).unwrap();
            (key, path)
        };
        let (_, old) = add_tree("old", 1);
        let (_, new) = add_tree("new", 2);
        let (key, live) = add_tree("pin", 0);
        let live_lease = lease_tree(&root, &key).unwrap();
        assert_eq!(live_lease.path(), live.join("tree"));
        let publishing_key = "b".repeat(64);
        let publishing = root.join("v1").join(&publishing_key);
        fs::create_dir_all(&publishing).unwrap();
        let publisher = acquire(&lock_path(&root, &publishing_key)).unwrap();
        let abandoned = root.join("tmp/tree-abandoned");
        File::create(&abandoned)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let staging_lease = crate::fetch::proxy::quota::lease_blocking(&root).unwrap();
        let incomplete = root.join("v1").join("a".repeat(64));
        fs::create_dir_all(&incomplete).unwrap();
        let add_blob = |contents: &[u8], used| {
            let path = store::blob_path(dir.path(), &sha256_of(contents));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(used)
                .unwrap();
            path
        };
        let old_blob = add_blob(b"old", UNIX_EPOCH);
        let new_blob = add_blob(b"new", SystemTime::now());
        let policy = dir.path().join("policy.yml");
        fs::write(
            &policy,
            "url_cache:\n  version: 1\n  tree_max_bytes: 6\n  tiers:\n    default: {max_bytes: 3}\n  routes:\n    example: {prefix: example.org/, mode: immutable}\n",
        )
        .unwrap();
        let routes = Routes::load(Some(&policy), dir.path()).unwrap();
        quota::gc(dir.path(), &routes.quotas).unwrap();
        assert!(!old_blob.exists());
        assert!(new_blob.exists());
        assert!(!old.exists());
        assert!(new.exists());
        assert!(live.exists());
        assert!(!incomplete.exists());
        assert!(publishing.exists());
        assert!(abandoned.exists());
        assert_eq!(stats(&root), (2, 6));
        let counters: Stats =
            serde_json::from_reader(File::open(root.join("stats.json")).unwrap()).unwrap();
        assert_eq!(counters.extract_misses, 3);

        drop(publisher);
        drop(staging_lease);
        let report = gc(&root, 0).unwrap();
        assert!(report.busy);
        assert_eq!(report.kept_bytes, 3);
        assert!(live.exists());
        assert!(!new.exists());
        assert!(!publishing.exists());
        assert!(!abandoned.exists());
        drop(live_lease);
        assert!(!gc(&root, 0).unwrap().busy);
        assert!(!live.exists());
    }

    async fn coexist(root: &Path, count: &AtomicUsize) {
        let first = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let second = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let third = kernal_api::fs::TemporaryDirectory::new().unwrap();
        kernal_api::rt::tokio::join!(
            install(Some(root), first.path(), count),
            install(Some(root), second.path(), count),
            install(Some(root), third.path(), count),
        );
        assert_eq!(fs::read_dir(root.join("v1")).unwrap().count(), 1);
    }

    #[test]
    fn concurrent_publishers_extract_once_and_corrupt_tree_is_recovered() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let count = AtomicUsize::new(0);
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(coexist(root.path(), &count));
        assert_eq!(count.load(Ordering::Relaxed), 1);

        let entry = root.path().join("v1").join(profile("").key());
        fs::remove_file(entry.join("stamp.json")).unwrap();
        runtime.block_on(coexist(root.path(), &count));
        assert_eq!(count.load(Ordering::Relaxed), 2);

        let payload = entry.join("tree/payload");
        let file = File::open(&payload).unwrap();
        permissions::make_writable_like(&file, &file.metadata().unwrap().permissions()).unwrap();
        fs::write(&payload, b"short").unwrap();
        runtime.block_on(coexist(root.path(), &count));
        assert_eq!(count.load(Ordering::Relaxed), 3);

        let file = File::open(&payload).unwrap();
        let mode = file.metadata().unwrap().permissions();
        permissions::make_writable_like(&file, &mode).unwrap();
        fs::write(&payload, b"altered").unwrap();
        fs::set_permissions(&payload, mode).unwrap();
        assert_eq!(verify(root.path()).unwrap(), [profile("").key()]);
        runtime.block_on(coexist(root.path(), &count));
        assert_eq!(count.load(Ordering::Relaxed), 4);

        let key = profile("").key();
        let mut stamp = read_valid_stamp(&entry, &key, None, false).unwrap();
        stamp.profile.extractor = "fixture/0".into();
        write_json(&entry.join("stamp.json"), &stamp).unwrap();
        runtime.block_on(coexist(root.path(), &count));
        assert_eq!(count.load(Ordering::Relaxed), 5);

        let stats: Stats =
            serde_json::from_reader(File::open(root.path().join("stats.json")).unwrap()).unwrap();
        assert_eq!(
            (stats.extract_misses, stats.extract_hits, stats.quarantined),
            (5, 10, 4)
        );
    }

    #[test]
    fn failed_extraction_is_retryable_and_disabled_cache_extracts_directly() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let dest = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let count = AtomicUsize::new(0);
        let result = runtime.block_on(materialize(
            Some(root.path()),
            profile(""),
            dest.path(),
            async |dir| {
                fs::write(dir.join("partial"), b"incomplete")?;
                Err(invalid("interrupted extraction").into())
            },
        ));
        assert!(result.is_err());
        assert_eq!(fs::read_dir(root.path().join("v1")).unwrap().count(), 0);
        runtime.block_on(install(None, dest.path(), &count));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(fs::read_dir(root.path().join("v1")).unwrap().count(), 0);
        let fresh = kernal_api::fs::TemporaryDirectory::new().unwrap();
        runtime.block_on(install(Some(root.path()), fresh.path(), &count));
        assert_eq!(count.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn extract_options_and_version_publish_distinct_trees() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let mut updated = profile("");
        updated.extractor = "fixture/2".into();
        for recipe in [profile(""), profile("filtered"), updated] {
            let key = recipe.key();
            assert!(populate(root.path(), recipe, |tree| {
                fs::write(tree.join("payload"), &key)?;
                Ok(())
            })
            .unwrap());
            let payload = root.path().join("v1").join(&key).join("tree/payload");
            assert_eq!(fs::read_to_string(payload).unwrap(), key);
        }
    }
}

#[cfg(test)]
mod process_tests;
#[cfg(test)]
mod shared_store_tests;

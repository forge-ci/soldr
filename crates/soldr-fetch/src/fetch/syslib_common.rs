//! Shared download and extraction helper for prebuilt `*-sys` C library
//! catalogue bundles.
//!
//! Each `<lib>_sysroot.rs` consumer calls [`ensure_syslib_bundle`] with its
//! `(lib_name, version, slug)` tuple. The helper:
//!
//! 1. Resolves the catalogue URL via [`asset_url_for`].
//! 2. Looks up the matching `sha256` in the process-wide toolchain catalogue
//!    ([`super::manifest_lookup`]); if absent, returns a catalogue-miss error
//!    so callers can fall back to the crate's vendored build.
//! 3. Downloads, SHA-256-verifies, and extracts the `tar.zst` bundle into
//!    `~/.soldr/bin/syslib/<lib>/<version>/<slug>/` behind a `.complete`
//!    sentinel so subsequent calls are a stat check.
//! 4. Returns the extracted sysroot root (`lib/`, `include/`,
//!    `lib/pkgconfig/`).

use crate::fetch::host_contract::BUNDLE_STAMP;
use kernal_api::archive::streaming;
use kernal_api::hash::Sha256Hasher;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::manifest_lookup;
use crate::core::{SoldrError, SoldrPaths};

pub const SYSLIB_ASSET_ORIGIN_ENV_VAR: &str = "SOLDR_SYSLIB_ASSET_ORIGIN";
const DEFAULT_SYSLIB_ASSET_ORIGIN: &str =
    "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets";

/// Build the canonical assets-branch URL for a `(lib, version, slug)`
/// tuple. Mirrors the layout `forge_to_catalogue.py` writes:
///
/// ```text
/// https://media.githubusercontent.com/media/zackees/soldr-toolchain/
///   assets/<lib>/<version>/<slug>/bundle.tar.zst
/// ```
pub fn asset_url_for(lib: &str, version: &str, slug: &str) -> String {
    let origin = soldr_core::core::EnvKey::SoldrSyslibAssetOrigin
        .var()
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SYSLIB_ASSET_ORIGIN.to_string());
    format!(
        "{}/{lib}/{version}/{slug}/bundle.tar.zst",
        origin.trim_end_matches('/')
    )
}

// Archive mtimes do not reflect use. Track the complete package layout,
// including symlinks, so a surviving sentinel cannot hide a missing member.
fn package_inventory(package: &Path) -> io::Result<String> {
    fn add_field(hash: &mut Sha256Hasher, bytes: &[u8]) {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }

    fn visit(dir: &Path, hash: &mut Sha256Hasher) -> io::Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let info = fs::symlink_metadata(&path)?;
            let kind = info.file_type();
            add_field(hash, entry.file_name().as_encoded_bytes());
            if kind.is_symlink() {
                hash.update(b"l");
                add_field(hash, fs::read_link(&path)?.as_os_str().as_encoded_bytes());
            } else if kind.is_dir() {
                hash.update(b"d");
                visit(&path, hash)?;
            } else if kind.is_file() {
                hash.update(b"f");
                hash.update(info.len().to_le_bytes());
            } else {
                return Err(io::Error::other("unsupported syslib package entry"));
            }
        }
        add_field(hash, b"");
        Ok(())
    }

    if !fs::symlink_metadata(package)?.is_dir() {
        return Err(io::Error::other("syslib package is not a directory"));
    }
    let mut hash = Sha256Hasher::new();
    visit(package, &mut hash)?;
    Ok(format!(
        "syslib-inventory-v1 {}\n",
        hash.finalize().to_hex()
    ))
}

/// Record the inventory of a verified GNU/Linux package before publication.
pub fn seal_gnu_linux_bundle(root: &Path) -> io::Result<()> {
    fs::write(
        root.join(BUNDLE_STAMP),
        package_inventory(&root.join("package"))?,
    )
}

fn bundle_hit(lib: &str, package: &Path, stamp: &Path) -> bool {
    if lib != "gnu-linux-toolchain" {
        return stamp.is_file() && package.is_dir();
    }
    fs::read_to_string(stamp).is_ok_and(|manifest| {
        manifest.starts_with("syslib-inventory-v1 ")
            && package_inventory(package).is_ok_and(|actual| actual == manifest)
    })
}

/// Materialize a syslib bundle on disk and return the sysroot root.
///
/// The returned path is what `blessed_build::prepare`'s env injection
/// expects: the directory whose children are `lib/`, `include/`, and
/// (for pkg-config-style libs) `lib/pkgconfig/`.
pub async fn ensure_syslib_bundle(
    paths: &SoldrPaths,
    lib: &str,
    version: &str,
    slug: &str,
) -> Result<PathBuf, SoldrError> {
    let install_root = paths.bin.join("syslib").join(lib).join(version).join(slug);
    // soldr#4319: a complete stamped bundle in the read-only lower is served
    // in place without touching locks, writable dirs, or the catalogue.
    for lower_root in super::toolchain_lower::bin_candidates(paths, &install_root) {
        let lower_sysroot = lower_root.join("package");
        let lower_stamp = lower_root.join(BUNDLE_STAMP);
        if bundle_hit(lib, &lower_sysroot, &lower_stamp) {
            return Ok(lower_sysroot);
        }
    }
    super::toolchain_lower::record_lower_miss(paths, lib, version, &install_root);
    paths.ensure_dirs()?;
    let url = asset_url_for(lib, version, slug);

    let sysroot = install_root.join("package");
    let stamp = install_root.join(BUNDLE_STAMP);

    if bundle_hit(lib, &sysroot, &stamp) {
        return Ok(sysroot);
    }

    // Cross-process install guard: cargo fans out build scripts and CI
    // fans out jobs, so several soldr processes can miss the stamp
    // simultaneously and race the staged promotion below.
    // Blocking exclusive lock — the winner installs, waiters re-check
    // the stamp after acquiring and short-circuit. Held (via the
    // returned handle) until this function returns.
    let _install_lock = acquire_install_lock(
        &paths.bin.join("syslib"),
        &format!("{lib}-{version}-{slug}"),
    )?;
    if bundle_hit(lib, &sysroot, &stamp) {
        return Ok(sysroot);
    }

    // Resolve sha256 from the toolchain catalogue. The catalogue is cached
    // per resolved configuration (soldr#2951); the first call under a given
    // configuration fetches the document, subsequent ones hit that entry.
    let source_path = format!("{lib}/{version}/{slug}/bundle.tar.zst");
    let entry = match catalogue_entry_for_source_path(&source_path, &url).await {
        Some(entry) => entry,
        None => {
            // soldr#2132 item 4: two very different causes used to produce the
            // same message. "Not yet ingested" is a real state, but so is "the
            // catalogue never loaded", and blaming ingestion for a network
            // failure sends the reader to the wrong repository.
            return Err(SoldrError::Other(missing_catalogue_entry_message(
                lib,
                version,
                slug,
                &url,
                manifest_lookup::get_or_fetch().await.entries.is_empty(),
            )));
        }
    };
    let resolved_url = manifest_lookup::resolved_download_label(&entry);

    if !crate::core::quiet::diagnostics_suppressed() {
        eprintln!("soldr: fetching syslib {lib}/{version}/{slug} from {resolved_url}...");
    }

    let install_parent = install_root
        .parent()
        .ok_or_else(|| SoldrError::Archive("syslib install path has no parent".into()))?;
    ensure_writable_dir_under(&paths.bin, install_parent)?;
    let staging =
        kernal_api::fs::TemporaryDirectory::in_directory(install_parent, staging_dir_prefix())?;
    super::extract_cache::catalogue(
        paths,
        &entry,
        "syslib-tar-zst/1",
        super::extract_cache::tar_options(),
        staging.path(),
        |archive, tree| extract_tar_zst(std::fs::File::open(archive)?, tree),
    )
    .await?;

    let staged_sysroot = staging.path().join("package");
    if !staged_sysroot.is_dir() {
        return Err(SoldrError::Archive(format!(
            "syslib extract for {lib}/{version}/{slug} did not produce expected \
             package/ directory (forge artifact layout drift?)"
        )));
    }

    if lib == "gnu-linux-toolchain" {
        seal_gnu_linux_bundle(staging.path())?;
    } else {
        fs::write(
            staging.path().join(BUNDLE_STAMP),
            format!("{lib} {version} {slug}"),
        )?;
    }
    match super::archive::promote_staged_tool_dir(staging.path(), &install_root) {
        Ok(()) => {
            let _ = staging.persist();
        }
        Err(SoldrError::Io(ref err))
            if matches!(
                err.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
            ) && bundle_hit(lib, &sysroot, &stamp) => {}
        Err(err) => return Err(err),
    }
    if !crate::core::quiet::diagnostics_suppressed() {
        eprintln!("soldr: extracted syslib to {}", sysroot.display());
    }
    Ok(sysroot)
}

/// Staging directory prefix inside `install_parent` (`.../syslib/<lib>/<version>`).
///
/// Repeating `{lib}-{version}-{slug}` inflated Windows staging paths close to
/// `MAX_PATH` for deep toolchains like `mingw-w64-gcc` (soldr#5401). Keep the
/// `.staging-` prefix shared with the rest of `soldr-fetch`.
pub(crate) fn staging_dir_prefix() -> &'static str {
    ".staging-"
}

/// Ensure `dir` exists as a writable directory, healing any stale dangling
/// symlink or non-directory entry that would cause `create_dir_all` to fail
/// with `EEXIST` (`os error 17`, soldr#5476).
///
/// Only inspects/heals path components strictly at or below `boundary` (when
/// `dir` is under `boundary`), or `dir` itself otherwise. Never follows
/// symlinks to delete external targets.
pub(crate) fn ensure_writable_dir_under(boundary: &Path, dir: &Path) -> Result<(), SoldrError> {
    const MAX_ATTEMPTS: usize = 4;
    let mut last_err: Option<io::Error> = None;

    for _ in 0..MAX_ATTEMPTS {
        match fs::create_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if dir.is_dir() {
                    return Ok(());
                }
                let healed = heal_blocking_non_dir_component(boundary, dir)?;
                last_err = Some(err);
                if !healed {
                    std::thread::yield_now();
                }
            }
            Err(err) => return Err(err.into()),
        }
    }

    if dir.is_dir() {
        return Ok(());
    }
    Err(last_err
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "path already exists"))
        .into())
}

/// Convenience wrapper for [`ensure_writable_dir_under`] bounded to `dir`'s
/// parent directory (or `dir` itself when it has no parent).
pub(crate) fn ensure_writable_dir(dir: &Path) -> Result<(), SoldrError> {
    let boundary = dir.parent().unwrap_or(dir);
    ensure_writable_dir_under(boundary, dir)
}

fn heal_blocking_non_dir_component(boundary: &Path, dir: &Path) -> io::Result<bool> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(rel) = dir.strip_prefix(boundary) {
        let mut cur = boundary.to_path_buf();
        candidates.push(cur.clone());
        for component in rel.components() {
            cur.push(component);
            candidates.push(cur.clone());
        }
    } else {
        candidates.push(dir.to_path_buf());
    }

    let mut healed = false;
    for path in candidates {
        if path.is_dir() {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
                // Dangling symlink or symlink to a non-directory blocks
                // `create_dir_all` with `EEXIST`. Unlink the link itself
                // without touching any external target.
                crate::platform::fs::links::remove_if_exists(&path)?;
                healed = true;
            }
            Ok(meta) if !meta.is_dir() => match fs::remove_file(&path) {
                Ok(()) => healed = true,
                Err(err) if err.kind() == io::ErrorKind::NotFound => healed = true,
                Err(err) => return Err(err),
            },
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) => return Err(err),
        }
    }
    Ok(healed)
}

/// Acquire a **blocking** exclusive cross-process lock for an install
/// keyed by `key`, creating `lock_dir` if needed. The lock lives in a
/// dotfile next to the install tree and releases when the returned
/// handle drops. Callers MUST re-check their completion stamp after
/// acquiring — a waiter usually finds the winner already finished.
///
/// Blocking (not `try_lock`) on purpose: the right behavior for a
/// second `soldr` process is to wait for the first install to finish
/// and then reuse it, not to fail or duplicate the download.
pub fn acquire_install_lock(lock_dir: &Path, key: &str) -> Result<std::fs::File, SoldrError> {
    ensure_writable_dir(lock_dir)?;
    let lock_path = lock_dir.join(format!(".{key}.lock"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    crate::platform::wait::lock_exclusive_announced(
        &file,
        crate::platform::wait::LONG_LOCK,
        &format!("the {key} install lock"),
    )?;
    Ok(file)
}

/// Look up a catalogue entry whose `url` field exactly matches `url`.
/// The v1 catalogue is keyed by `(owner, repo, tag, asset)` but the
/// asset names for our bundles collide across libs (`bundle.tar.zst`),
/// so we filter by URL substring instead. Returns `None` when the
/// catalogue is empty (network failure / disabled) or the URL hasn't
/// been ingested yet.
async fn catalogue_entry_for_source_path(
    source_path: &str,
    legacy_url: &str,
) -> Option<manifest_lookup::ManifestEntry> {
    let index = manifest_lookup::get_or_fetch().await;
    index
        .entries
        .iter()
        .find(|entry| {
            entry.source_path.as_deref() == Some(source_path)
                || entry.matches_legacy_url(legacy_url)
        })
        .cloned()
}

/// The error for a syslib bundle with no catalogue entry.
///
/// soldr#2132 item 4. `catalogue_empty` distinguishes the two causes that used
/// to share one message: an index that loaded but does not list this asset
/// (a genuine ingestion gap) versus an index that never loaded at all (a
/// network failure several steps earlier, already warned about by
/// `manifest_lookup::get_or_fetch`).
fn missing_catalogue_entry_message(
    lib: &str,
    version: &str,
    slug: &str,
    url: &str,
    catalogue_empty: bool,
) -> String {
    if catalogue_empty {
        format!(
            "syslib bundle for {lib}/{version}/{slug} cannot be resolved because the \
             soldr-toolchain catalogue is empty -- it failed to load earlier in this \
             run (see the warning above). This is a fetch failure, not a missing \
             asset. Expected URL: {url}"
        )
    } else {
        format!(
            "syslib bundle for {lib}/{version}/{slug} not yet ingested into the \
             soldr-toolchain catalogue. Expected URL: {url}\n\
             Track: https://github.com/zackees/soldr/issues/1064"
        )
    }
}

pub(super) fn extract_tar_zst<R: std::io::Read>(reader: R, dest: &Path) -> Result<(), SoldrError> {
    let zst = streaming::ZstdDecoder::new(reader)
        .map_err(|e| SoldrError::Archive(format!("zstd decoder init: {e}")))?;
    let mut archive = streaming::TarArchive::new(zst);
    // soldr#2300: symlink-aware unpack — on Windows, dir symlinks such as
    // the GNU/Linux sysroot's `usr/lib -> lib64` must be created with the
    // directory flavor (or copied) to be traversable.
    super::tar_extract::unpack_tar(&mut archive, dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn partial_gnu_linux_bundle_misses_with_stamp_and_siblings_present() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let package = root.path().join("package");
        let bin = package.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let linker = bin.join("x86_64-conda-linux-gnu-ld");
        let compiler = bin.join("x86_64-conda-linux-gnu-gcc");
        fs::write(&linker, b"linker").unwrap();
        fs::write(&compiler, b"compiler").unwrap();
        let stamp = root.path().join(".complete");
        fs::write(&stamp, "legacy sentinel").unwrap();
        assert!(!bundle_hit("gnu-linux-toolchain", &package, &stamp));

        seal_gnu_linux_bundle(root.path()).unwrap();
        assert!(bundle_hit("gnu-linux-toolchain", &package, &stamp));
        fs::remove_file(&linker).unwrap();
        assert!(compiler.is_file() && stamp.is_file());
        assert!(!bundle_hit("gnu-linux-toolchain", &package, &stamp));
    }

    #[test]
    fn asset_url_layout() {
        let u = asset_url_for("zstd", "1.5.7", "linux-x64-gnu");
        assert!(
            u.contains("/zstd/1.5.7/linux-x64-gnu/bundle.tar.zst"),
            "{u}"
        );
        assert!(u.starts_with("https://media.githubusercontent.com/"));
    }

    #[test]
    fn slug_distinct_per_target() {
        let a = asset_url_for("sqlite", "3.46.0", "windows-x64");
        let b = asset_url_for("sqlite", "3.46.0", "linux-arm64-musl");
        assert_ne!(a, b);
    }

    #[test]
    fn large_binary_download_uses_shared_idle_timeout() {
        assert_eq!(
            super::super::stream_download::ASSET_IDLE_TIMEOUT,
            Duration::from_secs(120)
        );
    }

    #[test]
    fn install_lock_serializes_racing_threads() {
        // 8 threads race the same install key and each performs a
        // deliberately non-atomic read-modify-write on a shared file
        // inside the critical section. Without mutual exclusion the
        // lost-update race makes the final count < 8; with the lock
        // it is exactly 8. (Native advisory locks are per-handle, so
        // same-process threads contend just like separate processes.)
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let lock_dir = tmp.path().to_path_buf();
        let counter = tmp.path().join("counter");
        std::fs::write(&counter, "0").unwrap();

        let threads: Vec<_> = (0..8)
            .map(|_| {
                let lock_dir = lock_dir.clone();
                let counter = counter.clone();
                std::thread::spawn(move || {
                    let _lock = acquire_install_lock(&lock_dir, "race-key").expect("lock");
                    let n: u32 = std::fs::read_to_string(&counter)
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    // Widen the race window so a broken lock actually
                    // loses updates rather than passing by luck.
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    std::fs::write(&counter, format!("{}", n + 1)).unwrap();
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }

        let final_count: u32 = std::fs::read_to_string(&counter)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(final_count, 8, "install lock must serialize writers");
    }

    #[test]
    fn missing_entry_message_names_the_real_cause() {
        // An index that loaded but does not list the asset: a genuine
        // ingestion gap, and the tracking issue is the right pointer.
        let ingestion_gap =
            missing_catalogue_entry_message("zstd", "1.5.6", "linux-x64-gnu", "https://x/y", false);
        assert!(
            ingestion_gap.contains("not yet ingested"),
            "expected the ingestion wording: {ingestion_gap}"
        );
        assert!(ingestion_gap.contains("issues/1064"));

        // An index that never loaded: a fetch failure several steps earlier.
        // Blaming ingestion here sends the reader to the wrong repository,
        // which is what soldr#2132 item 4 is about.
        let never_loaded =
            missing_catalogue_entry_message("zstd", "1.5.6", "linux-x64-gnu", "https://x/y", true);
        assert!(
            never_loaded.contains("catalogue is empty"),
            "expected the fetch-failure wording: {never_loaded}"
        );
        assert!(
            never_loaded.contains("not a missing asset"),
            "must say plainly that the asset is not the problem: {never_loaded}"
        );
        assert!(
            !never_loaded.contains("not yet ingested"),
            "must NOT blame ingestion for a fetch failure: {never_loaded}"
        );

        // Both name the asset, so the message is actionable either way.
        for message in [&ingestion_gap, &never_loaded] {
            assert!(message.contains("zstd/1.5.6/linux-x64-gnu"), "{message}");
        }
    }

    #[test]
    fn staging_dir_prefix_does_not_duplicate_syslib_tuple() {
        let lib = "mingw-w64-gcc";
        let version = "15.3.0posix-14.0.0-msvcrt-r1";
        let slug = "windows-x64-gnu";
        let legacy = format!(".{lib}-{version}-{slug}.staging-");
        let prefix = staging_dir_prefix();
        assert!(
            prefix.starts_with(".staging-"),
            "staging prefix must remain compatible with .staging-* sweepers: {prefix}"
        );
        assert!(!prefix.contains(lib), "must not duplicate lib: {prefix}");
        assert!(
            !prefix.contains(version),
            "must not duplicate version: {prefix}"
        );
        assert!(!prefix.contains(slug), "must not duplicate slug: {prefix}");
        assert!(
            prefix.len() < legacy.len(),
            "staging prefix must be strictly shorter than legacy {legacy} ({} >= {})",
            prefix.len(),
            legacy.len()
        );
    }

    #[test]
    fn install_lock_heals_blocking_dangling_symlink_and_file_without_eexist() {
        // soldr#5476 RED -> GREEN: reproduces job 160834942598's exact
        // `IO error: File exists (os error 17)` for bzip2, ninja, uv, and libuuid
        // when `<bin>/syslib` is a dangling symlink or stray file.
        for (tool, version, slug) in [
            (
                "bzip2",
                super::super::bzip2_sysroot::MANAGED_BZIP2_VERSION,
                "linux-x64-gnu",
            ),
            (
                "ninja",
                super::super::cmake_tools::MANAGED_NINJA_VERSION,
                "linux-x64-gnu",
            ),
            (
                "libuuid",
                super::super::libuuid_sysroot::MANAGED_LIBUUID_VERSION,
                "linux-x64-gnu",
            ),
        ] {
            let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
            let syslib_dir = tmp.path().join("bin").join("syslib");
            fs::create_dir_all(syslib_dir.parent().unwrap()).unwrap();
            crate::platform::fs::links::create("/nonexistent/stale/syslib", &syslib_dir, true)
                .expect("create dangling symlink");
            let key = format!("{tool}-{version}-{slug}");
            let lock = acquire_install_lock(&syslib_dir, &key)
                .unwrap_or_else(|e| panic!("{tool}: dangling symlink must not EEXIST: {e}"));
            drop(lock);
            assert!(syslib_dir.is_dir(), "{tool}: syslib dir must be healed");

            // Also test a regular file blocking `bin/syslib`.
            let tmp2 = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir2");
            let syslib_dir2 = tmp2.path().join("bin").join("syslib");
            fs::create_dir_all(syslib_dir2.parent().unwrap()).unwrap();
            fs::write(&syslib_dir2, b"stray").unwrap();
            let lock2 = acquire_install_lock(&syslib_dir2, &key)
                .unwrap_or_else(|e| panic!("{tool}: stray file must not EEXIST: {e}"));
            drop(lock2);
            assert!(syslib_dir2.is_dir(), "{tool}: syslib dir must replace file");
        }
    }
}

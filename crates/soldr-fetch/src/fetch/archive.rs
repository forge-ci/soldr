//! Download + archive extraction for tool fetches.
//!
//! Extracted from `fetch/mod.rs` during the >1k-LOC refactor.

use kernal_api::archive::streaming;
use std::path::{Path, PathBuf};

use crate::core::{SoldrError, SoldrPaths, TargetTriple};

use super::stream_download::{asset_http_client, get_request};
use super::stream_download::{
    send_asset_request, stream_response_to_temp_file, ASSET_HEADER_TIMEOUT, ASSET_IDLE_TIMEOUT,
};
use super::trust;

// soldr#2132: deliberately NOT wrapped in `super::retry::with_backoff`.
//
// Repository resolution (including manifest, binstall and QuickInstall paths)
// retries in `fetch_repo_binary_with_paths`. The independent reld bootstrap
// and explicit release-install API each retry at their own entry point.
// Keep this leaf single-attempt: retrying here would multiply those budgets.
// Zig uses its own downloader and retry layer.

pub(super) async fn download_and_extract(
    paths: &SoldrPaths,
    cache_name: &str,
    version: &str,
    url: &str,
    target: &TargetTriple,
    binary_names: &[&str],
) -> Result<PathBuf, SoldrError> {
    download_and_extract_with_pin(paths, cache_name, version, url, target, binary_names, None).await
}

/// Same as [`download_and_extract`] but takes an optional `manifest_pin`
/// argument of `(asset_name, expected_sha256)`. When provided, the
/// computed sha256 of the downloaded bytes MUST equal the expected pin
/// or the function returns an error — this is the manifest-first trust
/// invariant (see `manifest_lookup` module docs). The pin overrides
/// every other source of integrity policy (the env-var checksum store
/// and `SOLDR_TRUST_MODE` are not consulted when a manifest pin is
/// supplied because the manifest pin is strictly stronger).
pub(super) async fn download_and_extract_with_pin(
    paths: &SoldrPaths,
    cache_name: &str,
    version: &str,
    url: &str,
    target: &TargetTriple,
    binary_names: &[&str],
    manifest_pin: Option<(&str, &str)>,
) -> Result<PathBuf, SoldrError> {
    download_and_extract_with_pin_inner(
        paths,
        cache_name,
        version,
        url,
        target,
        binary_names,
        manifest_pin,
        None,
        None,
    )
    .await
}

/// Download + extract an asset that has no publisher-side checksum,
/// enforcing the caller-supplied pin store and trust mode instead of the
/// process environment (soldr#3700: QuickInstall). A pin mismatch is
/// always fatal and strict mode refuses an unpinned asset.
pub(super) async fn download_and_extract_with_policy(
    paths: &SoldrPaths,
    cache_name: &str,
    version: &str,
    url: &str,
    target: &TargetTriple,
    binary_names: &[&str],
    policy: (&trust::PinnedChecksumStore, trust::TrustMode),
) -> Result<PathBuf, SoldrError> {
    download_and_extract_with_pin_inner(
        paths,
        cache_name,
        version,
        url,
        target,
        binary_names,
        None,
        Some(policy),
        None,
    )
    .await
}

/// Pre-trust check on the downloaded asset file (soldr#3735: binstall
/// minisign). Runs before the pin/trust policy and before extraction; an
/// error aborts the install.
pub(super) type AssetVerifier<'a> = &'a (dyn Fn(&Path) -> Result<(), SoldrError> + Send + Sync);

/// Per-asset options for [`download_and_extract_with_policy_as`].
#[derive(Clone, Copy)]
pub(super) struct AssetAs<'a> {
    /// Suffix the extractor dispatches on; `""` means a raw binary.
    pub format_hint: &'a str,
    pub verify: Option<AssetVerifier<'a>>,
}

/// [`download_and_extract_with_policy`] for an asset whose URL does not
/// carry its archive suffix (soldr#3726: binstall `pkg-fmt`), optionally
/// checked by a verifier before trust policy and extraction.
#[expect(
    clippy::too_many_arguments,
    reason = "the policy variant plus the explicit archive format"
)]
pub(super) async fn download_and_extract_with_policy_as(
    paths: &SoldrPaths,
    cache_name: &str,
    version: &str,
    url: &str,
    target: &TargetTriple,
    binary_names: &[&str],
    policy: (&trust::PinnedChecksumStore, trust::TrustMode),
    asset_as: AssetAs<'_>,
) -> Result<PathBuf, SoldrError> {
    download_and_extract_with_pin_inner(
        paths,
        cache_name,
        version,
        url,
        target,
        binary_names,
        None,
        Some(policy),
        Some(asset_as),
    )
    .await
}

/// Sidecar recording the lowercase SHA-256 of the catalogue archive that
/// populated a cached tool directory.
pub(crate) const CATALOGUE_SHA256_STAMP: &str = ".catalogue-sha256";

/// Returns `true` when `tool_dir/.catalogue-sha256` exists and matches
/// `expected_sha256` case-insensitively (ignoring surrounding whitespace).
pub(crate) fn catalogue_stamp_matches(tool_dir: &Path, expected_sha256: &str) -> bool {
    let Ok(recorded) = std::fs::read_to_string(tool_dir.join(CATALOGUE_SHA256_STAMP)) else {
        return false;
    };
    let expected = expected_sha256.trim();
    !expected.is_empty() && recorded.trim().eq_ignore_ascii_case(expected)
}

/// Extract an already verified catalogue object.  Keeping extraction here
/// ensures direct and multipart transports share the exact same archive and
/// trust path; only transport materialization differs.
pub(super) async fn extract_catalogue_asset_with_pin(
    paths: &SoldrPaths,
    cache_name: &str,
    version: &str,
    entry: &super::manifest_lookup::ManifestEntry,
    target: &TargetTriple,
    binary_names: &[&str],
) -> Result<PathBuf, SoldrError> {
    let tool_dir = paths.bin.join(format!("{cache_name}-{version}"));
    let binaries = desired_binary_names(binary_names, target);
    let main = binaries
        .first()
        .ok_or_else(|| SoldrError::Other(format!("no binary names configured for {cache_name}")))?;
    let lock_dir = paths.bin.clone();
    let lock_key = format!("{cache_name}-{version}");
    let _install_lock = kernal_api::rt::tokio::task::spawn_blocking(move || {
        super::syslib_common::acquire_install_lock(&lock_dir, &lock_key)
    })
    .await
    .map_err(std::io::Error::other)??;
    // gh-runner#488: a republished `dylint-driver` asset shares the same
    // `<dylint_version>-<dated_nightly>` directory key, so require the
    // recorded catalogue SHA-256 stamp to match before reusing `tool_dir`.
    let stamp_ok =
        cache_name != "dylint-driver" || catalogue_stamp_matches(&tool_dir, &entry.sha256);
    if stamp_ok && binaries.iter().all(|name| tool_dir.join(name).is_file()) {
        return Ok(tool_dir.join(main));
    }
    let staging = kernal_api::fs::TemporaryDirectory::in_directory(
        &paths.bin,
        &format!(".{cache_name}-{version}.staging-"),
    )?;
    let format = ArchiveFormat::detect(&entry.asset);
    // The order matters when multiple requested names match the same member.
    let options =
        serde_json::to_string(&(format.name(), &binaries)).map_err(std::io::Error::from)?;
    super::extract_cache::catalogue(
        paths,
        entry,
        "catalogue-tool/1",
        &options,
        staging.path(),
        |archive, dest| extract_tool_asset(archive, dest, format, cache_name, &binaries),
    )
    .await?;
    std::fs::write(
        staging.path().join(CATALOGUE_SHA256_STAMP),
        entry.sha256.trim().to_ascii_lowercase(),
    )?;
    eprintln!(
        "soldr: trust: manifest-verified {cache_name} v{version} {} sha256={}",
        entry.asset, entry.sha256
    );
    promote_staged_tool_dir(staging.path(), &tool_dir)?;
    let _ = staging.persist();
    Ok(tool_dir.join(main))
}

#[expect(
    clippy::too_many_arguments,
    reason = "manifest pin and explicit trust policy are distinct trust inputs"
)]
async fn download_and_extract_with_pin_inner(
    paths: &SoldrPaths,
    cache_name: &str,
    version: &str,
    source_name: &str,
    target: &TargetTriple,
    binary_names: &[&str],
    manifest_pin: Option<(&str, &str)>,
    policy: Option<(&trust::PinnedChecksumStore, trust::TrustMode)>,
    asset_as: Option<AssetAs<'_>>,
) -> Result<PathBuf, SoldrError> {
    // soldr#3683: serialize download, extract and promote per tool+version
    // so concurrent fetches sharing one bin directory cannot race the
    // staged-directory promotion. A waiter re-checks the install after
    // acquiring and reuses the winner's complete tree.
    let tool_dir = paths.bin.join(format!("{cache_name}-{version}"));
    let desired_binaries = desired_binary_names(binary_names, target);
    let _install_lock =
        super::syslib_common::acquire_install_lock(&paths.bin, &format!("{cache_name}-{version}"))?;
    if let Some(main_binary) = desired_binaries.first() {
        if desired_binaries
            .iter()
            .all(|binary| tool_dir.join(binary).is_file())
        {
            return Ok(tool_dir.join(main_binary));
        }
    }
    let main_binary_name = desired_binaries
        .first()
        .cloned()
        .ok_or_else(|| SoldrError::Other(format!("no binary names configured for {cache_name}")))?;

    // soldr#4744: pinned release assets without custom format/verifier hooks
    // (e.g. reld, manifest-pinned tools) share verified extracted trees across
    // distinct unscoped SOLDR_CACHE_DIR roots via hardlinks.
    if asset_as.is_none() {
        if let Some((pinned_asset, expected_sha)) = manifest_pin {
            return extract_pinned_release_asset(
                paths,
                cache_name,
                version,
                source_name,
                &desired_binaries,
                &tool_dir,
                &main_binary_name,
                pinned_asset,
                expected_sha,
            )
            .await;
        }
    }

    let downloaded = download_release_asset(source_name).await?;

    // Integrity + trust enforcement (issue #42). Compute sha256 and consult
    // the pinned-checksum store before writing anything to disk.
    let asset_name = source_name
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(source_name);
    let digest = downloaded.sha256();
    if let Some(verify) = asset_as.and_then(|opts| opts.verify) {
        verify(downloaded.path())?;
    }

    if let Some((pinned_asset, expected_sha)) = manifest_pin {
        verify_manifest_pin(
            cache_name,
            version,
            pinned_asset,
            expected_sha,
            digest,
            source_name,
        )?;
    } else {
        let env_store;
        let (store, mode) = match policy {
            Some(explicit) => explicit,
            None => {
                env_store = trust::PinnedChecksumStore::from_env()?;
                (&env_store, trust::TrustMode::from_env())
            }
        };
        match trust::verify_download(cache_name, version, asset_name, digest, store, mode)? {
            trust::VerifyOutcome::Verified { sha256 } => {
                eprintln!(
                    "soldr: trust: verified {cache_name} v{version} {asset_name} sha256={sha256}"
                );
            }
            trust::VerifyOutcome::Unverified { sha256 } => {
                eprintln!(
                    "soldr: trust: unverified {cache_name} v{version} {asset_name} sha256={sha256} (set {} to pin; run with {}=strict to require pins)",
                    trust::CHECKSUMS_FILE_ENV_VAR,
                    trust::TRUST_MODE_ENV_VAR
                );
            }
        }
    }

    super::syslib_common::ensure_writable_dir(&paths.bin)?;
    let staging = kernal_api::fs::TemporaryDirectory::in_directory(
        &paths.bin,
        &format!(".{cache_name}-{version}.staging-"),
    )?;
    let staging_dir = staging.path();

    let dispatch_name = asset_as.map_or(source_name, |opts| opts.format_hint);
    extract_tool_asset(
        downloaded.path(),
        staging_dir,
        ArchiveFormat::detect(dispatch_name),
        cache_name,
        &desired_binaries,
    )?;
    promote_staged_tool_dir(staging_dir, &tool_dir)?;
    let _ = staging.persist();
    Ok(tool_dir.join(main_binary_name))
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors download_and_extract_with_pin_inner for pinned release assets"
)]
async fn extract_pinned_release_asset(
    paths: &SoldrPaths,
    cache_name: &str,
    version: &str,
    source_name: &str,
    desired_binaries: &[String],
    tool_dir: &Path,
    main_binary_name: &str,
    pinned_asset: &str,
    expected_sha: &str,
) -> Result<PathBuf, SoldrError> {
    super::syslib_common::ensure_writable_dir(&paths.bin)?;
    let staging = kernal_api::fs::TemporaryDirectory::in_directory(
        &paths.bin,
        &format!(".{cache_name}-{version}.staging-"),
    )?;
    let format = ArchiveFormat::detect(source_name);
    let options =
        serde_json::to_string(&(format.name(), desired_binaries)).map_err(std::io::Error::from)?;
    super::extract_cache::pinned(
        paths,
        expected_sha,
        "pinned-tool/1",
        &options,
        staging.path(),
        async |tree| {
            let downloaded = download_release_asset(source_name).await?;
            verify_manifest_pin(
                cache_name,
                version,
                pinned_asset,
                expected_sha,
                downloaded.sha256(),
                source_name,
            )?;
            extract_tool_asset(
                downloaded.path(),
                tree,
                format,
                cache_name,
                desired_binaries,
            )
        },
    )
    .await?;
    promote_staged_tool_dir(staging.path(), tool_dir)?;
    let _ = staging.persist();
    Ok(tool_dir.join(main_binary_name))
}

async fn download_release_asset(
    source_name: &str,
) -> Result<super::stream_download::DownloadedAsset, SoldrError> {
    let client = asset_http_client("release asset download")?;
    let resp = send_asset_request(
        get_request(&client, source_name),
        source_name,
        ASSET_HEADER_TIMEOUT,
    )
    .await?;
    // A missing asset is permanent, unlike a transient 5xx or timeout.
    if resp.status() == 404 {
        return Err(SoldrError::ReleaseNotFound(format!(
            "asset download {} failed: HTTP {}",
            super::stream_download::safe_asset_url(source_name),
            resp.status()
        )));
    }
    stream_response_to_temp_file(resp, source_name, ASSET_IDLE_TIMEOUT).await
}

fn verify_manifest_pin(
    cache_name: &str,
    version: &str,
    pinned_asset: &str,
    expected_sha: &str,
    digest: &str,
    source_name: &str,
) -> Result<(), SoldrError> {
    let expected = expected_sha.trim().to_ascii_lowercase();
    let actual = digest.to_ascii_lowercase();
    if expected != actual {
        return Err(SoldrError::Other(format!(
            "manifest-first: pinned sha256 mismatch for {cache_name} v{version} asset {pinned_asset}\n  expected: {expected}\n  actual:   {actual}\n  source:   {source_name}",
        )));
    }
    eprintln!(
        "soldr: trust: manifest-verified {cache_name} v{version} {pinned_asset} sha256={actual}"
    );
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum ArchiveFormat {
    Zip,
    Gzip,
    Zstd,
    Bzip2,
    Tar,
    Xz,
    Raw,
}

impl ArchiveFormat {
    pub(super) fn detect(name: &str) -> Self {
        for (format, suffixes) in [
            (Self::Zip, &[".zip"][..]),
            (Self::Gzip, &[".tar.gz", ".tgz"]),
            (Self::Zstd, &[".tar.zst", ".tzst"]),
            (Self::Bzip2, &[".tar.bz2", ".tbz2"]),
            (Self::Tar, &[".tar"]),
            (Self::Xz, &[".tar.xz", ".txz"]),
        ] {
            if suffixes.iter().any(|suffix| name.ends_with(suffix)) {
                return format;
            }
        }
        Self::Raw
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::Gzip => "tar.gz",
            Self::Zstd => "tar.zst",
            Self::Bzip2 => "tar.bz2",
            Self::Tar => "tar",
            Self::Xz => "tar.xz",
            Self::Raw => "raw",
        }
    }
}

pub(super) fn extract_tool_asset(
    archive: &Path,
    dest: &Path,
    format: ArchiveFormat,
    cache_name: &str,
    binaries: &[String],
) -> Result<(), SoldrError> {
    let input = std::fs::File::open(archive)?;
    match format {
        ArchiveFormat::Zip => extract_zip(input, dest, binaries)?,
        ArchiveFormat::Gzip => extract_tar_gz(input, dest, binaries)?,
        ArchiveFormat::Zstd => extract_tar(streaming::ZstdDecoder::new(input)?, dest, binaries)?,
        ArchiveFormat::Bzip2 => extract_tar(streaming::bzip2_decoder(input), dest, binaries)?,
        ArchiveFormat::Tar => extract_tar(input, dest, binaries)?,
        ArchiveFormat::Xz => extract_tar_xz(input, dest, binaries)?,
        ArchiveFormat::Raw => {
            let [binary] = binaries else {
                return Err(SoldrError::Archive(format!(
                    "cannot extract multiple binaries from raw asset for {cache_name}"
                )));
            };
            std::fs::copy(archive, dest.join(binary))?;
        }
    }
    for name in binaries {
        let binary = dest.join(name);
        if !binary.is_file() {
            return Err(SoldrError::Archive(format!(
                "archive for {cache_name} did not produce required binary {name}"
            )));
        }
        crate::platform::fs::permissions::make_executable(&binary)?;
    }
    Ok(())
}

fn is_rename_collision(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::AlreadyExists
            | std::io::ErrorKind::DirectoryNotEmpty
            | std::io::ErrorKind::NotADirectory
    )
}

/// Promote a completely verified sibling directory while preserving an
/// existing installation if the final rename fails. Handles dangling symlinks,
/// stray files, and concurrent promotion races without failing with `EEXIST` /
/// `ENOTEMPTY` / `ENOTDIR` (soldr#3683, soldr#5476).
pub(super) fn promote_staged_tool_dir(
    staging: &Path,
    destination: &Path,
) -> Result<(), SoldrError> {
    const PROMOTE_ATTEMPTS: usize = 16;
    let parent = destination
        .parent()
        .ok_or_else(|| SoldrError::Archive("tool install path has no parent".into()))?;
    let mut last_error: Option<std::io::Error> = None;

    for attempt in 0..PROMOTE_ATTEMPTS {
        match std::fs::symlink_metadata(destination) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::rename(staging, destination) {
                    Ok(()) => return Ok(()),
                    Err(error) if is_rename_collision(&error) && attempt + 1 < PROMOTE_ATTEMPTS => {
                        last_error = Some(error);
                        std::thread::yield_now();
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) || !meta.is_dir() => {
                if crate::platform::fs::links::is_link_or_reparse(&meta) {
                    crate::platform::fs::links::remove_if_exists(destination)?;
                } else if let Err(error) = std::fs::remove_file(destination) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        return Err(error.into());
                    }
                }
            }
            Ok(_) => {
                // Collision-proof backup slot inside a unique temporary dir
                // so concurrent promotions never collide on `.previous-*`.
                let backup_holder =
                    kernal_api::fs::TemporaryDirectory::in_directory(parent, ".previous-")?;
                let backup = backup_holder.path().join("entry");
                match std::fs::rename(destination, &backup) {
                    Ok(()) => {}
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound
                            && attempt + 1 < PROMOTE_ATTEMPTS =>
                    {
                        last_error = Some(error);
                        std::thread::yield_now();
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
                match std::fs::rename(staging, destination) {
                    Ok(()) => {
                        let _ = backup_holder.close();
                        return Ok(());
                    }
                    Err(error) => {
                        let _ = std::fs::rename(&backup, destination);
                        if is_rename_collision(&error) && attempt + 1 < PROMOTE_ATTEMPTS {
                            last_error = Some(error);
                            std::thread::yield_now();
                        } else {
                            return Err(error.into());
                        }
                    }
                }
            }
            Err(error) => return Err(error.into()),
        }
    }

    Err(last_error
        .unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "staged tool promotion exhausted collision retries",
            )
        })
        .into())
}

pub(crate) fn desired_binary_names(binary_names: &[&str], target: &TargetTriple) -> Vec<String> {
    binary_names
        .iter()
        .map(|binary_name| with_binary_ext(binary_name, target.binary_ext()))
        .collect()
}

/// Append the target's executable suffix to an extensionless name only.
///
/// A listed file that already has an extension (reld's `libllvm_ld.so`
/// engine, `LICENSE-LLVM.txt`) is a payload, not an executable, and keeps
/// its name: on Windows it must not become `libllvm_ld.so.exe` (soldr#4281).
pub(crate) fn with_binary_ext(name: &str, binary_ext: &str) -> String {
    if std::path::Path::new(name).extension().is_some() {
        name.to_owned()
    } else {
        format!("{name}{binary_ext}")
    }
}

fn extract_zip<R: std::io::Read + std::io::Seek>(
    reader: R,
    dest_dir: &Path,
    binary_names: &[String],
) -> Result<(), SoldrError> {
    let mut archive =
        streaming::ZipArchive::new(reader).map_err(|e| SoldrError::Archive(e.to_string()))?;
    let mut found = std::collections::BTreeSet::new();

    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| SoldrError::Archive(e.to_string()))?;

        if file.is_dir() {
            continue;
        }

        // `name()` is fallible in zip 9; raw bytes keep the old lossy behaviour.
        let entry_name = String::from_utf8_lossy(file.name_raw()).into_owned();
        let file_name = Path::new(&entry_name)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("");

        let wanted = binary_names.iter().find(|binary_name| {
            file_name == *binary_name || file_name == binary_name.trim_end_matches(".exe")
        });

        if let Some(binary_name) = wanted {
            let mut out = std::fs::File::create(dest_dir.join(binary_name))?;
            std::io::copy(&mut file, &mut out)?;
            found.insert(binary_name.clone());
        }
    }

    ensure_all_binaries_found(binary_names, &found)
}

fn extract_tar_gz<R: std::io::Read>(
    reader: R,
    dest_dir: &Path,
    binary_names: &[String],
) -> Result<(), SoldrError> {
    let gz = streaming::gzip_decoder(reader);
    extract_tar(gz, dest_dir, binary_names)
}

fn extract_tar_xz<R: std::io::Read>(
    reader: R,
    dest_dir: &Path,
    binary_names: &[String],
) -> Result<(), SoldrError> {
    let xz = streaming::xz_decoder(reader);
    extract_tar(xz, dest_dir, binary_names)
}

/// Walk a `kernal_api::archive::streaming::TarArchive` over any reader and copy entries whose file
/// name matches one of `binary_names` into `dest_dir`. Shared between
/// the `.tar.gz` and `.tar.xz` extract paths.
fn extract_tar<R: std::io::Read>(
    reader: R,
    dest_dir: &Path,
    binary_names: &[String],
) -> Result<(), SoldrError> {
    let mut archive = streaming::TarArchive::new(reader);
    let mut found = std::collections::BTreeSet::new();

    for entry in archive
        .entries()
        .map_err(|e| SoldrError::Archive(e.to_string()))?
    {
        let mut entry = entry.map_err(|e| SoldrError::Archive(e.to_string()))?;
        let path = entry
            .path()
            .map_err(|e| SoldrError::Archive(e.to_string()))?;

        let file_name = path.file_name().and_then(|f| f.to_str()).unwrap_or("");

        let wanted = binary_names.iter().find(|binary_name| {
            file_name == *binary_name || file_name == binary_name.trim_end_matches(".exe")
        });

        if let Some(binary_name) = wanted {
            let mut out = std::fs::File::create(dest_dir.join(binary_name))?;
            std::io::copy(&mut entry, &mut out)?;
            found.insert(binary_name.clone());
        }
    }

    ensure_all_binaries_found(binary_names, &found)
}

fn ensure_all_binaries_found(
    binary_names: &[String],
    found: &std::collections::BTreeSet<String>,
) -> Result<(), SoldrError> {
    let missing = binary_names
        .iter()
        .filter(|binary_name| !found.contains(*binary_name))
        .cloned()
        .collect::<Vec<_>>();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(SoldrError::Archive(format!(
            "missing binaries in archive: {}",
            missing.join(", ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Build a tarball whose single binary entry mirrors cargo-zigbuild's
    /// per-triple layout: `cargo-zigbuild-<triple>/cargo-zigbuild` with
    /// recognizable ELF-ish magic bytes as the payload.
    fn build_tarball(binary_name: &str, payload: &[u8]) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = streaming::TarBuilder::new(&mut tar_bytes);
            let entry_path = format!("cargo-zigbuild-x86_64-unknown-linux-gnu/{binary_name}");
            let mut header = streaming::TarHeader::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, &entry_path, payload)
                .expect("append");
            builder.finish().expect("finish");
        }
        tar_bytes
    }

    fn xz_compress(data: &[u8]) -> Vec<u8> {
        let mut compressor = streaming::XzEncoder::new(Vec::new(), 6);
        compressor.write_all(data).expect("write");
        compressor.finish().expect("finish")
    }

    fn catalogue_fixture(
        paths: &SoldrPaths,
        name: &str,
        bytes: &[u8],
    ) -> super::super::manifest_lookup::ManifestEntry {
        use super::super::manifest_lookup::{AssetTransport, ManifestEntry};
        let digest = trust::sha256_of(bytes);
        let assets = paths.cache.join("catalogue-v2/assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(assets.join(&digest), bytes).unwrap();
        ManifestEntry {
            owner: "forge-ci".into(),
            repo: "fixture".into(),
            tag: "v1".into(),
            asset: name.into(),
            transport: AssetTransport::Direct { urls: Vec::new() },
            sha256: digest,
            size_bytes: bytes.len() as u64,
            min_client_version: None,
            source_path: None,
        }
    }

    #[test]
    fn catalogue_reinstall_reuses_extracted_tree() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(root.path().to_path_buf());
        let payload = b"fixture tool payload";
        let bytes = xz_compress(&build_tarball("fixture-tool", payload));
        let entry = catalogue_fixture(&paths, "fixture.tar.xz", &bytes);
        let target = TargetTriple::host().unwrap();
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let scoped = paths.scoped(&crate::core::ScopeId::sanitize("second").unwrap());
        for install_paths in [&paths, &scoped] {
            let binary = runtime
                .block_on(extract_catalogue_asset_with_pin(
                    install_paths,
                    "fixture",
                    "1",
                    &entry,
                    &target,
                    &["fixture-tool"],
                ))
                .unwrap();
            assert_eq!(std::fs::read(binary).unwrap(), payload);
            // The second scope has neither a local install nor an archive.
            let _ =
                std::fs::remove_file(paths.cache.join("catalogue-v2/assets").join(&entry.sha256));
        }
        let stats: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.path().join("proxy/trees/stats.json")).expect("tree cache stats"),
        )
        .unwrap();
        assert_eq!(stats["extract_misses"], 1);
        assert_eq!(stats["extract_hits"], 1);
    }

    #[test]
    fn republished_dylint_driver_replaces_stale_cached_binary() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(root.path().to_path_buf());
        let target = TargetTriple::host().unwrap();
        let version = "6.6.0-nightly-2026-11-13";
        let tool_dir = paths.bin.join(format!("dylint-driver-{version}"));
        let bin_name = desired_binary_names(&["dylint-driver"], &target)[0].clone();

        // Seed a legacy cached binary with no `.catalogue-sha256` stamp.
        std::fs::create_dir_all(&tool_dir).unwrap();
        std::fs::write(tool_dir.join(&bin_name), b"stale-pre-stamp-driver").unwrap();

        let bytes_v1 = xz_compress(&build_tarball("dylint-driver", b"driver-v1"));
        let entry_v1 = catalogue_fixture(&paths, "dylint-driver.tar.xz", &bytes_v1);
        let bytes_v2 = xz_compress(&build_tarball("dylint-driver", b"driver-v2"));
        let entry_v2 = catalogue_fixture(&paths, "dylint-driver.tar.xz", &bytes_v2);
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let binary = runtime
            .block_on(extract_catalogue_asset_with_pin(
                &paths,
                "dylint-driver",
                version,
                &entry_v1,
                &target,
                &["dylint-driver"],
            ))
            .unwrap();
        assert_eq!(std::fs::read(&binary).unwrap(), b"driver-v1");
        assert!(catalogue_stamp_matches(&tool_dir, &entry_v1.sha256));

        // Republished catalogue entry with a different SHA-256 replaces the
        // cached binary in place.
        let binary = runtime
            .block_on(extract_catalogue_asset_with_pin(
                &paths,
                "dylint-driver",
                version,
                &entry_v2,
                &target,
                &["dylint-driver"],
            ))
            .unwrap();
        assert_eq!(std::fs::read(&binary).unwrap(), b"driver-v2");
        assert!(catalogue_stamp_matches(&tool_dir, &entry_v2.sha256));
    }

    // Regression guard for #809. cargo-zigbuild's binary tarball is
    // `.tar.xz`; before this fix soldr fell through to the "raw binary"
    // branch and wrote the compressed bytes verbatim to the binary
    // path, producing a file the shell tried to parse as a script.
    #[test]
    fn extract_tar_xz_finds_binary_in_per_triple_dir_layout() {
        let dest = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let payload = b"\x7fELF\x02\x01\x01\x00 fake cargo-zigbuild binary payload";
        let tarball = build_tarball("cargo-zigbuild", payload);
        let xz = xz_compress(&tarball);

        let desired = vec!["cargo-zigbuild".to_string()];
        extract_tar_xz(std::io::Cursor::new(xz), dest.path(), &desired).expect("extract tar.xz");

        let installed = dest.path().join("cargo-zigbuild");
        assert!(
            installed.exists(),
            "extract_tar_xz failed to write cargo-zigbuild into dest dir",
        );
        let contents = std::fs::read(&installed).expect("read installed");
        assert_eq!(
            contents.as_slice(),
            payload,
            "installed bytes must be the inner ELF payload, not the compressed tarball — the #809 symptom is the binary path containing the tar.xz bytes verbatim",
        );
        assert_ne!(
            &contents[0..4],
            b"\xfd7zX",
            "regression: writing the .tar.xz magic bytes as the binary is exactly the #809 bug",
        );
    }

    // The cargo-zigbuild URL convention is what soldr's
    // `download_and_extract` dispatches on. If a future URL ends in
    // `.txz` instead of `.tar.xz` the same path must trigger.
    /// soldr#4281: on Windows only extensionless executables gain `.exe`;
    /// reld's `libllvm_ld.so` engine and licence files keep their names.
    #[test]
    fn binary_ext_is_appended_only_to_extensionless_names() {
        assert_eq!(with_binary_ext("reld", ".exe"), "reld.exe");
        assert_eq!(with_binary_ext("reld-link", ".exe"), "reld-link.exe");
        assert_eq!(with_binary_ext("libllvm_ld.so", ".exe"), "libllvm_ld.so");
        assert_eq!(
            with_binary_ext("LICENSE-LLVM.txt", ".exe"),
            "LICENSE-LLVM.txt"
        );
        assert_eq!(with_binary_ext("reld", ""), "reld");
    }

    #[test]
    fn tar_xz_url_suffix_recognized_for_dispatch() {
        // This is a documentation test for the dispatch table in
        // `download_and_extract` — keep the suffix list aligned with the
        // url.ends_with(...) branches above.
        for url in [
            "https://example.invalid/cargo-zigbuild-x86_64-unknown-linux-gnu.tar.xz",
            "https://example.invalid/cargo-zigbuild-x86_64-unknown-linux-musl.tar.xz",
            "https://example.invalid/some-tool.txz",
        ] {
            assert!(
                url.ends_with(".tar.xz") || url.ends_with(".txz"),
                "tar.xz dispatch suffix coverage missed {url}",
            );
        }
    }

    #[test]
    fn staged_tool_promotion_replaces_only_complete_directory() {
        let parent = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let destination = parent.path().join("tool-1");
        let staging = parent.path().join("staging");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(destination.join("tool"), b"old").unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("tool"), b"new").unwrap();

        promote_staged_tool_dir(&staging, &destination).expect("promote");
        assert_eq!(std::fs::read(destination.join("tool")).unwrap(), b"new");
        assert!(!staging.exists());
    }

    #[test]
    fn failed_stage_promotion_restores_existing_installation() {
        let parent = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let destination = parent.path().join("tool-1");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(destination.join("tool"), b"old").unwrap();
        let absent_staging = parent.path().join("absent-staging");

        assert!(promote_staged_tool_dir(&absent_staging, &destination).is_err());
        assert_eq!(std::fs::read(destination.join("tool")).unwrap(), b"old");
    }

    /// soldr#3683: two concurrent fetches of the same tool into one bin
    /// directory must both succeed; the loser must not see ENOTEMPTY or
    /// a transiently missing install tree.
    #[test]
    fn concurrent_fetches_of_same_tool_both_succeed() {
        let target = TargetTriple::host().expect("host triple");
        for round in 0..40 {
            let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let paths = SoldrPaths::with_root(root.path().to_path_buf());
            let entry = catalogue_fixture(&paths, "fixture-tool", b"fixture tool payload");
            let barrier = std::sync::Barrier::new(4);
            let results: Vec<Result<PathBuf, String>> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..4)
                    .map(|_| {
                        scope.spawn(|| {
                            let runtime =
                                kernal_api::rt::tokio::runtime::Builder::new_current_thread()
                                    .build()
                                    .expect("runtime");
                            barrier.wait();
                            runtime
                                .block_on(extract_catalogue_asset_with_pin(
                                    &paths,
                                    "fixture-tool",
                                    "1.0.0",
                                    &entry,
                                    &target,
                                    &["fixture-tool"],
                                ))
                                .map_err(|error| error.to_string())
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for result in results {
                let binary = result.unwrap_or_else(|error| {
                    panic!("round {round}: concurrent fetch failed: {error}")
                });
                assert_eq!(std::fs::read(&binary).unwrap(), b"fixture tool payload");
            }
        }
    }

    #[test]
    fn staged_tool_promotion_heals_dangling_symlink_file_and_concurrent_race() {
        // soldr#5476 RED -> GREEN: dangling symlink, stray file, and concurrent
        // races on the destination path for bzip2, ninja, and libuuid must not
        // fail with EEXIST / ENOTEMPTY / ENOTDIR.
        for tool in ["bzip2", "ninja", "libuuid"] {
            // 1. Dangling symlink at destination.
            let parent = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let destination = parent.path().join(tool);
            let staging = parent.path().join(format!(".staging-{tool}"));
            std::fs::create_dir_all(staging.join("package")).unwrap();
            std::fs::write(staging.join("package").join("marker"), tool.as_bytes()).unwrap();
            std::fs::write(staging.join(".complete"), b"ok").unwrap();
            crate::platform::fs::links::create("/nonexistent/stale-bundle", &destination, true)
                .expect("dangling symlink");

            promote_staged_tool_dir(&staging, &destination)
                .unwrap_or_else(|e| panic!("{tool}: dangling symlink promotion failed: {e}"));
            assert_eq!(
                std::fs::read(destination.join("package").join("marker")).unwrap(),
                tool.as_bytes()
            );

            // 2. Stray regular file at destination.
            let parent2 = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let destination2 = parent2.path().join(tool);
            let staging2 = parent2.path().join(format!(".staging-{tool}"));
            std::fs::create_dir_all(staging2.join("package")).unwrap();
            std::fs::write(staging2.join("package").join("marker"), tool.as_bytes()).unwrap();
            std::fs::write(&destination2, b"stray-file").unwrap();

            promote_staged_tool_dir(&staging2, &destination2)
                .unwrap_or_else(|e| panic!("{tool}: stray file promotion failed: {e}"));
            assert_eq!(
                std::fs::read(destination2.join("package").join("marker")).unwrap(),
                tool.as_bytes()
            );

            // 3. Concurrent racing promotions into the same destination (without
            // external lock) must all succeed without EEXIST / ENOTEMPTY.
            let parent3 = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let destination3 = parent3.path().join(tool);
            let barrier = std::sync::Barrier::new(6);
            let outcomes: Vec<Result<(), String>> = std::thread::scope(|scope| {
                (0..6)
                    .map(|idx| {
                        let destination3 = destination3.clone();
                        let staging_dir = parent3.path().join(format!(".staging-{tool}-{idx}"));
                        std::fs::create_dir_all(staging_dir.join("package")).unwrap();
                        std::fs::write(staging_dir.join("package").join("marker"), tool.as_bytes())
                            .unwrap();
                        let barrier = &barrier;
                        scope.spawn(move || {
                            barrier.wait();
                            promote_staged_tool_dir(&staging_dir, &destination3)
                                .map_err(|e| e.to_string())
                        })
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .collect()
            });
            for outcome in outcomes {
                outcome.unwrap_or_else(|e| panic!("{tool}: concurrent promote failed: {e}"));
            }
            assert_eq!(
                std::fs::read(destination3.join("package").join("marker")).unwrap(),
                tool.as_bytes()
            );
        }
    }
}

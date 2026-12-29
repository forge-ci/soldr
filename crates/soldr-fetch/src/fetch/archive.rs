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

#[path = "archive_promote.rs"]
mod promote;
pub(super) use promote::promote_staged_tool_dir;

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
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: format!("no binary names configured for {cache_name}"),
        })?;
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
    let main_binary_name =
        desired_binaries
            .first()
            .cloned()
            .ok_or_else(|| SoldrError::InvalidConfiguration {
                message: format!("no binary names configured for {cache_name}"),
            })?;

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
        return Err(SoldrError::IntegrityVerification {
            message: format!(
                "manifest-first: pinned sha256 mismatch for {cache_name} v{version} asset {pinned_asset}\n  expected: {expected}\n  actual:   {actual}\n  source:   {source_name}",
            ),
        });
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
#[path = "archive_tests.rs"]
mod tests;

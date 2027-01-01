//! Fill rustup's download cache before rustup runs (soldr#4853).
//!
//! rustup downloads two archives at a time, one connection each. It also
//! reuses any file already at `<RUSTUP_HOME>/downloads/<sha256 of the
//! .tar.xz>`, after checking the hash itself. So soldr fetches the archives
//! of a [`RustupPlan`] with its own downloader (several files at once, each
//! split into Range segments when the server allows it, one stream
//! otherwise) and puts them where rustup looks. rustup then installs from
//! them unchanged; soldr never unpacks or installs a component.
//!
//! Origins, in order (soldr#5176): soldr's archive store, then the
//! soldr-toolchain catalogue (looked up by the archive's sha256, which is
//! the manifest's `xz_hash`), then the dist server. A catalogue miss is
//! reported with the archive's name and sha256. The channel manifest is
//! read from the catalogue the same way, by path, before the dist server.
//!
//! Rules:
//! - A file is promoted to `downloads/<sha256>` only after its sha256
//!   matches the plan. It is written as `<sha256>.partial` and renamed.
//! - Nothing here is fatal. A failed archive is reported and left for
//!   rustup to download.
//! - A file already present is left alone; rustup verifies it.
//!
//! The caller must hold the rustup home lock.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kernal_api::rt::tokio::sync::Semaphore;
use kernal_api::rt::tokio::task::JoinSet;

use crate::core::{Sha256Hex, SoldrError};

use super::rustup_archive_store::{copy_atomic, ArchiveStore, VerifiedArchive};
use super::rustup_mirror::{dist_source_path, Catalogue, Lookup};
use super::rustup_plan::{
    fetch_manifest, manifest_url, plan_from_manifest, sidecar_digest, PlanRequest, PlannedArchive,
    RustupPlan, PUBLIC_DIST_SERVER,
};
use super::stream_download::{
    asset_http_client, get_request, send_asset_request, stream_response_to_temp_file,
    ASSET_HEADER_TIMEOUT, ASSET_IDLE_TIMEOUT,
};

/// Archives fetched at the same time. Each may itself use several
/// connections; the downloader's socket pool bounds the total.
pub const PRESEED_PARALLEL_FILES: usize = 6;

/// What one pre-seed pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PreseedReport {
    /// Archives downloaded, verified and placed.
    pub seeded: usize,
    /// Bytes of those archives.
    pub seeded_bytes: u64,
    /// Archives copied from soldr's archive store, with no download.
    pub from_store: usize,
    /// Archives placed from the soldr-toolchain catalogue (soldr#5176).
    pub from_catalogue: usize,
    /// Bytes of those archives.
    pub from_catalogue_bytes: u64,
    /// `(file name, sha256)` of each archive the catalogue does not mirror,
    /// so it came from the dist server (or was left to rustup).
    pub catalogue_misses: Vec<(String, String)>,
    /// Archives already in `downloads/`.
    pub already_present: usize,
    /// `(file name, reason)` for each archive left to rustup.
    pub failed: Vec<(String, String)>,
}

/// Where rustup looks for an archive with this validated sha256.
pub fn seed_path(rustup_home: &Path, sha256: &Sha256Hex) -> PathBuf {
    rustup_home.join("downloads").join(sha256.to_hex())
}

fn file_name(archive: &PlannedArchive) -> String {
    archive
        .url
        .rsplit('/')
        .next()
        .unwrap_or(&archive.url)
        .to_string()
}

enum Seeded {
    Present,
    Restored,
    Catalogue(u64),
    Fetched(u64),
}

/// The catalogue's copy of `archive`, verified, placed and kept in `store`.
/// `Err` carries why the catalogue could not supply it.
async fn seed_from_catalogue(
    archive: &PlannedArchive,
    destination: &Path,
    store: Option<&ArchiveStore>,
    catalogue: &Catalogue,
) -> Result<u64, String> {
    let expected_hex = archive.sha256.to_hex();
    let asset = match catalogue.archive(&expected_hex).await {
        Lookup::Hit(asset) => asset,
        Lookup::Miss => return Err("not in the soldr-toolchain catalogue".to_string()),
        Lookup::Failed(error) => return Err(format!("catalogue fetch failed: {error}")),
    };
    if !asset.sha256().eq_ignore_ascii_case(&expected_hex) {
        return Err(format!(
            "catalogue sha256 {} does not match the channel manifest's {expected_hex}",
            asset.sha256()
        ));
    }
    if let Some(store) = store {
        if let Ok(verified) = VerifiedArchive::verify(asset.path().to_path_buf(), &archive.sha256) {
            let _ = store.insert(&verified);
        }
    }
    copy_atomic(asset.path(), destination).map_err(|error| error.to_string())
}

async fn seed_one(
    archive: &PlannedArchive,
    rustup_home: &Path,
    store: Option<&ArchiveStore>,
    catalogue: Option<&Catalogue>,
    catalogue_miss: &mut Option<String>,
) -> Result<Seeded, SoldrError> {
    let destination = seed_path(rustup_home, &archive.sha256);
    if destination.is_file() {
        return Ok(Seeded::Present);
    }
    // A store error is a miss: the archive is downloaded instead.
    if let Some(Ok(Some(_))) = store.map(|store| store.restore(&archive.sha256, &destination)) {
        return Ok(Seeded::Restored);
    }
    if let Some(catalogue) = catalogue {
        match seed_from_catalogue(archive, &destination, store, catalogue).await {
            Ok(bytes) => return Ok(Seeded::Catalogue(bytes)),
            Err(reason) => *catalogue_miss = Some(reason),
        }
    }
    let url = archive.url.as_str();
    let client = asset_http_client("rustup pre-seed")?;
    let response = send_asset_request(get_request(&client, url), url, ASSET_HEADER_TIMEOUT)
        .await
        .map_err(|error| {
            error.map_network_message(|message| format!("GET {url}: network error: {message}"))
        })?;
    let downloaded = stream_response_to_temp_file(response, url, ASSET_IDLE_TIMEOUT).await?;
    let actual_sha =
        Sha256Hex::parse_ascii_case_insensitive(downloaded.sha256()).map_err(|_| {
            SoldrError::IntegrityVerification {
                message: format!(
                    "downloaded archive produced malformed sha256 `{}`",
                    downloaded.sha256()
                ),
            }
        })?;
    let verified = VerifiedArchive::from_verified_digest(
        downloaded.path().to_path_buf(),
        actual_sha,
        &archive.sha256,
    )?;
    // Keeping a copy is best effort; the seed is what the install needs.
    if let Some(store) = store {
        let _ = store.insert(&verified);
    }
    Ok(Seeded::Fetched(copy_atomic(verified.path(), &destination)?))
}

/// Place every archive of `plan` that `rustup_home/downloads` lacks: from
/// `store` when it has the archive, else from `catalogue`, else by download
/// (the last two also fill the store). Never fails: see
/// [`PreseedReport::failed`].
pub async fn preseed(
    plan: &RustupPlan,
    rustup_home: &Path,
    store: Option<&ArchiveStore>,
    catalogue: Option<&Catalogue>,
) -> PreseedReport {
    let permits = Arc::new(Semaphore::new(PRESEED_PARALLEL_FILES));
    let mut tasks = JoinSet::new();
    for archive in plan.archives.clone() {
        let permits = Arc::clone(&permits);
        let home = rustup_home.to_path_buf();
        let store = store.cloned();
        let catalogue = catalogue.cloned();
        tasks.spawn(async move {
            let _permit = permits.acquire().await;
            let mut miss = None;
            let outcome = seed_one(
                &archive,
                &home,
                store.as_ref(),
                catalogue.as_ref(),
                &mut miss,
            )
            .await;
            (file_name(&archive), archive.sha256, miss, outcome)
        });
    }
    let mut report = PreseedReport::default();
    while let Some(joined) = tasks.join_next().await {
        let (name, sha256, miss, outcome) = match joined {
            Ok(done) => done,
            Err(error) => {
                report
                    .failed
                    .push(("<task>".to_string(), error.to_string()));
                continue;
            }
        };
        if let Some(reason) = miss {
            report
                .catalogue_misses
                .push((name.clone(), format!("sha256 {sha256}: {reason}")));
        }
        match outcome {
            Ok(Seeded::Present) => report.already_present += 1,
            Ok(Seeded::Restored) => report.from_store += 1,
            Ok(Seeded::Catalogue(bytes)) => {
                report.from_catalogue += 1;
                report.from_catalogue_bytes += bytes;
            }
            Ok(Seeded::Fetched(bytes)) => {
                report.seeded += 1;
                report.seeded_bytes += bytes;
            }
            Err(error) => report.failed.push((name, error.to_string())),
        }
    }
    report.failed.sort();
    report.catalogue_misses.sort();
    if let Some(store) = store {
        store.evict();
    }
    report
}

/// The channel manifest at catalogue path `source`, checked against the
/// catalogue's `.sha256` sidecar the way rustup checks it.
async fn catalogue_manifest(catalogue: &Catalogue, source: &str) -> Result<String, String> {
    let read = |lookup: Lookup| match lookup {
        Lookup::Hit(asset) => std::fs::read_to_string(asset.path())
            .map(|text| (text, asset.sha256().to_string()))
            .map_err(|error| error.to_string()),
        Lookup::Miss => Err("not in the soldr-toolchain catalogue".to_string()),
        Lookup::Failed(error) => Err(format!("catalogue fetch failed: {error}")),
    };
    let (manifest, digest) = read(catalogue.dist_file(source).await)?;
    let (sidecar, _) = read(catalogue.dist_file(&format!("{source}.sha256")).await)?;
    match sidecar_digest(&sidecar) {
        Some(expected) if expected.eq_ignore_ascii_case(&digest) => Ok(manifest),
        _ => Err(format!(
            "the catalogue's {source} does not match its .sha256 sidecar"
        )),
    }
}

/// The channel manifest for `request`: from `catalogue` when it mirrors the
/// channel, else fetched and kept in `store`, or, when it cannot be fetched,
/// the copy `store` kept for an immutable channel.
async fn manifest_for(
    request: &PlanRequest,
    dist_server: Option<&str>,
    store: Option<&ArchiveStore>,
    catalogue: Option<&Catalogue>,
) -> Result<String, SoldrError> {
    let public = manifest_url(&request.channel, None)?;
    let source = public
        .strip_prefix(PUBLIC_DIST_SERVER)
        .and_then(dist_source_path);
    if let (Some(catalogue), Some(source)) = (catalogue, source) {
        match catalogue_manifest(catalogue, &source).await {
            Ok(text) => return Ok(text),
            Err(reason) => eprintln!(
                "soldr: rustup origin miss for {source}: {reason}; reading it from the dist server"
            ),
        }
    }
    let url = manifest_url(&request.channel, dist_server)?;
    match fetch_manifest(&url).await {
        Ok(text) => {
            if let Some(store) = store {
                let _ = store.save_manifest(&request.channel, &text);
            }
            Ok(text)
        }
        Err(error) => store
            .and_then(|store| store.manifest(&request.channel))
            .ok_or(error),
    }
}

/// Plan for `request` from the channel manifest, then [`preseed`]. The error
/// case is a plan that could not be made (manifest unreachable, channel
/// shape unknown); the caller treats it as "no pre-seed", not as a failed
/// install.
pub async fn preseed_request(
    request: &PlanRequest,
    dist_server: Option<&str>,
    rustup_home: &Path,
    store: Option<&ArchiveStore>,
    catalogue: Option<&Catalogue>,
) -> Result<PreseedReport, SoldrError> {
    let manifest = manifest_for(request, dist_server, store, catalogue).await?;
    let plan = plan_from_manifest(&manifest, request, dist_server)?;
    Ok(preseed(&plan, rustup_home, store, catalogue).await)
}

/// [`preseed_request`] for synchronous callers, on a helper thread with its
/// own runtime.
pub fn preseed_request_blocking(
    request: PlanRequest,
    dist_server: Option<String>,
    rustup_home: PathBuf,
    store: Option<ArchiveStore>,
    catalogue: Option<Catalogue>,
) -> Result<PreseedReport, SoldrError> {
    super::rustup_init::run_blocking(async move {
        preseed_request(
            &request,
            dist_server.as_deref(),
            &rustup_home,
            store.as_ref(),
            catalogue.as_ref(),
        )
        .await
    })
}

#[cfg(test)]
#[path = "rustup_preseed_tests.rs"]
mod tests;

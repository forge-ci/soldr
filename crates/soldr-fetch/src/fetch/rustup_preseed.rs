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

use crate::core::SoldrError;

use super::rustup_plan::{fetch_plan, PlanRequest, PlannedArchive, RustupPlan};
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
    /// Archives already in `downloads/`.
    pub already_present: usize,
    /// `(file name, reason)` for each archive left to rustup.
    pub failed: Vec<(String, String)>,
}

/// Where rustup looks for an archive with this sha256.
pub fn seed_path(rustup_home: &Path, sha256: &str) -> PathBuf {
    rustup_home.join("downloads").join(sha256)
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
    Fetched(u64),
}

async fn seed_one(archive: &PlannedArchive, rustup_home: &Path) -> Result<Seeded, SoldrError> {
    let destination = seed_path(rustup_home, &archive.sha256);
    if destination.is_file() {
        return Ok(Seeded::Present);
    }
    let url = archive.url.as_str();
    let client = asset_http_client("rustup pre-seed")?;
    let response = send_asset_request(get_request(&client, url), url, ASSET_HEADER_TIMEOUT)
        .await
        .map_err(|error| SoldrError::Network(format!("GET {url}: {error}")))?;
    let downloaded = stream_response_to_temp_file(response, url, ASSET_IDLE_TIMEOUT).await?;
    if !downloaded.sha256().eq_ignore_ascii_case(&archive.sha256) {
        return Err(SoldrError::Other(format!(
            "sha256 {} does not match the channel manifest's {}; not used",
            downloaded.sha256(),
            archive.sha256
        )));
    }
    let partial = destination.with_extension("partial");
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let promoted = std::fs::copy(downloaded.path(), &partial)
        .and_then(|bytes| std::fs::rename(&partial, &destination).map(|()| bytes));
    match promoted {
        Ok(bytes) => Ok(Seeded::Fetched(bytes)),
        Err(error) => {
            let _ = std::fs::remove_file(&partial);
            Err(error.into())
        }
    }
}

/// Fetch every archive of `plan` that `rustup_home/downloads` lacks.
/// Never fails: see [`PreseedReport::failed`].
pub async fn preseed(plan: &RustupPlan, rustup_home: &Path) -> PreseedReport {
    let permits = Arc::new(Semaphore::new(PRESEED_PARALLEL_FILES));
    let mut tasks = JoinSet::new();
    for archive in plan.archives.clone() {
        let permits = Arc::clone(&permits);
        let home = rustup_home.to_path_buf();
        tasks.spawn(async move {
            let _permit = permits.acquire().await;
            let outcome = seed_one(&archive, &home).await;
            (file_name(&archive), outcome)
        });
    }
    let mut report = PreseedReport::default();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((_, Ok(Seeded::Present))) => report.already_present += 1,
            Ok((_, Ok(Seeded::Fetched(bytes)))) => {
                report.seeded += 1;
                report.seeded_bytes += bytes;
            }
            Ok((name, Err(error))) => report.failed.push((name, error.to_string())),
            Err(error) => report
                .failed
                .push(("<task>".to_string(), error.to_string())),
        }
    }
    report.failed.sort();
    report
}

/// Plan for `request` from the channel manifest, then [`preseed`]. The error
/// case is a plan that could not be made (manifest unreachable, channel
/// shape unknown); the caller treats it as "no pre-seed", not as a failed
/// install.
pub async fn preseed_request(
    request: &PlanRequest,
    dist_server: Option<&str>,
    rustup_home: &Path,
) -> Result<PreseedReport, SoldrError> {
    let plan = fetch_plan(request, dist_server).await?;
    Ok(preseed(&plan, rustup_home).await)
}

/// [`preseed_request`] for synchronous callers, on a helper thread with its
/// own runtime.
pub fn preseed_request_blocking(
    request: PlanRequest,
    dist_server: Option<String>,
    rustup_home: PathBuf,
) -> Result<PreseedReport, SoldrError> {
    super::rustup_init::run_blocking(async move {
        preseed_request(&request, dist_server.as_deref(), &rustup_home).await
    })
}

#[cfg(test)]
#[path = "rustup_preseed_tests.rs"]
mod tests;

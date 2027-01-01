//! Range-tail resume helpers for catalogue part downloads.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use super::sha256_file;
use crate::core::{NetworkFailureKind, SoldrError};

pub(crate) enum TailFailure {
    Retry(SoldrError),
    RestartWhole,
}

pub(crate) async fn download_catalogue_part_tail(
    url: &str,
    partial: &Path,
    capability: &Path,
    start: u64,
    expected_bytes: u64,
    header_timeout: Duration,
) -> Result<super::super::stream_download::DownloadedAsset, TailFailure> {
    if start >= expected_bytes {
        return Err(TailFailure::RestartWhole);
    }
    let end = expected_bytes - 1;
    let client =
        super::super::stream_download::asset_http_client_no_redirect("catalogue part tail resume")
            .map_err(TailFailure::Retry)?;
    let response = super::super::stream_download::send_asset_request(
        super::super::stream_download::get_request(&client, url)
            .header("accept-encoding", "identity")
            .header("range", format!("bytes={start}-{end}")),
        url,
        header_timeout,
    )
    .await
    .map_err(TailFailure::Retry)?;
    if !valid_part_tail_response(&response, start, end, expected_bytes) {
        return Err(TailFailure::RestartWhole);
    }
    // This marker contains no URL or request metadata (which could include
    // query credentials).  It records only that this SHA-keyed object saw an
    // exact valid 206 before any tail bytes were appended.
    std::fs::write(capability, b"validated-206\n")
        .map_err(SoldrError::from)
        .map_err(TailFailure::Retry)?;
    let mut file = OpenOptions::new()
        .append(true)
        .open(partial)
        .map_err(SoldrError::from)
        .map_err(TailFailure::Retry)?;
    super::super::stream_download::stream_catalogue_part_into_file(response, url, &mut file)
        .await
        .map_err(TailFailure::Retry)?;
    let bytes = partial
        .metadata()
        .map_err(SoldrError::from)
        .map_err(TailFailure::Retry)?
        .len();
    if bytes != expected_bytes {
        return Err(TailFailure::Retry(SoldrError::network(
            NetworkFailureKind::TruncatedBody,
            format!("catalogue part tail remained short: {bytes}/{expected_bytes}"),
        )));
    }
    downloaded_from_partial(partial).map_err(TailFailure::Retry)
}

fn valid_part_tail_response(
    response: &kernal_api::http::Response,
    start: u64,
    end: u64,
    total: u64,
) -> bool {
    if response.status() != 206 || response.content_length() != Some(end - start + 1) {
        return false;
    }
    let Some(value) = response
        .header("content-range")
        .and_then(|v| std::str::from_utf8(v).ok())
    else {
        return false;
    };
    value == format!("bytes {start}-{end}/{total}")
}

pub(super) fn downloaded_from_partial(
    partial: &Path,
) -> Result<super::super::stream_download::DownloadedAsset, SoldrError> {
    let mut temp =
        kernal_api::fs::TemporaryFile::new_in(soldr_core::core::ensure_temp_root_normalized())?;
    std::io::copy(&mut std::fs::File::open(partial)?, &mut temp)?;
    temp.flush()?;
    let (sha256, bytes) = sha256_file(partial)?;
    Ok(super::super::stream_download::DownloadedAsset {
        file: temp,
        sha256,
        bytes,
        shared: false,
    })
}

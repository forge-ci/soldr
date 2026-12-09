// Adapter for the Soldr proxy Actions origin module.
use std::ops::Range;
use std::time::{Duration, Instant};

use super::*;
use crate::fetch::stream_download::next_asset_chunk;

/// Per-header / per-chunk idle timeout for an 8 MiB origin block fetch.
/// Detects a wedged upstream socket quickly so `fill_with_retry` can redial.
const BLOCK_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Whole-attempt safety cap for one 8 MiB origin block fetch. Fits comfortably
/// inside nginx's 300 s `proxy_read_timeout` even across all `BLOCK_ATTEMPTS`.
const BLOCK_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);

fn is_transient_http_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

fn validate_block_headers(
    response: &kernal_api::http::Response,
    etag: &str,
    block: Range<u64>,
    size: u64,
    started: Instant,
) -> io::Result<u64> {
    let status = response.status();
    let expected_len = block.end - block.start;
    let content_range = header_str(response, "content-range").unwrap_or_default();
    let content_length = header_str(response, "content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or_default();
    let response_etag = header_str(response, "etag").unwrap_or_default();
    let etag_match = response_etag == etag;
    if is_transient_http_status(status) {
        return Err(io::Error::other(format!(
            "transient upstream status (status={status} etag_match={etag_match} bytes=0/{expected_len} elapsed_ms={})",
            started.elapsed().as_millis(),
        )));
    }
    let content_encoding = header_str(response, "content-encoding").unwrap_or("identity");
    if content_encoding != "identity"
        || !ranges::valid_block_response(
            status,
            content_range,
            content_length,
            response_etag,
            etag,
            block,
            size,
        )
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "archive block generation or range changed (status={status} etag_match={etag_match} content_length={content_length} expected_len={expected_len} content_range={content_range:?} content_encoding={content_encoding:?} elapsed_ms={})",
                started.elapsed().as_millis(),
            ),
        ));
    }
    Ok(content_length)
}

async fn stream_block_body(
    inner: &Inner,
    response: &mut kernal_api::http::Response,
    status: u16,
    content_length: u64,
    mut file: kernal_api::rt::tokio::fs::File,
    started: Instant,
) -> io::Result<()> {
    let mut received = 0u64;
    let mut remaining = content_length;
    while let Some(chunk) = kernal_api::rt::tokio::time::timeout(BLOCK_IDLE_TIMEOUT, next_asset_chunk(response))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "upstream body stalled (status={status} etag_match=true bytes={received}/{content_length} elapsed_ms={})",
                    started.elapsed().as_millis(),
                ),
            )
        })?
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "upstream body read failed (status={status} etag_match=true bytes={received}/{content_length} elapsed_ms={}): {error}",
                    started.elapsed().as_millis(),
                ),
            )
        })?
    {
        let bytes = chunk.as_ref();
        inner.stats.account(
            ROUTE,
            RouteBytes {
                upstream: bytes.len() as u64,
                ..RouteBytes::default()
            },
        );
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "oversized archive block (status={status} etag_match=true bytes={}/{content_length} elapsed_ms={})",
                        received.saturating_add(bytes.len() as u64),
                        started.elapsed().as_millis(),
                    ),
                )
            })?;
        received = received.saturating_add(bytes.len() as u64);
        file.write_all(bytes).await?;
    }
    if remaining != 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "truncated archive block (status={status} etag_match=true bytes={received}/{content_length} elapsed_ms={})",
                started.elapsed().as_millis(),
            ),
        ));
    }
    file.flush().await
}

async fn fetch_archive_block(
    inner: &Inner,
    client: &Client,
    url: &str,
    etag: &str,
    size: u64,
    block: Range<u64>,
    file: kernal_api::rt::tokio::fs::File,
) -> io::Result<()> {
    let started = Instant::now();
    let bytes = format!("bytes={}-{}", block.start, block.end - 1);
    let expected_len = block.end - block.start;
    inner.stats.actions_archive_get();
    let mut response = kernal_api::rt::tokio::time::timeout(
        BLOCK_IDLE_TIMEOUT,
        get_request(client, url)
            .header("range", &bytes)
            .header("if-match", etag)
            .execute(url, b""),
    )
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "upstream headers timed out (bytes=0/{expected_len} elapsed_ms={})",
                started.elapsed().as_millis(),
            ),
        )
    })?
    .map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "upstream request failed (bytes=0/{expected_len} elapsed_ms={}): {error}",
                started.elapsed().as_millis(),
            ),
        )
    })?;
    let status = response.status();
    let content_length = validate_block_headers(&response, etag, block, size, started)?;
    stream_block_body(inner, &mut response, status, content_length, file, started).await
}

pub(super) async fn stream_granted_archive(
    inner: &Inner,
    archive: &async_fill::AsyncArchive,
    url: &str,
    etag: &str,
    range: Option<Range<u64>>,
    transfer: &response_mode::ResponseMode,
    socket: &mut TcpStream,
) -> io::Result<bool> {
    let client = inner
        .actions_client
        .as_ref()
        .expect("Actions cache is enabled");
    let size = archive.size();
    let staging = inner.store.join("tmp");
    download::serve(
        archive,
        range,
        etag,
        transfer,
        &staging,
        Some(&inner.stats),
        |block, file| async move {
            kernal_api::rt::tokio::time::timeout(
                BLOCK_ATTEMPT_TIMEOUT,
                fetch_archive_block(inner, client, url, etag, size, block.clone(), file),
            )
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "archive block {}-{} timed out after {}s",
                        block.start,
                        block.end - 1,
                        BLOCK_ATTEMPT_TIMEOUT.as_secs(),
                    ),
                )
            })?
        },
        socket,
    )
    .await
}

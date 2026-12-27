use std::{future::Future, io, ops::Range, path::Path};

use kernal_api::rt::tokio::{
    fs::File,
    io::{AsyncWrite, AsyncWriteExt},
};

use super::async_fill::AsyncArchive;
use super::ProxyStats;

#[expect(
    clippy::too_many_arguments,
    reason = "proxy download handler threads request state, archive, and fallback callback"
)]
pub async fn serve<F>(
    archive: &AsyncArchive,
    range: Option<Range<u64>>,
    etag: &str,
    transfer: &super::response_mode::ResponseMode,
    staging: &Path,
    stats: Option<&ProxyStats>,
    mut fetch: impl FnMut(Range<u64>, File) -> F,
    output: &mut (impl AsyncWrite + Unpin),
) -> io::Result<bool>
where
    F: Future<Output = io::Result<()>>,
{
    let size = archive.size();
    let requested = range.clone().unwrap_or(0..size);
    if let Err(error) = archive
        .prepare(requested.clone(), staging, stats, &mut fetch)
        .await
    {
        eprintln!(
            "soldr proxy: actions archive prepare {}-{} failed, redirecting to origin: {error}",
            requested.start,
            requested.end - 1,
        );
        return Ok(false);
    }
    if !transfer.choose(super::response_mode::Transfer::Local) {
        return Ok(false);
    }
    let (status, content_range) = if let Some(range) = range {
        (
            "206 Partial Content",
            format!(
                "Content-Range: bytes {}-{}/{size}\r\n",
                range.start,
                range.end - 1
            ),
        )
    } else {
        ("200 OK", String::new())
    };
    output.write_all(format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{content_range}Accept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
        requested.end - requested.start
    ).as_bytes()).await?;
    if let Err(error) = archive
        .stream(requested.clone(), staging, stats, fetch, output)
        .await
    {
        eprintln!(
            "soldr proxy: actions archive stream {}-{} aborted mid-body: {error}",
            requested.start,
            requested.end - 1,
        );
        return Err(error);
    }
    Ok(true)
}

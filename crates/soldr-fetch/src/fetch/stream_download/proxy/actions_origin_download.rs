use std::{future::Future, io, ops::Range, path::Path};

use tokio::{
    fs::File,
    io::{AsyncWrite, AsyncWriteExt},
};

use super::async_fill::AsyncArchive;

pub async fn serve<F>(
    archive: &AsyncArchive,
    range: Option<Range<u64>>,
    etag: &str,
    transfer: &super::response_mode::ResponseMode,
    staging: &Path,
    mut fetch: impl FnMut(Range<u64>, File) -> F,
    output: &mut (impl AsyncWrite + Unpin),
) -> io::Result<bool>
where
    F: Future<Output = io::Result<()>>,
{
    let size = archive.size();
    let requested = range.clone().unwrap_or(0..size);
    if archive
        .prepare(requested.clone(), staging, &mut fetch)
        .await
        .is_err()
    {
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
    archive.stream(requested, staging, fetch, output).await?;
    Ok(true)
}

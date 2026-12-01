// Draft adapter for the Soldr proxy Actions origin module.
use std::ops::Range;
use std::time::Duration;

use super::*;
use crate::fetch::stream_download::next_asset_chunk;

async fn fetch_archive_block(
    inner: &Inner,
    client: &Client,
    url: &str,
    etag: &str,
    size: u64,
    block: Range<u64>,
    mut file: tokio::fs::File,
) -> io::Result<()> {
    let bytes = format!("bytes={}-{}", block.start, block.end - 1);
    inner.stats.actions_archive_get();
    let mut response = get_request(client, url)
        .header("range", &bytes)
        .header("if-match", etag)
        .execute(url, b"")
        .await?;
    let content_range = header_str(&response, "content-range").unwrap_or_default();
    let content_length = header_str(&response, "content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or_default();
    let response_etag = header_str(&response, "etag").unwrap_or_default();
    if header_str(&response, "content-encoding").is_some_and(|value| value != "identity")
        || !ranges::valid_block_response(
            response.status(),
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
            "archive block generation or range changed",
        ));
    }

    let mut remaining = content_length;
    while let Some(chunk) = next_asset_chunk(&mut response).await? {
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
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "oversized archive block"))?;
        file.write_all(bytes).await?;
    }
    if remaining != 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated archive block",
        ));
    }
    file.flush().await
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
        |block, file| async move {
            tokio::time::timeout(
                Duration::from_secs(30),
                fetch_archive_block(inner, client, url, etag, size, block, file),
            )
            .await?
        },
        socket,
    )
    .await
}

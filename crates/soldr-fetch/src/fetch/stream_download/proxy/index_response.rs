//! Responses for the proxy's mutable index routes.

use std::io;

use super::{ecosystems, store, DownloadSocket, IndexKind, Inner, Req, Route, RouteBytes};

pub(super) async fn serve_cached_index(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    route: &Route,
    entry: store::MutableEntry,
    body: Vec<u8>,
) -> io::Result<()> {
    serve_index(
        inner,
        socket,
        req,
        route.index,
        body,
        entry.content_type.as_deref(),
        true,
    )
    .await
}

/// Serve a mutable body, rewritten for named endpoints.
pub(super) async fn serve_index(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    rewrite: Option<IndexKind>,
    body: Vec<u8>,
    content_type: Option<&str>,
    from_store: bool,
) -> io::Result<()> {
    let content_type = content_type.unwrap_or("application/octet-stream");
    let body = match rewrite.filter(|_| req.named) {
        Some(kind) => ecosystems::rewrite(kind, &body, &req.proxy_host),
        _ => body,
    };
    let result = if from_store { "HIT" } else { "MISS" };
    let head = format!(
        "HTTP/1.1 200 OK\r\nX-Soldr-Cache: {result}\r\nContent-Length: {}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await?;
    if !req.head_only {
        socket.write_all(&body).await?;
        let served = body.len() as u64;
        inner.stats.account(
            req.label(),
            RouteBytes {
                served,
                saved: if from_store { served } else { 0 },
                ..RouteBytes::default()
            },
        );
    }
    socket.shutdown().await
}

//! Responses for the proxy's mutable index routes.

use std::io;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use super::{ecosystems, store, IndexKind, Inner, Req, Route, RouteBytes};

pub(super) async fn serve_cached_index(
    inner: &Inner,
    socket: &mut TcpStream,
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
    socket: &mut TcpStream,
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
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n",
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

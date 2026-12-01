//! Upstream download redirects and uncached response streaming.

use std::io;
use std::sync::atomic::Ordering;

use kernal_api::http::Response;
use url::Url;

use super::{
    header_str, note_status, reason, respond_status, store, DownloadSocket, Inner, Req, RouteBytes,
};
use crate::fetch::stream_download::{get_request, next_asset_chunk, MAX_REDIRECT_HOPS};

pub(super) fn signed_url(url: &Url) -> bool {
    url.query_pairs().any(|(name, _)| {
        let name = name.to_ascii_lowercase();
        matches!(
            name.as_str(),
            "sig" | "signature" | "token" | "auth" | "awsaccesskeyid" | "key-pair-id"
        ) || name.ends_with("_token")
            || name.ends_with("-token")
            || name.starts_with("x-amz-")
            || name.starts_with("x-goog-")
    })
}

pub(super) async fn upstream_get(
    inner: &Inner,
    url: &str,
    mut extra: &[(&'static str, &str)],
) -> io::Result<(Response, bool)> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid proxy upstream URL or redirect",
        )
    };
    let mut url = Url::parse(url).map_err(|_| invalid())?;
    let mut signed = false;
    // Inspect every hop before any response can enter the cache.
    for hop in 0..=MAX_REDIRECT_HOPS {
        signed |= signed_url(&url);
        let mut request =
            get_request(&inner.download_client, url.as_str()).header("accept-encoding", "identity");
        for (name, value) in extra {
            request = request.header(name, *value);
        }
        let response = request.execute(url.as_str(), &[]).await?;
        let Some(location) = header_str(&response, "location")
            .filter(|_| matches!(response.status(), 301..=303 | 307..=308))
        else {
            return Ok((response, signed));
        };
        let next = url.join(location).map_err(|_| invalid())?;
        if hop == MAX_REDIRECT_HOPS
            || !matches!(next.scheme(), "http" | "https")
            || (url.scheme() == "https" && next.scheme() != "https")
            || !next.username().is_empty()
            || next.password().is_some()
        {
            return Err(invalid());
        }
        if url.origin() != next.origin() {
            extra = &[];
        }
        url = next;
    }
    Err(invalid())
}

pub(super) async fn revalidate_index(
    inner: &Inner,
    req: &Req<'_>,
    cached: Option<&store::MutableEntry>,
) -> io::Result<(Response, bool)> {
    let mut conditional = req.accept_header();
    if let Some(entry) = cached {
        inner.stats.revalidations.fetch_add(1, Ordering::Relaxed);
        if let Some(etag) = &entry.etag {
            conditional.push(("if-none-match", etag.as_str()));
        }
        if let Some(modified) = &entry.last_modified {
            conditional.push(("if-modified-since", modified.as_str()));
        }
    }
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    upstream_get(inner, &req.url, &conditional).await
}

/// Relay an upstream response without storing it.
pub(super) async fn passthrough(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    range: Option<&str>,
) -> io::Result<()> {
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let mut extra = req.accept_header();
    extra.extend(range.map(|range| ("range", range)));
    extra.extend(
        req.bypass_headers
            .iter()
            .map(|(name, value)| (*name, value.as_str())),
    );
    let Ok((response, signed)) = upstream_get(inner, &req.url, &extra).await else {
        return respond_status(socket, 502).await;
    };
    if signed || req.private.load(Ordering::Relaxed) {
        req.private.store(true, Ordering::Relaxed);
    } else {
        note_status(req, response.status());
    }
    relay_response(inner, socket, req, response).await
}

pub(super) async fn relay_private_redirect(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    response: Response,
) -> io::Result<()> {
    req.private.store(true, Ordering::Relaxed);
    inner.stats.passthrough.fetch_add(1, Ordering::Relaxed);
    inner.stats.request(req.label(), false, "credentials");
    relay_response(inner, socket, req, response).await
}

async fn relay_response(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    mut response: Response,
) -> io::Result<()> {
    let status = response.status();
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nConnection: close\r\n",
        reason(status)
    );
    if let Some(length) = response.content_length() {
        head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    for name in [
        "content-type",
        "content-range",
        "accept-ranges",
        "etag",
        "last-modified",
    ] {
        if let Some(value) = header_str(&response, name) {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;
    let mut relayed = 0u64;
    if !req.head_only {
        while let Some(chunk) = next_asset_chunk(&mut response).await? {
            socket.write_all(chunk.as_ref()).await?;
            relayed += chunk.as_ref().len() as u64;
        }
    }
    inner.stats.account(
        req.label(),
        RouteBytes {
            served: relayed,
            upstream: relayed,
            ..RouteBytes::default()
        },
    );
    socket.shutdown().await
}

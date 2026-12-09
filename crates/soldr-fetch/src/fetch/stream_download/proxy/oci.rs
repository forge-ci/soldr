//! Pull-only OCI distribution endpoints backed by the download proxy's CAS.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use kernal_api::http::Response;
use kernal_api::rt::tokio::io::AsyncWriteExt;
use kernal_api::rt::tokio::net::TcpStream;

use super::{
    blob_path, get_request, header_str, is_sha256_hex, next_asset_chunk, origin_url, read_body,
    reason, respond_status, send_body, store, Head, Inner, RouteBytes, Sha256Hasher,
    MAX_MUTABLE_BYTES,
};
use crate::fetch::stream_download::head_request;

#[path = "oci/hosts.rs"]
pub(super) mod hosts;

const HUB: &str = "registry-1.docker.io";
const TTL: Duration = Duration::from_secs(60);

struct Pull<'a> {
    host: &'a str,
    repository: &'a str,
    kind: &'a str,
    reference: &'a str,
}

impl Pull<'_> {
    fn path(&self, reference: &str) -> String {
        format!("/v2/{}/{}/{reference}", self.repository, self.kind)
    }

    fn digest(&self) -> Option<&str> {
        self.reference.strip_prefix("sha256:")
    }

    fn cache_key(&self, url: &str, head: &Head) -> String {
        // Digest requests are independent of Accept. Tags can negotiate an
        // index or manifest format, and those representations have different digests.
        match self.digest() {
            Some(_) => format!("oci:{url}"),
            None => format!("oci:{url}|accept={}", head.header("accept").unwrap_or("")),
        }
    }
}

fn registry(host: &str) -> Option<&str> {
    match host {
        "docker.io" | HUB => Some(HUB),
        "ghcr.io" | "quay.io" | "mcr.microsoft.com" | "public.ecr.aws" => Some(host),
        _ => None,
    }
}

pub(super) fn is_target(target: &str) -> bool {
    target.starts_with("/v2/") || target.starts_with("/oci/")
}

fn registry_target(target: &str) -> Option<(&str, &str)> {
    let (target, query) = target.split_once('?').unwrap_or((target, ""));
    let (host, path) = match target.strip_prefix("/oci/") {
        Some(rest) => rest.split_once('/')?,
        None => (HUB, target.strip_prefix('/')?),
    };
    let host = registry(host)?;
    if !query.is_empty() && query.strip_prefix("ns=").and_then(registry) != Some(host) {
        return None;
    }
    Some((host, path.strip_prefix("v2/")?))
}

fn parse_pull<'a>(host: &'a str, path: &'a str) -> Option<Pull<'a>> {
    let (prefix, reference) = path.rsplit_once('/')?;
    let (repository, kind) = prefix.rsplit_once('/')?;
    let valid_repository = repository.len() <= 255
        && repository.split('/').all(|component| {
            component.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && component.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && component.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
        });
    let valid_reference = match reference.strip_prefix("sha256:") {
        Some(digest) => is_sha256_hex(digest),
        None => {
            kind == "manifests"
                && reference.len() <= 128
                && reference.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                && reference
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        }
    };
    (valid_repository && valid_reference && matches!(kind, "manifests" | "blobs")).then_some(Pull {
        host,
        repository,
        kind,
        reference,
    })
}

pub(super) async fn handle(inner: &Inner, socket: &mut TcpStream, head: &Head) -> io::Result<()> {
    let Some((host, path)) = registry_target(&head.target) else {
        return respond_status(socket, 400).await;
    };
    let credentialed = head.header("authorization").is_some() || head.header("cookie").is_some();
    let head_only = head.method == "HEAD";
    if path.is_empty() {
        // Docker's mirror discovery can proceed anonymously. Per-repository
        // challenges are handled on pull requests, after the scope is known.
        if host == HUB && !credentialed {
            send_head(socket, 200, Some(0), &[]).await?;
            return socket.shutdown().await;
        }
        let response = upstream(
            inner,
            &origin_url(inner, host, "/v2/"),
            head,
            head_only,
            None,
            None,
        )
        .await;
        return relay(inner, socket, head_only, response).await;
    }
    let Some(pull) = parse_pull(host, path) else {
        return respond_status(socket, 400).await;
    };
    let url = origin_url(inner, pull.host, &pull.path(pull.reference));
    if credentialed
        || [
            "range",
            "if-match",
            "if-none-match",
            "if-modified-since",
            "if-unmodified-since",
        ]
        .iter()
        .any(|name| head.header(name).is_some())
    {
        let anonymous_pull = (!credentialed).then_some(&pull);
        let response = upstream(inner, &url, head, head_only, anonymous_pull, None).await;
        return relay(inner, socket, head_only, response).await;
    }

    let key = pull.cache_key(&url, head);
    if pull.kind == "blobs" {
        blob(inner, socket, head, &pull, &url, &key).await
    } else {
        manifest(inner, socket, head, &pull, &url, &key).await
    }
}

async fn upstream(
    inner: &Inner,
    url: &str,
    head: &Head,
    head_only: bool,
    anonymous_pull: Option<&Pull<'_>>,
    etag: Option<&str>,
) -> io::Result<Response> {
    let mut request = if head_only {
        head_request(&inner.client, url)
    } else {
        get_request(&inner.client, url)
    }
    .header("accept-encoding", "identity");
    for name in [
        "accept",
        "authorization",
        "cookie",
        "range",
        "if-range",
        "if-match",
        "if-none-match",
        "if-modified-since",
        "if-unmodified-since",
    ] {
        if let Some(value) = head.header(name) {
            request = request.header(name, value);
        }
    }
    if let Some(etag) = etag {
        request = request.header("if-none-match", etag);
    }
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let response = request.execute(url, &[]).await?;
    let Some(pull) = anonymous_pull.filter(|_| bearer_challenge(&response)) else {
        return Ok(response);
    };
    let Some(token) = anonymous_token(inner, pull).await else {
        return Ok(response);
    };
    request.bearer_auth(&token).execute(url, &[]).await
}

fn bearer_challenge(response: &Response) -> bool {
    response.status() == 401
        && header_str(response, "www-authenticate")
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("bearer "))
}

async fn anonymous_token(inner: &Inner, pull: &Pull<'_>) -> Option<String> {
    // The token authority and pull scope are fixed by the route. Client
    // credentials and upstream-provided token URLs are never used here.
    let (authority, endpoint, service) = match pull.host {
        HUB => ("auth.docker.io", "/token", "registry.docker.io"),
        "ghcr.io" => ("ghcr.io", "/token", "ghcr.io"),
        "public.ecr.aws" => ("public.ecr.aws", "/token/", "public.ecr.aws"),
        _ => return None,
    };
    let repository = pull.repository;
    let path = format!("{endpoint}?service={service}&scope=repository:{repository}:pull");
    let url = origin_url(inner, authority, &path);
    let mut response = get_request(&inner.client, &url)
        .execute(&url, &[])
        .await
        .ok()?;
    if response.status() != 200 {
        return None;
    }
    let bytes = read_body(&mut response, 64 << 10).await.ok()?;
    let body: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    body.get("token")
        .or_else(|| body.get("access_token"))?
        .as_str()
        .map(str::to_owned)
}

async fn blob(
    inner: &Inner,
    socket: &mut TcpStream,
    head: &Head,
    pull: &Pull<'_>,
    url: &str,
    key: &str,
) -> io::Result<()> {
    let head_only = head.method == "HEAD";
    let digest = pull.digest().expect("validated blob digest");
    let path = blob_path(&inner.store, digest);
    // Authorize by repository before allowing a lookup in the shared CAS.
    if store::index_lookup(&inner.store, key).as_deref() == Some(digest) {
        if let Ok(file) = File::open(&path) {
            return cached_file(inner, socket, head_only, file, &path, digest, None).await;
        }
    }
    let response = upstream(inner, url, head, head_only, Some(pull), None).await;
    let mut response = match response {
        Ok(response) if !head_only && response.status() == 200 => response,
        response => return relay(inner, socket, head_only, response).await,
    };
    let Ok((file, size, verified)) = fill_blob(inner, &mut response, &path, digest, key).await
    else {
        return respond_status(socket, 502).await;
    };
    if !verified {
        return reject(inner, socket).await;
    }
    let digest = format!("sha256:{digest}");
    send_head(
        socket,
        200,
        Some(size),
        &[
            ("docker-content-digest", &digest),
            ("content-type", "application/octet-stream"),
        ],
    )
    .await?;
    send_body(socket, file, size).await?;
    account(inner, size, size, 0);
    socket.shutdown().await
}

async fn fill_blob(
    inner: &Inner,
    response: &mut Response,
    path: &Path,
    digest: &str,
    key: &str,
) -> io::Result<(File, u64, bool)> {
    let temp = kernal_api::fs::TemporaryFile::new_in(inner.store.join("tmp"))
        .or_else(|_| kernal_api::fs::TemporaryFile::new())?;
    let mut output = kernal_api::rt::tokio::fs::File::from_std(temp.reopen()?);
    let mut hash = Sha256Hasher::new();
    let mut size = 0;
    while let Some(chunk) = next_asset_chunk(response).await? {
        hash.update(chunk.as_ref());
        output.write_all(chunk.as_ref()).await?;
        size += chunk.as_ref().len() as u64;
    }
    output.flush().await?;
    drop(output);
    let file = temp.reopen()?;
    let verified = hash.finalize().to_hex() == digest;
    if verified {
        let store_dir = inner.store.clone();
        let path = path.to_path_buf();
        let key = key.to_owned();
        let digest = digest.to_owned();
        kernal_api::rt::tokio::task::spawn_blocking(move || {
            fs::create_dir_all(path.parent().unwrap_or(&store_dir))?;
            store::persist(temp, &path)?;
            store::index_record(&store_dir, &key, &digest)
        })
        .await
        .ok();
    }
    Ok((file, size, verified))
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
struct Manifest {
    digest: String,
    content_type: Option<String>,
    etag: Option<String>,
}

fn metadata_path(store: &Path, key: &str) -> PathBuf {
    store.join("oci").join(store::sha256_hex(key.as_bytes()))
}

fn load_manifest(store: &Path, key: &str) -> Option<(Manifest, PathBuf, File, File)> {
    let meta = File::options()
        .read(true)
        .write(true)
        .open(metadata_path(store, key))
        .ok()?;
    let stored: Manifest = serde_json::from_reader(&meta).ok()?;
    if !is_sha256_hex(&stored.digest) {
        return None;
    }
    let path = blob_path(store, &stored.digest);
    let file = File::open(&path).ok()?;
    Some((stored, path, file, meta))
}

async fn manifest(
    inner: &Inner,
    socket: &mut TcpStream,
    head: &Head,
    pull: &Pull<'_>,
    url: &str,
    key: &str,
) -> io::Result<()> {
    let head_only = head.method == "HEAD";
    let cached = load_manifest(&inner.store, key);
    let upstream_head = head_only && cached.is_none();
    let response = match cached {
        Some((stored, path, file, meta)) => {
            let fresh = meta
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|time| time.elapsed().is_ok_and(|age| age < TTL));
            let refresh = if fresh || pull.digest().is_some() {
                None
            } else {
                Some(upstream(inner, url, head, false, Some(pull), stored.etag.as_deref()).await)
            };
            match refresh {
                Some(response) if !response.as_ref().is_ok_and(|res| res.status() == 304) => {
                    response
                }
                validated => {
                    if validated.is_some() {
                        // Refresh the file we read. A concurrent tag move may
                        // already have replaced the mapping with a new file.
                        let _ = meta.set_modified(SystemTime::now());
                    }
                    return cached_file(
                        inner,
                        socket,
                        head_only,
                        file,
                        &path,
                        &stored.digest,
                        Some(&stored),
                    )
                    .await;
                }
            }
        }
        None => upstream(inner, url, head, upstream_head, Some(pull), None).await,
    };
    match response {
        Ok(response) if !upstream_head && response.status() == 200 => {
            fill_manifest(inner, socket, head_only, pull, key, response).await
        }
        response => relay(inner, socket, head_only, response).await,
    }
}

fn save_metadata(store: &Path, key: &str, manifest: &Manifest) {
    if let Ok(data) = serde_json::to_vec(manifest) {
        let _ = store::write_atomic(store, &metadata_path(store, key), &data);
    }
}

async fn fill_manifest(
    inner: &Inner,
    socket: &mut TcpStream,
    head_only: bool,
    pull: &Pull<'_>,
    key: &str,
    mut response: Response,
) -> io::Result<()> {
    let body = match read_body(&mut response, MAX_MUTABLE_BYTES).await {
        Ok(body) => body,
        Err(_) => return respond_status(socket, 502).await,
    };
    let digest = store::sha256_hex(&body);
    let digest_header = format!("sha256:{digest}");
    if pull.digest().is_some_and(|expected| expected != digest)
        || header_str(&response, "docker-content-digest")
            .is_some_and(|declared| declared != digest_header)
    {
        return reject(inner, socket).await;
    }
    let stored = Manifest {
        digest,
        content_type: header_str(&response, "content-type").map(str::to_owned),
        etag: header_str(&response, "etag").map(str::to_owned),
    };
    let path = blob_path(&inner.store, &stored.digest);
    let store_dir = inner.store.clone();
    let digest_url = origin_url(inner, pull.host, &pull.path(&digest_header));
    let tag_key = pull.digest().is_none().then(|| key.to_owned());
    let metadata = stored.clone();
    let body = kernal_api::rt::tokio::task::spawn_blocking(move || {
        if path.is_file() || store::write_atomic(&store_dir, &path, &body).is_ok() {
            save_metadata(&store_dir, &format!("oci:{digest_url}"), &metadata);
            if let Some(key) = tag_key {
                save_metadata(&store_dir, &key, &metadata);
            }
        }
        body
    })
    .await?;
    let size = body.len() as u64;
    send_head(
        socket,
        200,
        Some(size),
        &representation_headers(&digest_header, Some(&stored)),
    )
    .await?;
    if !head_only {
        socket.write_all(&body).await?;
    }
    account(inner, if head_only { 0 } else { size }, size, 0);
    socket.shutdown().await
}

fn representation_headers<'a>(
    digest: &'a str,
    manifest: Option<&'a Manifest>,
) -> Vec<(&'static str, &'a str)> {
    let content_type = manifest
        .and_then(|item| item.content_type.as_deref())
        .unwrap_or("application/octet-stream");
    let mut headers = vec![
        ("docker-content-digest", digest),
        ("content-type", content_type),
    ];
    if let Some(etag) = manifest.and_then(|item| item.etag.as_deref()) {
        headers.push(("etag", etag));
    }
    headers
}

async fn cached_file(
    inner: &Inner,
    socket: &mut TcpStream,
    head_only: bool,
    file: File,
    path: &Path,
    digest: &str,
    manifest: Option<&Manifest>,
) -> io::Result<()> {
    let length = file.metadata()?.len();
    let digest = format!("sha256:{digest}");
    store::touch(path);
    inner.stats.hits.fetch_add(1, Ordering::Relaxed);
    send_head(
        socket,
        200,
        Some(length),
        &representation_headers(&digest, manifest),
    )
    .await?;
    if !head_only {
        send_body(socket, file, length).await?;
        account(inner, length, 0, length);
    }
    socket.shutdown().await
}

async fn reject(inner: &Inner, socket: &mut TcpStream) -> io::Result<()> {
    inner.stats.verify_failed.fetch_add(1, Ordering::Relaxed);
    respond_status(socket, 502).await
}

async fn relay(
    inner: &Inner,
    socket: &mut TcpStream,
    head_only: bool,
    response: io::Result<Response>,
) -> io::Result<()> {
    let Ok(mut response) = response else {
        return respond_status(socket, 502).await;
    };
    inner.stats.passthrough.fetch_add(1, Ordering::Relaxed);
    let headers: Vec<_> = [
        "www-authenticate",
        "content-type",
        "content-range",
        "accept-ranges",
        "content-encoding",
        "docker-content-digest",
        "etag",
        "last-modified",
        "retry-after",
    ]
    .into_iter()
    .filter_map(|name| header_str(&response, name).map(|value| (name, value)))
    .collect();
    send_head(
        socket,
        response.status(),
        response.content_length(),
        &headers,
    )
    .await?;
    if !head_only {
        let mut bytes = 0;
        while let Some(chunk) = next_asset_chunk(&mut response).await? {
            socket.write_all(chunk.as_ref()).await?;
            bytes += chunk.as_ref().len() as u64;
        }
        account(inner, bytes, bytes, 0);
    }
    socket.shutdown().await
}

async fn send_head(
    socket: &mut TcpStream,
    status: u16,
    length: Option<u64>,
    headers: &[(&str, &str)],
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {}\r\nConnection: close\r\nDocker-Distribution-Api-Version: registry/2.0\r\n", reason(status));
    if let Some(length) = length {
        head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await
}

fn account(inner: &Inner, served: u64, upstream: u64, saved: u64) {
    inner.stats.account(
        "oci",
        RouteBytes {
            served,
            upstream,
            saved,
            ..RouteBytes::default()
        },
    );
}

#[cfg(test)]
#[path = "oci/tests.rs"]
mod tests;

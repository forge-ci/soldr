use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use kernal_api::rt::tokio::sync::OnceCell;
use kernal_api::{hash::Sha256Hasher, http::Response};

use super::ecosystems::{Expect, Sha512};
use super::store::blob_path;
use super::{
    go_sum, next_asset_chunk, note_status, quota, relay_private_redirect, respond_status,
    safe_asset_url, store, upstream_get, DownloadSocket, Inner, Req, RouteBytes,
};

const MAX_BLOB_BYTES: u64 = 4 << 30;

#[derive(Clone)]
pub(super) enum VerifiedBlob {
    Stored(String),
    PrivateRedirect,
    Temporary(Arc<kernal_api::fs::TemporaryFile>),
}

#[derive(Clone, Copy)]
enum BlobSource {
    Hit,
    Stored,
    Temporary,
}

pub(super) type Fetch = Arc<OnceCell<Result<VerifiedBlob, u16>>>;

pub(super) async fn serve_digest(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    expect: &Expect,
    index: bool,
    peer_authority: bool,
) -> io::Result<()> {
    let go_key = matches!(expect, Expect::GoH1 { .. })
        .then(|| format!("go-sum|{}|{}", req.url, expect.encode()));
    let stored_digest = match expect {
        Expect::Sha256(digest) => Some(digest.clone()),
        Expect::GoH1 { .. } => go_key
            .as_deref()
            .filter(|_| req.cache_available)
            .and_then(|key| store::index_lookup(&req.cache, key)),
        Expect::Sha512(_) => None,
    };
    if let Some(digest) = stored_digest {
        let blob = blob_path(&req.cache, &digest);
        if let Some(file) = req.cache_available.then(|| open_blob(&blob)).flatten() {
            inner.stats.hits.fetch_add(1, Ordering::Relaxed);
            store::touch(&blob);
            record_indexes(req, &digest, index, None).await;
            inner.stats.request(req.label(), true, "blob");
            return serve_file(inner, socket, req, file, BlobSource::Hit).await;
        }
    }
    let key = (
        req.tier().to_owned(),
        go_key.clone().unwrap_or_else(|| expect.encode()),
    );
    let mut private_response = None;
    let outcome = loop {
        let cell = Arc::clone(inner.inflight.lock().entry(key.clone()).or_default());
        let outcome = cell
            .get_or_init(|| {
                fetch_verified(inner, req, expect, peer_authority, &mut private_response)
            })
            .await
            .clone();
        {
            let mut inflight = inner.inflight.lock();
            if inflight
                .get(&key)
                .is_some_and(|entry| Arc::ptr_eq(entry, &cell))
            {
                inflight.remove(&key);
            }
        }
        // The caller that followed the redirect owns the private response.
        if !matches!(outcome, Ok(VerifiedBlob::PrivateRedirect)) {
            break outcome;
        }
        if let Some(response) = private_response.take() {
            return relay_private_redirect(inner, socket, req, response).await;
        }
    };
    let reason = if outcome.is_ok() {
        "upstream"
    } else {
        "verification_or_upstream_error"
    };
    inner.stats.request(req.label(), false, reason);
    match outcome {
        Ok(VerifiedBlob::PrivateRedirect) => unreachable!(),
        Ok(VerifiedBlob::Stored(digest)) => {
            if let Some(file) = open_blob(&blob_path(&req.cache, &digest)) {
                record_indexes(req, &digest, index, go_key.as_deref()).await;
                return serve_file(inner, socket, req, file, BlobSource::Stored).await;
            }
            // The blob may disappear on a broken store after persistence.
            // Re-verify from the origin into a system spool in that case.
            let req = Req {
                cache_available: false,
                ..req.clone()
            };
            match fetch_and_store(inner, &req, expect, &mut private_response).await {
                Ok(VerifiedBlob::PrivateRedirect) => {
                    let response = private_response.expect("private redirect response");
                    relay_private_redirect(inner, socket, &req, response).await
                }
                Ok(VerifiedBlob::Temporary(temp)) => {
                    serve_temporary(inner, socket, &req, &temp).await
                }
                Ok(VerifiedBlob::Stored(_)) => unreachable!("cache disabled"),
                Err(status) => respond_status(socket, status).await,
            }
        }
        Ok(VerifiedBlob::Temporary(temp)) => serve_temporary(inner, socket, req, &temp).await,
        Err(status) => respond_status(socket, status).await,
    }
}

async fn record_indexes(req: &Req<'_>, digest: &str, index: bool, go_key: Option<&str>) {
    if index {
        let _ = store::index_record_async(&req.cache, &req.url, digest).await;
    }
    if let Some(key) = go_key {
        let _ = store::index_record_async(&req.cache, key, digest).await;
    }
}

async fn serve_temporary(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    temp: &kernal_api::fs::TemporaryFile,
) -> io::Result<()> {
    let file = temp.reopen()?;
    let length = file.metadata()?.len();
    serve_file(inner, socket, req, (file, length), BlobSource::Temporary).await
}

async fn fetch_verified(
    inner: &Inner,
    req: &Req<'_>,
    expect: &Expect,
    peer_authority: bool,
    private_response: &mut Option<Response>,
) -> Result<VerifiedBlob, u16> {
    let (Some(peer), Expect::Sha256(digest)) = (&inner.peer, expect) else {
        return fetch_and_store(inner, req, expect, private_response).await;
    };
    if !peer_authority || req.cache != inner.store || !req.cache_available {
        return fetch_and_store(inner, req, expect, private_response).await;
    }

    let dir = req.cache.join("tmp");
    let first_byte = kernal_api::rt::tokio::sync::Notify::new();
    let peer_fetch = peer.fetch(inner, digest, &dir, MAX_BLOB_BYTES, &first_byte);
    kernal_api::rt::tokio::pin!(peer_fetch);
    let peer_result = kernal_api::rt::tokio::select! {
        biased;
        result = &mut peer_fetch => result,
        _ = first_byte.notified() => (&mut peer_fetch).await,
        _ = kernal_api::rt::tokio::time::sleep(peer.hedge_delay()) => {
            let upstream = fetch_and_store(inner, req, expect, private_response);
            kernal_api::rt::tokio::pin!(upstream);
            kernal_api::rt::tokio::select! {
                result = &mut peer_fetch => {
                    if result.is_none() {
                        return upstream.await;
                    }
                    result
                }
                result = &mut upstream => {
                    if result.is_ok() {
                        inner.stats.peer_hedge_wins.fetch_add(1, Ordering::Relaxed);
                        return result;
                    }
                    let peer_result = peer_fetch.await;
                    if peer_result.is_none() {
                        return result;
                    }
                    peer_result
                }
            }
        }
    };
    if let Some((temp, length, publish)) = peer_result {
        inner.stats.peer_hits.fetch_add(1, Ordering::Relaxed);
        inner.stats.peer_bytes.fetch_add(length, Ordering::Relaxed);
        return publish_verified(inner, req, temp, digest.to_owned(), length, publish).await;
    }
    fetch_and_store(inner, req, expect, private_response).await
}

/// One upstream GET into a temp file, renamed to its sha256 blob only when
/// it matches `expect`. Returns the blob's sha256.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
async fn fetch_and_store(
    inner: &Inner,
    req: &Req<'_>,
    expect: &Expect,
    private_response: &mut Option<Response>,
) -> Result<VerifiedBlob, u16> {
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let (mut response, signed) = upstream_get(inner, &req.url, &[])
        .await
        .map_err(|_| 502u16)?;
    if signed {
        *private_response = Some(response);
        return Ok(VerifiedBlob::PrivateRedirect);
    }
    match response.status() {
        200 => {}
        status @ (404 | 410) => {
            note_status(req, status).await;
            return Err(status);
        }
        _ => return Err(502),
    }
    let max_bytes = match expect {
        Expect::GoH1 {
            module_file: true, ..
        } => go_sum::MAX_MOD_BYTES,
        Expect::GoH1 { .. } => go_sum::MAX_ZIP_BYTES,
        _ => MAX_BLOB_BYTES,
    };
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        return Err(502);
    }
    let cache_temp = req
        .cache_available
        .then(|| kernal_api::fs::TemporaryFile::new_in(req.cache.join("tmp")).ok())
        .flatten();
    let mut publish = cache_temp.is_some();
    let mut temp = cache_temp
        .map_or_else(kernal_api::fs::TemporaryFile::new, Ok)
        .map_err(|_| 502u16)?;
    let mut hasher = Sha256Hasher::new();
    let mut sha512 = Sha512::default();
    let mut upstream = 0u64;
    while let Some(chunk) = next_asset_chunk(&mut response).await.map_err(|_| 502u16)? {
        let chunk_size = chunk.as_ref().len() as u64;
        if chunk_size > max_bytes - upstream {
            return Err(502);
        }
        hasher.update(chunk.as_ref());
        if matches!(expect, Expect::Sha512(_)) {
            sha512.update(chunk.as_ref());
        }
        if let Err(error) = io::Write::write_all(&mut temp, chunk.as_ref()) {
            if !publish {
                eprintln!("soldr proxy: verified download spool failed: {error}");
                return Err(502);
            }
            temp = store::move_spool(&temp, upstream, chunk.as_ref()).map_err(|_| 502u16)?;
            publish = false;
        }
        upstream += chunk_size;
    }
    inner.stats.account(
        req.label(),
        RouteBytes {
            upstream,
            ..RouteBytes::default()
        },
    );
    let digest = hasher.finalize().to_hex();
    let verified = matches_expectation(expect, &digest, sha512, &temp).await?;
    if !verified {
        inner.stats.verify_failed.fetch_add(1, Ordering::Relaxed);
        eprintln!(
            "soldr proxy: {} failed {} verification; not stored",
            safe_asset_url(&req.url),
            expect.encode().split(' ').next().unwrap_or_default()
        );
        return Err(502);
    }
    publish_verified(inner, req, temp, digest, upstream, publish).await
}

async fn publish_verified(
    inner: &Inner,
    req: &Req<'_>,
    temp: kernal_api::fs::TemporaryFile,
    digest: String,
    length: u64,
    publish: bool,
) -> Result<VerifiedBlob, u16> {
    let blob = blob_path(&req.cache, &digest);
    if !publish || std::fs::create_dir_all(blob.parent().unwrap_or(&req.cache)).is_err() {
        return Ok(VerifiedBlob::Temporary(Arc::new(temp)));
    }
    if let Some(&max_bytes) = inner.routes.quotas.tiers.get(req.tier()) {
        quota::warn_overage(req.tier(), length, max_bytes);
    }
    let fallback = persist_verified(temp, blob).await.map_err(|_| 502_u16)?;
    if let Some(temp) = fallback {
        return Ok(VerifiedBlob::Temporary(Arc::new(temp)));
    }
    if let Some(worker) = &inner.trees {
        worker.enqueue(&req.cache, &digest);
    }
    Ok(VerifiedBlob::Stored(digest))
}

// Keep the spool as a verified response when the store cannot publish it.
async fn persist_verified(
    temp: kernal_api::fs::TemporaryFile,
    blob: PathBuf,
) -> io::Result<Option<kernal_api::fs::TemporaryFile>> {
    kernal_api::rt::tokio::task::spawn_blocking(move || {
        if soldr_platform::durability::sync_before_publish(temp.as_file()).is_err() {
            return Some(temp);
        }
        match temp.persist(&blob) {
            Ok(_) => {
                soldr_platform::durability::record_published(&blob);
                None
            }
            Err(error) => Some(error.file),
        }
    })
    .await
    .map_err(io::Error::other)
}

async fn matches_expectation(
    expect: &Expect,
    digest: &str,
    sha512: Sha512,
    temp: &kernal_api::fs::TemporaryFile,
) -> Result<bool, u16> {
    Ok(match expect {
        Expect::Sha256(expected) => expected == digest,
        Expect::Sha512(expected) => *expected == sha512.finalize_base64(),
        Expect::GoH1 {
            digest,
            module_file,
        } => {
            let file = temp.reopen().map_err(|_| 502u16)?;
            let module_file = *module_file;
            kernal_api::rt::tokio::task::spawn_blocking(move || go_sum::hash(file, module_file))
                .await
                .is_ok_and(|hash| hash.is_ok_and(|hash| hash == *digest))
        }
    })
}

fn open_blob(path: &Path) -> Option<(std::fs::File, u64)> {
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    meta.is_file().then_some((file, meta.len()))
}

async fn serve_file(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    (file, length): (std::fs::File, u64),
    source: BlobSource,
) -> io::Result<()> {
    let hit = matches!(source, BlobSource::Hit);
    let result = if hit { "HIT" } else { "MISS" };
    let stored = if matches!(source, BlobSource::Stored) {
        "X-Soldr-Blob-Stored: 1\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nX-Soldr-Cache: {result}\r\n{stored}Content-Length: {length}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n"
    );
    socket.write_all(head.as_bytes()).await?;
    if !req.head_only {
        send_body(socket, file, length).await?;
        inner.stats.account(
            req.label(),
            RouteBytes {
                served: length,
                saved: if hit { length } else { 0 },
                ..RouteBytes::default()
            },
        );
    }
    socket.shutdown().await
}

/// `sendfile(2)` where the host has it, a buffered copy elsewhere.
pub(super) async fn send_body(
    socket: &mut impl DownloadSocket,
    file: std::fs::File,
    length: u64,
) -> io::Result<()> {
    if let Some(plain) = socket.plain() {
        if crate::platform::fs::sendfile::send_file(plain, &file, length).await? {
            return Ok(());
        }
    }
    let mut file = kernal_api::rt::tokio::fs::File::from_std(file);
    kernal_api::rt::tokio::io::copy(&mut file, socket)
        .await
        .map(|_| ())
}

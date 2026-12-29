use url::Url;

/// Derive an archive identity only from a recognized immutable storage URL.
/// Credentials are used by the downloader and never stored as index keys.
fn archive_resource(signed_url: &str) -> Option<Url> {
    if signed_url.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    let mut resource = Url::parse(signed_url).ok()?;
    if resource.scheme() != "https"
        || !resource.host_str()?.ends_with(".blob.core.windows.net")
        || resource.port().is_some()
        || !resource.username().is_empty()
        || resource.password().is_some()
        || resource.fragment().is_some()
    {
        return None;
    }

    let mut generation = None;
    for (name, value) in resource.query_pairs() {
        match name.as_ref() {
            "snapshot" | "versionid" if generation.is_none() && !value.is_empty() => {
                generation = Some((name.into_owned(), value.into_owned()));
            }
            "sv" | "ss" | "srt" | "sp" | "st" | "se" | "spr" | "sip" | "sig" | "sr" | "si"
            | "skoid" | "sktid" | "skt" | "ske" | "sks" | "skv" | "saoid" | "suoid" | "scid" => {}
            _ => return None,
        }
    }
    resource.set_query(None);
    if let Some((key, value)) = generation {
        resource.query_pairs_mut().append_pair(&key, &value);
    }
    Some(resource)
}

use super::*;
use crate::fetch::stream_download::head_request;

#[path = "actions_origin_async_fill.rs"]
mod async_fill;
#[path = "actions_origin_download.rs"]
mod download;
#[path = "actions_origin_grants.rs"]
mod grants;
#[path = "actions_origin_pending_route.rs"]
mod pending_route;
#[path = "actions_origin_ranges.rs"]
mod ranges;
#[path = "actions_origin_response_mode.rs"]
mod response_mode;

static PENDING: std::sync::LazyLock<crate::platform::sync::Mutex<grants::Grants>> =
    std::sync::LazyLock::new(|| {
        crate::platform::sync::Mutex::new(grants::Grants::new(8 << 30, 256))
    });

pub(super) const ROUTE: &str = "actions-cache-origin-archive";
const MAX_ARCHIVE: u64 = 4 << 30;
static FILLS: [kernal_api::rt::tokio::sync::Semaphore; 64] =
    [const { kernal_api::rt::tokio::sync::Semaphore::const_new(1) }; 64];
static ACTIVE: kernal_api::rt::tokio::sync::Semaphore =
    kernal_api::rt::tokio::sync::Semaphore::const_new(2);

#[cfg(not(test))]
const READTHROUGH_MIN_BYTES: u64 = 128 << 20;
#[cfg(test)]
const READTHROUGH_MIN_BYTES: u64 = 24 << 20;

pub(super) async fn replace_url(
    inner: &Inner,
    job: &Job,
    id: &str,
    body: &[u8],
    artifact_name: Option<&str>,
    request: Option<&CacheRequest>,
) -> Option<Value> {
    let is_artifact = artifact_name.is_some();
    let mut message: Value = serde_json::from_slice(body).ok()?;
    let field = if is_artifact {
        if message.get("signed_url").is_some() {
            "signed_url"
        } else {
            "signedUrl"
        }
    } else {
        if !message.get("ok")?.as_bool()? {
            return None;
        }
        if message.get("signedDownloadUrl").is_some() {
            "signedDownloadUrl"
        } else {
            "signed_download_url"
        }
    };
    let grant = message.get(field)?.as_str()?;
    let resource = archive_resource(grant)?;
    if is_artifact && !resource.path().ends_with(".zip") {
        return None;
    }
    let fixture_url;
    let download_url = if let Some(upstream) = inner.upstream.as_ref().filter(|_| cfg!(test)) {
        let parsed = Url::parse(grant).ok()?;
        fixture_url = format!(
            "{upstream}{}?{}",
            parsed.path(),
            parsed.query().unwrap_or("")
        );
        &fixture_url
    } else {
        grant
    };
    let work = async {
        let client = inner.actions_client.as_ref()?;
        let head = head_request(client, download_url)
            .execute(download_url, b"")
            .await
            .ok()?;
        let (size, etag) = metadata(&head)?;
        let generation = hash_parts([&job.repository, resource.as_str(), etag, &size.to_string()]);
        let key = match &job.peer_tenant {
            Some(tenant) => hash_parts([tenant, &generation]),
            None => generation,
        };
        let lookup = match artifact_name {
            Some(name) => peer::Lookup::delegated(job, "artifact-v2", name, &key),
            None => delegated_scope(job, request, &message, &key),
        };
        if let Some(lookup) = &lookup {
            if let Some(url) = peer_url(inner, job, id, lookup.clone()).await {
                return Some(url);
            }
        }

        if size >= READTHROUGH_MIN_BYTES {
            return issue_pending(inner, job, id, &key, (size, etag, download_url), lookup).await;
        }
        let stripe = usize::from(u8::from_str_radix(&key[..2], 16).ok()?) % FILLS.len();
        let _fill = FILLS[stripe].acquire().await.ok()?;
        let _quota = quota::lease(&inner.store).await.ok()?;
        let index = inner.store.join("actions-origin").join(&key);
        let digest = match std::fs::read_to_string(&index).ok().filter(|digest| {
            is_sha256_hex(digest) && store::actions_blob_path(&inner.store, digest).is_file()
        }) {
            Some(digest) => {
                inner.stats.request(ROUTE, true, "blob");
                digest
            }
            None => {
                let _permit = ACTIVE.try_acquire().ok()?;
                inner.stats.request(ROUTE, false, "upstream");
                let digest = fill(inner, client, download_url, etag, size).await.ok()?;
                store::write_atomic_async(&inner.store, index, digest.as_bytes().to_vec())
                    .await
                    .ok()?;
                if let Some(lookup) = &lookup {
                    peer::record(inner, lookup, &digest, size).await;
                }
                digest
            }
        };
        grant_archive(&inner.store, id, &digest).await.ok()?;
        Some(job.blob_url(id, "get", &digest))
    };
    let local = kernal_api::rt::tokio::time::timeout(std::time::Duration::from_secs(90), work)
        .await
        .ok()??;
    if is_artifact {
        let local = blob::artifact_url(&inner.store, job, &local)?;
        message.as_object_mut()?.remove("signedUrl");
        message["signed_url"] = Value::String(local);
    } else {
        message[field] = Value::String(local);
    }
    Some(message)
}

async fn peer_url(inner: &Inner, job: &Job, id: &str, lookup: peer::Lookup) -> Option<String> {
    let _quota = quota::lease(&inner.store).await.ok()?;
    let record = peer::restore(inner, lookup).await?;
    grant_archive(&inner.store, id, &record.digest).await.ok()?;
    Some(job.blob_url(id, "get", &record.digest))
}

fn delegated_scope(
    job: &Job,
    request: Option<&CacheRequest>,
    message: &Value,
    generation: &str,
) -> Option<peer::Lookup> {
    let matched = message
        .get("matchedKey")
        .or_else(|| message.get("matched_key"))?
        .as_str()?;
    peer::Lookup::delegated(job, &request?.version, matched, generation)
}

async fn issue_pending(
    inner: &Inner,
    job: &Job,
    id: &str,
    key: &str,
    (size, etag, url): (u64, &str, &str),
    lookup: Option<peer::Lookup>,
) -> Option<String> {
    let store = &inner.store;
    let index = store.join("actions-origin").join(key);
    let quota = quota::lease(store).await.ok()?;
    if let Ok(digest) = fs::read_to_string(&index) {
        if is_sha256_hex(&digest) && store::actions_blob_path(store, &digest).is_file() {
            grant_archive(store, id, &digest).await.ok()?;
            inner.stats.request(ROUTE, true, "blob");
            return Some(job.blob_url(id, "get", &digest));
        }
    }
    drop(quota);
    let owner = hash_parts([&store.to_string_lossy(), id]);
    let generation = hash_parts([&store.to_string_lossy(), key]);
    let expires = std::time::Instant::now()
        + std::time::Duration::from_secs(job.expires_at.saturating_sub(seconds()).min(600));
    let expired = PENDING.lock().drain_expired(std::time::Instant::now());
    drop_grants_blocking(expired).await;
    let replaced = PENDING
        .lock()
        .register(
            &owner,
            &generation,
            size,
            (url.into(), etag.into()),
            expires,
            lookup,
        )
        .ok()?;
    if let Some(replaced) = replaced {
        drop_grants_blocking(vec![replaced]).await;
    }
    inner.stats.request(ROUTE, false, "upstream");
    Some(job.blob_url(id, "origin", key))
}

async fn drop_grants_blocking(grants: Vec<grants::Grant>) {
    if !grants.is_empty() {
        let _ = kernal_api::rt::tokio::task::spawn_blocking(move || drop(grants)).await;
    }
}

pub(super) async fn revoke_pending(store_dir: &Path, id: &str) {
    let owner = hash_parts([&store_dir.to_string_lossy(), id]);
    let evicted = PENDING.lock().revoke(&owner);
    drop_grants_blocking(evicted).await;
}

pub(super) async fn serve_pending(
    inner: &Inner,
    socket: &mut TcpStream,
    head: &Head,
    id: &str,
    key: &str,
) -> io::Result<()> {
    let store = &inner.store;
    let owner = hash_parts([&store.to_string_lossy(), id]);
    let generation = hash_parts([&store.to_string_lossy(), key]);
    let grant = PENDING
        .lock()
        .get(&owner, &generation, std::time::Instant::now())
        .cloned();
    let Some(grant) = grant else {
        return respond_status(socket, 404).await;
    };
    let size = grant.archive.size();
    if head.method == "HEAD" {
        socket.write_all(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nAccept-Ranges: bytes\r\nETag: {}\r\nConnection: close\r\n\r\n",
            grant.etag
        ).as_bytes()).await?;
        return socket.shutdown().await;
    }
    let range = if let Some(header) = head.header("x-ms-range").or_else(|| head.header("range")) {
        let Some((start, end)) = blob::parse_range(header, size) else {
            return respond_status(socket, 416).await;
        };
        Some(start..end + 1)
    } else {
        None
    };
    if grant.transfer.is_origin()
        || !pending_route::stream_granted_archive(
            inner,
            &grant.archive,
            &grant.signed_url,
            &grant.etag,
            range,
            &grant.transfer,
            socket,
        )
        .await?
    {
        if !grant.transfer.choose(response_mode::Transfer::Origin) {
            return respond_status(socket, 502).await;
        }
        let header = format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", grant.signed_url);
        socket.write_all(header.as_bytes()).await?;
        return socket.shutdown().await;
    }
    let result = publish_completed(inner, key, &grant.archive, grant.lookup.as_ref()).await;
    if let Err(ref error) = result {
        eprintln!("soldr proxy: actions archive publish failed: {error}");
    }
    socket.shutdown().await?;
    result
}

async fn publish_completed(
    inner: &Inner,
    key: &str,
    archive: &async_fill::AsyncArchive,
    lookup: Option<&peer::Lookup>,
) -> io::Result<()> {
    let stripe =
        usize::from(u8::from_str_radix(&key[..2], 16).expect("generation is hex")) % FILLS.len();
    let _fill = kernal_api::rt::tokio::time::timeout(
        std::time::Duration::from_secs(15),
        FILLS[stripe].acquire(),
    )
    .await?
    .map_err(io::Error::other)?;
    let store_dir = &inner.store;
    let _quota = quota::lease(store_dir).await?;
    let index = store_dir.join("actions-origin").join(key);
    if fs::read_to_string(&index).is_ok_and(|value| {
        is_sha256_hex(&value) && store::actions_blob_path(store_dir, &value).is_file()
    }) {
        return Ok(());
    }
    let Some(staged) = archive.assemble(&store_dir.join("tmp")).await? else {
        return Ok(());
    };
    let mut file = kernal_api::rt::tokio::fs::File::from_std(staged.reopen()?);
    let mut hash = Sha256Hasher::new();
    let mut buffer = vec![0; 256 << 10];
    loop {
        let count = file.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    drop(file);
    let digest = hash.finalize().to_hex();
    blob::publish_verified(store_dir, staged, &digest).await?;
    store::write_atomic_async(store_dir, index, digest.as_bytes().to_vec()).await?;
    if let Some(lookup) = lookup {
        peer::record(inner, lookup, &digest, archive.size()).await;
    }
    Ok(())
}

fn metadata(response: &kernal_api::http::Response) -> Option<(u64, &str)> {
    if response.status() != 200
        || header_str(response, "content-encoding").is_some_and(|v| v != "identity")
    {
        return None;
    }
    let size = header_str(response, "content-length")?.parse().ok()?;
    let etag = header_str(response, "etag")?;
    (0 < size
        && size <= MAX_ARCHIVE
        && etag.len() > 2
        && etag.starts_with('"')
        && etag.ends_with('"'))
    .then_some((size, etag))
}

async fn fill(
    inner: &Inner,
    client: &Client,
    url: &str,
    etag: &str,
    size: u64,
) -> io::Result<String> {
    inner.stats.actions_archive_get();
    let mut response = get_request(client, url)
        .header("if-match", etag)
        .execute(url, b"")
        .await?;
    if metadata(&response) != Some((size, etag)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "archive generation changed",
        ));
    }
    let temp = kernal_api::fs::TemporaryFile::new_in(inner.store.join("tmp"))?;
    let mut output = kernal_api::rt::tokio::fs::File::from_std(temp.reopen()?);
    let mut digest = Sha256Hasher::new();
    let mut remaining = size;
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
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "oversized archive"))?;
        output.write_all(bytes).await?;
        digest.update(bytes);
    }
    if remaining != 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated archive",
        ));
    }
    output.flush().await?;
    drop(output);
    let digest = digest.finalize().to_hex();
    blob::publish_verified(&inner.store, temp, &digest).await?;
    Ok(digest)
}

pub(super) fn prune_index(store_dir: &Path) {
    let mut paths = Vec::new();
    store::files(&store_dir.join("actions-origin"), &mut paths);
    for path in paths {
        let valid = std::fs::read_to_string(&path).is_ok_and(|digest| {
            is_sha256_hex(&digest) && store::actions_blob_path(store_dir, &digest).is_file()
        });
        if !valid {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_are_discarded_and_versions_remain_distinct() {
        let first = "https://runner.blob.core.windows.net/cache/blob?sig=first&versionid=v1";
        let second = "https://runner.blob.core.windows.net/cache/blob?versionid=v1&sig=second";
        let replacement = "https://runner.blob.core.windows.net/cache/blob?sig=third&versionid=v2";
        assert_eq!(archive_resource(first), archive_resource(second));
        assert_ne!(archive_resource(first), archive_resource(replacement));
    }

    #[test]
    fn ambiguous_generation_and_unknown_hosts_fall_back() {
        for source in [
            "https://runner.blob.core.windows.net/cache/blob?versionid=a&snapshot=b",
            "https://runner.blob.core.windows.net/cache/blob?versionid=",
            "https://runner.blob.core.windows.net/cache/blob?unknown=1",
            "https://runner.blob.core.windows.net.invalid/cache/blob?sig=1",
            "https://runner.blob.core.windows.net:8443/cache/blob?sig=1",
        ] {
            assert!(archive_resource(source).is_none());
        }
    }
}

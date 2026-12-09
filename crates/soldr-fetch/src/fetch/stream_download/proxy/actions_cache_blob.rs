use std::collections::HashSet;

use kernal_api::rt::tokio::io::AsyncSeekExt;

use super::*;

const MAX_BLOCK: usize = 128 << 20;

pub(super) fn staging(store: &Path, id: &str, upload: &str) -> PathBuf {
    store
        .join("tmp")
        .join("actions-uploads")
        .join(id)
        .join(upload)
}

pub(super) async fn read_body(
    socket: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    head: &Head,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    copy_body(socket, head, limit, &mut body).await?;
    Ok(body)
}

async fn copy_body(
    socket: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    head: &Head,
    limit: usize,
    output: &mut (impl kernal_api::rt::tokio::io::AsyncWrite + Unpin),
) -> io::Result<()> {
    let length: usize = head
        .header("content-length")
        .unwrap_or("0")
        .parse()
        .map_err(io::Error::other)?;
    if head.header("transfer-encoding").is_some() || length > limit || head.body.len() > length {
        return Err(io::Error::other("invalid Actions request body length"));
    }
    if head
        .header("expect")
        .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
    {
        socket.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    output.write_all(&head.body).await?;
    let remaining = (length - head.body.len()) as u64;
    if kernal_api::rt::tokio::io::copy(&mut socket.take(remaining), output).await? != remaining {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "incomplete Actions request",
        ));
    }
    Ok(())
}

const ARTIFACT_PATH: &str = "artifact.zip";
const ARTIFACT_GRANTS_LIMIT: usize = 256;
type ArtifactGrants = HashMap<String, (String, u64)>;
static ARTIFACT_GRANTS: std::sync::LazyLock<crate::platform::sync::Mutex<ArtifactGrants>> =
    std::sync::LazyLock::new(|| crate::platform::sync::Mutex::new(HashMap::new()));

pub(super) fn artifact_url(store: &Path, job: &Job, url: &str) -> Option<String> {
    let now = seconds();
    let expires = job.expires_at.min(now.saturating_add(600));
    if expires <= now {
        return None;
    }
    let prefix = format!("{}{BLOBS}", job.public_url.trim_end_matches('/'));
    let path = url.strip_prefix(&prefix)?;
    let signature = hash_parts(["actions-artifact", path]);
    let key = hash_parts([&store.to_string_lossy(), &signature]);
    let mut grants = ARTIFACT_GRANTS.lock();
    grants.retain(|_, (_, expires)| *expires > now);
    if grants.len() >= ARTIFACT_GRANTS_LIMIT && !grants.contains_key(&key) {
        return None;
    }
    grants.insert(key, (path.to_owned(), expires));
    Some(format!("{prefix}{ARTIFACT_PATH}?sig={signature}"))
}

fn artifact_grant(store: &Path, signature: &str) -> Option<String> {
    if !is_sha256_hex(signature) {
        return None;
    }
    let key = hash_parts([&store.to_string_lossy(), signature]);
    let mut grants = ARTIFACT_GRANTS.lock();
    grants.retain(|_, (_, expires)| *expires > seconds());
    grants.get(&key).map(|(path, _)| path.clone())
}

pub(super) async fn handle(
    inner: &Inner,
    socket: &mut TcpStream,
    head: &Head,
    path: &str,
) -> io::Result<()> {
    let store = &inner.store;
    if let Some(capability) = path.strip_prefix(DELEGATED) {
        return delegated_download(store, socket, head, capability).await;
    }
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let archive_path;
    let path = if path == ARTIFACT_PATH && matches!(head.method.as_str(), "GET" | "HEAD") {
        let Some(grant) = query
            .strip_prefix("sig=")
            .and_then(|sig| artifact_grant(store, sig))
        else {
            return respond_status(socket, 404).await;
        };
        archive_path = grant;
        archive_path.as_str()
    } else {
        path
    };
    let parts = path.split('/').collect::<Vec<_>>();
    let [id, secret, mode, value] = parts.as_slice() else {
        return respond_status(socket, 404).await;
    };
    let Some(job) = Job::load(store, id) else {
        origin::revoke_pending(store, id).await;
        return respond_status(socket, 404).await;
    };
    if job.blob_secret != *secret || !is_sha256_hex(value) {
        return respond_status(socket, 404).await;
    }
    if *mode == "origin" && matches!(head.method.as_str(), "GET" | "HEAD") {
        return origin::serve_pending(inner, socket, head, id, value).await;
    }
    let Ok(_lease) = quota::lease(store).await else {
        return respond_status(socket, 502).await;
    };
    match (*mode, head.method.as_str()) {
        ("put", "PUT") => {
            let path = staging(store, id, value);
            if !path.join("reserved").is_file() {
                return respond_status(socket, 404).await;
            }
            if upload(store, socket, head, &path, query).await.is_err() {
                return respond_status(socket, 400).await;
            }
            respond_status(socket, 201).await
        }
        ("get", "GET" | "HEAD") => {
            if !store
                .join("tmp")
                .join("actions-downloads")
                .join(id)
                .join(value)
                .is_file()
            {
                return respond_status(socket, 404).await;
            }
            download(store, socket, head, value).await
        }
        _ => respond_status(socket, 405).await,
    }
}

async fn upload(
    store: &Path,
    socket: &mut TcpStream,
    head: &Head,
    path: &Path,
    query: &str,
) -> io::Result<()> {
    let params: HashMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
    let target = match params.get("comp").map(|value| value.as_ref()) {
        Some("block") => {
            let id = params
                .get("blockid")
                .filter(|id| valid_block_id(id))
                .ok_or_else(|| io::Error::other("invalid Azure block id"))?;
            path.join(store::sha256_hex(id.as_bytes()))
        }
        Some("blocklist") => {
            let body = read_body(socket, head, 4 << 20).await?;
            return commit_blocks(store, path, &body).await;
        }
        None => path.join("committed"),
        _ => return Err(io::Error::other("unsupported Azure operation")),
    };
    let temp = kernal_api::fs::TemporaryFile::new_in(store.join("tmp"))?;
    let mut file = kernal_api::rt::tokio::fs::File::from_std(temp.reopen()?);
    copy_body(socket, head, MAX_BLOCK, &mut file).await?;
    file.flush().await?;
    drop(file);
    store::persist_async(temp, target).await
}

fn valid_block_id(id: &str) -> bool {
    use base64::Engine as _;
    id.len() <= 88
        && base64::engine::general_purpose::STANDARD
            .decode(id)
            .is_ok_and(|bytes| !bytes.is_empty())
}

/// The Azure SDK emits a list of Latest block IDs in archive order.
async fn commit_blocks(store: &Path, path: &Path, body: &[u8]) -> io::Result<()> {
    let invalid = || io::Error::other("invalid Azure block list");
    let mut xml = std::str::from_utf8(body).map_err(io::Error::other)?.trim();
    if xml.starts_with("<?xml") {
        xml = xml.split_once("?>").ok_or_else(invalid)?.1.trim_start();
    }
    let list = xml
        .strip_prefix("<BlockList>")
        .and_then(|xml| xml.strip_suffix("</BlockList>"))
        .ok_or_else(invalid)?;
    let temp = kernal_api::fs::TemporaryFile::new_in(store.join("tmp"))?;
    let mut output = kernal_api::rt::tokio::fs::File::from_std(temp.reopen()?);
    let mut remaining = list.trim();
    let mut seen = HashSet::new();
    while !remaining.is_empty() {
        let (tag, body) = remaining
            .strip_prefix('<')
            .and_then(|xml| xml.split_once('>'))
            .ok_or_else(invalid)?;
        if !matches!(tag, "Latest" | "Uncommitted") {
            return Err(invalid());
        }
        let (id, rest) = body.split_once(&format!("</{tag}>")).ok_or_else(invalid)?;
        if !valid_block_id(id) || !seen.insert(id) {
            return Err(invalid());
        }
        let mut block =
            kernal_api::rt::tokio::fs::File::open(path.join(store::sha256_hex(id.as_bytes())))
                .await?;
        kernal_api::rt::tokio::io::copy(&mut block, &mut output).await?;
        remaining = rest.trim_start();
    }
    output.flush().await?;
    drop(output);
    store::persist_async(temp, path.join("committed")).await
}

pub(super) async fn publish(store: &Path, staging: &Path, size: u64) -> io::Result<Option<String>> {
    let mut input = match kernal_api::rt::tokio::fs::File::open(staging.join("committed")).await {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if input.metadata().await?.len() != size {
        return Ok(None);
    }
    let temp = kernal_api::fs::TemporaryFile::new_in(store.join("tmp"))?;
    let mut output = kernal_api::rt::tokio::fs::File::from_std(temp.reopen()?);
    let mut hasher = Sha256Hasher::new();
    let mut buffer = vec![0; 256 << 10];
    let mut remaining = size;
    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let Some(next) = remaining.checked_sub(read as u64) else {
            return Ok(None);
        };
        remaining = next;
        hasher.update(&buffer[..read]);
        output.write_all(&buffer[..read]).await?;
    }
    if remaining != 0 {
        return Ok(None);
    }
    output.flush().await?;
    drop(output);
    let digest = hasher.finalize().to_hex();
    publish_verified(store, temp, &digest).await?;
    Ok(Some(digest))
}

pub(super) async fn publish_verified(
    store: &Path,
    temp: kernal_api::fs::TemporaryFile,
    digest: &str,
) -> io::Result<()> {
    let store = store.to_path_buf();
    let digest = digest.to_owned();
    kernal_api::rt::tokio::task::spawn_blocking(move || {
        store::replace_actions_blob(&store, temp, &digest)
    })
    .await?
}

async fn download(
    store: &Path,
    socket: &mut TcpStream,
    head: &Head,
    digest: &str,
) -> io::Result<()> {
    let Ok(mut file) =
        kernal_api::rt::tokio::fs::File::open(store::actions_blob_path(store, digest)).await
    else {
        return respond_status(socket, 404).await;
    };
    let size = file.metadata().await?.len();
    let range = head.header("x-ms-range").or_else(|| head.header("range"));
    let (status, start, length, content_range) = if let Some(range) = range {
        let Some((start, end)) = parse_range(range, size) else {
            return respond_status(socket, 416).await;
        };
        (
            206,
            start,
            end - start + 1,
            format!("Content-Range: bytes {start}-{end}/{size}\r\n"),
        )
    } else {
        (200, 0, size, String::new())
    };
    socket.write_all(format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {length}\r\n{content_range}Accept-Ranges: bytes\r\nETag: \"{digest}\"\r\nContent-Type: application/octet-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        reason(status)
    ).as_bytes()).await?;
    if head.method == "GET" {
        if start == 0 && length == size {
            send_body(socket, file.into_std().await, size).await?;
        } else {
            file.seek(io::SeekFrom::Start(start)).await?;
            kernal_api::rt::tokio::io::copy(&mut file.take(length), socket).await?;
        }
    }
    socket.shutdown().await
}

pub(in super::super) fn parse_range(range: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = range.strip_prefix("bytes=")?.split_once('-')?;
    let last = size.checked_sub(1)?;
    let start: u64 = start.parse().ok()?;
    let end = if end.is_empty() {
        last
    } else {
        last.min(end.parse().ok()?)
    };
    (start <= end).then_some((start, end))
}

const DELEGATED: &str = "delegated/";
const GRANT_LIFETIME: u64 = 120;

#[derive(Deserialize, Serialize)]
struct MirroredEntry {
    #[serde(flatten)]
    entry: Entry,
    etag: String,
    size: u64,
}

#[derive(Deserialize, Serialize)]
struct DownloadGrant {
    digest: String,
    expires_at: u64,
}

fn grant_path(store: &Path, token: &str, capability: &str) -> PathBuf {
    store
        .join("tmp/actions-delegated-downloads")
        .join(store::sha256_hex(token.as_bytes()))
        .join(capability)
}

async fn delegated_download(
    store: &Path,
    socket: &mut TcpStream,
    head: &Head,
    capability: &str,
) -> io::Result<()> {
    if !read_json::<Delegated>(&store.join(DELEGATED_CONFIG))
        .is_some_and(|config| config.verified_blob_mirror)
    {
        return respond_status(socket, 404).await;
    }
    let Some(token) = bearer(head) else {
        return respond_status(socket, 404).await;
    };
    if !is_sha256_hex(capability) || !matches!(head.method.as_str(), "GET" | "HEAD") {
        return respond_status(socket, 404).await;
    }
    let grant = read_json::<DownloadGrant>(&grant_path(store, token, capability));
    let Some(grant) =
        grant.filter(|grant| grant.expires_at > seconds() && is_sha256_hex(&grant.digest))
    else {
        return respond_status(socket, 404).await;
    };
    let Ok(_lease) = quota::lease(store).await else {
        return respond_status(socket, 502).await;
    };
    download(store, socket, head, &grant.digest).await
}

// Strong ETags have meaning only within a resource. Keep the origin and
// object path and discard only Azure SAS authentication parameters.
fn object_identity(signed_url: &str) -> Option<(String, String)> {
    let mut url = url::Url::parse(signed_url).ok()?;
    let host = url.host_str()?;
    let azure = url.scheme() == "https"
        && url.port().is_none()
        && host
            .strip_suffix(".blob.core.windows.net")
            .is_some_and(|account| {
                !account.is_empty() && account.bytes().all(|byte| byte.is_ascii_alphanumeric())
            });
    let fixture = cfg!(test) && url.scheme() == "https" && host == "localhost";
    if !(azure || fixture)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !url.query_pairs().all(|(name, _)| {
            matches!(
                name.as_ref(),
                "sv" | "ss"
                    | "srt"
                    | "sp"
                    | "se"
                    | "st"
                    | "spr"
                    | "sig"
                    | "sr"
                    | "si"
                    | "sip"
                    | "skoid"
                    | "sktid"
                    | "skt"
                    | "ske"
                    | "sks"
                    | "skv"
                    | "saoid"
                    | "suoid"
                    | "scid"
            )
        })
    {
        return None;
    }
    let request_url = url.to_string();
    url.set_query(None);
    Some((request_url, url.into()))
}

fn validator(response: &kernal_api::http::Response) -> Option<(&str, u64)> {
    if response.status() != 200 || header_str(response, "content-encoding").is_some() {
        return None;
    }
    let etag = header_str(response, "etag")?;
    let tag = etag.strip_prefix('"')?.strip_suffix('"')?;
    if tag.is_empty()
        || !tag
            .bytes()
            .all(|byte| byte == b'!' || (b'#'..=b'~').contains(&byte))
    {
        return None;
    }
    Some((etag, header_str(response, "content-length")?.parse().ok()?))
}

pub(super) async fn mirror(
    inner: &Inner,
    config: &Delegated,
    token: &str,
    version: &str,
    lookup: &Value,
) -> Option<(&'static str, String)> {
    use crate::fetch::stream_download::{get_request, head_request};

    let matched = lookup
        .get("matchedKey")
        .or_else(|| lookup.get("matched_key"))?
        .as_str()?;
    let field = if lookup.get("signedDownloadUrl").is_some() {
        "signedDownloadUrl"
    } else {
        "signed_download_url"
    };
    let signed_url = lookup.get(field)?.as_str()?;
    let (signed_url, object) = object_identity(signed_url)?;
    let client = inner.actions_client.as_ref()?;
    let response = head_request(client, &signed_url)
        .header("accept-encoding", "identity")
        .send()
        .await
        .ok()?;
    let (etag, size) = validator(&response)?;
    let entry_id = hash_parts([&object, version, matched]);
    let store = &inner.store;
    let _lease = quota::lease(store).await.ok()?;
    let index = store.join("actions-entries/delegated").join(&entry_id);
    let digest = if let Some(record) = read_json::<MirroredEntry>(&index) {
        if record.etag != etag || record.size != size || record.entry.key != matched {
            return None;
        }
        let digest = record.entry.digest;
        if !is_sha256_hex(&digest)
            || fs::metadata(store::actions_blob_path(store, &digest))
                .ok()?
                .len()
                != size
        {
            return None;
        }
        digest
    } else {
        let download = get_request(client, &signed_url)
            .header("accept-encoding", "identity")
            .header("if-match", etag)
            .send()
            .await
            .ok()?;
        if validator(&download) != Some((etag, size)) {
            return None;
        }
        let digest = save_verified(store, download, size).await.ok()?;
        let record = MirroredEntry {
            entry: Entry {
                key: matched.to_owned(),
                digest: digest.clone(),
            },
            etag: etag.to_owned(),
            size,
        };
        store::write_atomic_async(store, index, serde_json::to_vec(&record).ok()?)
            .await
            .ok()?;
        digest
    };
    let expires_at = seconds() + GRANT_LIFETIME;
    let capability = hash_parts([token, &entry_id, etag, &digest, &expires_at.to_string()]);
    let grant = DownloadGrant { digest, expires_at };
    store::write_atomic_async(
        store,
        grant_path(store, token, &capability),
        serde_json::to_vec(&grant).ok()?,
    )
    .await
    .ok()?;
    store::touch(&store::actions_blob_path(store, &grant.digest));
    Some((
        field,
        format!(
            "{}{BLOBS}{DELEGATED}{capability}",
            config.public_origin.trim_end_matches('/'),
        ),
    ))
}

async fn save_verified(
    store: &Path,
    response: kernal_api::http::Response,
    size: u64,
) -> io::Result<String> {
    save_response(store, response, size, None).await
}

pub(super) async fn save_expected(
    store: &Path,
    response: kernal_api::http::Response,
    size: u64,
    digest: &str,
) -> io::Result<String> {
    save_response(store, response, size, Some(digest)).await
}

async fn save_response(
    store: &Path,
    mut response: kernal_api::http::Response,
    size: u64,
    expected: Option<&str>,
) -> io::Result<String> {
    let temp = kernal_api::fs::TemporaryFile::new_in(store.join("tmp"))?;
    let mut output = kernal_api::rt::tokio::fs::File::from_std(temp.reopen()?);
    let mut hasher = Sha256Hasher::new();
    let mut received = 0;
    while let Some(chunk) = next_asset_chunk(&mut response).await? {
        let bytes = chunk.as_ref();
        received += bytes.len() as u64;
        if received > size {
            return Err(io::Error::other("oversized cache blob"));
        }
        hasher.update(bytes);
        output.write_all(bytes).await?;
    }
    if received != size {
        return Err(io::Error::other("incomplete cache blob"));
    }
    output.flush().await?;
    drop(output);
    let digest = hasher.finalize().to_hex();
    if expected.is_some_and(|expected| digest != expected) {
        return Err(io::Error::other("wrong Actions archive SHA-256"));
    }
    publish_verified(store, temp, &digest).await?;
    Ok(digest)
}

pub(super) async fn commit_expected(
    store: &Path,
    temp: kernal_api::fs::TemporaryFile,
    digest: &str,
) -> io::Result<()> {
    let mut file = kernal_api::rt::tokio::fs::File::from_std(temp.reopen()?);
    let mut buffer = vec![0; 256 << 10];
    let mut hash = Sha256Hasher::new();
    loop {
        let count = file.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    drop(file);
    if hash.finalize().to_hex() != digest {
        return Err(io::Error::other("wrong Actions archive SHA-256"));
    }
    publish_verified(store, temp, digest).await
}

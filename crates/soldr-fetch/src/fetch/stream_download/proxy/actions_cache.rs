//! House Actions cache v2. The runner provisions the job record outside the job.
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::*;
use crate::fetch::stream_download::post_request;

#[path = "actions_cache_blob.rs"]
mod blob;
pub(super) use blob::parse_range;

#[path = "actions_cache_origin.rs"]
mod origin;

#[path = "actions_cache_peer.rs"]
mod peer;

const TWIRP: &str = "/twirp/";
const SERVICE: &str = "github.actions.results.api.v1.CacheService/";
const ARTIFACT_LOOKUP: &str =
    "/twirp/github.actions.results.api.v1.ArtifactService/GetSignedArtifactURL";
const BLOBS: &str = "/_soldr/actions/";
const RESULTS: &str = "https://results-receiver.actions.githubusercontent.com";
const DELEGATED_CONFIG: &str = "actions-delegated.json";
const MAX_RPC: usize = 64 << 20;

#[derive(Deserialize)]
struct Job {
    repository: String,
    write_ref: String,
    #[serde(default)]
    allow_write: bool,
    read_refs: Vec<String>,
    expires_at: u64,
    public_url: String,
    results_url: String,
    blob_secret: String,
    // Set only by the trusted supervisor for house, non-fork assignments.
    peer_tenant: Option<String>,
}

#[derive(Deserialize)]
struct Fleet {
    enabled: bool,
    org_class: HashMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CacheRequest {
    key: String,
    version: String,
    #[serde(default, alias = "restore_keys")]
    restore_keys: Vec<String>,
    #[serde(default, alias = "size_bytes")]
    size_bytes: Option<Size>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Size {
    String(String),
    Number(u64),
}

impl Size {
    fn bytes(&self) -> Option<u64> {
        match self {
            Self::String(value) => value.parse().ok(),
            Self::Number(value) => Some(*value),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Entry {
    key: String,
    digest: String,
}

pub(super) fn enabled(store: &Path) -> bool {
    store.join("actions-policy.json").is_file() || store.join(DELEGATED_CONFIG).is_file()
}

pub(super) fn prune_entries(store: &Path) {
    origin::prune_index(store);
    peer::prune(store);
    let mut paths = Vec::new();
    store::files(&store.join("actions-entries"), &mut paths);
    for path in paths {
        if load_entry(store, &path).is_none() {
            let _ = fs::remove_file(path);
        }
    }
}

pub(super) fn is_target(target: &str) -> bool {
    target.starts_with(TWIRP) || target.starts_with(BLOBS) || target == peer::PATH
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Job {
    fn load(store: &Path, id: &str) -> Option<Self> {
        if !is_sha256_hex(id) {
            return None;
        }
        let mut job: Self = read_json(&store.join("actions-jobs").join(id))?;
        job.repository.make_ascii_lowercase();
        let (owner, repo) = job.repository.split_once('/')?;
        (house_org(store, owner)
            && !repo.is_empty()
            && !job.write_ref.is_empty()
            && job.expires_at > seconds()
            && is_sha256_hex(&job.blob_secret)
            && valid_origin(&job.public_url, cfg!(test))
            && valid_origin(&job.results_url, false)
            && url::Url::parse(&job.results_url).ok()?.host_str()
                == Some("results-receiver.actions.githubusercontent.com"))
        .then_some(job)
    }

    fn refs(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.write_ref.as_str()).chain(
            self.read_refs
                .iter()
                .map(String::as_str)
                .filter(|reference| reference.starts_with("refs/heads/")),
        )
    }

    fn scope(&self, store: &Path, reference: &str, version: &str) -> PathBuf {
        let scope = match &self.peer_tenant {
            Some(tenant) => hash_parts([tenant, &self.repository, reference, version]),
            None => hash_parts([&self.repository, reference, version]),
        };
        store.join("actions-entries").join(scope)
    }

    fn blob_url(&self, id: &str, mode: &str, value: &str) -> String {
        format!(
            "{}{BLOBS}{id}/{}/{mode}/{value}",
            self.public_url.trim_end_matches('/'),
            self.blob_secret
        )
    }
}

fn house_org(store: &Path, owner: &str) -> bool {
    read_json::<Fleet>(&store.join("actions-policy.json")).is_some_and(|policy| {
        policy.enabled
            && policy
                .org_class
                .get(owner)
                .is_some_and(|class| class == "house")
    })
}

fn valid_origin(value: &str, allow_http: bool) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        (url.scheme() == "https" || (allow_http && url.scheme() == "http"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

fn hash_parts<const N: usize>(parts: [&str; N]) -> String {
    store::sha256_hex(&serde_json::to_vec(&parts.as_slice()).expect("string array serializes"))
}

fn bearer(head: &Head) -> Option<&str> {
    head.header("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|token| !token.is_empty())
}

pub(super) async fn handle(inner: &Inner, socket: &mut TcpStream, head: Head) -> io::Result<()> {
    if head.target == peer::PATH {
        return peer::serve(inner, socket, &head).await;
    }
    if let Some(path) = head.target.strip_prefix(BLOBS) {
        return blob::handle(inner, socket, &head, path).await;
    }
    if head.method != "POST" {
        return respond_status(socket, 405).await;
    }
    let Some(token) = bearer(&head) else {
        return respond_status(socket, 403).await;
    };
    let id = store::sha256_hex(token.as_bytes());
    let job = Job::load(&inner.store, &id);
    let delegated = inner.store.join(DELEGATED_CONFIG);
    if job.is_none() && delegated.exists() {
        return delegated_lookup(inner, socket, &head, token, &delegated).await;
    }
    let Ok(body) = blob::read_body(socket, &head, MAX_RPC).await else {
        return respond_status(socket, 400).await;
    };
    if !head.target.strip_prefix(TWIRP).is_some_and(|path| {
        path.split_once('/').is_some_and(|(service, method)| {
            !service.is_empty()
                && !method.is_empty()
                && service
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_'))
                && method
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    }) {
        return respond_status(socket, 400).await;
    }
    let method = head
        .target
        .strip_prefix(TWIRP)
        .and_then(|path| path.strip_prefix(SERVICE));
    if let (Some(job), Some(method), Ok(request)) = (
        job.as_ref(),
        method,
        serde_json::from_slice::<CacheRequest>(&body),
    ) {
        if !request.version.is_empty() && !request.key.is_empty() && request.key.len() <= 512 {
            if let Ok(_lease) = quota::lease(&inner.store).await {
                if let Ok(Some(response)) = local(inner, job, &id, method, &request).await {
                    return send_json(socket, response).await;
                }
            }
        }
    }
    relay(inner, socket, &head, &body, job.as_ref()).await
}

#[derive(Deserialize)]
struct Delegated {
    results_origin: String,
    public_origin: String,
    // Enable only after a GitHub canary demonstrates stable blob validators.
    #[serde(default)]
    verified_blob_mirror: bool,
}

async fn delegated_lookup(
    inner: &Inner,
    socket: &mut TcpStream,
    head: &Head,
    token: &str,
    config_path: &Path,
) -> io::Result<()> {
    if head.target != format!("{TWIRP}{SERVICE}GetCacheEntryDownloadURL") {
        return respond_status(socket, 405).await;
    }
    let Some(config) = read_json::<Delegated>(config_path).filter(|config| {
        valid_origin(&config.results_origin, false)
            && valid_origin(&config.public_origin, cfg!(test))
    }) else {
        return respond_status(socket, 502).await;
    };
    let Ok(body) = blob::read_body(socket, head, 64 << 10).await else {
        return respond_status(socket, 400).await;
    };
    let Ok(request) = serde_json::from_slice::<CacheRequest>(&body) else {
        return respond_status(socket, 400).await;
    };
    let body = json!({
        "key": request.key,
        "version": request.version,
        "restoreKeys": request.restore_keys,
    })
    .to_string();
    let origin = inner
        .upstream
        .as_deref()
        .filter(|_| cfg!(test))
        .unwrap_or(&config.results_origin);
    let url = format!("{}{}", origin.trim_end_matches('/'), head.target);
    let client = inner
        .actions_client
        .as_ref()
        .expect("Actions client configured");
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    #[cfg(not(test))]
    const DELEGATED_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    #[cfg(test)]
    const DELEGATED_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

    let result = kernal_api::rt::tokio::time::timeout(DELEGATED_LOOKUP_TIMEOUT, async {
        let mut response = post_request(client, &url)
            .header(
                "authorization",
                head.header("authorization").unwrap_or_default(),
            )
            .header("content-type", "application/json")
            .execute(&url, body.as_bytes())
            .await?;
        let status = response.status();
        let mut bytes = Vec::new();
        if status == 200 {
            while let Some(chunk) = next_asset_chunk(&mut response).await? {
                if bytes.len() + chunk.as_ref().len() > 64 << 10 {
                    return Err(io::Error::other("oversized cache lookup response"));
                }
                bytes.extend_from_slice(chunk.as_ref());
            }
        }
        Ok::<_, io::Error>((status, bytes))
    })
    .await;
    let Ok(Ok((status, bytes))) = result else {
        return respond_status(socket, 502).await;
    };
    if status != 200 {
        let status = if (400..600).contains(&status) {
            status
        } else {
            502
        };
        return respond_status(socket, status).await;
    }
    let Ok(mut response) = serde_json::from_slice::<Value>(&bytes) else {
        return respond_status(socket, 502).await;
    };
    if config.verified_blob_mirror && response["ok"] == true {
        let mirrored = kernal_api::rt::tokio::time::timeout(
            std::time::Duration::from_secs(30),
            blob::mirror(inner, &config, token, &request.version, &response),
        )
        .await;
        if let Ok(Some((field, local_url))) = mirrored {
            response[field] = local_url.into();
        }
    }
    send_json(socket, response).await
}

async fn local(
    inner: &Inner,
    job: &Job,
    id: &str,
    method: &str,
    request: &CacheRequest,
) -> io::Result<Option<Value>> {
    let store = &inner.store;
    if method == "GetCacheEntryDownloadURL" {
        if let Some(hit) = restore(store, job, id, request).await? {
            return Ok(Some(hit));
        }
        if let Some(lookup) = peer::Lookup::from_job(job, request) {
            return match peer::restore(inner, lookup).await {
                Some(record) => restore_response(store, job, id, &record.key, &record.digest)
                    .await
                    .map(Some),
                None => Ok(None),
            };
        }
        return Ok(None);
    }
    let key_hash = store::sha256_hex(request.key.as_bytes());
    let entry_path = job
        .scope(store, &job.write_ref, &request.version)
        .join(key_hash);
    let upload = hash_parts([id, &request.key, &request.version]);
    let staging = blob::staging(store, id, &upload);
    match method {
        "CreateCacheEntry" | "FinalizeCacheEntryUpload" if !job.allow_write => {
            Ok(Some(json!({"ok": false})))
        }
        "CreateCacheEntry" => {
            if load_entry(store, &entry_path).is_some() {
                return Ok(Some(json!({"ok": false})));
            }
            fs::create_dir_all(store.join("actions-blobs"))?;
            fs::create_dir_all(&staging)?;
            store::write_atomic_async(store, staging.join("reserved"), Vec::new()).await?;
            Ok(Some(
                json!({"ok": true, "signedUploadUrl": job.blob_url(id, "put", &upload)}),
            ))
        }
        "FinalizeCacheEntryUpload" if staging.join("reserved").is_file() => {
            let Some(size) = request.size_bytes.as_ref().and_then(Size::bytes) else {
                return Ok(Some(json!({"ok": false})));
            };
            let Some(digest) = blob::publish(store, &staging, size).await? else {
                return Ok(Some(json!({"ok": false})));
            };
            let record = Entry {
                key: request.key.clone(),
                digest: digest.clone(),
            };
            let tmp_dir = store.join("tmp");
            let publish_path = entry_path.clone();
            let published = kernal_api::rt::tokio::task::spawn_blocking(move || {
                if let Some(parent) = publish_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut entry = kernal_api::fs::TemporaryFile::new_in(tmp_dir)?;
                serde_json::to_writer(&mut entry, &record)?;
                soldr_platform::durability::sync_before_publish(entry.as_file())?;
                entry
                    .into_temp_path()
                    .persist_noclobber(&publish_path)
                    .map_err(|error| error.error)?;
                soldr_platform::durability::record_published(&publish_path);
                Ok::<(), io::Error>(())
            })
            .await?;
            let saved = match published {
                Ok(_) => {
                    if let Some(lookup) = peer::Lookup::from_job(job, request) {
                        peer::record(inner, &lookup, &digest, size).await;
                    }
                    true
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    load_entry(store, &entry_path).is_some()
                }
                Err(error) => return Err(error),
            };
            let _ = fs::remove_dir_all(staging);
            Ok(Some(json!({"ok": saved, "entryId": "1"})))
        }
        _ => Ok(None),
    }
}

fn load_entry(store: &Path, path: &Path) -> Option<Entry> {
    let entry: Entry = read_json(path)?;
    (is_sha256_hex(&entry.digest) && store::actions_blob_path(store, &entry.digest).is_file())
        .then_some(entry)
}

async fn grant_archive(store: &Path, id: &str, digest: &str) -> io::Result<()> {
    let grants = store.join("tmp").join("actions-downloads").join(id);
    store::write_atomic_async(store, grants.join(digest), Vec::new()).await?;
    store::touch(&store::actions_blob_path(store, digest));
    Ok(())
}

pub(super) fn live_archive_grants(store: &Path) -> std::collections::HashSet<String> {
    let mut grants = std::collections::HashSet::new();
    let Ok(jobs) = fs::read_dir(store.join("tmp").join("actions-downloads")) else {
        return grants;
    };
    for job in jobs.flatten() {
        let id = job.file_name();
        if !id.to_str().is_some_and(|id| Job::load(store, id).is_some()) {
            continue;
        }
        if let Ok(archives) = fs::read_dir(job.path()) {
            grants.extend(archives.flatten().filter_map(|archive| {
                archive
                    .file_name()
                    .into_string()
                    .ok()
                    .filter(|digest| is_sha256_hex(digest))
            }));
        }
    }
    grants
}

async fn restore(
    store: &Path,
    job: &Job,
    id: &str,
    request: &CacheRequest,
) -> io::Result<Option<Value>> {
    for reference in job.refs() {
        let scope = job.scope(store, reference, &request.version);
        let entry = load_entry(
            store,
            &scope.join(store::sha256_hex(request.key.as_bytes())),
        )
        .or_else(|| prefix_entry(store, &scope, request));
        if let Some(entry) = entry {
            return restore_response(store, job, id, &entry.key, &entry.digest)
                .await
                .map(Some);
        }
    }
    Ok(None)
}

async fn restore_response(
    store: &Path,
    job: &Job,
    id: &str,
    key: &str,
    digest: &str,
) -> io::Result<Value> {
    grant_archive(store, id, digest).await?;
    Ok(json!({
        "ok": true,
        "matchedKey": key,
        "signedDownloadUrl": job.blob_url(id, "get", digest)
    }))
}

fn prefix_entry(store: &Path, scope: &Path, request: &CacheRequest) -> Option<Entry> {
    let mut entries = fs::read_dir(scope)
        .ok()?
        .flatten()
        .filter_map(|file| {
            Some((
                file.metadata().ok()?.modified().ok()?,
                load_entry(store, &file.path())?,
            ))
        })
        .collect::<Vec<_>>();
    entries.sort_unstable_by(|(time_a, entry_a), (time_b, entry_b)| {
        (time_b, &entry_b.key).cmp(&(time_a, &entry_a.key))
    });
    let prefixes = std::iter::once(&request.key).chain(&request.restore_keys);
    for prefix in prefixes.filter(|prefix| !prefix.is_empty()) {
        if let Some(index) = entries
            .iter()
            .position(|(_, entry)| entry.key == *prefix)
            .or_else(|| {
                entries
                    .iter()
                    .position(|(_, entry)| entry.key.starts_with(prefix))
            })
        {
            return Some(entries.swap_remove(index).1);
        }
    }
    None
}

async fn send_json(socket: &mut (impl AsyncWriteExt + Unpin), response: Value) -> io::Result<()> {
    let body = response.to_string();
    socket.write_all(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ).as_bytes()).await?;
    socket.write_all(body.as_bytes()).await?;
    socket.shutdown().await
}

fn artifact_lookup_name(target: &str, body: &[u8]) -> Option<String> {
    if target != ARTIFACT_LOOKUP {
        return None;
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|request| request["name"].as_str().map(str::to_owned))
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 256
                && !name.bytes().any(|byte| byte.is_ascii_control())
        })
}

async fn relay(
    inner: &Inner,
    socket: &mut TcpStream,
    head: &Head,
    body: &[u8],
    job: Option<&Job>,
) -> io::Result<()> {
    let origin = job.map_or(RESULTS, |job| &job.results_url);
    let url = if let Some(upstream) = inner.upstream.as_ref().filter(|_| cfg!(test)) {
        format!("{upstream}{}", head.target)
    } else {
        format!("{}{}", origin.trim_end_matches('/'), head.target)
    };
    let client = inner
        .actions_client
        .as_ref()
        .expect("Actions route is configured");
    let mut request = post_request(client, &url);
    for name in [
        "authorization",
        "content-type",
        "accept",
        "content-encoding",
        "twirp-version",
    ] {
        if let Some(value) = head.header(name) {
            request = request.header(name, value);
        }
    }
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let Ok(mut response) = request.execute(&url, body).await else {
        return respond_status(socket, 502).await;
    };
    let status = response.status();
    let mut bytes = Vec::new();
    let artifact_name = artifact_lookup_name(&head.target, body);
    if let Some(job) = job.filter(|_| {
        status == 200
            && (artifact_name.is_some()
                || head
                    .target
                    .strip_prefix(TWIRP)
                    .and_then(|target| target.strip_prefix(SERVICE))
                    == Some("GetCacheEntryDownloadURL"))
            && header_str(&response, "content-encoding").is_none_or(|value| value == "identity")
            && header_str(&response, "content-type").is_some_and(|value| {
                value
                    .split(';')
                    .next()
                    .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
            })
    }) {
        const LOOKUP_MAX: usize = 64 << 10;
        while bytes.len() <= LOOKUP_MAX {
            let Some(chunk) = next_asset_chunk(&mut response).await? else {
                break;
            };
            bytes.extend_from_slice(chunk.as_ref());
        }
        let id = store::sha256_hex(
            head.header("authorization")
                .unwrap_or_default()
                .trim_start_matches("Bearer ")
                .as_bytes(),
        );
        if bytes.len() <= LOOKUP_MAX {
            let request = serde_json::from_slice::<CacheRequest>(body).ok();
            if let Some(local) = origin::replace_url(
                inner,
                job,
                &id,
                &bytes,
                artifact_name.as_deref(),
                request.as_ref(),
            )
            .await
            {
                return send_json(socket, local).await;
            }
        }
    }
    let mut response_head = format!(
        "HTTP/1.1 {status} {}\r\nConnection: close\r\n",
        reason(status)
    );
    for name in ["content-type", "content-encoding", "location"] {
        if let Some(value) = header_str(&response, name) {
            use std::fmt::Write as _;
            let _ = write!(response_head, "{name}: {value}\r\n");
        }
    }
    response_head.push_str("\r\n");
    socket.write_all(response_head.as_bytes()).await?;
    socket.write_all(&bytes).await?;
    while let Some(chunk) = next_asset_chunk(&mut response).await? {
        socket.write_all(chunk.as_ref()).await?;
    }
    socket.shutdown().await
}

#[cfg(test)]
#[path = "actions_cache_tests.rs"]
mod actions_cache_tests;

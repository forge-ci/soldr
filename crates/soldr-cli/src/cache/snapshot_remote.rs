//! Authenticated remote archive publish/fetch transport for `soldr cache
//! snapshot` (soldr#4708, soldr#4259).
//!
//! Supports:
//! - Standard HTTP(S) mirror endpoints (`http://` / `https://`):
//!   - `<remote>/archives/<key_id>.tar.zst`
//!   - `<remote>/latest/<repo_compat_hash>.json`
//! - OCI / forge-ci HTTP cache endpoints (`oci+http://`, `oci+https://`, or
//!   URLs containing `/v2/`):
//!   - `<base>/blobs/sha256:<archive_sha256>` (or `<base>/blobs/<key_id>.tar.zst`)
//!   - `<base>/manifests/latest-<repo_compat_hash>`
//! - Local/NAS mirrors (`file://<dir>`)
//! - Optional bearer authentication (`SOLDR_SNAPSHOT_REMOTE_TOKEN`, never logged)
//! - Bounded, logged retries on transient 5xx / 429 / transport errors, and none
//!   on 4xx client/auth errors. `soldr-fetch` owns the HTTP client.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Serialize};

use crate::core::{hex_lower, NetworkFailureKind, SoldrError};
use soldr_fetch::fetch::snapshot_transfer::SnapshotHttp;
pub use soldr_fetch::fetch::snapshot_transfer::{
    RetryPolicy, DEFAULT_REMOTE_BASE_DELAY, DEFAULT_REMOTE_MAX_ATTEMPTS,
};

/// Environment variable supplying an optional bearer token for remote snapshot
/// HTTP/OCI requests (matches `forge-ci/setup-soldr#761`).
pub const SNAPSHOT_REMOTE_TOKEN_ENV: &str = "SOLDR_SNAPSHOT_REMOTE_TOKEN";

/// Latest-snapshot pointer stored at `<remote>/latest/<repo_compat_hash>.json`
/// (or OCI manifest endpoint).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSnapshotPointer {
    pub schema_version: u32,
    pub key_id: String,
    pub compat_key: String,
    pub repo: String,
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub created_unix_ms: u64,
}

/// Receipt returned after publishing a snapshot archive to a remote mirror.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePublishReceipt {
    pub archive_url: String,
    pub pointer_url: String,
    pub archive_sha256: String,
    pub archive_bytes: u64,
}

/// Outcome of [`fetch_latest_snapshot_if_missing`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteFetchOutcome {
    /// Remote has no pointer for `(repo, compat_key)` (404 / NotFound).
    NotFound,
    /// Remote pointer matches a sealed base already present locally — archive
    /// download was skipped completely.
    AlreadyPresent { pointer: RemoteSnapshotPointer },
    /// Remote archive was downloaded and SHA-256 verified into `archive_path`.
    Downloaded {
        pointer: RemoteSnapshotPointer,
        archive_path: PathBuf,
    },
}

/// Optional bearer authentication configuration for remote snapshot HTTP/OCI calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteAuthConfig {
    bearer_token: Option<String>,
}

impl RemoteAuthConfig {
    /// Read bearer token from `SOLDR_SNAPSHOT_REMOTE_TOKEN` (ignoring empty strings).
    #[must_use]
    pub fn from_env() -> Self {
        let token = crate::core::EnvKey::SoldrSnapshotRemoteToken
            .var()
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        Self {
            bearer_token: token,
        }
    }

    /// Construct with an explicit bearer token (redacted in debug/error output).
    #[must_use]
    pub fn from_token(token: impl Into<String>) -> Self {
        let trimmed = token.into().trim().to_string();
        Self {
            bearer_token: (!trimmed.is_empty()).then_some(trimmed),
        }
    }

    fn authorization_header(&self) -> Option<String> {
        self.bearer_token
            .as_deref()
            .map(|tok| format!("Bearer {tok}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteEndpoint {
    File(PathBuf),
    HttpMirror { base: String },
    OciHttp { base: String },
}

impl RemoteEndpoint {
    fn parse(remote_url: &str) -> Result<Self, SoldrError> {
        if let Some(rest) = remote_url.strip_prefix("file://") {
            let trimmed = rest.strip_prefix("localhost").unwrap_or(rest);
            if trimmed.is_empty() {
                return Err(SoldrError::Other(format!(
                    "empty file:// remote URL: {remote_url}"
                )));
            }
            return Ok(Self::File(PathBuf::from(trimmed)));
        }
        if let Some(rest) = remote_url.strip_prefix("oci+http://") {
            return Ok(Self::OciHttp {
                base: format!("http://{}", rest.trim_end_matches('/')),
            });
        }
        if let Some(rest) = remote_url.strip_prefix("oci+https://") {
            return Ok(Self::OciHttp {
                base: format!("https://{}", rest.trim_end_matches('/')),
            });
        }
        if remote_url.starts_with("http://") || remote_url.starts_with("https://") {
            let trimmed = remote_url.trim_end_matches('/').to_string();
            if trimmed.contains("/v2/") {
                return Ok(Self::OciHttp { base: trimmed });
            }
            return Ok(Self::HttpMirror { base: trimmed });
        }
        Err(SoldrError::Other(format!(
            "unsupported remote URL scheme (expected http://, https://, oci+http://, oci+https://, or file://): {remote_url}"
        )))
    }

    fn archive_url(&self, key_id: &str, sha256: &str) -> String {
        match self {
            Self::File(root) => format!("file://{}/archives/{key_id}.tar.zst", root.display()),
            Self::HttpMirror { base } => format!("{base}/archives/{key_id}.tar.zst"),
            Self::OciHttp { base } => format!("{base}/blobs/sha256:{sha256}"),
        }
    }

    fn pointer_url(&self, ptr_id: &str) -> String {
        match self {
            Self::File(root) => format!("file://{}/latest/{ptr_id}.json", root.display()),
            Self::HttpMirror { base } => format!("{base}/latest/{ptr_id}.json"),
            Self::OciHttp { base } => format!("{base}/manifests/latest-{ptr_id}"),
        }
    }

    fn archive_content_type(&self) -> &'static str {
        match self {
            Self::OciHttp { .. } => "application/octet-stream",
            Self::HttpMirror { .. } | Self::File(_) => "application/zstd",
        }
    }

    fn pointer_content_type(&self) -> &'static str {
        match self {
            Self::OciHttp { .. } => "application/vnd.oci.image.manifest.v1+json",
            Self::HttpMirror { .. } | Self::File(_) => "application/json",
        }
    }
}

/// Deterministic `<repo_compat_hash>` filename stem for a `(repo, compat_key)` pair.
#[must_use]
pub fn repo_compat_pointer_id(repo: &str, compat_key: &str) -> String {
    let mut h = Sha256Hasher::new();
    h.update(b"soldr-snapshot-remote-ptr-v1\n");
    h.update(repo.as_bytes());
    h.update(b"\n");
    h.update(compat_key.as_bytes());
    h.update(b"\n");
    hex_lower(h.finalize().as_bytes())
}

/// Compute lowercase hex SHA-256 and byte length of `path` using `PageCacheFile`.
pub fn sha256_file_hex(path: &Path) -> io::Result<(String, u64)> {
    let mut file = soldr_platform::fs::page_cache::PageCacheFile::new(File::open(path)?);
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hex_lower(hasher.finalize().as_bytes()), total))
}

/// Publish a PAX `.tar.zst` snapshot archive + latest pointer to `remote_url`
/// using ambient `SOLDR_SNAPSHOT_REMOTE_TOKEN` auth and default retry policy.
pub async fn publish_snapshot_archive(
    remote_url: &str,
    archive_path: &Path,
    key_id: &str,
    repo: &str,
    compat_key: &str,
    created_unix_ms: u64,
) -> Result<RemotePublishReceipt, SoldrError> {
    publish_snapshot_archive_with_options(
        remote_url,
        archive_path,
        key_id,
        repo,
        compat_key,
        created_unix_ms,
        &RemoteAuthConfig::from_env(),
        RetryPolicy::default(),
    )
    .await
}

/// Publish with explicit authentication and retry settings.
#[expect(
    clippy::too_many_arguments,
    reason = "remote snapshot publish threads URL, auth, archive, and retry policy"
)]
pub async fn publish_snapshot_archive_with_options(
    remote_url: &str,
    archive_path: &Path,
    key_id: &str,
    repo: &str,
    compat_key: &str,
    created_unix_ms: u64,
    auth: &RemoteAuthConfig,
    retry: RetryPolicy,
) -> Result<RemotePublishReceipt, SoldrError> {
    let (archive_sha256, archive_bytes) = sha256_file_hex(archive_path)?;
    let ptr_id = repo_compat_pointer_id(repo, compat_key);
    let pointer = RemoteSnapshotPointer {
        schema_version: 1,
        key_id: key_id.to_string(),
        compat_key: compat_key.to_string(),
        repo: repo.to_string(),
        archive_sha256: archive_sha256.clone(),
        archive_bytes,
        created_unix_ms,
    };
    let pointer_bytes = serde_json::to_vec_pretty(&pointer)
        .map_err(|err| SoldrError::Other(format!("serialize remote pointer: {err}")))?;
    let endpoint = RemoteEndpoint::parse(remote_url)?;

    if let RemoteEndpoint::File(local_root) = &endpoint {
        let archive_dest = local_root
            .join("archives")
            .join(format!("{key_id}.tar.zst"));
        let pointer_dest = local_root.join("latest").join(format!("{ptr_id}.json"));
        write_file_atomic_from_path(archive_path, &archive_dest)?;
        write_bytes_atomic(&pointer_bytes, &pointer_dest)?;
        return Ok(RemotePublishReceipt {
            archive_url: endpoint.archive_url(key_id, &archive_sha256),
            pointer_url: endpoint.pointer_url(&ptr_id),
            archive_sha256,
            archive_bytes,
        });
    }

    let archive_url = endpoint.archive_url(key_id, &archive_sha256);
    let pointer_url = endpoint.pointer_url(&ptr_id);
    let archive_bytes_vec = std::fs::read(archive_path)?;

    let http = SnapshotHttp::new(auth.authorization_header(), retry)?;
    // Repeatable: the archive is stored under its own key or digest, so every
    // attempt writes the same bytes to the same address.
    let digest = format!("sha256:{archive_sha256}");
    let archive_headers = [
        ("content-type", endpoint.archive_content_type()),
        ("x-soldr-snapshot-digest", digest.as_str()),
    ];
    http.post_repeatable(&archive_url, &archive_headers, &archive_bytes_vec)
        .await?;
    // Repeatable too: every attempt writes the same pointer. At worst a repeat
    // replaces a newer pointer from another publisher. This one still names a
    // valid archive, and a reader checks that archive against its digest.
    let pointer_headers = [("content-type", endpoint.pointer_content_type())];
    http.post_repeatable(&pointer_url, &pointer_headers, &pointer_bytes)
        .await?;

    Ok(RemotePublishReceipt {
        archive_url,
        pointer_url,
        archive_sha256,
        archive_bytes,
    })
}

/// Fetch the latest compatible snapshot archive for `(repo, compat_key)` from
/// `remote_url` into `dest_dir`, verifying SHA-256 before returning.
pub async fn fetch_latest_snapshot_archive(
    remote_url: &str,
    repo: &str,
    compat_key: &str,
    dest_dir: &Path,
) -> Result<Option<(RemoteSnapshotPointer, PathBuf)>, SoldrError> {
    match fetch_latest_snapshot_with_options(
        remote_url,
        repo,
        compat_key,
        None,
        dest_dir,
        &RemoteAuthConfig::from_env(),
        RetryPolicy::default(),
    )
    .await?
    {
        RemoteFetchOutcome::NotFound => Ok(None),
        RemoteFetchOutcome::Downloaded {
            pointer,
            archive_path,
        } => Ok(Some((pointer, archive_path))),
        RemoteFetchOutcome::AlreadyPresent { .. } => Ok(None),
    }
}

/// Fetch the latest snapshot pointer and short-circuit without downloading the
/// archive body when `local_bases_dir/<key_id>/manifest.json` already exists.
pub async fn fetch_latest_snapshot_if_missing(
    remote_url: &str,
    repo: &str,
    compat_key: &str,
    local_bases_dir: &Path,
    dest_dir: &Path,
) -> Result<RemoteFetchOutcome, SoldrError> {
    fetch_latest_snapshot_with_options(
        remote_url,
        repo,
        compat_key,
        Some(local_bases_dir),
        dest_dir,
        &RemoteAuthConfig::from_env(),
        RetryPolicy::default(),
    )
    .await
}

/// Full-featured fetch with optional local warm-base short-circuit, bearer
/// authentication, and bounded retry/backoff policy.
pub async fn fetch_latest_snapshot_with_options(
    remote_url: &str,
    repo: &str,
    compat_key: &str,
    local_bases_dir: Option<&Path>,
    dest_dir: &Path,
    auth: &RemoteAuthConfig,
    retry: RetryPolicy,
) -> Result<RemoteFetchOutcome, SoldrError> {
    std::fs::create_dir_all(dest_dir)?;
    let ptr_id = repo_compat_pointer_id(repo, compat_key);
    let endpoint = RemoteEndpoint::parse(remote_url)?;

    if let RemoteEndpoint::File(local_root) = &endpoint {
        let pointer_src = local_root.join("latest").join(format!("{ptr_id}.json"));
        let pointer_bytes = match std::fs::read(&pointer_src) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(RemoteFetchOutcome::NotFound);
            }
            Err(err) => return Err(SoldrError::Io(err)),
        };
        let pointer: RemoteSnapshotPointer = serde_json::from_slice(&pointer_bytes)
            .map_err(|err| SoldrError::Other(format!("invalid remote pointer JSON: {err}")))?;
        if base_already_present(local_bases_dir, &pointer.key_id) {
            return Ok(RemoteFetchOutcome::AlreadyPresent { pointer });
        }
        let archive_src = local_root
            .join("archives")
            .join(format!("{}.tar.zst", pointer.key_id));
        let local_archive = dest_dir.join(format!("{}.tar.zst", pointer.key_id));
        write_file_atomic_from_path(&archive_src, &local_archive)?;
        verify_downloaded_sha256(&local_archive, &pointer.archive_sha256)?;
        return Ok(RemoteFetchOutcome::Downloaded {
            pointer,
            archive_path: local_archive,
        });
    }

    let pointer_url = endpoint.pointer_url(&ptr_id);
    let http = SnapshotHttp::new(auth.authorization_header(), retry)?;
    let Some(pointer_bytes) = http.get_optional(&pointer_url).await? else {
        return Ok(RemoteFetchOutcome::NotFound);
    };
    let pointer: RemoteSnapshotPointer = serde_json::from_slice(&pointer_bytes)
        .map_err(|err| SoldrError::Other(format!("invalid remote pointer JSON: {err}")))?;
    if base_already_present(local_bases_dir, &pointer.key_id) {
        return Ok(RemoteFetchOutcome::AlreadyPresent { pointer });
    }

    let archive_url = endpoint.archive_url(&pointer.key_id, &pointer.archive_sha256);
    let Some(archive_bytes) = http.get_optional(&archive_url).await? else {
        return Err(SoldrError::network(
            NetworkFailureKind::ClientError,
            format!(
                "remote pointer references missing archive {}",
                pointer.key_id
            ),
        ));
    };
    let local_archive = dest_dir.join(format!("{}.tar.zst", pointer.key_id));
    write_bytes_atomic(&archive_bytes, &local_archive)?;
    verify_downloaded_sha256(&local_archive, &pointer.archive_sha256)?;
    Ok(RemoteFetchOutcome::Downloaded {
        pointer,
        archive_path: local_archive,
    })
}

fn base_already_present(local_bases_dir: Option<&Path>, key_id: &str) -> bool {
    let Some(private_dir) = local_bases_dir else {
        return false;
    };
    let shared_dir = super::snapshot_read_through::shared_snapshot_bases_dir();
    super::snapshot_read_through::base_present_in_slot_or_shared(
        super::snapshot_read_through::is_store_read_through_enabled(),
        shared_dir.as_deref(),
        private_dir,
        key_id,
    )
}

fn verify_downloaded_sha256(path: &Path, expected_hex: &str) -> Result<(), SoldrError> {
    let (actual_hex, _) = sha256_file_hex(path)?;
    if actual_hex != expected_hex {
        let _ = std::fs::remove_file(path);
        return Err(SoldrError::Other(format!(
            "remote snapshot archive sha256 mismatch (expected {expected_hex}, got {actual_hex})"
        )));
    }
    Ok(())
}

fn write_bytes_atomic(bytes: &[u8], dest: &Path) -> io::Result<()> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = kernal_api::fs::TemporaryFileBuilder::new()
        .prefix(".remote-tmp-")
        .in_directory(parent)?;
    io::Write::write_all(&mut tmp, bytes)?;
    tmp.persist(dest).map_err(|err| err.error)?;
    Ok(())
}

fn write_file_atomic_from_path(src: &Path, dest: &Path) -> io::Result<()> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = kernal_api::fs::TemporaryFileBuilder::new()
        .prefix(".remote-copy-")
        .in_directory(parent)?;
    let tmp_path = tmp.path().to_path_buf();
    std::fs::copy(src, &tmp_path)?;
    tmp.persist(dest).map_err(|err| err.error)?;
    Ok(())
}

/// Resolved input source for `soldr cache snapshot restore`.
pub enum ResolvedRestoreSource {
    None,
    Archive {
        path: PathBuf,
        _fetched_dir: Option<kernal_api::fs::TemporaryDirectory>,
    },
    AlreadyPresent {
        key_id: String,
        compat_key: String,
    },
}

/// Resolve an explicit archive path or optional `--remote` URL into a restore source.
///
/// When `--remote` points at an authenticated HTTP/OCI cache and the latest
/// sealed base already exists under `bases_dir`, returns
/// `ResolvedRestoreSource::AlreadyPresent` without re-downloading the archive.
pub async fn resolve_restore_source(
    archive: Option<PathBuf>,
    remote: Option<&str>,
    repo: &str,
    compat_key: &str,
    bases_dir: &Path,
) -> Result<ResolvedRestoreSource, SoldrError> {
    if let Some(path) = archive {
        return Ok(ResolvedRestoreSource::Archive {
            path,
            _fetched_dir: None,
        });
    }
    let Some(url) = remote else {
        return Ok(ResolvedRestoreSource::None);
    };
    let dl_dir = kernal_api::fs::TemporaryDirectory::in_directory(
        std::env::temp_dir(),
        "soldr-remote-fetch-",
    )?;
    match fetch_latest_snapshot_if_missing(url, repo, compat_key, bases_dir, dl_dir.path()).await? {
        RemoteFetchOutcome::NotFound => Ok(ResolvedRestoreSource::None),
        RemoteFetchOutcome::AlreadyPresent { pointer } => {
            Ok(ResolvedRestoreSource::AlreadyPresent {
                key_id: pointer.key_id,
                compat_key: pointer.compat_key,
            })
        }
        RemoteFetchOutcome::Downloaded { archive_path, .. } => Ok(ResolvedRestoreSource::Archive {
            path: archive_path,
            _fetched_dir: Some(dl_dir),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::http_server::{
        Limits, Request as ServerRequest, Response as ServerResponse, Server,
    };
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    fn fast_retry() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 4,
            base_delay: Duration::from_millis(1),
        }
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    #[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
    async fn bearer_auth_enforced_401_fails_fast_and_valid_token_succeeds() {
        let store: Arc<soldr_platform::sync::Mutex<HashMap<String, Vec<u8>>>> =
            Arc::new(soldr_platform::sync::Mutex::new(HashMap::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let server = Server::bind("127.0.0.1:0".parse().unwrap(), Limits::default())
            .await
            .expect("bind auth server");
        let base_url = format!("http://{}", server.local_addr().unwrap());
        let store_srv = Arc::clone(&store);
        let hits_srv = Arc::clone(&hits);
        let task = kernal_api::rt::tokio::spawn(server.serve(move |req: ServerRequest| {
            let store_srv = Arc::clone(&store_srv);
            let hits_srv = Arc::clone(&hits_srv);
            async move {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let authorized = req.header("authorization") == Some(b"Bearer fleet-secret-token");
                if !authorized {
                    return ServerResponse::new(401, b"unauthorized".to_vec()).unwrap();
                }
                if req.method() == "POST" {
                    store_srv
                        .lock()
                        .insert(req.path().to_string(), req.body().to_vec());
                    ServerResponse::new(201, Vec::new()).unwrap()
                } else {
                    match store_srv.lock().get(req.path()).cloned() {
                        Some(body) => ServerResponse::new(200, body).unwrap(),
                        None => ServerResponse::new(404, Vec::new()).unwrap(),
                    }
                }
            }
        }));

        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let archive = tmp.path().join("snap.tar.zst");
        std::fs::write(&archive, b"pax-zstd-payload-v1").unwrap();

        // Unauthenticated publish must fail fast with 401 and ZERO retries.
        let err = publish_snapshot_archive_with_options(
            &base_url,
            &archive,
            "key123",
            "forge-ci/soldr",
            "compat-1",
            1_700_000_000_000,
            &RemoteAuthConfig::default(),
            fast_retry(),
        )
        .await
        .expect_err("unauthenticated publish must fail");
        assert!(err.to_string().contains("401"), "unexpected error: {err}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "401 must not trigger transient retries"
        );

        // Authenticated publish + fetch roundtrip succeeds cleanly.
        let auth = RemoteAuthConfig::from_token("fleet-secret-token");
        let receipt = publish_snapshot_archive_with_options(
            &base_url,
            &archive,
            "key123",
            "forge-ci/soldr",
            "compat-1",
            1_700_000_000_000,
            &auth,
            fast_retry(),
        )
        .await
        .expect("authenticated publish");
        assert_eq!(receipt.archive_bytes, 19);

        let dl_dir = tmp.path().join("dl");
        let outcome = fetch_latest_snapshot_with_options(
            &base_url,
            "forge-ci/soldr",
            "compat-1",
            None,
            &dl_dir,
            &auth,
            fast_retry(),
        )
        .await
        .expect("authenticated fetch");
        match outcome {
            RemoteFetchOutcome::Downloaded {
                pointer,
                archive_path,
            } => {
                assert_eq!(pointer.key_id, "key123");
                assert_eq!(std::fs::read(archive_path).unwrap(), b"pax-zstd-payload-v1");
            }
            other => panic!("expected Downloaded, got {other:?}"),
        }
        task.abort();
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn transient_503_retries_to_200_and_oci_endpoint_roundtrips_with_warm_short_circuit() {
        let store: Arc<soldr_platform::sync::Mutex<HashMap<String, Vec<u8>>>> =
            Arc::new(soldr_platform::sync::Mutex::new(HashMap::new()));
        let post_attempts = Arc::new(AtomicUsize::new(0));
        let blob_gets = Arc::new(AtomicUsize::new(0));
        let server = Server::bind("127.0.0.1:0".parse().unwrap(), Limits::default())
            .await
            .expect("bind oci server");
        let base_url = format!("http://{}", server.local_addr().unwrap());
        let store_srv = Arc::clone(&store);
        let post_srv = Arc::clone(&post_attempts);
        let blob_srv = Arc::clone(&blob_gets);
        let task = kernal_api::rt::tokio::spawn(server.serve(move |req: ServerRequest| {
            let store_srv = Arc::clone(&store_srv);
            let post_srv = Arc::clone(&post_srv);
            let blob_srv = Arc::clone(&blob_srv);
            async move {
                if req.method() == "POST" {
                    let n = post_srv.fetch_add(1, Ordering::SeqCst);
                    // First two POST attempts return transient HTTP 503.
                    if n < 2 {
                        return ServerResponse::new(503, b"service unavailable".to_vec()).unwrap();
                    }
                    store_srv
                        .lock()
                        .insert(req.path().to_string(), req.body().to_vec());
                    ServerResponse::new(201, Vec::new()).unwrap()
                } else {
                    if req.path().contains("/blobs/") {
                        blob_srv.fetch_add(1, Ordering::SeqCst);
                    }
                    match store_srv.lock().get(req.path()).cloned() {
                        Some(body) => ServerResponse::new(200, body).unwrap(),
                        None => ServerResponse::new(404, Vec::new()).unwrap(),
                    }
                }
            }
        }));

        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let archive = tmp.path().join("oci.tar.zst");
        std::fs::write(&archive, b"oci-pax-archive-bytes").unwrap();
        let oci_url = format!("oci+{base_url}/v2/forge-ci/soldr");
        let auth = RemoteAuthConfig::from_token("oci-tok");

        let receipt = publish_snapshot_archive_with_options(
            &oci_url,
            &archive,
            "ocikey01",
            "forge-ci/soldr",
            "compat-oci",
            1_700_000_000_001,
            &auth,
            fast_retry(),
        )
        .await
        .expect("OCI publish succeeds after transient 503 retries");
        assert!(receipt.archive_url.contains("/blobs/sha256:"));
        assert!(receipt.pointer_url.contains("/manifests/latest-"));
        assert!(post_attempts.load(Ordering::SeqCst) >= 4);

        // First fetch downloads the blob.
        let bases_dir = tmp.path().join("bases");
        let dl_dir = tmp.path().join("dl");
        let first = fetch_latest_snapshot_with_options(
            &oci_url,
            "forge-ci/soldr",
            "compat-oci",
            Some(&bases_dir),
            &dl_dir,
            &auth,
            fast_retry(),
        )
        .await
        .expect("first OCI fetch");
        assert!(matches!(first, RemoteFetchOutcome::Downloaded { .. }));
        assert_eq!(blob_gets.load(Ordering::SeqCst), 1);

        // Materialize local base marker and prove warm short-circuit skips blob GET.
        let local_base = bases_dir.join("ocikey01");
        std::fs::create_dir_all(&local_base).unwrap();
        std::fs::write(local_base.join("manifest.json"), b"{}").unwrap();
        let second = fetch_latest_snapshot_with_options(
            &oci_url,
            "forge-ci/soldr",
            "compat-oci",
            Some(&bases_dir),
            &dl_dir,
            &auth,
            fast_retry(),
        )
        .await
        .expect("warm OCI fetch");
        assert!(matches!(second, RemoteFetchOutcome::AlreadyPresent { .. }));
        assert_eq!(
            blob_gets.load(Ordering::SeqCst),
            1,
            "warm local base must skip downloading the remote blob"
        );
        task.abort();
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn a_digest_mismatch_is_final_on_the_first_download() {
        let pointer = RemoteSnapshotPointer {
            schema_version: 1,
            key_id: "key123".into(),
            compat_key: "compat-1".into(),
            repo: "forge-ci/soldr".into(),
            archive_sha256: "0".repeat(64),
            archive_bytes: 7,
            created_unix_ms: 0,
        };
        let pointer = serde_json::to_vec(&pointer).unwrap();
        let archive_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&archive_reads);
        let server = Server::bind("127.0.0.1:0".parse().unwrap(), Limits::default())
            .await
            .unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let task = kernal_api::rt::tokio::spawn(server.serve(move |req: ServerRequest| {
            let body = if req.path().starts_with("/latest/") {
                pointer.clone()
            } else {
                reads.fetch_add(1, Ordering::SeqCst);
                b"changed".to_vec()
            };
            async move { ServerResponse::new(200, body).unwrap() }
        }));
        let dest = kernal_api::fs::TemporaryDirectory::new().unwrap();

        let error = fetch_latest_snapshot_with_options(
            &url,
            "forge-ci/soldr",
            "compat-1",
            None,
            dest.path(),
            &RemoteAuthConfig::default(),
            fast_retry(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("sha256 mismatch"), "{error}");
        assert_eq!(archive_reads.load(Ordering::SeqCst), 1);
        assert!(!dest.path().join("key123.tar.zst").exists());
        task.abort();
    }
}

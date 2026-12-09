//! Remote archive publish/fetch transport for `soldr cache snapshot`
//! (soldr#4708).
//!
//! Supports both `http://` / `https://` mirrors (via `kernal_api::http::Client`)
//! and `file://<dir>` local/NAS mirrors over the exact same PAX `.tar.zst`
//! archive contract from #4707:
//! - `<remote>/archives/<key_id>.tar.zst` — immutable content-addressed archive
//! - `<remote>/latest/<repo_compat_hash>.json` — latest pointer for `(repo, compat_key)`

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher;
use kernal_api::http::{Client, Limits, Method, Request};
use serde::{Deserialize, Serialize};

use crate::core::{hex_lower, SoldrError};

/// Latest-snapshot pointer stored at `<remote>/latest/<repo_compat_hash>.json`.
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
/// (`http://`, `https://`, or `file://`).
pub async fn publish_snapshot_archive(
    remote_url: &str,
    archive_path: &Path,
    key_id: &str,
    repo: &str,
    compat_key: &str,
    created_unix_ms: u64,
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

    if let Some(local_root) = parse_file_remote(remote_url)? {
        let archive_dest = local_root
            .join("archives")
            .join(format!("{key_id}.tar.zst"));
        let pointer_dest = local_root.join("latest").join(format!("{ptr_id}.json"));
        write_file_atomic_from_path(archive_path, &archive_dest)?;
        write_bytes_atomic(&pointer_bytes, &pointer_dest)?;
        return Ok(RemotePublishReceipt {
            archive_url: format!(
                "{}/archives/{key_id}.tar.zst",
                remote_url.trim_end_matches('/')
            ),
            pointer_url: format!("{}/latest/{ptr_id}.json", remote_url.trim_end_matches('/')),
            archive_sha256,
            archive_bytes,
        });
    }

    let base = remote_url.trim_end_matches('/');
    let archive_url = format!("{base}/archives/{key_id}.tar.zst");
    let pointer_url = format!("{base}/latest/{ptr_id}.json");
    let archive_bytes_vec = std::fs::read(archive_path)?;

    let client = Client::new(Limits::default())
        .map_err(|err| SoldrError::Network(format!("create HTTP client: {err}")))?;
    http_post_bytes(
        &client,
        &archive_url,
        &archive_bytes_vec,
        "application/zstd",
    )
    .await?;
    http_post_bytes(&client, &pointer_url, &pointer_bytes, "application/json").await?;

    Ok(RemotePublishReceipt {
        archive_url,
        pointer_url,
        archive_sha256,
        archive_bytes,
    })
}

/// Fetch the latest compatible snapshot archive for `(repo, compat_key)` from
/// `remote_url` into `dest_dir`, verifying its SHA-256 digest before returning
/// the local downloaded archive path. Returns `Ok(None)` when the remote has
/// no snapshot for `(repo, compat_key)` (404 / NotFound).
pub async fn fetch_latest_snapshot_archive(
    remote_url: &str,
    repo: &str,
    compat_key: &str,
    dest_dir: &Path,
) -> Result<Option<(RemoteSnapshotPointer, PathBuf)>, SoldrError> {
    std::fs::create_dir_all(dest_dir)?;
    let ptr_id = repo_compat_pointer_id(repo, compat_key);

    if let Some(local_root) = parse_file_remote(remote_url)? {
        let pointer_src = local_root.join("latest").join(format!("{ptr_id}.json"));
        let pointer_bytes = match std::fs::read(&pointer_src) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(SoldrError::Io(err)),
        };
        let pointer: RemoteSnapshotPointer = serde_json::from_slice(&pointer_bytes)
            .map_err(|err| SoldrError::Other(format!("invalid remote pointer JSON: {err}")))?;
        let archive_src = local_root
            .join("archives")
            .join(format!("{}.tar.zst", pointer.key_id));
        let local_archive = dest_dir.join(format!("{}.tar.zst", pointer.key_id));
        write_file_atomic_from_path(&archive_src, &local_archive)?;
        verify_downloaded_sha256(&local_archive, &pointer.archive_sha256)?;
        return Ok(Some((pointer, local_archive)));
    }

    let base = remote_url.trim_end_matches('/');
    let pointer_url = format!("{base}/latest/{ptr_id}.json");
    let client = Client::new(Limits::default())
        .map_err(|err| SoldrError::Network(format!("create HTTP client: {err}")))?;
    let Some(pointer_bytes) = http_get_optional(&client, &pointer_url).await? else {
        return Ok(None);
    };
    let pointer: RemoteSnapshotPointer = serde_json::from_slice(&pointer_bytes)
        .map_err(|err| SoldrError::Other(format!("invalid remote pointer JSON: {err}")))?;

    let archive_url = format!("{base}/archives/{}.tar.zst", pointer.key_id);
    let Some(archive_bytes) = http_get_optional(&client, &archive_url).await? else {
        return Err(SoldrError::Network(format!(
            "remote pointer references missing archive {archive_url}"
        )));
    };
    let local_archive = dest_dir.join(format!("{}.tar.zst", pointer.key_id));
    write_bytes_atomic(&archive_bytes, &local_archive)?;
    verify_downloaded_sha256(&local_archive, &pointer.archive_sha256)?;
    Ok(Some((pointer, local_archive)))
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

fn parse_file_remote(remote_url: &str) -> Result<Option<PathBuf>, SoldrError> {
    if let Some(rest) = remote_url.strip_prefix("file://") {
        let trimmed = rest.strip_prefix("localhost").unwrap_or(rest);
        if trimmed.is_empty() {
            return Err(SoldrError::Other(format!(
                "empty file:// remote URL: {remote_url}"
            )));
        }
        return Ok(Some(PathBuf::from(trimmed)));
    }
    if remote_url.starts_with("http://") || remote_url.starts_with("https://") {
        return Ok(None);
    }
    Err(SoldrError::Other(format!(
        "unsupported remote URL scheme (expected http://, https://, or file://): {remote_url}"
    )))
}

async fn http_post_bytes(
    client: &Client,
    url: &str,
    body: &[u8],
    content_type: &str,
) -> Result<(), SoldrError> {
    let req = Request {
        method: Method::Post,
        url,
        headers: &[("content-type", content_type)],
        body,
    };
    let resp = client
        .execute(req)
        .await
        .map_err(|err| SoldrError::Network(format!("POST {url} failed: {err}")))?;
    if !(200..300).contains(&resp.status()) {
        return Err(SoldrError::Network(format!(
            "POST {url} returned HTTP {}",
            resp.status()
        )));
    }
    Ok(())
}

async fn http_get_optional(client: &Client, url: &str) -> Result<Option<Vec<u8>>, SoldrError> {
    let resp = client
        .execute(Request::get(url))
        .await
        .map_err(|err| SoldrError::Network(format!("GET {url} failed: {err}")))?;
    if resp.status() == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&resp.status()) {
        return Err(SoldrError::Network(format!(
            "GET {url} returned HTTP {}",
            resp.status()
        )));
    }
    let bytes = resp
        .into_bytes()
        .await
        .map_err(|err| SoldrError::Network(format!("read body from {url} failed: {err}")))?;
    Ok(Some(bytes))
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

//! Fetching, TTL caching, SHA-256 snapshot pinning, and offline fallback for
//! `toolchain-channels.v1.json` (soldr#5421, soldr#5422).
//!
//! Resolution order:
//! 1. If `expected_sha256` (`SOLDR_TOOLCHAIN_CHANNEL_SHA256`) is set:
//!    * A cached document whose SHA-256 matches `expected_sha256` is returned
//!      immediately regardless of TTL (immutable snapshot pin).
//!    * Otherwise fetch from the `soldr-toolchain` origin failover chain
//!      (trying `sha256/<digest>/toolchain-channels.v1.json` first, then
//!      `toolchain-channels.v1.json`) and fail closed if the digest does not
//!      match. Never silently fall back to stale cache or embedded defaults.
//! 2. Otherwise (normal floating mode):
//!    * Fresh on-disk cache (`<cache>/toolchain-channels.v1.json`, TTL 6 hours)
//!      -> [`ManifestSource::Cached`] with zero network calls.
//!    * Unless offline or `SOLDR_MANIFEST_DISABLE=1`, try the SHA-pinned
//!      catalogue asset first (`forge-ci/soldr-toolchain`, then
//!      `zackees/soldr-toolchain`), then direct origin failover via
//!      [`super::manifest_lookup::fetch_from_origins`] ->
//!      [`ManifestSource::Fetched`], atomically refreshing the cache.
//!    * On any network/origin failure: valid stale cache ->
//!      [`ManifestSource::StaleCached`], else compiled-in default ->
//!      [`ManifestSource::EmbeddedDefault`].

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::manifest_lookup::{
    catalogue_disabled, fetch_from_origins, fetch_verified_catalogue_asset, OriginError, OriginPlan,
};
use super::stream_download;
use crate::core::toolchain_channels::{
    embedded_toolchain_channels_manifest, embedded_toolchain_channels_sha256, sha256_hex,
    ToolchainChannelsManifest, TOOLCHAIN_CHANNELS_ASSET_NAME,
};
use crate::core::toolchain_policy::ManifestSource;
use crate::core::{SoldrError, SoldrPaths};

/// Cache filename under [`SoldrPaths::cache`].
pub const TOOLCHAIN_CHANNELS_CACHE_FILE_NAME: &str = TOOLCHAIN_CHANNELS_ASSET_NAME;

/// Default freshness window for cached `toolchain-channels.v1.json` (6 hours).
pub const DEFAULT_TOOLCHAIN_CHANNELS_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// Wall-clock timeout for one direct origin fetch of `toolchain-channels.v1.json`.
pub const TOOLCHAIN_CHANNELS_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on manifest size to guard against hostile/broken responses.
const MAX_CHANNELS_BODY_BYTES: usize = 512 * 1024;

/// Options controlling [`load_toolchain_channels`].
#[derive(Debug, Clone)]
pub struct ToolchainChannelsLoadOptions {
    /// Immutable SHA-256 snapshot pin (`SOLDR_TOOLCHAIN_CHANNEL_SHA256`).
    pub expected_sha256: Option<String>,
    /// Cache freshness window (defaults to 6 hours).
    pub ttl: Duration,
    /// When true, never touch the network (cache or embedded default only).
    pub offline: bool,
    /// Reference clock for TTL comparisons (injectable for deterministic tests).
    pub now: SystemTime,
}

impl Default for ToolchainChannelsLoadOptions {
    fn default() -> Self {
        Self {
            expected_sha256: None,
            ttl: DEFAULT_TOOLCHAIN_CHANNELS_TTL,
            offline: false,
            now: SystemTime::now(),
        }
    }
}

/// A validated `toolchain-channels.v1.json` manifest plus its content hash and source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedToolchainChannels {
    pub manifest: ToolchainChannelsManifest,
    pub sha256: String,
    pub source: ManifestSource,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedChannelsRecord {
    fetched_at_unix_secs: u64,
    sha256: String,
    body: String,
}

struct ParsedCache {
    manifest: ToolchainChannelsManifest,
    sha256: String,
    fetched_at_unix_secs: u64,
}

/// Path of the cached `toolchain-channels.v1.json` record for this soldr root.
#[must_use]
pub fn toolchain_channels_cache_file(paths: &SoldrPaths) -> PathBuf {
    paths.cache.join(TOOLCHAIN_CHANNELS_CACHE_FILE_NAME)
}

/// Fast, synchronous, network-free lookup returning the cached manifest (fresh
/// or stale) if valid on disk, else the compiled-in embedded default.
#[must_use]
pub fn load_cached_or_embedded_toolchain_channels(paths: &SoldrPaths) -> LoadedToolchainChannels {
    let cache_file = toolchain_channels_cache_file(paths);
    if let Some(cached) = read_cache_record(&cache_file) {
        return LoadedToolchainChannels {
            manifest: cached.manifest,
            sha256: cached.sha256,
            source: ManifestSource::Cached,
        };
    }
    embedded_loaded()
}

/// Load `toolchain-channels.v1.json` using the configured origin failover chain,
/// catalogue lookup, 6-hour atomic cache, and graceful offline fallback.
pub async fn load_toolchain_channels(
    paths: &SoldrPaths,
    options: &ToolchainChannelsLoadOptions,
) -> Result<LoadedToolchainChannels, SoldrError> {
    let cache_file = toolchain_channels_cache_file(paths);
    let expected_sha = normalize_expected_sha256(options.expected_sha256.as_deref())?;
    let cached = read_cache_record(&cache_file);

    if let Some(ref pin) = expected_sha {
        if let Some(hit) = cached.as_ref().filter(|c| c.sha256 == *pin) {
            return Ok(LoadedToolchainChannels {
                manifest: hit.manifest.clone(),
                sha256: hit.sha256.clone(),
                source: ManifestSource::Cached,
            });
        }
        if options.offline {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "SOLDR_TOOLCHAIN_CHANNEL_SHA256={pin} is not present in local cache and offline mode forbids fetching"
                ),
            });
        }
        return fetch_pinned_manifest(paths, &cache_file, pin, options.now).await;
    }

    if let Some(ref hit) = cached {
        if is_fresh(hit.fetched_at_unix_secs, options.ttl, options.now) {
            return Ok(LoadedToolchainChannels {
                manifest: hit.manifest.clone(),
                sha256: hit.sha256.clone(),
                source: ManifestSource::Cached,
            });
        }
    }

    if options.offline || catalogue_disabled() {
        return Ok(fallback_from_cache_or_embedded(cached));
    }

    if let Some(fetched) = try_fetch_via_catalogue(paths).await {
        let _ = write_cache_record(&cache_file, &fetched.sha256, &fetched.body, options.now);
        return Ok(LoadedToolchainChannels {
            manifest: fetched.manifest,
            sha256: fetched.sha256,
            source: ManifestSource::Fetched,
        });
    }

    let resolved_origins = OriginPlan::from_env().resolve().await;
    match fetch_direct_from_origins(&resolved_origins.origins, None).await {
        Ok(fetched) => {
            let _ = write_cache_record(&cache_file, &fetched.sha256, &fetched.body, options.now);
            Ok(LoadedToolchainChannels {
                manifest: fetched.manifest,
                sha256: fetched.sha256,
                source: ManifestSource::Fetched,
            })
        }
        Err(_) => Ok(fallback_from_cache_or_embedded(cached)),
    }
}

/// Pure testable counterpart taking an explicit cache path and origin list
/// (never reads process env vars or global catalogue cache).
pub async fn load_toolchain_channels_from_origins(
    cache_file: &Path,
    origins: &[String],
    options: &ToolchainChannelsLoadOptions,
) -> Result<LoadedToolchainChannels, SoldrError> {
    let expected_sha = normalize_expected_sha256(options.expected_sha256.as_deref())?;
    let cached = read_cache_record(cache_file);

    if let Some(ref pin) = expected_sha {
        if let Some(hit) = cached.as_ref().filter(|c| c.sha256 == *pin) {
            return Ok(LoadedToolchainChannels {
                manifest: hit.manifest.clone(),
                sha256: hit.sha256.clone(),
                source: ManifestSource::Cached,
            });
        }
        if options.offline {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "SOLDR_TOOLCHAIN_CHANNEL_SHA256={pin} is not present in local cache and offline mode forbids fetching"
                ),
            });
        }
        let fetched = fetch_direct_from_origins(origins, Some(pin)).await?;
        verify_pinned_digest(pin, &fetched.sha256)?;
        let _ = write_cache_record(cache_file, &fetched.sha256, &fetched.body, options.now);
        return Ok(LoadedToolchainChannels {
            manifest: fetched.manifest,
            sha256: fetched.sha256,
            source: ManifestSource::Fetched,
        });
    }

    if let Some(ref hit) = cached {
        if is_fresh(hit.fetched_at_unix_secs, options.ttl, options.now) {
            return Ok(LoadedToolchainChannels {
                manifest: hit.manifest.clone(),
                sha256: hit.sha256.clone(),
                source: ManifestSource::Cached,
            });
        }
    }

    if options.offline {
        return Ok(fallback_from_cache_or_embedded(cached));
    }

    match fetch_direct_from_origins(origins, None).await {
        Ok(fetched) => {
            let _ = write_cache_record(cache_file, &fetched.sha256, &fetched.body, options.now);
            Ok(LoadedToolchainChannels {
                manifest: fetched.manifest,
                sha256: fetched.sha256,
                source: ManifestSource::Fetched,
            })
        }
        Err(_) => Ok(fallback_from_cache_or_embedded(cached)),
    }
}

struct FetchedBody {
    manifest: ToolchainChannelsManifest,
    sha256: String,
    body: String,
}

async fn fetch_pinned_manifest(
    paths: &SoldrPaths,
    cache_file: &Path,
    expected_sha: &str,
    now: SystemTime,
) -> Result<LoadedToolchainChannels, SoldrError> {
    if !catalogue_disabled() {
        if let Some(fetched) = try_fetch_via_catalogue(paths).await {
            if fetched.sha256 == expected_sha {
                let _ = write_cache_record(cache_file, &fetched.sha256, &fetched.body, now);
                return Ok(LoadedToolchainChannels {
                    manifest: fetched.manifest,
                    sha256: fetched.sha256,
                    source: ManifestSource::Fetched,
                });
            }
        }
    }
    let resolved_origins = OriginPlan::from_env().resolve().await;
    let fetched = fetch_direct_from_origins(&resolved_origins.origins, Some(expected_sha)).await?;
    verify_pinned_digest(expected_sha, &fetched.sha256)?;
    let _ = write_cache_record(cache_file, &fetched.sha256, &fetched.body, now);
    Ok(LoadedToolchainChannels {
        manifest: fetched.manifest,
        sha256: fetched.sha256,
        source: ManifestSource::Fetched,
    })
}

async fn try_fetch_via_catalogue(paths: &SoldrPaths) -> Option<FetchedBody> {
    for owner in ["forge-ci", "zackees"] {
        if let Ok(bytes) = fetch_verified_catalogue_asset(
            paths,
            owner,
            "soldr-toolchain",
            "assets",
            TOOLCHAIN_CHANNELS_ASSET_NAME,
        )
        .await
        {
            if let Ok(parsed) = parse_fetched_bytes(bytes) {
                return Some(parsed);
            }
        }
    }
    None
}

async fn fetch_direct_from_origins(
    origins: &[String],
    pinned_sha: Option<&str>,
) -> Result<FetchedBody, SoldrError> {
    fetch_from_origins(
        origins,
        TOOLCHAIN_CHANNELS_ASSET_NAME,
        |origin, _is_last| {
            let pinned_sha = pinned_sha.map(str::to_string);
            async move {
                let trimmed = origin.trim_end_matches('/');
                if let Some(sha) = pinned_sha.as_deref() {
                    let content_url =
                        format!("{trimmed}/sha256/{sha}/{TOOLCHAIN_CHANNELS_ASSET_NAME}");
                    match fetch_url_once(&content_url).await {
                        Ok(body) => return Ok(body),
                        Err(OriginError::Unavailable(_)) => {}
                        Err(OriginError::Fatal(err)) => return Err(OriginError::Fatal(err)),
                    }
                }
                let url = format!("{trimmed}/{TOOLCHAIN_CHANNELS_ASSET_NAME}");
                fetch_url_once(&url).await
            }
        },
    )
    .await
}

async fn fetch_url_once(url: &str) -> Result<FetchedBody, OriginError> {
    let safe_url = stream_download::safe_asset_url(url);
    let attempt = async {
        let client = stream_download::control_http_client("toolchain-channels manifest")
            .map_err(OriginError::Fatal)?;
        let response = stream_download::send_control_request_with_timeout(
            stream_download::get_request(&client, url),
            &safe_url,
            TOOLCHAIN_CHANNELS_FETCH_TIMEOUT,
        )
        .await
        .map_err(OriginError::Unavailable)?;
        let status = response.status();
        if !(200..300).contains(&status) {
            let err = SoldrError::Network(format!("{safe_url} returned HTTP {status}"));
            return Err(OriginError::from_status(status, err));
        }
        let body = stream_download::read_control_text(
            response,
            &safe_url,
            TOOLCHAIN_CHANNELS_FETCH_TIMEOUT,
        )
        .await
        .map_err(OriginError::Unavailable)?;
        parse_fetched_bytes(body.into_bytes()).map_err(OriginError::Fatal)
    };
    kernal_api::rt::tokio::time::timeout(TOOLCHAIN_CHANNELS_FETCH_TIMEOUT, attempt)
        .await
        .map_err(|_| {
            OriginError::Unavailable(SoldrError::Network(format!(
                "timed out fetching {safe_url}"
            )))
        })?
}

fn parse_fetched_bytes(bytes: Vec<u8>) -> Result<FetchedBody, SoldrError> {
    if bytes.len() > MAX_CHANNELS_BODY_BYTES {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "{TOOLCHAIN_CHANNELS_ASSET_NAME} exceeds maximum size of {MAX_CHANNELS_BODY_BYTES} bytes"
            ),
        });
    }
    let sha256 = sha256_hex(&bytes);
    let manifest = ToolchainChannelsManifest::parse_and_validate(&bytes)?;
    let body = String::from_utf8(bytes).map_err(|err| SoldrError::InvalidConfiguration {
        message: format!("{TOOLCHAIN_CHANNELS_ASSET_NAME} is not valid UTF-8: {err}"),
    })?;
    Ok(FetchedBody {
        manifest,
        sha256,
        body,
    })
}

fn verify_pinned_digest(expected: &str, actual: &str) -> Result<(), SoldrError> {
    if actual != expected {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "toolchain-channels.v1.json SHA-256 mismatch: expected {expected} (SOLDR_TOOLCHAIN_CHANNEL_SHA256), got {actual}"
            ),
        });
    }
    Ok(())
}

fn normalize_expected_sha256(raw: Option<&str>) -> Result<Option<String>, SoldrError> {
    let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let lower = raw.to_ascii_lowercase();
    if lower.len() != 64 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "invalid SOLDR_TOOLCHAIN_CHANNEL_SHA256 {raw:?}: expected 64 hex characters"
            ),
        });
    }
    Ok(Some(lower))
}

fn fallback_from_cache_or_embedded(cached: Option<ParsedCache>) -> LoadedToolchainChannels {
    if let Some(stale) = cached {
        return LoadedToolchainChannels {
            manifest: stale.manifest,
            sha256: stale.sha256,
            source: ManifestSource::StaleCached,
        };
    }
    embedded_loaded()
}

fn embedded_loaded() -> LoadedToolchainChannels {
    LoadedToolchainChannels {
        manifest: embedded_toolchain_channels_manifest(),
        sha256: embedded_toolchain_channels_sha256(),
        source: ManifestSource::EmbeddedDefault,
    }
}

fn is_fresh(fetched_at_unix_secs: u64, ttl: Duration, now: SystemTime) -> bool {
    if ttl.is_zero() {
        return false;
    }
    let Ok(now_secs) = now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()) else {
        return false;
    };
    now_secs.saturating_sub(fetched_at_unix_secs) <= ttl.as_secs()
}

/// Atomically persist the cached manifest record via a temp file + rename.
pub fn write_cache_record(
    cache_file: &Path,
    sha256: &str,
    body: &str,
    now: SystemTime,
) -> Result<(), SoldrError> {
    let parent = cache_file
        .parent()
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: "toolchain-channels cache file has no parent directory".into(),
        })?;
    std::fs::create_dir_all(parent)?;
    let fetched_at_unix_secs = now
        .duration_since(UNIX_EPOCH)
        .map_err(|err| SoldrError::SystemClock {
            detail: err.to_string(),
        })?
        .as_secs();
    let record = CachedChannelsRecord {
        fetched_at_unix_secs,
        sha256: sha256.to_string(),
        body: body.to_string(),
    };
    let encoded = serde_json::to_vec(&record).map_err(|source| SoldrError::JsonSerialize {
        context: "toolchain-channels cache record",
        source,
    })?;
    let mut temp = kernal_api::fs::TemporaryFile::new_in(parent)?;
    temp.write_all(&encoded)?;
    temp.persist(cache_file)
        .map_err(|err| SoldrError::from(err.error))?;
    Ok(())
}

fn read_cache_record(cache_file: &Path) -> Option<ParsedCache> {
    let bytes = std::fs::read(cache_file).ok()?;
    let record: CachedChannelsRecord = serde_json::from_slice(&bytes).ok()?;
    let actual_sha = sha256_hex(record.body.as_bytes());
    if actual_sha != record.sha256 {
        return None;
    }
    let manifest = ToolchainChannelsManifest::parse_and_validate(record.body.as_bytes()).ok()?;
    Some(ParsedCache {
        manifest,
        sha256: actual_sha,
        fetched_at_unix_secs: record.fetched_at_unix_secs,
    })
}

#[cfg(test)]
#[path = "toolchain_channels_tests.rs"]
mod tests;

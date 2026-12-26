use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use super::*;
use crate::core::toolchain_channels::embedded_toolchain_channels_json;

fn runtime() -> kernal_api::rt::tokio::runtime::Runtime {
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

fn refused_origin() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    format!("http://{addr}")
}

fn spawn_static_server(
    status: u16,
    body: String,
    expected_requests: usize,
) -> (String, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let handle = thread::spawn(move || {
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let reason = if status == 200 { "OK" } else { "Not Found" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), hits, handle)
}

fn sample_manifest_with_floating(rust_channel: &str, msrv_train: &str) -> String {
    serde_json::json!({
        "schema_version": 1,
        "revision": "2026-12-26-live",
        "default_channel": "floating",
        "channels": {
            "floating": {
                "rust": { "channel": rust_channel, "msrv_train": msrv_train },
                "dylint_bundle": "6.6.0-nightly-2026-11-13"
            },
            "canary": {
                "rust": { "channel": "1.102.0", "msrv_train": "1.102" },
                "dylint_bundle": "6.6.0-nightly-2026-11-13"
            }
        },
        "dylint_bundles": {
            "6.6.0-nightly-2026-11-13": {
                "cargo_dylint_version": "6.6.0",
                "dylint_link_version": "6.6.0",
                "dylint_linting_version": "6.6.0",
                "dylint_testing_version": "6.6.0",
                "nightly": "nightly-2026-11-13",
                "rustc_release": "1.102.0-nightly",
                "status": "active"
            }
        }
    })
    .to_string()
}

#[test]
fn offline_without_cache_falls_back_to_embedded_default() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cache = dir.path().join(TOOLCHAIN_CHANNELS_CACHE_FILE_NAME);
    let loaded = runtime()
        .block_on(load_toolchain_channels_from_origins(
            &cache,
            &[refused_origin()],
            &ToolchainChannelsLoadOptions {
                offline: true,
                ..Default::default()
            },
        ))
        .unwrap();
    assert_eq!(loaded.source, ManifestSource::EmbeddedDefault);
    assert_eq!(loaded.sha256, embedded_toolchain_channels_sha256());
    assert_eq!(
        loaded.manifest.channel("floating").unwrap().rust.channel,
        "1.100.1"
    );
}

#[test]
fn fetches_from_failover_origin_caches_and_reuses_within_ttl() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cache = dir.path().join(TOOLCHAIN_CHANNELS_CACHE_FILE_NAME);
    let body = sample_manifest_with_floating("1.101.0", "1.101");
    let expected_sha = sha256_hex(body.as_bytes());
    let (origin_404, hits_404, h1) = spawn_static_server(404, "missing".into(), 1);
    let (origin_ok, hits_ok, h2) = spawn_static_server(200, body, 1);

    let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let fetched = runtime()
        .block_on(load_toolchain_channels_from_origins(
            &cache,
            &[origin_404, origin_ok.clone()],
            &ToolchainChannelsLoadOptions {
                now,
                ..Default::default()
            },
        ))
        .unwrap();
    h1.join().unwrap();
    h2.join().unwrap();

    assert_eq!(hits_404.load(Ordering::SeqCst), 1);
    assert_eq!(hits_ok.load(Ordering::SeqCst), 1);
    assert_eq!(fetched.source, ManifestSource::Fetched);
    assert_eq!(fetched.sha256, expected_sha);
    assert_eq!(
        fetched.manifest.channel("floating").unwrap().rust.channel,
        "1.101.0"
    );

    // Within 6h TTL, must return Cached without hitting any origin.
    let cached = runtime()
        .block_on(load_toolchain_channels_from_origins(
            &cache,
            &[refused_origin()],
            &ToolchainChannelsLoadOptions {
                now: now + Duration::from_secs(3600),
                ..Default::default()
            },
        ))
        .unwrap();
    assert_eq!(cached.source, ManifestSource::Cached);
    assert_eq!(cached.sha256, expected_sha);

    // Past 6h TTL and unreachable origin -> falls back to StaleCached!
    let stale = runtime()
        .block_on(load_toolchain_channels_from_origins(
            &cache,
            &[refused_origin()],
            &ToolchainChannelsLoadOptions {
                now: now + DEFAULT_TOOLCHAIN_CHANNELS_TTL + Duration::from_secs(60),
                ..Default::default()
            },
        ))
        .unwrap();
    assert_eq!(stale.source, ManifestSource::StaleCached);
    assert_eq!(stale.sha256, expected_sha);
}

#[test]
fn snapshot_sha256_pin_verifies_digest_and_fails_closed_on_mismatch() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cache = dir.path().join(TOOLCHAIN_CHANNELS_CACHE_FILE_NAME);
    let body = sample_manifest_with_floating("1.101.0", "1.101");
    let good_sha = sha256_hex(body.as_bytes());
    let wrong_sha = "0".repeat(64);

    // Server serves content-addressed URL on 1st request, fails on mismatch.
    let (origin, _hits, handle) = spawn_static_server(200, body.clone(), 2);

    // Mismatched pin MUST fail closed (never fall back to embedded default).
    let err = runtime()
        .block_on(load_toolchain_channels_from_origins(
            &cache,
            std::slice::from_ref(&origin),
            &ToolchainChannelsLoadOptions {
                expected_sha256: Some(wrong_sha),
                ..Default::default()
            },
        ))
        .unwrap_err();
    assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");

    // Matching pin succeeds and caches.
    let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let loaded = runtime()
        .block_on(load_toolchain_channels_from_origins(
            &cache,
            &[origin],
            &ToolchainChannelsLoadOptions {
                expected_sha256: Some(good_sha.clone()),
                now,
                ..Default::default()
            },
        ))
        .unwrap();
    handle.join().unwrap();
    assert_eq!(loaded.source, ManifestSource::Fetched);
    assert_eq!(loaded.sha256, good_sha);

    // Matching pin hits cache even after TTL expires (immutable snapshot).
    let pinned_hit = runtime()
        .block_on(load_toolchain_channels_from_origins(
            &cache,
            &[refused_origin()],
            &ToolchainChannelsLoadOptions {
                expected_sha256: Some(good_sha.clone()),
                now: now + Duration::from_secs(365 * 24 * 3600),
                ..Default::default()
            },
        ))
        .unwrap();
    assert_eq!(pinned_hit.source, ManifestSource::Cached);
    assert_eq!(pinned_hit.sha256, good_sha);
}

#[test]
fn corrupted_cache_record_is_ignored_and_falls_back_to_embedded() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cache = dir.path().join(TOOLCHAIN_CHANNELS_CACHE_FILE_NAME);
    // Tampered sha256 in cache record.
    write_cache_record(
        &cache,
        &"f".repeat(64),
        embedded_toolchain_channels_json(),
        SystemTime::now(),
    )
    .unwrap();

    let loaded = runtime()
        .block_on(load_toolchain_channels_from_origins(
            &cache,
            &[refused_origin()],
            &ToolchainChannelsLoadOptions {
                offline: true,
                ..Default::default()
            },
        ))
        .unwrap();
    assert_eq!(loaded.source, ManifestSource::EmbeddedDefault);
}

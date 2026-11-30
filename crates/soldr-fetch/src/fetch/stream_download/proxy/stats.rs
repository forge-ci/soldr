use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::store;
use crate::platform::sync::Mutex;

/// Counters for one running proxy.
#[derive(Debug, Default)]
pub struct ProxyStats {
    /// Requests served from the blob store.
    pub hits: AtomicU64,
    /// Upstream GETs issued by the proxy.
    pub upstream_fetches: AtomicU64,
    /// Upstream bodies rejected because they did not match the digest.
    pub verify_failed: AtomicU64,
    /// Requests streamed without storing (no digest, or a range).
    pub passthrough: AtomicU64,
    /// Digest-less requests answered through the URL -> digest index.
    pub index_hits: AtomicU64,
    /// Mutable-route requests served from the store within their TTL or
    /// after a 304 revalidation.
    pub mutable_hits: AtomicU64,
    /// Mutable-route conditional requests sent upstream.
    pub revalidations: AtomicU64,
    /// Requests answered from a cached 404/410.
    pub negative_hits: AtomicU64,
    /// Mutable bodies served past their TTL because the upstream failed.
    pub stale_served: AtomicU64,
    /// Trees published by the background worker.
    pub tree_extracted: AtomicU64,
    /// Background extraction failures.
    pub tree_extract_failed: AtomicU64,
    /// Background notifications dropped when the worker could not accept them.
    pub tree_extract_dropped: AtomicU64,
    /// Read-only tree hits reported by consumers.
    pub tree_hits: AtomicU64,
    persist_lock: Mutex<()>,
    /// Bytes per route prefix (`-` for unrouted requests).
    pub routes: Mutex<BTreeMap<String, RouteBytes>>,
}

/// Byte counters for one route.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RouteBytes {
    /// Requests served from the cache.
    pub hits: u64,
    /// Requests that needed an origin response.
    pub misses: u64,
    /// Body bytes sent to clients.
    pub served: u64,
    /// Body bytes read from the upstream.
    pub upstream: u64,
    /// Body bytes sent to clients from the store, without an upstream body.
    pub saved: u64,
}

impl ProxyStats {
    pub(super) fn account(&self, label: &str, bytes: RouteBytes) {
        let mut routes = self.routes.lock();
        let entry = routes.entry(label.to_owned()).or_default();
        entry.hits += bytes.hits;
        entry.misses += bytes.misses;
        entry.served += bytes.served;
        entry.upstream += bytes.upstream;
        entry.saved += bytes.saved;
    }

    pub(super) fn request(&self, label: &str, hit: bool) {
        self.account(
            label,
            RouteBytes {
                hits: u64::from(hit),
                misses: u64::from(!hit),
                ..RouteBytes::default()
            },
        );
    }

    /// The counters of the route with `prefix`.
    pub fn route_bytes(&self, prefix: &str) -> RouteBytes {
        self.routes.lock().get(prefix).copied().unwrap_or_default()
    }

    pub(super) fn persist(&self, store_dir: &Path) {
        let _guard = self.persist_lock.lock();
        let _ = store::write_atomic(
            store_dir,
            &store_dir.join("stats.json"),
            self.to_json().as_bytes(),
        );
    }

    fn to_json(&self) -> String {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let routes: serde_json::Map<String, serde_json::Value> = self
            .routes
            .lock()
            .iter()
            .map(|(prefix, bytes)| {
                (
                    prefix.clone(),
                    serde_json::json!({
                        "hits": bytes.hits,
                        "misses": bytes.misses,
                        "bytes_served": bytes.served,
                        "bytes_upstream": bytes.upstream,
                        "bytes_saved": bytes.saved,
                    }),
                )
            })
            .collect();
        serde_json::json!({
            "negative_hits": load(&self.negative_hits),
            "stale_served": load(&self.stale_served),
            "routes": routes,
            "hits": load(&self.hits),
            "upstream_fetches": load(&self.upstream_fetches),
            "verify_failed": load(&self.verify_failed),
            "passthrough": load(&self.passthrough),
            "index_hits": load(&self.index_hits),
            "mutable_hits": load(&self.mutable_hits),
            "revalidations": load(&self.revalidations),
            "tree_extracted": load(&self.tree_extracted),
            "tree_extract_failed": load(&self.tree_extract_failed),
            "tree_extract_dropped": load(&self.tree_extract_dropped),
            "tree_hits": load(&self.tree_hits),
        })
        .to_string()
    }
}

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::store;

tokio::task_local! {
    pub(super) static JOB: (String, String);
}
use crate::platform::sync::Mutex;

/// Counters for one running proxy.
#[derive(Debug, Default)]
pub struct ProxyStats {
    /// Requests served from the blob store.
    pub hits: AtomicU64,
    /// Upstream GETs issued by the proxy.
    pub peer_hits: AtomicU64,
    pub peer_bytes: AtomicU64,
    pub peer_mismatches: AtomicU64,
    pub peer_hedge_wins: AtomicU64,
    pub upstream_fetches: AtomicU64,
    /// Attempts to download an Actions cache archive from its origin.
    pub actions_archive_upstream_gets: AtomicU64,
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
    jobs: Mutex<BTreeMap<String, JobCounters>>,
    /// Bytes per route prefix (`-` for unrouted requests).
    pub routes: Mutex<BTreeMap<String, RouteBytes>>,
}

#[derive(Debug, Default)]
struct JobCounters {
    routes: BTreeMap<String, RouteBytes>,
    requests: BTreeMap<(String, String, bool, &'static str), u64>,
}

impl JobCounters {
    fn json(&self) -> serde_json::Value {
        let requests: Vec<_> = self
            .requests
            .iter()
            .map(|((host, route, hit, reason), total)| {
                serde_json::json!({
                    "host": host,
                    "route": route,
                    "result": if *hit { "hit" } else { "miss" },
                    "reason": reason,
                    "total": total,
                })
            })
            .collect();
        serde_json::json!({ "routes": self.routes, "requests": requests })
    }
}

/// Byte counters for one route.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct RouteBytes {
    /// Requests served from the cache.
    pub hits: u64,
    /// Requests that needed an origin response.
    pub misses: u64,
    /// Body bytes sent to clients.
    #[serde(rename = "bytes_served")]
    pub served: u64,
    /// Body bytes read from the upstream.
    #[serde(rename = "bytes_upstream")]
    pub upstream: u64,
    /// Body bytes sent to clients from the store, without an upstream body.
    #[serde(rename = "bytes_saved")]
    pub saved: u64,
}

impl ProxyStats {
    pub(super) fn actions_archive_get(&self) {
        self.upstream_fetches.fetch_add(1, Ordering::Relaxed);
        self.actions_archive_upstream_gets
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn account(&self, label: &str, bytes: RouteBytes) {
        self.routes
            .lock()
            .entry(label.to_owned())
            .or_default()
            .add(bytes);
        let _ = JOB.try_with(|(job, host)| {
            let mut jobs = self.jobs.lock();
            jobs.entry(job.clone())
                .or_default()
                .routes
                .entry(if label == "-" {
                    host.clone()
                } else {
                    label.to_owned()
                })
                .or_default()
                .add(bytes);
        });
    }

    pub fn job_route_bytes(&self, job: &str, route: &str) -> RouteBytes {
        self.jobs
            .lock()
            .get(job)
            .and_then(|job| job.routes.get(route))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn request(&self, label: &str, hit: bool, reason: &'static str) {
        self.account(
            label,
            RouteBytes {
                hits: u64::from(hit),
                misses: u64::from(!hit),
                ..RouteBytes::default()
            },
        );
        let _ = JOB.try_with(|(job, host)| {
            let mut jobs = self.jobs.lock();
            *jobs
                .entry(job.clone())
                .or_default()
                .requests
                .entry((host.clone(), label.to_owned(), hit, reason))
                .or_default() += 1;
        });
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
        let jobs: serde_json::Map<_, _> = self
            .jobs
            .lock()
            .iter()
            .map(|(job, counters)| (job.clone(), counters.json()))
            .collect();
        serde_json::json!({
            "negative_hits": load(&self.negative_hits),
            "stale_served": load(&self.stale_served),
            "routes": &*self.routes.lock(),
            "jobs": jobs,
            "hits": load(&self.hits),
            "peer_hits": load(&self.peer_hits),
            "peer_bytes": load(&self.peer_bytes),
            "peer_mismatches": load(&self.peer_mismatches),
            "peer_hedge_wins": load(&self.peer_hedge_wins),
            "upstream_fetches": load(&self.upstream_fetches),
            "actions_archive_upstream_gets": load(&self.actions_archive_upstream_gets),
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

impl RouteBytes {
    fn add(&mut self, bytes: Self) {
        self.hits += bytes.hits;
        self.misses += bytes.misses;
        self.served += bytes.served;
        self.upstream += bytes.upstream;
        self.saved += bytes.saved;
    }
}

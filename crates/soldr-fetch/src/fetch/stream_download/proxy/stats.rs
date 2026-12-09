use std::collections::BTreeMap;
use std::io;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::store;

kernal_api::rt::tokio::task_local! {
    pub(super) static JOB: (String, String);
}
use crate::platform::sync::{Condvar, Mutex};

type StatsShutdown = kernal_api::rt::tokio::sync::oneshot::Sender<io::Result<()>>;

const PERSIST_WAIT_SLICE: Duration = Duration::from_secs(1);

/// Background coalescing writer for `<store>/stats.json`.
///
/// Request handlers and background workers notify this persister instead of
/// running blocking disk I/O on a `tokio-rt-worker` thread or
/// holding a tracked `Mutex` across `store::write_atomic`.
#[derive(Clone)]
pub(super) struct StatsPersister {
    tx: kernal_api::rt::tokio::sync::mpsc::Sender<Option<StatsShutdown>>,
}

impl StatsPersister {
    pub(super) fn start(store_dir: PathBuf, stats: Arc<ProxyStats>) -> Self {
        Self::start_with_writer(stats, move |stats| stats.persist(&store_dir))
    }

    fn start_with_writer<F>(stats: Arc<ProxyStats>, write: F) -> Self
    where
        F: Fn(&ProxyStats) -> io::Result<()> + Send + Sync + 'static,
    {
        // Capacity 1 coalesces bursts while a write is in flight: once the
        // worker pops a notification it snapshots the latest counters and runs
        // `write` on Tokio's blocking pool; any updates arriving during that
        // write leave at most one queued follow-up pass.
        let (tx, mut rx) = kernal_api::rt::tokio::sync::mpsc::channel::<Option<StatsShutdown>>(1);
        let write = Arc::new(write);
        kernal_api::rt::tokio::spawn(async move {
            while let Some(shutdown) = rx.recv().await {
                let stats = Arc::clone(&stats);
                let write = Arc::clone(&write);
                let result = kernal_api::rt::tokio::task::spawn_blocking(move || write(&stats))
                    .await
                    .map_err(io::Error::other)
                    .flatten();
                if let Some(ack) = shutdown {
                    let _ = ack.send(result);
                    break;
                }
            }
        });
        Self { tx }
    }

    /// Queue a coalesced background write of `stats.json` without blocking.
    pub(super) fn schedule(&self) {
        let _ = self.tx.try_send(None);
    }

    pub(super) async fn shutdown(&self) -> io::Result<()> {
        let (ack, done) = kernal_api::rt::tokio::sync::oneshot::channel();
        self.tx.send(Some(ack)).await.map_err(io::Error::other)?;
        done.await.map_err(io::Error::other)?
    }
}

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
    /// Actions-origin archive block attempts that failed transiently and were retried.
    pub actions_archive_block_retries: AtomicU64,
    /// Actions-origin archive blocks that failed terminally (exhausted retries or generation mismatch).
    pub actions_archive_block_failures: AtomicU64,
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
    /// Held only briefly to claim/release the active persist slot; never held
    /// across `to_json` or blocking disk I/O (`soldr#3836`).
    persist_writing: Mutex<bool>,
    persist_done: Condvar,
    jobs: Mutex<BTreeMap<String, JobCounters>>,
    /// Bytes per route prefix (`-` for unrouted requests).
    pub routes: Mutex<BTreeMap<String, RouteBytes>>,
}

#[derive(Debug, Default, Clone)]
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

    pub(super) fn persist(&self, store_dir: &Path) -> io::Result<()> {
        self.persist_with(|bytes| {
            store::write_atomic(store_dir, &store_dir.join("stats.json"), bytes)
        })
    }

    fn persist_with<T>(&self, write: impl FnOnce(&[u8]) -> T) -> T {
        let mut writing = self.persist_writing.lock();
        while *writing {
            (writing, _) =
                self.persist_done
                    .wait_timeout_while(writing, PERSIST_WAIT_SLICE, |active| *active);
        }
        *writing = true;
        drop(writing);

        struct Release<'a>(&'a ProxyStats);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                *self.0.persist_writing.lock() = false;
                self.0.persist_done.notify_all();
            }
        }
        let _release = Release(self);

        let json = self.to_json();
        write(json.as_bytes())
    }

    fn to_json(&self) -> String {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let jobs_snapshot = self.jobs.lock().clone();
        let routes_snapshot = self.routes.lock().clone();
        let jobs: serde_json::Map<_, _> = jobs_snapshot
            .into_iter()
            .map(|(job, counters)| (job, counters.json()))
            .collect();
        serde_json::json!({
            "negative_hits": load(&self.negative_hits),
            "stale_served": load(&self.stale_served),
            "routes": routes_snapshot,
            "jobs": jobs,
            "hits": load(&self.hits),
            "peer_hits": load(&self.peer_hits),
            "peer_bytes": load(&self.peer_bytes),
            "peer_mismatches": load(&self.peer_mismatches),
            "peer_hedge_wins": load(&self.peer_hedge_wins),
            "upstream_fetches": load(&self.upstream_fetches),
            "actions_archive_upstream_gets": load(&self.actions_archive_upstream_gets),
            "actions_archive_block_retries": load(&self.actions_archive_block_retries),
            "actions_archive_block_failures": load(&self.actions_archive_block_failures),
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

#[cfg(test)]
#[path = "stats_tests.rs"]
mod tests;

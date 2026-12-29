//! Best-effort population of the shared extracted-tree store.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use kernal_api::hash::Sha256Hasher;
use kernal_api::rt::tokio::runtime::Handle;
use kernal_api::rt::tokio::task::AbortHandle;

use crate::core::SoldrError;
use crate::fetch::extract_cache;
use crate::fetch::manifest_lookup::{
    copy_and_hash, get_or_fetch, AssetTransport, ManifestEntry, ManifestIndex,
};
use crate::platform::sync::Mutex;
use crate::platform::wait::LONG_CHILD;

use super::super::DIRECT_ONLY;
use super::stats::StatsPersister;
use super::{quota, store, ProxyStats};

const QUEUE_DEPTH: usize = 64;

#[derive(Debug)]
enum CatalogueFetch {
    Ready(ArchiveIndex),
    TimedOut,
    Shutdown,
}

pub(super) struct TreeWorker {
    sender: Mutex<Option<mpsc::SyncSender<(PathBuf, String)>>>,
    stats: Arc<ProxyStats>,
    shutdown: Arc<AtomicBool>,
    inflight_fetch: Arc<Mutex<Option<AbortHandle>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl TreeWorker {
    pub(super) fn start(
        root: PathBuf,
        stats: Arc<ProxyStats>,
        stats_persister: StatsPersister,
    ) -> io::Result<Self> {
        let runtime = Handle::current();
        let shutdown = Arc::new(AtomicBool::new(false));
        let inflight_fetch = Arc::new(Mutex::new(None));
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_fetch = Arc::clone(&inflight_fetch);
        let counters = Arc::clone(&stats);
        Self::start_worker(stats, shutdown, inflight_fetch, move |jobs| {
            let mut catalogue: Option<ArchiveIndex> = None;
            let mut attempted = HashSet::new();
            for (cache, digest) in jobs {
                if worker_shutdown.load(Ordering::Acquire) {
                    break;
                }
                let archives = match catalogue.as_ref() {
                    Some(archives) => archives,
                    None => match fetch_archives(&runtime, &worker_shutdown, &worker_fetch) {
                        CatalogueFetch::Ready(archives) => catalogue.insert(archives),
                        CatalogueFetch::TimedOut => catalogue.insert(ArchiveIndex::new()),
                        CatalogueFetch::Shutdown => break,
                    },
                };
                if let Some(entries) = archives.get(&digest) {
                    for entry in entries {
                        if worker_shutdown.load(Ordering::Acquire) {
                            return;
                        }
                        populate(
                            &root,
                            &cache,
                            entry,
                            &counters,
                            &stats_persister,
                            &mut attempted,
                        );
                    }
                }
            }
        })
    }

    fn start_worker(
        stats: Arc<ProxyStats>,
        shutdown: Arc<AtomicBool>,
        inflight_fetch: Arc<Mutex<Option<AbortHandle>>>,
        body: impl FnOnce(mpsc::Receiver<(PathBuf, String)>) + Send + 'static,
    ) -> io::Result<Self> {
        let (sender, jobs) = mpsc::sync_channel::<(PathBuf, String)>(QUEUE_DEPTH);
        let thread = std::thread::Builder::new()
            .name("soldr-tree-extract".into())
            .spawn(move || {
                crate::platform::process::lower_current_thread_priority();
                body(jobs);
            })?;
        Ok(Self {
            sender: Mutex::new(Some(sender)),
            stats,
            shutdown,
            inflight_fetch,
            thread: Mutex::new(Some(thread)),
        })
    }

    pub(super) fn enqueue(&self, cache: &Path, digest: &str) {
        let sent = self.sender.lock().as_ref().is_some_and(|sender| {
            sender
                .try_send((cache.to_path_buf(), digest.to_owned()))
                .is_ok()
        });
        if !sent {
            self.stats
                .tree_extract_dropped
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn signal_stop(&self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(abort) = self.inflight_fetch.lock().take() {
            abort.abort();
        }
        drop(self.sender.lock().take());
    }

    /// Stop accepting new extractions, abort any in-flight catalogue fetch,
    /// and wait (on the blocking pool) for the `"soldr-tree-extract"` OS
    /// thread to finish any active extraction and exit (soldr#5568).
    pub(super) async fn shutdown(&self) -> io::Result<()> {
        self.signal_stop();
        let Some(thread) = self.thread.lock().take() else {
            return Ok(());
        };
        kernal_api::rt::tokio::task::spawn_blocking(move || {
            crate::platform::wait::join_for(thread, soldr_platform::durability::FLUSH_BUDGET)
                .map_err(|(_, error)| io::Error::from(error))
        })
        .await
        .map_err(io::Error::other)?
    }
}

pub(super) async fn shutdown_opt(worker: Option<&TreeWorker>) -> io::Result<()> {
    match worker {
        Some(worker) => worker.shutdown().await,
        None => Ok(()),
    }
}

impl Drop for TreeWorker {
    fn drop(&mut self) {
        // Non-blocking fallback for ungraceful drops (aborted tasks): never
        // join the OS thread on Drop so Tokio executors cannot be stalled.
        self.signal_stop();
    }
}

fn fetch_archives(
    runtime: &Handle,
    shutdown: &AtomicBool,
    inflight_fetch: &Mutex<Option<AbortHandle>>,
) -> CatalogueFetch {
    fetch_archives_with(runtime, shutdown, inflight_fetch, || {
        DIRECT_ONLY.scope((), get_or_fetch())
    })
}

fn fetch_archives_with<F>(
    runtime: &Handle,
    shutdown: &AtomicBool,
    inflight_fetch: &Mutex<Option<AbortHandle>>,
    load: impl FnOnce() -> F,
) -> CatalogueFetch
where
    F: std::future::Future<Output = Arc<ManifestIndex>> + Send + 'static,
{
    if shutdown.load(Ordering::Acquire) {
        return CatalogueFetch::Shutdown;
    }
    let (tx, rx) = mpsc::sync_channel(1);
    // Run the catalogue lookup as a runtime-owned task rather than calling
    // `Handle::block_on` from this background OS thread (soldr#5501). Tokio
    // cancels spawned tasks before tearing down its time/IO drivers, avoiding
    // "A Tokio 1.x context was found, but it is being shutdown." panics on
    // teardown while allowing `TreeWorker::drop` to abort an in-flight lookup
    // immediately without blocking the dropping runtime thread.
    let task = runtime.spawn({
        let future = load();
        async move {
            let index = future.await;
            let _ = tx.try_send(index);
        }
    });
    let abort = task.abort_handle();
    {
        let mut slot = inflight_fetch.lock();
        if shutdown.load(Ordering::Acquire) {
            abort.abort();
            return CatalogueFetch::Shutdown;
        }
        *slot = Some(abort.clone());
    }
    struct ClearFetch<'a> {
        slot: &'a Mutex<Option<AbortHandle>>,
        abort: AbortHandle,
    }
    impl Drop for ClearFetch<'_> {
        fn drop(&mut self) {
            *self.slot.lock() = None;
            self.abort.abort();
        }
    }
    let _clear = ClearFetch {
        slot: inflight_fetch,
        abort,
    };
    match rx.recv_timeout(LONG_CHILD) {
        Ok(index) => CatalogueFetch::Ready(index_archives(&index)),
        Err(mpsc::RecvTimeoutError::Timeout) => CatalogueFetch::TimedOut,
        Err(mpsc::RecvTimeoutError::Disconnected) => CatalogueFetch::Shutdown,
    }
}

type ArchiveIndex = HashMap<String, Vec<Arc<ManifestEntry>>>;

fn index_archives(index: &ManifestIndex) -> ArchiveIndex {
    let mut archives = ArchiveIndex::new();
    for entry in &index.entries {
        if extract_cache::profiles(entry).is_empty() {
            continue;
        }
        let entry = Arc::new(entry.clone());
        match &entry.transport {
            AssetTransport::Direct { .. } => {
                archives
                    .entry(entry.sha256.clone())
                    .or_default()
                    .push(entry);
            }
            AssetTransport::Multipart { parts } => {
                for part in parts {
                    archives
                        .entry(part.sha256.clone())
                        .or_default()
                        .push(Arc::clone(&entry));
                }
            }
        }
    }
    archives
}

fn populate(
    root: &Path,
    store_dir: &Path,
    entry: &ManifestEntry,
    stats: &ProxyStats,
    stats_persister: &StatsPersister,
    attempted: &mut HashSet<String>,
) {
    with_ready_blobs(store_dir, entry, || {
        for (profile, extractor) in extract_cache::profiles(entry) {
            let key = profile.key();
            if !attempted.insert(key.clone()) {
                continue;
            }
            match extract_cache::populate(root, profile, |tree| {
                with_archive(store_dir, entry, |archive| extractor.extract(archive, tree))
            }) {
                Ok(true) => {
                    stats.tree_extracted.fetch_add(1, Ordering::Relaxed);
                }
                Ok(false) => continue,
                Err(error) => {
                    eprintln!("soldr proxy: background extraction {key} failed: {error}");
                    stats.tree_extract_failed.fetch_add(1, Ordering::Relaxed);
                }
            }
            stats_persister.schedule();
        }
    });
}

fn with_ready_blobs(store_dir: &Path, entry: &ManifestEntry, read: impl FnOnce()) {
    // Keep quota GC out from the existence check through archive extraction.
    let Ok(_lease) = quota::lease_blocking(store_dir) else {
        return;
    };
    let ready = match &entry.transport {
        AssetTransport::Direct { .. } => store::blob_path(store_dir, &entry.sha256).is_file(),
        AssetTransport::Multipart { parts } => parts
            .iter()
            .all(|part| store::blob_path(store_dir, &part.sha256).is_file()),
    };
    if ready {
        read();
    }
}

fn with_archive(
    store_dir: &Path,
    entry: &ManifestEntry,
    extract: impl FnOnce(&Path) -> Result<(), SoldrError>,
) -> Result<(), SoldrError> {
    match &entry.transport {
        AssetTransport::Direct { .. } => extract(&store::blob_path(store_dir, &entry.sha256)),
        AssetTransport::Multipart { parts } => {
            let mut archive = kernal_api::fs::TemporaryFile::new_in(store_dir.join("tmp"))?;
            let mut hasher = Sha256Hasher::new();
            let mut bytes = 0u64;
            for part in parts {
                let mut blob = File::open(store::blob_path(store_dir, &part.sha256))?;
                bytes = bytes.saturating_add(copy_and_hash(&mut blob, &mut archive, &mut hasher)?);
            }
            if bytes != entry.size_bytes || hasher.finalize().to_hex() != entry.sha256 {
                return Err(SoldrError::IntegrityVerification {
                    message: "catalogue multipart archive failed final verification".into(),
                });
            }
            extract(archive.path())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn quota_gc_skips_in_flight_tree_worker_read() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let store_dir = dir.path();
        let contents = b"tree worker archive";
        let entry = ManifestEntry {
            owner: "forge-ci".into(),
            repo: "zccache".into(),
            tag: "v1".into(),
            asset: "zccache.tar.gz".into(),
            transport: AssetTransport::Direct { urls: Vec::new() },
            sha256: store::sha256_hex(contents),
            size_bytes: contents.len() as u64,
            min_client_version: None,
            source_path: None,
        };
        let blob = store::blob_path(store_dir, &entry.sha256);
        fs::create_dir_all(blob.parent().unwrap()).unwrap();
        fs::write(&blob, contents).unwrap();

        let mut read = false;
        with_ready_blobs(store_dir, &entry, || {
            with_archive(store_dir, &entry, |archive| {
                let report = store::gc(store_dir, 0).unwrap();
                assert!(report.busy);
                assert!(report.evicted.is_empty());
                assert_eq!(fs::read(archive).unwrap(), contents);
                read = true;
                Ok(())
            })
            .unwrap();
        });
        assert!(read);

        let report = store::gc(store_dir, 0).unwrap();
        assert!(!report.busy);
        assert_eq!(report.evicted, [entry.sha256]);
        assert!(!blob.exists());
    }

    #[test]
    fn runtime_teardown_cancels_inflight_catalogue_fetch_without_panic() {
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let inflight_fetch = Arc::new(Mutex::new(None));
        let (started_tx, started_rx) = mpsc::sync_channel(1);

        let worker_shutdown = Arc::clone(&shutdown);
        let worker_fetch = Arc::clone(&inflight_fetch);
        let worker = std::thread::spawn(move || {
            fetch_archives_with(
                &handle,
                &worker_shutdown,
                &worker_fetch,
                move || async move {
                    let _ = started_tx.send(());
                    kernal_api::rt::tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    Arc::new(ManifestIndex::empty())
                },
            )
        });

        // Drive the current_thread runtime just long enough for the spawned
        // catalogue task to register its timer, then drop the runtime directly.
        runtime.block_on(async {
            while started_rx.try_recv().is_err() {
                kernal_api::rt::tokio::task::yield_now().await;
            }
        });
        drop(runtime);

        let outcome = worker
            .join()
            .expect("tree worker must not panic on Tokio shutdown");
        assert!(matches!(outcome, CatalogueFetch::Shutdown));
    }

    #[kernal_api::rt::tokio::test(
        crate = "kernal_api::rt::tokio",
        flavor = "multi_thread",
        worker_threads = 2
    )]
    async fn serve_until_waits_for_inflight_tree_worker_before_persisting_stats() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let store_dir = dir.path().to_path_buf();
        let mut proxy =
            super::super::Proxy::bind("127.0.0.1:0".parse().unwrap(), store_dir.clone(), None)
                .await
                .unwrap();

        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let worker_exited = Arc::new(AtomicBool::new(false));

        let stats = Arc::clone(&proxy.inner.stats);
        let stats_persister = proxy.inner.stats_persister.clone();
        let stamp_path = store_dir.join("trees/v1/test-tree/stamp.json");
        let marker_path = stamp_path.clone();
        let exited_flag = Arc::clone(&worker_exited);
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let inflight_fetch = Arc::new(Mutex::new(None));
        let worker = TreeWorker::start_worker(
            Arc::clone(&stats),
            shutdown_flag,
            inflight_fetch,
            move |jobs| {
                struct MarkExit(Arc<AtomicBool>);
                impl Drop for MarkExit {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Release);
                    }
                }
                let _mark = MarkExit(exited_flag);
                for (_cache, _digest) in jobs {
                    let _ = started_tx.send(());
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .expect("test must release in-flight extraction");
                    fs::create_dir_all(marker_path.parent().unwrap()).unwrap();
                    fs::write(&marker_path, b"{\"ok\":true}").unwrap();
                    soldr_platform::durability::record_published(&marker_path);
                    stats.tree_extracted.fetch_add(1, Ordering::Relaxed);
                    stats_persister.schedule();
                }
            },
        )
        .unwrap();
        worker.enqueue(&store_dir, "deadbeef");
        Arc::get_mut(&mut proxy.inner)
            .expect("unique proxy inner")
            .trees = Some(worker);

        kernal_api::rt::tokio::task::spawn_blocking(move || {
            started_rx.recv_timeout(std::time::Duration::from_secs(5))
        })
        .await
        .unwrap()
        .expect("tree worker must start processing job");

        let (shutdown_tx, shutdown_rx) = kernal_api::rt::tokio::sync::oneshot::channel::<()>();
        let serve_task = kernal_api::rt::tokio::spawn(async move {
            proxy
                .serve_until(async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });

        shutdown_tx.send(()).unwrap();
        kernal_api::rt::tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !serve_task.is_finished(),
            "serve_until must not return while TreeWorker is still mutating the store"
        );

        release_tx.send(()).unwrap();
        kernal_api::rt::tokio::time::timeout(std::time::Duration::from_secs(5), serve_task)
            .await
            .expect("serve_until should complete once TreeWorker finishes")
            .expect("serve_until task must not panic")
            .expect("serve_until must return Ok");

        assert!(
            worker_exited.load(Ordering::Acquire),
            "TreeWorker OS thread must have exited before serve_until returned"
        );
        assert!(
            stamp_path.is_file(),
            "in-flight TreeWorker store writes must finish before serve_until returns"
        );
        let stats_bytes = fs::read(store_dir.join("stats.json")).unwrap();
        let snapshot: serde_json::Value = serde_json::from_slice(&stats_bytes).unwrap();
        assert_eq!(
            snapshot["tree_extracted"], 1,
            "stats_persister.shutdown() must persist TreeWorker's extracted count"
        );
    }

    #[test]
    fn serve_until_cancels_inflight_tree_fetch_and_joins_on_current_thread() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let store_dir = dir.path().to_path_buf();
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let worker_exited = Arc::new(AtomicBool::new(false));
        let exited_flag = Arc::clone(&worker_exited);

        runtime.block_on(async move {
            let mut proxy =
                super::super::Proxy::bind("127.0.0.1:0".parse().unwrap(), store_dir.clone(), None)
                    .await
                    .unwrap();
            let (started_tx, started_rx) = mpsc::sync_channel(1);
            let handle = Handle::current();
            let shutdown_flag = Arc::new(AtomicBool::new(false));
            let inflight_fetch = Arc::new(Mutex::new(None));
            let worker_shutdown = Arc::clone(&shutdown_flag);
            let worker_fetch = Arc::clone(&inflight_fetch);
            let worker = TreeWorker::start_worker(
                Arc::clone(&proxy.inner.stats),
                shutdown_flag,
                inflight_fetch,
                move |jobs| {
                    struct MarkExit(Arc<AtomicBool>);
                    impl Drop for MarkExit {
                        fn drop(&mut self) {
                            self.0.store(true, Ordering::Release);
                        }
                    }
                    let _mark = MarkExit(exited_flag);
                    let mut started_tx = Some(started_tx);
                    for (_cache, _digest) in jobs {
                        if let Some(tx) = started_tx.take() {
                            let outcome = fetch_archives_with(
                                &handle,
                                &worker_shutdown,
                                &worker_fetch,
                                move || async move {
                                    let _ = tx.send(());
                                    kernal_api::rt::tokio::time::sleep(
                                        std::time::Duration::from_secs(60),
                                    )
                                    .await;
                                    Arc::new(ManifestIndex::empty())
                                },
                            );
                            if matches!(outcome, CatalogueFetch::Shutdown) {
                                break;
                            }
                        }
                    }
                },
            )
            .unwrap();
            worker.enqueue(&store_dir, "cafebabe");
            Arc::get_mut(&mut proxy.inner)
                .expect("unique proxy inner")
                .trees = Some(worker);

            while started_rx.try_recv().is_err() {
                kernal_api::rt::tokio::task::yield_now().await;
            }

            kernal_api::rt::tokio::time::timeout(
                std::time::Duration::from_secs(5),
                proxy.serve_until(async {}),
            )
            .await
            .expect("serve_until must cancel in-flight fetch without deadlocking current_thread")
            .expect("serve_until must succeed");

            assert!(
                worker_exited.load(Ordering::Acquire),
                "TreeWorker OS thread must be joined before serve_until returns"
            );
        });

        drop(runtime);
    }
}

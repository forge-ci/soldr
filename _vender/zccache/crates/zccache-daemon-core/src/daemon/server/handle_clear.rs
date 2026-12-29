//! Clear retires live names under publication exclusion, then sweeps off-lane.
use super::*;

pub(super) async fn handle_clear(state: &Arc<SharedState>) -> Response {
    let maintenance = state.disk_maintenance.acquire_for(OPERATION_TIMEOUT).await;
    if !pending_writes::await_all(&state.pending_cache_writes, crate::core::wait::PROBE).await {
        return Response::Error {
            message: "pending artifact writes did not drain before Clear".into(),
        };
    }
    let Some(root) = state.cache_root_lock.lease_for(STATE_TIMEOUT) else {
        return Response::Error {
            message: "Clear skipped because cache-root ownership was released".into(),
        };
    };
    let worker_state = Arc::clone(state);
    match state
        .launch_blocking_with_root(root, move || {
            let state = worker_state;
            let _maintenance = maintenance;
            clear_on_blocking_lane(&state, crate::core::wait::PROBE)
        })
        .await
    {
        Ok(response) => response,
        Err(error) => Response::Error {
            message: format!("Clear worker failed: {error}"),
        },
    }
}

static CLEAR_RETIRE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Atomically detach a cache directory (such as `depgraph.entries/` or
/// `rust-plan/`) while publication exclusion is held (`A4-07`), returning the
/// detached sibling path for post-lock recursive deletion.
fn detach_clear_directory(target: &Path) -> std::io::Result<Option<std::path::PathBuf>> {
    match std::fs::symlink_metadata(target) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let Some(parent) = target.parent() else {
        return Ok(None);
    };
    let Some(file_name) = target.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    let seq = CLEAR_RETIRE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let retired = parent.join(format!(
        ".{file_name}.clear-retired-{}-{seq}",
        std::process::id()
    ));
    match std::fs::rename(target, &retired) {
        Ok(()) => Ok(Some(retired)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        total = total.saturating_add(dir_size_bytes(&entry.path()));
    }
    total
}

fn sweep_detached_clear_dir(path: &Path) -> u64 {
    let bytes = dir_size_bytes(path);
    let removed = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path).is_ok(),
        Ok(_) => std::fs::remove_file(path).is_ok(),
        Err(_) => false,
    };
    if removed {
        bytes
    } else {
        0
    }
}

fn sweep_stale_clear_retired_dirs(parent: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return 0;
    };
    let mut freed = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.contains(".clear-retired-") {
            freed = freed.saturating_add(sweep_detached_clear_dir(&entry.path()));
        }
    }
    freed
}

fn clear_on_blocking_lane(state: &SharedState, bound: std::time::Duration) -> Response {
    let Some(index_clear) = wal::reserve_index_clear_blocking(&state.index_writer_tx, bound) else {
        return Response::Error {
            message: "index writer Clear reservation failed or timed out".into(),
        };
    };
    // Keep retired owners in the outer scope: even an error/panic releases
    // publication exclusion before a last private-plan owner can clean files.
    let mut retired_artifacts = Vec::new();
    let (
        artifacts_removed,
        metadata_cleared,
        dep_graph_contexts_cleared,
        staged,
        kv,
        detached_dirs,
        index_cleared,
    ) = {
        let _publication = state
            .artifact_publication
            .blocking_write_for(OPERATION_TIMEOUT);
        let artifacts_removed = state.artifacts.len() as u64;
        let metadata_cleared = state.cache_system.metadata().len() as u64;
        let dep_graph_contexts_cleared = state.dep_graph.load().stats().context_count as u64;
        let keys: Vec<_> = state
            .artifacts
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        retired_artifacts.reserve(keys.len());
        for key in keys {
            if let Some((_, artifact)) = state.artifacts.remove(&key) {
                retired_artifacts.push(artifact);
            }
        }
        // Compiler environment caches self-verify and intentionally survive Clear (#558).
        state.dep_graph.load().clear();
        state.cache_system.clear();
        state.fast_hit_cache.clear();
        state.request_cache.clear();
        state.request_validation_cache.clear();
        state.rsp_cache.clear();
        state.watched_raw_dirs.clear();
        state
            .watched_dirs
            .with_blocking_for(STATE_TIMEOUT, |dirs| dirs.clear());
        let staged = match persist::detach_clear_artifact_paths_for(
            state.artifact_dir.as_path(),
            &state.cache_dir,
            bound,
        ) {
            Ok(detached) => detached,
            Err(error) => {
                return Response::Error {
                    message: format!("Clear artifact retirement failed: {error}"),
                }
            }
        };
        let kv = match state
            .exec_store
            .detach_namespace_for(handle_exec_probe::EXEC_PROBE_NAMESPACE, bound)
        {
            Ok(detached) => detached,
            Err(error) => {
                return Response::Error {
                    message: format!("Clear exec retirement failed: {error}"),
                }
            }
        };
        // `A4-07`: atomically retire `depgraph.entries/` (preventing post-clear
        // crash resurrection) and `rust-plan/` while publication is excluded.
        let depgraph_entries = depgraph_file_path_for_cache_dir(&state.cache_dir)
            .as_path()
            .with_extension("entries");
        let rust_plan_dir = state.cache_dir.join("rust-plan");
        let mut detached_dirs = Vec::new();
        for dir in [depgraph_entries, rust_plan_dir.into_path_buf()] {
            match detach_clear_directory(&dir) {
                Ok(Some(retired)) => detached_dirs.push(retired),
                Ok(None) => {}
                Err(error) => {
                    return Response::Error {
                        message: format!(
                            "Clear retirement of {} failed: {error}",
                            dir.display()
                        ),
                    };
                }
            }
        }
        // Preserve actor ordering: old queued inserts must be cleared before
        // allowing a new publication to enqueue its own index row.
        state.stats.reset();
        state.profiler.reset();
        for profile in &state.session_staged_profiles {
            profile.value().reset();
        }
        let index_cleared = index_clear.commit_for(_publication, bound);
        (
            artifacts_removed,
            metadata_cleared,
            dep_graph_contexts_cleared,
            staged,
            kv,
            detached_dirs,
            index_cleared,
        )
    };
    drop(retired_artifacts);
    // Wait for disk durability only after releasing publication exclusion.
    let index_cleared = index_cleared.is_some_and(|pending| pending.wait_for(bound));
    #[cfg(test)]
    persist::StagedHookGuard::pause_kv_sweep(state.cache_dir.as_path());
    let mut on_disk_bytes_freed = 0u64;
    match staged.sweep_for(bound) {
        Ok(report) => {
            on_disk_bytes_freed = on_disk_bytes_freed.saturating_add(report.reclaimed_bytes)
        }
        Err(error) => tracing::warn!(%error, "detached Clear artifacts await recovery"),
    }
    match kv.sweep_for(bound) {
        Ok(report) => {
            on_disk_bytes_freed = on_disk_bytes_freed.saturating_add(report.reclaimed_bytes)
        }
        Err(error) => tracing::warn!(%error, "detached Clear exec namespace awaits recovery"),
    }
    // Retry durable names left by older failed or cancelled cleanup too.
    match persist::sweep_staged_trash_for(state.artifact_dir.as_path(), bound) {
        Ok(report) => {
            on_disk_bytes_freed = on_disk_bytes_freed.saturating_add(report.reclaimed_bytes);
            if report.failures > 0 || report.deferred {
                tracing::warn!(
                    failures = report.failures,
                    deferred = report.deferred,
                    "Clear left staged trash for the next maintenance pass"
                );
            }
        }
        Err(error) => tracing::warn!(%error, "Clear staged recovery deferred"),
    }
    for detached_dir in detached_dirs {
        on_disk_bytes_freed =
            on_disk_bytes_freed.saturating_add(sweep_detached_clear_dir(&detached_dir));
    }
    on_disk_bytes_freed =
        on_disk_bytes_freed.saturating_add(sweep_stale_clear_retired_dirs(state.cache_dir.as_path()));
    if let Some(depgraph_parent) = depgraph_file_path_for_cache_dir(&state.cache_dir).parent() {
        on_disk_bytes_freed =
            on_disk_bytes_freed.saturating_add(sweep_stale_clear_retired_dirs(depgraph_parent));
    }
    on_disk_bytes_freed =
        on_disk_bytes_freed.saturating_add(recover_retired_exec_for(&state.exec_store, bound));
    if !index_cleared {
        return Response::Error {
            message: "persistent artifact index Clear failed or timed out".into(),
        };
    }
    tracing::info!(
        artifacts_removed,
        metadata_cleared,
        dep_graph_contexts_cleared,
        on_disk_bytes_freed,
        "cache cleared"
    );
    Response::Cleared {
        artifacts_removed,
        metadata_cleared,
        dep_graph_contexts_cleared,
        on_disk_bytes_freed,
    }
}

#[cfg(test)]
mod clear_store_coverage_tests {
    use super::*;

    /// `A4-07`: `zccache clear` must atomically retire and delete BOTH
    /// `depgraph.entries/` (preventing post-clear crash resurrection) and
    /// `rust-plan/`.
    #[tokio::test]
    async fn clear_removes_depgraph_entries_and_rust_plan_directories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut server = crate::daemon::server::tests::bind_isolated_server(temp.path());
        let writer = tokio::spawn(run_index_writer(
            server.index_writer_rx.take().unwrap(),
            Arc::clone(&server.state.artifact_store),
            Arc::clone(&server.state.index_writer_shutdown),
            server
                .state
                .cache_root_lock
                .lease_for(STATE_TIMEOUT)
                .unwrap(),
        ));
        let state = Arc::clone(&server.state);

        let entries_dir = depgraph_file_path_for_cache_dir(&state.cache_dir)
            .as_path()
            .with_extension("entries");
        let rust_plan_dir = state.cache_dir.join("rust-plan");
        std::fs::create_dir_all(&entries_dir).unwrap();
        std::fs::write(entries_dir.join("checkpoint.bin"), b"stale-journal-bytes").unwrap();
        std::fs::create_dir_all(rust_plan_dir.join("plan-1")).unwrap();
        std::fs::write(rust_plan_dir.join("plan-1/bundle.tar"), b"rust-plan-bytes").unwrap();

        let resp = handle_clear(&state).await;
        state.index_writer_shutdown.notify_one();
        writer.await.expect("index writer join");
        match resp {
            Response::Cleared {
                on_disk_bytes_freed,
                ..
            } => {
                assert!(
                    on_disk_bytes_freed >= ("stale-journal-bytes".len() + "rust-plan-bytes".len()) as u64,
                    "expected reclaimed bytes to include depgraph.entries and rust-plan, got {on_disk_bytes_freed}"
                );
            }
            other => panic!("expected Cleared, got {other:?}"),
        }
        assert!(
            !entries_dir.exists(),
            "depgraph.entries/ must be removed by Clear (A4-07)"
        );
        assert!(
            !rust_plan_dir.exists(),
            "rust-plan/ must be removed by Clear (A4-07)"
        );
    }
}

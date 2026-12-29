async fn handle_connection<S>(
    mut stream: S,
    mut control: ControlContext,
    peer: crate::daemon::ipc_peer::PeerIdentity,
) -> std::io::Result<()>
where
    S: kernal_api::rt::tokio::io::AsyncRead + kernal_api::rt::tokio::io::AsyncWrite + Unpin,
{
    use kernal_api::rt::tokio::io::AsyncReadExt;

    let Some(req) = read_control_request(&mut stream, &mut control).await else {
        return Ok(());
    };
    let _in_flight = if matches!(
        req,
        Request::AcquireResidentCapacity { .. }
            | Request::Status
            | Request::DumpDiagnostics
            | Request::RecordTargetTouch { .. }
            | Request::CookTouch { .. }
    ) {
        None
    } else {
        match Arc::clone(&control.in_flight).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                let _ = write_frame_async(&mut stream, &Response::busy(control_busy_message())).await;
                return Ok(());
            }
        }
    };
    // soldr#2558: fire-and-forget requests acknowledge RECEIPT before anything
    // else. On macOS/BSD a connection the client closes before this server
    // accepts it is discarded together with its buffered frame, so pure
    // write-then-close lost every touch that raced the accept loop; the client
    // now holds the connection until this ack (bounded). soldr#3169: receipt
    // needs no state, so it also precedes waiting for `State` -- a touch that
    // arrives during bringup is acknowledged instead of timing out the bound.
    // A client that already closed makes this write fail, which is fine: its
    // frame was received, which is all the ack exists to prove.
    let is_receipt_ack_request = matches!(
        req,
        Request::RecordTargetTouch { .. } | Request::CookTouch { .. }
    );
    if is_receipt_ack_request {
        let _ = write_frame_async(&mut stream, &Response::Ack).await;
    }
    if !request_is_cancel_safe(&req) {
        let result = dispatch_request(req, &mut control, peer, &mut stream).await;
        if is_receipt_ack_request {
            // soldr#4144: half-close the write side and briefly wait for the
            // client to close after reading `Response::Ack` so the broker's
            // `copy_bidirectional` flushes the ack frame cleanly instead of
            // tearing down the tunnel with ECONNRESET / broken pipe.
            use kernal_api::rt::tokio::io::AsyncWriteExt;
            let _ = stream.shutdown().await;
            let mut eof_probe = [0_u8; 1];
            let _ = kernal_api::rt::tokio::time::timeout(
                std::time::Duration::from_millis(50),
                stream.read(&mut eof_probe),
            )
            .await;
        }
        return result;
    }
    // soldr#3839: a read-only request whose client hangs up is abandoned
    // instead of holding its task and socket until a wedged handler returns.
    // Clients never write after the request frame (they never half-close), so
    // any read completing here -- EOF or stray bytes -- ends the request.
    let (mut reader, writer) = kernal_api::rt::tokio::io::split(stream);
    let mut writer = kernal_api::rt::tokio::io::join(kernal_api::rt::tokio::io::empty(), writer);
    let mut probe = [0_u8; 1];
    kernal_api::rt::tokio::select! {
        result = dispatch_request(req, &mut control, peer, &mut writer) => result,
        _ = reader.read(&mut probe) => {
            kernal_api::log::tracing::debug!("soldr-daemon: client hung up; abandoning read-only request");
            Ok(())
        }
    }
}

async fn read_control_request<S>(stream: &mut S, control: &mut ControlContext) -> Option<Request>
where
    S: kernal_api::rt::tokio::io::AsyncRead + kernal_api::rt::tokio::io::AsyncWrite + Unpin,
{
    use running_process::broker::backend_sdk::MuxPoll;
    use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
    use kernal_api::rt::tokio::time::timeout;

    let mux = soldr_backend_endpoint_mux(control.daemon_identity.clone());
    let mut prefix = [0_u8; CONTROL_FRAME_HEADER_BYTES];
    if !matches!(
        timeout(HANDSHAKE_READ_TIMEOUT, stream.read_exact(&mut prefix)).await,
        Ok(Ok(_))
    ) {
        return None;
    }
    let mut buffered = prefix.to_vec();
    loop {
        match mux.poll(&buffered) {
            Ok(MuxPoll::Legacy) => break,
            Ok(MuxPoll::NeedMoreBytes) => {
                let mut chunk = [0_u8; 4096];
                let read = match timeout(HANDSHAKE_READ_TIMEOUT, stream.read(&mut chunk)).await {
                    Ok(Ok(0)) | Err(_) => return None,
                    Ok(Ok(n)) => n,
                    Ok(Err(_)) => return None,
                };
                buffered.extend_from_slice(&chunk[..read]);
            }
            Ok(MuxPoll::ProbeAnswered { reply, .. }) => {
                // A probe is how a route is judged live, so it still waits for
                // `State`: soldr#3169 moves receipt earlier, not readiness.
                control.state().await?;
                let _ = timeout(HANDSHAKE_READ_TIMEOUT, stream.write_all(&reply)).await;
                let _ = timeout(HANDSHAKE_READ_TIMEOUT, stream.flush()).await;
                return None;
            }
            Ok(MuxPoll::Payload { .. }) | Err(_) => {
                // #1853: never drop a socket with the peer's bytes still
                // queued — see `drain_then_close`.
                drain_then_close(stream).await;
                return None;
            }
        }
    }

    // #1853: check the peer's version explicitly rather than letting the
    // decode fail. A version mismatch is a known, diagnosable condition, and
    // reporting it as an opaque transport reset is what made this cost a day
    // to attribute downstream.
    if buffered.len() >= CONTROL_FRAME_HEADER_BYTES {
        let peer_version = u32::from_le_bytes(
            buffered[4..CONTROL_FRAME_HEADER_BYTES]
                .try_into()
                .expect("slice of CONTROL_FRAME_HEADER_BYTES-4 bytes is always 4 bytes wide"),
        );
        if peer_version != PROTOCOL_VERSION {
            reject_version_mismatch(stream, peer_version).await;
            return None;
        }
    }

    match read_frame_async_with_prefix(stream, &buffered).await {
        Ok(request) => Some(request),
        Err(error) => {
            kernal_api::log::tracing::debug!(%error, "soldr-daemon: dropping undecodable IPC frame");
            drain_then_close(stream).await;
            None
        }
    }
}

fn control_busy_message() -> String {
    format!(
        "soldr-daemon: {MAX_CONTROL_REQUESTS_IN_FLIGHT} control requests are already in \
         flight and none is completing, so the daemon looks wedged (soldr#3839). Check \
         `soldr daemon status`, restart with `soldr daemon stop` then `soldr daemon start`, \
         and find its logs with `soldr logs paths`."
    )
}

/// Requests that only read daemon state, so dropping their handler when the
/// client hangs up loses nothing (soldr#3839). Mutating, fire-and-forget and
/// lease requests always run to completion.
fn request_is_cancel_safe(req: &Request) -> bool {
    matches!(
        req,
        Request::ListTargetRegistry
            | Request::Status
            | Request::DumpDiagnostics
            | Request::CompileStats
            | Request::BuildLogInputs { .. }
            | Request::ListBuilds { .. }
            | Request::ListSlowBuilds { .. }
    )
}

/// Does this request restart the idle clock? (soldr#4335)
///
/// Passive health probes (`Status`, `CompileStats`, `DumpDiagnostics`) do not:
/// the broker and `soldr status` poll them, and when a probe counted as
/// activity, a probed daemon never went idle at all.
fn request_counts_as_activity(req: &Request) -> bool {
    !matches!(
        req,
        Request::Status | Request::CompileStats | Request::DumpDiagnostics
    )
}

/// Build an in-process daemon diagnostics snapshot for `Request::DumpDiagnostics`
/// without blocking on SQLite or compile-service locks (soldr#3813).
fn build_daemon_diagnostics_dump(state: &State) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "soldr-daemon cooperative diagnostics dump (soldr#3813)");
    let _ = writeln!(
        out,
        "pid={} version={} protocol={} uptime_secs={}",
        std::process::id(),
        crate::core::version(),
        crate::daemon::protocol::PROTOCOL_VERSION,
        state.start_instant.elapsed().as_secs()
    );
    let _ = writeln!(
        out,
        "requests_served={} shutdown_requested={} maintenance_active={} active_resident_leases={}",
        state.request_count.load(std::sync::atomic::Ordering::Relaxed),
        state.shutdown.is_requested(),
        state.maintenance_activity.is_active(),
        state
            .active_resident_leases
            .load(std::sync::atomic::Ordering::Acquire)
    );
    let inflight = crate::daemon::inflight_compiles::snapshot();
    let _ = writeln!(out, "inflight_compiles ({}):", inflight.len());
    for entry in &inflight {
        let _ = writeln!(
            out,
            "  id={} crate={} unit={} elapsed_ms={}",
            entry.id,
            entry.crate_name.as_deref().unwrap_or("<unknown>"),
            entry.unit_key.as_deref().unwrap_or("<unknown>"),
            entry.elapsed_ms
        );
    }
    let admission =
        crate::admission_progress::snapshot_with_adaptive(state.compile_service.adaptive_status());
    let _ = writeln!(out, "admission: {admission:?}");
    out
}

fn registry_error_response(
    context: &str,
    error: &crate::cache_lib::target_registry::RegistryError,
) -> Response {
    let message = format!("{context}: {error}");
    if error.is_busy() {
        Response::contention(message)
    } else {
        Response::Error(message)
    }
}

fn embedded_flush_error_response(prefix: &str, error: impl std::fmt::Display) -> Response {
    let detail = error.to_string();
    let message = format!("{prefix}: {detail}");
    // Classify zccache/durability SQLite lock contention once at the daemon
    // boundary so CLI callers match `ClientError::Contention` without parsing
    // error strings (soldr#5753).
    if detail.contains("database is locked")
        || detail.contains("database table is locked")
        || detail.contains("SQLITE_BUSY")
    {
        Response::contention(message)
    } else {
        Response::Error(message)
    }
}

// Explicit persistence boundary used by archive export and soldr cache flush.
async fn flush_caches(state: &State) -> Response {
    // Event rows are diagnostic. A snapshot conflict there must not prevent
    // the compiler cache from being checkpointed (#3288, #3290).
    if let Err(error) = state.event_batcher.checkpoint().await {
        kernal_api::log::tracing::warn!("state database checkpoint failed during cache flush: {error}");
    }
    if let Err(error) = state.target_touch_batcher.flush().await {
        kernal_api::log::tracing::warn!("target-touch flush failed during cache flush: {error}");
    }
    let compile = state.compile_service.flush().await;
    let durability = soldr_platform::durability::flush_process().await;
    match (compile, durability) {
        (Ok(report), Ok(())) => Response::CacheFlushed(report),
        (Ok(_), Err(error)) => embedded_flush_error_response("soldr deferred flush failed", error),
        (Err(error), _) => embedded_flush_error_response("embedded zccache flush failed", error),
    }
}

#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
async fn dispatch_request<S>(
    req: Request,
    control: &mut ControlContext,
    peer: crate::daemon::ipc_peer::PeerIdentity,
    mut stream: &mut S,
) -> std::io::Result<()>
where
    S: kernal_api::rt::tokio::io::AsyncRead + kernal_api::rt::tokio::io::AsyncWrite + Unpin,
{
    use kernal_api::rt::tokio::io::AsyncReadExt;
    let Some(state) = control.state().await else {
        return Ok(());
    };
    state.request_count.fetch_add(1, Ordering::Relaxed);
    if request_counts_as_activity(&req) {
        state.touch_activity();
    }
    match req {
        Request::ListTargetRegistry => {
            // Flush staged target touches so `soldr gc list` immediately sees
            // every acknowledged touch (soldr#4534).
            let _ = state.target_touch_batcher.flush().await;
            let response = state
                .dbs
                .targets
                .run(|registry| registry.list())
                .await
                .map(|rows| {
                    Response::TargetRegistryRows(
                        rows.into_iter()
                            .map(|row| crate::daemon::protocol::TargetRegistryRow {
                                path: row.path.display().to_string(),
                                last_used: row.last_used,
                            })
                            .collect(),
                    )
                })
                .unwrap_or_else(|error| registry_error_response("list target registry", &error));
            let _ = write_frame_async(&mut stream, &response).await;
        }
        Request::RemoveTargetRegistry { paths } => {
            // Flush staged target touches before deleting rows so a buffered
            // touch cannot resurrect a pruned path (soldr#4534).
            let _ = state.target_touch_batcher.flush().await;
            let paths = paths
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>();
            let response = state
                .dbs
                .targets
                .run(move |registry| registry.remove_many(&paths))
                .await
                .map(|removed| Response::TargetRegistryRemoved {
                    removed: removed as u32,
                })
                .unwrap_or_else(|error| {
                    registry_error_response("remove target registry rows", &error)
                });
            let _ = write_frame_async(&mut stream, &response).await;
        }
        Request::AcquireResidentCapacity { permits, lint } => {
            if permits == 0 {
                let _ = write_frame_async(
                    &mut stream,
                    &Response::Error("resident capacity requires at least one permit".to_string()),
                )
                .await;
                return Ok(());
            }

            // Track this lease for the entire queued + held lifetime so the
            // idle watchdog never reaps the daemon while a resident client
            // (e.g. Nextest execution, soldr#2878) is active (soldr#5647).
            // The guard drops automatically on release, disconnect, or panic.
            let _active_lease = ActiveResidentLeaseGuard::enter(&state.active_resident_leases);

            // The embedded service owns the canonical compile-capacity
            // semaphore. Retaining this opaque guard in the connection task
            // makes both explicit release and transport disconnect release the
            // same permits with no polling or daemon-global lease registry.
            // A client sends nothing until it is granted, so any read
            // completing here means it hung up (or broke protocol): leave the
            // queue at once rather than blocking compiles for a request nobody
            // will use (soldr#3836 audit).
            let acquire = state
                .compile_service
                .acquire_resident_capacity(permits, lint);
            let mut probe = [0_u8; 1];
            let acquired = kernal_api::rt::tokio::select! {
                acquired = acquire => acquired,
                _ = stream.read(&mut probe) => {
                    kernal_api::log::tracing::debug!(permits, lint, "resident-capacity client left while queued");
                    return Ok(());
                }
            };
            let (granted, resident_capacity) = match acquired {
                Ok(capacity) => capacity,
                Err(error) => {
                    let _ = write_frame_async(
                        &mut stream,
                        &Response::Error(format!("acquire resident compile capacity: {error}")),
                    )
                    .await;
                    return Ok(());
                }
            };

            // `Ok(false)` (lease declined) and `Err(_)` (transport failure)
            // are both "nothing to record"; only a granted lease counts as a
            // served request. Written as `if let` because `-D warnings`
            // promotes clippy::single_match to an error.
            if let Ok(true) =
                serve_resident_capacity_lease(&mut stream, granted, resident_capacity).await
            {
                state.request_count.fetch_add(1, Ordering::Relaxed);
            }
            // Reset the idle clock before `_active_lease` drops so the full
            // idle timeout counts from lease end (both explicit release and
            // client disconnect).
            state.touch_activity();
        }
        Request::ReleaseResidentCapacity => {
            let _ = write_frame_async(
                &mut stream,
                &Response::Error(
                    "ReleaseResidentCapacity requires an active lease on this connection"
                        .to_string(),
                ),
            )
            .await;
        }
        Request::RecordTargetTouch { path, unix_seconds } => {
            // Receipt was acknowledged before dispatch (soldr#2558, soldr#3169).
            // soldr#4534: coalesce per-rustc touches onto one dedicated writer
            // connection instead of opening a fresh SQLite connection per
            // compile on the blocking pool (which caused SQLITE_BUSY storms
            // under concurrent sessions).
            state
                .target_touch_batcher
                .record(PathBuf::from(path), unix_seconds)
                .await;
        }
        Request::Status => {
            let info = kernal_api::rt::tokio::task::spawn_blocking(move || state.status()).await.map_err(std::io::Error::other)?;
            let _ = write_frame_async(&mut stream, &Response::Status(info)).await;
        }
        Request::DumpDiagnostics => {
            let report = build_daemon_diagnostics_dump(&state);
            let _ = write_frame_async(&mut stream, &Response::DiagnosticsDump { report }).await;
        }
        Request::Shutdown => {
            let requester_pid = peer.pid;
            let requester_exe = peer.exe.clone();
            peer.record_shutdown_requested(&state.paths, state.daemon_identity.started_at_unix_ms);
            let _ = write_frame_async(
                &mut stream,
                &Response::ShuttingDown(ShutdownAck {
                    pid: std::process::id(),
                    generation: state.daemon_identity.started_at_unix_ms,
                }),
            )
            .await;
            state
                .shutdown
                .request_with_cause(crate::daemon::lifecycle::ShutdownCause::StopRequest {
                    requester_pid,
                    requester_exe,
                });
        }
        Request::FlushCaches => {
            let _ = write_frame_async(&mut stream, &flush_caches(&state).await).await;
        }
        Request::CompileStats => {
            // soldr#1368: return the embedded zccache service's cumulative
            // compile counters so `soldr session start/end` can diff two
            // snapshots into per-session hit/miss stats.
            let response = match state.compile_service.stats().await {
                Ok(info) => Response::CompileStats(info),
                Err(err) => Response::Error(format!("embedded zccache stats failed: {err}")),
            };
            let _ = write_frame_async(&mut stream, &response).await;
        }
        Request::BuildSessionStart {
            session_id,
            repo_root,
            started_at_ms,
        } => {
            // The cargo front door owns an OS-held BuildActivityLease before
            // sending this request and retains it through history
            // publication. Do not mirror that lease in the daemon: this
            // request has no durable connection, so a crashed client could
            // otherwise block maintenance for the daemon's whole lifetime.
            let response = async {
                // soldr#2224: read + merge + write under ONE pooled handle,
                // on the blocking pool (soldr#5149).
                let repo_root = repo_root.clone();
                state.dbs.builds.run(move |db| {
                    let existing = db::get_build_in(db, session_id)?;
                    let record =
                        merge_build_session_start(existing, session_id, repo_root, started_at_ms);
                    db::upsert_build_in(db, &record)
                })
                .await
                .map_err(|err| format!("persist build session start: {err}"))?;
                // L4 (issue soldr#980): route the SessionStart event through
                // the batcher so we don't compete with the build's first
                // compile-event burst for the SQLite event writer.
                state
                    .event_batcher
                    .record(db::Event {
                        ts_ms: started_at_ms,
                        session_id: Some(session_id),
                        kind: db::EventKind::SessionStart,
                        crate_name: None,
                        duration_us: None,
                        target_dir: None,
                        exit_code: None,
                    })
                    .await
                    .map_err(|err| format!("queue session start event: {err}"))?;
                state
                    .event_batcher
                    .flush()
                    .await
                    .map_err(|err| format!("flush session start event: {err}"))?;
                Ok::<(), String>(())
            }
            .await;
            let response = match response {
                // soldr#2023: the ack reports the limit this daemon is
                // running with, so the front door can warn on drift.
                Ok(()) => crate::compile_limit::build_session_started(
                    state.compile_service.applied_jobs(),
                ),
                Err(err) => Response::Error(err),
            };
            let _ = write_frame_async(&mut stream, &response).await;
        }
        Request::BuildSessionEnd {
            session_id,
            exit_code,
            ended_at_ms,
        } => {
            let response = match finalize_build_session(
                &state.dbs,
                &state.event_batcher,
                session_id,
                exit_code,
                ended_at_ms,
            )
            .await
            {
                Ok(completed) => state.compile_service.finish_build(session_id, completed)
                    .map_or(Response::Ack, Response::CompileStats),
                Err(err) => Response::Error(err),
            };
            // soldr#1536: acknowledge the finalization. When the wrapper
            // sees this Ack, the BuildRecord aggregate is persisted and
            // every staged session event is durable in SQLite, so it can
            // skip its own full-table aggregate re-scan.
            let _ = write_frame_async(&mut stream, &response).await;
        }
        Request::BuildLogInputs { session_id } => {
            // Read `events.sqlite3` and `builds.sqlite3` concurrently in WAL
            // mode on the blocking pool (zero exclusive lock contention).
            let (events_res, record_res) = kernal_api::rt::tokio::join!(
                state
                    .dbs
                    .events
                    .run(move |db| db::list_events_for_session_in(db, session_id)),
                state.dbs.builds.run(move |db| db::get_build_in(db, session_id)),
            );
            let response = match events_res {
                Ok(events) => Response::BuildLogInputs {
                    events,
                    // A missing row is normal, not an error — the log renders
                    // without it. Only a genuine events read failure is reported.
                    record: record_res.ok().flatten().map(Box::new),
                },
                Err(err) => registry_error_response("build log inputs", &err),
            };
            let _ = write_frame_async(&mut stream, &response).await;
        }
        Request::AttachBuildLogHistory(update) => {
            let events = Arc::clone(&state.dbs.events);
            let response = state.dbs.builds.run(move |builds_db| {
                if update.daemon_finalized {
                    return Ok(attach_build_log_history(builds_db, None, &update));
                }
                // The events read is best effort: without it the merge runs
                // on the builds row alone.
                let mut events_lease = events.lease();
                Ok(attach_build_log_history(
                    builds_db,
                    events_lease.get().ok(),
                    &update,
                ))
            })
            .await
            .unwrap_or_else(|err| registry_error_response("read build history", &err));
            let _ = write_frame_async(&mut stream, &response).await;
        }
        Request::ShouldWarnCargoDebugDefault { repo_root } => {
            // soldr#1814 slice 2c: the daemon owns state_db's tables, so it
            // performs this read-modify-write (record the repo, prune expired
            // rows) instead of every front-door invocation opening the file.
            // soldr#2224: the state-DB write belongs on the blocking pool
            // rather than a tokio worker.
            let emit = state
                .dbs
                .cli_state
                .run(move |db| {
                    db.should_emit_cargo_debug_default_warning(std::path::Path::new(&repo_root))
                })
                .await
                // Fail open, matching the pre-#1814 caller: a state-DB
                // problem must not silently suppress a warning the user
                // should see.
                .unwrap_or(true);
            let _ = write_frame_async(&mut stream, &Response::CargoDebugWarning { emit }).await;
        }
        Request::ListBuilds { limit, since_ms } => {
            let response = match state
                .dbs
                .builds
                .run(move |db| db::list_builds_in(db, limit, since_ms))
                .await
            {
                Ok(rows) => Response::Builds(rows),
                Err(err) => registry_error_response("list builds", &err),
            };
            let _ = write_frame_async(&mut stream, &response).await;
        }
        Request::ListSlowBuilds {
            threshold_ms,
            limit,
        } => {
            let response = match state
                .dbs
                .builds
                .run(move |db| db::list_slow_builds_in(db, threshold_ms, limit))
                .await
            {
                Ok(rows) => Response::Builds(rows),
                Err(err) => registry_error_response("list slow builds", &err),
            };
            let _ = write_frame_async(&mut stream, &response).await;
        }
        Request::CookLookup {
            recipe_hash,
            target_triple,
            profile,
            channel,
            rustc_version,
            origin_url_normalized,
            branch_lineage,
        } => {
            let key = match CookKey::from_wire_fields(
                recipe_hash,
                &target_triple,
                &profile,
                &channel,
                &rustc_version,
            ) {
                Ok(key) => key,
                Err(error) => {
                    let _ = write_frame_async(
                        &mut stream,
                        &Response::Error(format!("invalid cook lookup key: {error}")),
                    )
                    .await;
                    return Ok(());
                }
            };
            // One pooled WAL `cook.sqlite3` handle serves the exact ->
            // fallback -> drift queries (soldr#5149), and never contends with
            // `telemetry.sqlite3`.
            let lookup_state = state.clone();
            let reply = kernal_api::rt::tokio::task::spawn_blocking(move || {
                let state = lookup_state;
                let mut lease = state.dbs.cook.lease();
                let db = match lease.get() {
                    Ok(db) => db,
                    Err(e) => return registry_error_response("cook_index open failed", &e),
                };
                match cook_index::lookup_in(db, &key) {
                    Ok(Some(entry)) => {
                        state.cook_hits_this_session.fetch_add(1, Ordering::Relaxed);
                        let path = cook_artifact_path(&state.paths, &entry.sha256)
                            .display()
                            .to_string();
                        Response::CookHit {
                            sha256: entry.sha256,
                            path,
                            size_bytes: entry.size_bytes,
                            origin_url_normalized: entry.origin_url_normalized,
                            matched_recipe_hash: Some(recipe_hash),
                            exact_recipe_match: true,
                            branch_name: entry.branch_name,
                            compile_duration_ms: entry.compile_duration_ms,
                            save_elapsed_ms: entry.save_elapsed_ms,
                        }
                    }
                    Ok(None) => {
                        match cook_index::lookup_origin_fallback_in(
                            db,
                            &key,
                            origin_url_normalized.as_deref(),
                            &branch_lineage,
                        ) {
                            Ok(Some((matched_key, entry))) => {
                                state.cook_hits_this_session.fetch_add(1, Ordering::Relaxed);
                                let path = cook_artifact_path(&state.paths, &entry.sha256)
                                    .display()
                                    .to_string();
                                Response::CookHit {
                                    sha256: entry.sha256,
                                    path,
                                    size_bytes: entry.size_bytes,
                                    origin_url_normalized: entry.origin_url_normalized,
                                    matched_recipe_hash: Some(matched_key.recipe_hash),
                                    exact_recipe_match: false,
                                    branch_name: entry.branch_name,
                                    compile_duration_ms: entry.compile_duration_ms,
                                    save_elapsed_ms: entry.save_elapsed_ms,
                                }
                            }
                            Ok(None) => {
                                let previous = cook_index::drift_recipe_hashes_in(
                                    db,
                                    &key,
                                    origin_url_normalized.as_deref(),
                                    COOK_DRIFT_LIMIT,
                                )
                                .unwrap_or_default();
                                Response::CookMiss {
                                    previous_origin_recipe_hashes: previous,
                                }
                            }
                            Err(e) => {
                                registry_error_response("cook_index fallback lookup failed", &e)
                            }
                        }
                    }
                    Err(e) => registry_error_response("cook_index lookup failed", &e),
                }
            })
            .await
            .unwrap_or_else(|error| Response::Error(format!("cook lookup task failed: {error}")));
            let _ = write_frame_async(&mut stream, &reply).await;
        }
        Request::CookRecord {
            recipe_hash,
            target_triple,
            profile,
            channel,
            rustc_version,
            sha256,
            size_bytes,
            origin_url_normalized,
            branch_name,
            cook_cmd_summary,
            compile_duration_ms,
            save_elapsed_ms,
        } => {
            let key = match CookKey::from_wire_fields(
                recipe_hash,
                &target_triple,
                &profile,
                &channel,
                &rustc_version,
            ) {
                Ok(key) => key,
                Err(error) => {
                    let _ = write_frame_async(
                        &mut stream,
                        &Response::Error(format!("invalid cook record key: {error}")),
                    )
                    .await;
                    return Ok(());
                }
            };
            let now_ms = next_cook_unix_ms();
            let entry = CookEntry {
                sha256,
                size_bytes,
                created_unix_ms: now_ms,
                last_used_unix_ms: now_ms,
                origin_url_normalized,
                cook_cmd_summary,
                branch_name,
                compile_duration_ms,
                save_elapsed_ms,
            };
            let result = state
                .dbs
                .cook
                .run(move |db| cook_index::upsert_in(db, &key, &entry))
                .await;
            match result {
                Ok(()) => {
                    let _ = write_frame_async(&mut stream, &Response::Ack).await;
                }
                Err(e) => {
                    let _ = write_frame_async(
                        &mut stream,
                        &registry_error_response("cook_index upsert failed", &e),
                    )
                    .await;
                }
            }
        }
        Request::CookTouch { sha256 } => {
            // Fire-and-forget bump of last_used_unix_ms, its receipt already
            // acknowledged (soldr#3169). Silent on failure — the caller
            // already moved on.
            let _ = state
                .dbs
                .cook
                .run(move |db| cook_index::touch_in(db, &sha256, next_cook_unix_ms()))
                .await;
        }
    }
    Ok(())
}

/// Strictly monotonic wall-clock milliseconds for cook-index entries so
/// back-to-back `CookRecord` / `CookTouch` requests within the same OS clock
/// tick (notably Windows' 15.6 ms timer resolution) preserve insertion order
/// in same-origin fallback queries (soldr#5668).
fn next_cook_unix_ms() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_COOK_UNIX_MS: AtomicU64 = AtomicU64::new(0);
    loop {
        let prev = LAST_COOK_UNIX_MS.load(Ordering::Relaxed);
        let next = current_unix_ms().max(prev.saturating_add(1));
        if LAST_COOK_UNIX_MS
            .compare_exchange_weak(prev, next, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            return next;
        }
    }
}

/// Hold an opaque embedded-service capacity guard for the lifetime of one
/// control connection. `Ok(true)` means the peer explicitly released it;
/// `Ok(false)` means it sent a different frame. Transport errors include EOF.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
async fn serve_resident_capacity_lease<S, G>(
    stream: &mut S,
    permits: u32,
    resident_capacity: G,
) -> std::io::Result<bool>
where
    S: kernal_api::rt::tokio::io::AsyncRead + kernal_api::rt::tokio::io::AsyncWrite + Unpin,
{
    write_frame_async(
        &mut *stream,
        &Response::ResidentCapacityAcquired { permits },
    )
    .await?;

    match crate::daemon::ipc::read_frame_async::<_, Request>(&mut *stream).await? {
        Request::ReleaseResidentCapacity => {
            // Ack means release is complete, so drop before writing it rather
            // than relying on scope exit after the response is in flight.
            drop(resident_capacity);
            write_frame_async(&mut *stream, &Response::Ack).await?;
            Ok(true)
        }
        other => {
            write_frame_async(
                &mut *stream,
                &Response::Error(format!(
                    "expected ReleaseResidentCapacity, received {other:?}"
                )),
            )
            .await?;
            Ok(false)
        }
    }
}

#[cfg(test)]
mod idle_activity_tests {
    use super::*;

    #[test]
    fn passive_probes_do_not_keep_a_daemon_alive() {
        assert!(!request_counts_as_activity(&Request::Status));
        assert!(!request_counts_as_activity(&Request::CompileStats));
        assert!(request_counts_as_activity(&Request::FlushCaches));
        assert!(request_counts_as_activity(&Request::ListTargetRegistry));
    }
}

#[cfg(test)]
mod resident_capacity_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct DropProbe(Arc<AtomicBool>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn explicit_release_drops_capacity_before_ack() {
        let (mut client, mut server) = kernal_api::rt::tokio::io::duplex(1024);
        let dropped = Arc::new(AtomicBool::new(false));
        let server_dropped = dropped.clone();
        let task = kernal_api::rt::tokio::spawn(async move {
            serve_resident_capacity_lease(&mut server, 2, DropProbe(server_dropped)).await
        });

        assert!(matches!(
            crate::daemon::ipc::read_frame_async::<_, Response>(&mut client)
                .await
                .expect("acquired response"),
            Response::ResidentCapacityAcquired { permits: 2 }
        ));
        assert!(!dropped.load(Ordering::SeqCst));
        crate::daemon::ipc::write_frame_async(&mut client, &Request::ReleaseResidentCapacity)
            .await
            .expect("release request");
        assert!(matches!(
            crate::daemon::ipc::read_frame_async::<_, Response>(&mut client)
                .await
                .expect("release ack"),
            Response::Ack
        ));
        assert!(dropped.load(Ordering::SeqCst));
        assert!(task.await.expect("server task").expect("serve lease"));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn disconnect_drops_capacity_without_release() {
        let (mut client, mut server) = kernal_api::rt::tokio::io::duplex(1024);
        let dropped = Arc::new(AtomicBool::new(false));
        let server_dropped = dropped.clone();
        let task = kernal_api::rt::tokio::spawn(async move {
            serve_resident_capacity_lease(&mut server, 1, DropProbe(server_dropped)).await
        });

        assert!(matches!(
            crate::daemon::ipc::read_frame_async::<_, Response>(&mut client)
                .await
                .expect("acquired response"),
            Response::ResidentCapacityAcquired { permits: 1 }
        ));
        drop(client);
        assert!(task.await.expect("server task").is_err());
        assert!(dropped.load(Ordering::SeqCst));
    }
}

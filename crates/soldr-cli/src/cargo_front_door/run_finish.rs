// The build session of `run_cargo_front_door` (run.rs): session start, the
// child cargo run, and its completion -- the aborted path and the normal one.

/// The build session wrapped around one child cargo run.
struct FrontDoorBuildSession {
    session_id: u64,
    started_at_ms: i64,
    repo_root: PathBuf,
    /// False for pure non-compiling subcommands (`soldr#5466`), which bypass
    /// daemon/broker IPC (`BuildSessionStart`/`BuildSessionEnd`) and leases.
    daemon_attached: bool,
    /// soldr#1790: full invoked argv (the soldr binary + every arg),
    /// captured once and reused by `write_always_on_build_log` at both the
    /// cargo-run-error and normal-completion call sites.
    invoked_argv: Vec<String>,
    build_activity_lease: Option<crate::cache_lib::build_active::BuildActivityLease>,
    target_build_lease: Option<crate::cache_lib::target_lease::TargetBuildLease>,
    publish: Option<std::thread::JoinHandle<()>>,
    compile_journal_start_len: u64,
    compile_fallback_cursor: crate::compile_dispatch::CompileFallbackCursor,
    cache_state_tail: Option<cache_states::CacheStateTail>,
    /// Where a `--porcelain` run's per-unit cache annotations went instead of
    /// stderr. `None` for a default run (its annotations streamed live) and for
    /// a run with no cache session.
    cache_aux: Option<cache_annotations::DeferredCacheLines>,
}

impl FrontDoorBuildSession {
    fn begin(
        prepared: &PreparedCargo,
        command: &mut std::process::Command,
        profile: &mut crate::startup_profile::WrapperProfile,
    ) -> Result<Self, SoldrError> {
        // Start session correlation only after every fallible pre-cargo
        // preparation step (especially no-cache ownership detachment) succeeds.
        // From here, the cargo runner's success/error paths always pair this with
        // BuildSessionEnd and clear build_active, so a rejected preflight cannot
        // strand daemon maintenance in the "build active" state.
        let session_id = generate_build_session_id();
        command.env_key(
            crate::core::EnvKey::SoldrBuildSessionId,
            session_id.to_string(),
        );
        let started_at_ms = current_unix_ms();
        let repo_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let invoked_argv: Vec<String> = std::env::args().collect();
        let paths = &prepared.paths;
        let daemon_attached = prepared.subcommand_kind.attaches_to_daemon();
        let (target_build_lease, build_activity_lease, publish, cache_state_tail, cache_aux) =
            if daemon_attached {
                // soldr#4489 Spec §0: advertise per-target busyness alongside Cargo's
                // `.cargo-lock` so daemon eager-prune skips this target without
                // waiting and never blocks builds on another checkout.
                let target_build_lease = prepared
                    .cache_plan
                    .target_dir_for_hooks(&prepared.args)
                    .and_then(|target_dir| {
                        match crate::cache_lib::target_lease::TargetBuildLease::acquire(
                            paths,
                            &target_dir,
                        ) {
                            Ok(lease) => Some(lease),
                            Err(error) => {
                                kernal_api::log::tracing::warn!(
                                    target = %target_dir.display(),
                                    %error,
                                    "could not acquire per-target build lease"
                                );
                                None
                            }
                        }
                    });
                let build_activity_lease = begin_build_activity_lease(paths, session_id)?;
                profile.mark("build_activity_lease");
                // soldr#1843: publish BuildSessionStart concurrently with cargo (its ~740 ms IPC off the critical path), joined before BuildSessionEnd below.
                let publish = build_session::spawn_start_and_warn_on_jobs_drift(
                    paths,
                    session_id,
                    &repo_root,
                    started_at_ms,
                );
                profile.mark("build_session_ipc_spawn");
                // Snapshot daemon-wide counters for auxiliary timings and cache saves.
                if let Some(session) = prepared.cache_plan.zccache_session() {
                    crate::cache::capture_build_baseline(&session.cache_dir, &session.session_id);
                }
                let compile_journal_start_len = file_len(&embedded_compile_journal_path(paths));
                // soldr#2302: live per-unit HIT/MISS annotations (no-op for a --no-cache run).
                // Under --porcelain they are deferred into the durable run log rather
                // than printed: the caller asked for one JSON line and its counts.
                let (cache_state_tail, cache_aux) = match cache_states::start_tail(
                    &prepared.cache_plan,
                    paths,
                    compile_journal_start_len,
                    &prepared.args,
                    prepared.porcelain,
                ) {
                    Some(started) => (started.tail, started.deferred),
                    None => (None, None),
                };
                (
                    target_build_lease,
                    Some(build_activity_lease),
                    Some(publish),
                    cache_state_tail,
                    cache_aux,
                )
            } else {
                (None, None, None, None, None)
            };
        let compile_journal_start_len = file_len(&embedded_compile_journal_path(paths));
        let compile_fallback_cursor =
            crate::compile_dispatch::compile_daemon_fallback_cursor(paths);
        Ok(Self {
            session_id,
            started_at_ms,
            repo_root,
            daemon_attached,
            invoked_argv,
            build_activity_lease,
            target_build_lease,
            publish,
            compile_journal_start_len,
            compile_fallback_cursor,
            cache_state_tail,
            cache_aux,
        })
    }

    fn drop_leases(&mut self) {
        drop(self.target_build_lease.take());
        drop(self.build_activity_lease.take());
    }

    /// Persist the zccache build-log history, when a cache session ran.
    fn persist_history(
        &self,
        prepared: &PreparedCargo,
        exit_code: i32,
        ended_at_ms: i64,
        daemon_finalized: bool,
    ) -> Option<crate::daemon::protocol::BuildLogPaths> {
        let session = prepared.cache_plan.zccache_session()?;
        persist_build_log_history(BuildLogHistoryRequest {
            paths: &prepared.paths,
            build_session_id: self.session_id,
            repo_root: &self.repo_root,
            started_at_ms: self.started_at_ms,
            session,
            compile_journal_start_len: self.compile_journal_start_len,
            exit_code,
            ended_at_ms,
            daemon_finalized,
        })
    }

    /// Write the always-on per-build log (soldr#1790).
    fn write_build_log(
        &self,
        prepared: &PreparedCargo,
        ended_at_ms: i64,
        exit_code: i32,
        fingerprint_dirty: Vec<crate::build_log::FingerprintDirty>,
    ) -> Option<PathBuf> {
        write_always_on_build_log(
            &prepared.paths,
            self.session_id,
            &self.repo_root,
            &self.invoked_argv,
            self.started_at_ms,
            ended_at_ms,
            exit_code,
            self.compile_journal_start_len,
            &prepared.cargo,
            prepared.dylint_plan.is_some(),
            prepared.cache_plan.wrapper_identity(),
            fingerprint_dirty,
        )
    }
}

fn run_child_cargo(
    mut command: std::process::Command,
    prepared: &PreparedCargo,
    setup: &FrontDoorSetup,
) -> CargoRunResult {
    // soldr#2924: one nested-Cargo guard, shared by whichever mode spawns Cargo.
    let guard = NestedCargoGuard::for_front_door(setup.nested_cargo_mode);
    let guard = guard.as_ref();
    let cargo_wait_timeout = setup.cargo_wait_timeout;
    if prepared.porcelain {
        // `--porcelain` / `SOLDR_PORCELAIN` takes precedence over every other
        // capture mode: its whole contract is that the child's bytes never
        // reach the caller's stdio. It still recovers the artifact closure
        // from the (already `--message-format=json`) stdout when the
        // packed-DWARF capture is on, so the two compose rather than cancel.
        let target_dir = prepared
            .cache_plan
            .target_dir_for_hooks(&prepared.args)
            .unwrap_or_else(|| disk::cargo_disk_space_probe_path(&prepared.args));
        let label = porcelain::command_string(&prepared.args);
        run_command_capturing_porcelain(
            &mut command,
            &target_dir,
            cargo_wait_timeout,
            guard,
            prepared.capture_cargo_artifacts,
            &prepared.paths,
            &label,
        )
        .map(|(status, captured, paths, log)| (status, Some(captured), paths, log))
    } else if prepared.capture_cargo_artifacts {
        let target_dir = prepared
            .cache_plan
            .target_dir_for_hooks(&prepared.args)
            .unwrap_or_else(|| disk::cargo_disk_space_probe_path(&prepared.args));
        run_command_capturing_cargo_json(
            &mut command,
            &target_dir,
            cargo_wait_timeout,
            guard,
            &prepared.fresh_units,
        )
        .map(|(status, captured, paths)| (status, Some(captured), Some(paths), None))
    } else if prepared.capture_for_diagnostics && !debug_trace::observed_spawn_required() {
        // Diagnostic-tail capture attaches the descendant monitor post-hoc
        // on Unix (running-process#1026), keeping both diagnostics and the
        // descendant timeline under headless `--debug`. Windows uses the
        // observed inherited-stdio spawn instead because its Job Object
        // discovery must be wired at spawn.
        run_command_capturing_diagnostic_tail(
            &mut command,
            cargo_wait_timeout,
            guard,
            &prepared.fresh_units,
        )
        .map(|(status, captured)| (status, Some(captured), None, None))
    } else {
        // Under `--debug` on a terminal, builds run inherited-stdio through
        // the running-process observer (`with_observer_and_command`) so the
        // timeline records descendants without touching cargo's TTY output.
        // The JSON artifact-capture mode above keeps its pipe plumbing and
        // observes via post-hoc attach.
        run_command_inheriting_stdio(command, cargo_wait_timeout, guard, &prepared.fresh_units)
            .map(|status| (status, None, None, None))
    }
}

/// soldr#5211: hand the count to the session before its stats are written.
fn publish_fresh_units(prepared: &PreparedCargo) {
    if let (Some(session), Some(count)) = (
        prepared.cache_plan.zccache_session(),
        prepared.fresh_units.count(),
    ) {
        let _ = session.fresh_units.set(count);
    }
}

/// The child cargo run failed to complete (spawn error, timeout, ...):
/// close the session, report, and retry without cache when allowed.
fn handle_aborted_cargo_run(
    err: SoldrError,
    prepared: &PreparedCargo,
    mut session: FrontDoorBuildSession,
    setup: &FrontDoorSetup,
) -> Result<i32, SoldrError> {
    let paths = &prepared.paths;
    let args = prepared.args.as_slice();
    let timeout = cargo_run_error_is_timeout(&err);
    let ended_at_ms = current_unix_ms();
    let (daemon_finalized, end_stats) = end_build_session(paths, &session, -1, ended_at_ms);
    let cleanup = cleanup_after_aborted_cargo_run(&prepared.cache_plan, args, timeout);
    let finish_result = prepared.cache_plan.finish_zccache_session(
        setup.command_lifetime_shutdown_timeout,
        end_stats,
        args,
        false,
    );
    let build_log_paths = session.persist_history(prepared, -1, ended_at_ms, daemon_finalized);
    let build_log = session.write_build_log(prepared, ended_at_ms, -1, Vec::new());
    if session.daemon_attached {
        crate::cache_lib::build_active::set(false);
    }
    session.drop_leases();
    let compile_fallback_log =
        emit_compile_fallback_summary(paths, &session.compile_fallback_cursor, session.session_id);
    // soldr#2302: whatever the cache managed before the abort.
    finish_tail_and_emit_stats(prepared, &mut session);
    // soldr#1813: an aborted/timed-out cargo run is exactly when the
    // user most needs the log paths, and this arm always returns early —
    // so the summary is emitted here too rather than at the shared tail.
    if !prepared.porcelain {
        log_summary::emit_session_log_summary(
            &log_summary::SessionLogs {
                build_log,
                build_log_paths,
                compile_fallback_log,
            },
            -1,
        );
    }
    if let Err(finish_err) = finish_result {
        eprintln!(
            "soldr warning: failed to finish zccache session after aborted cargo run: {finish_err}"
        );
    }
    let augmented = augment_aborted_cargo_error(err, cleanup, timeout);
    let auto_retry_planned =
        timeout && cargo_timeout_retry_allowed(prepared.cache_enabled_for_cargo, args);
    match append_cargo_abort_log(CargoAbortLogRequest {
        paths,
        session_id: session.session_id,
        repo_root: &session.repo_root,
        started_at_ms: session.started_at_ms,
        ended_at_ms,
        args,
        timeout,
        cargo_wait_timeout: setup.cargo_wait_timeout,
        cleanup,
        message: &augmented.to_string(),
        auto_retry_planned,
    }) {
        Ok(path) => eprintln!("soldr: cargo abort details written to {}", path.display()),
        Err(log_err) => {
            eprintln!("soldr warning: failed to write cargo abort log: {log_err}")
        }
    }
    if auto_retry_planned {
        if !prepared.porcelain {
            eprintln!(
                "soldr: retrying timed-out cargo run without cache: soldr --no-cache cargo <same args>"
            );
        }
        return match retry_timed_out_cargo_without_cache(
            args,
            prepared.explicit_toolchain.as_deref(),
        ) {
            Ok(status) => {
                let code = status
                    .code()
                    .unwrap_or(if status.success() { 0 } else { 1 });
                if !prepared.porcelain {
                    eprintln!("soldr: no-cache cargo retry exited with code {code}");
                }
                Ok(code)
            }
            Err(retry_err) => Err(SoldrError::Other(format!(
                "{augmented}; no-cache retry failed: {retry_err}"
            ))),
        };
    }
    // Porcelain: the cargo run never produced a status, so there is no run
    // log from the capture path. Write a small failure log holding soldr's
    // own diagnosis and emit the single JSON line, then fall through to the
    // error that sets the process exit code.
    //
    // The reported code is the one this process will exit with: `Err` below
    // reaches `report_and_exit`, which exits 1. Emitting `-1` here made the
    // JSON disagree with `$?` for the same failed run.
    if prepared.porcelain {
        let message = augmented.to_string();
        let failure_log =
            porcelain::write_failure_log(paths, &porcelain::command_string(args), &message);
        // The tail was already stopped, so these annotations are complete; a
        // run that aborted must not lose them just because it has no capture
        // log to append to.
        let deferred = session.cache_aux.take().map(|aux| aux.drain());
        porcelain::append_deferred_annotations_to(failure_log.as_deref(), deferred.as_ref());
        porcelain::emit(&porcelain::report_for_failure(
            &porcelain::command_string(args),
            porcelain::FAILURE_EXIT_CODE,
            failure_log,
            Some(&message),
        ));
    }
    Err(augmented)
}

/// Append the annotations a `--porcelain` run deferred from stderr to its
/// durable log, returning how many moved.
///
/// run.rs stops the tail as soon as cargo exits, so the buffer is complete by
/// the time this runs. Keeping the move here rather than inline leaves
/// `complete_cargo_run` inside clippy's `too_many_lines` ceiling.
fn append_deferred_annotations(
    porcelain_log: Option<&porcelain::PorcelainLogArtifact>,
    session: &mut FrontDoorBuildSession,
) -> usize {
    if session.cache_aux.is_some() {
        // The deferred lines go into the report built next, so a porcelain run
        // joins its tail here, without the session count (soldr#4633).
        cache_states::finish_tail(session.cache_state_tail.take(), None);
    }
    let deferred = session.cache_aux.take().map(|aux| aux.drain());
    porcelain::append_deferred_annotations(porcelain_log, deferred.as_ref())
}

/// Send `BuildSessionEnd`, falling back to direct finalization when the daemon
/// does not acknowledge it. Returns whether the daemon finalized the session.
/// Pure non-compiling subcommands (`soldr#5466`) bypass daemon IPC completely.
fn end_build_session(
    paths: &SoldrPaths,
    session: &FrontDoorBuildSession,
    exit_code: i32,
    ended_at_ms: i64,
) -> (bool, Option<crate::daemon::protocol::CompileStatsInfo>) {
    if !session.daemon_attached {
        return (false, None);
    }
    let session_id = session.session_id;
    let end = crate::daemon::client::build_session_end(paths, session_id, exit_code, ended_at_ms);
    let daemon_finalized = end.is_ok();
    if !daemon_finalized {
        persist_build_session_end_fallback(paths, session_id, exit_code, ended_at_ms);
    }
    (daemon_finalized, end.ok().flatten())
}

/// Join the per-unit tail once the session is finalized, then print the
/// build's cache-stats line (soldr#2302). Both read the same session summary:
/// the tail waits only for the records that summary says are still owed, so a
/// no-op build does not wait at all (soldr#4633).
fn finish_tail_and_emit_stats(prepared: &PreparedCargo, session: &mut FrontDoorBuildSession) {
    let summary = cache_states::read_session_summary(&prepared.cache_plan, &prepared.args);
    cache_states::finish_tail(
        session.cache_state_tail.take(),
        cache_states::expected_records_for(summary.as_ref()),
    );
    cache_states::emit_build_stats(summary.as_ref());
}

/// Report a signal-terminated child before the exit code loses the signal
/// (soldr#3938). Extracted so `complete_cargo_run` stays inside clippy's
/// `too_many_lines` ceiling.
fn warn_on_signal_termination(status: &std::process::ExitStatus) {
    if status.code().is_none() {
        let returncode = soldr_platform::process::test_child::returncode(status);
        if returncode < 0 {
            eprintln!(
                "soldr: cargo terminated by signal {}",
                returncode.saturating_neg()
            );
        }
    }
}

/// The child cargo ran to completion: close the session, publish logs and
/// artifacts, and apply the post-build fallbacks.
async fn complete_cargo_run(
    (status, diagnostic_capture, cargo_artifact_paths, porcelain_log): (
        std::process::ExitStatus,
        Option<String>,
        Option<Vec<String>>,
        Option<porcelain::PorcelainLogArtifact>,
    ),
    prepared: &PreparedCargo,
    mut session: FrontDoorBuildSession,
    setup: &FrontDoorSetup,
    normalized: NormalizedArgs,
) -> Result<i32, SoldrError> {
    let paths = &prepared.paths;
    // soldr#4633: time each post-Cargo step under SOLDR_PROFILE_STARTUP.
    let mut profile = crate::startup_profile::WrapperProfile::new();
    profile.mark("cargo_exited");
    warn_on_signal_termination(&status);
    // Before the report is built, so the log and the count agree.
    let deferred_cache_lines = append_deferred_annotations(porcelain_log.as_ref(), &mut session);
    let captured_stderr_for_diagnosis = diagnostic_capture;
    crate::verdict::gate::note_output(captured_stderr_for_diagnosis.as_deref());
    let compile_fallback_log =
        emit_compile_fallback_summary(paths, &session.compile_fallback_cursor, session.session_id);
    let strip_outcome = strip_diagnostics::StripOutcome::from_cargo(
        status.success(),
        captured_stderr_for_diagnosis.as_deref(),
    );
    let hollow_dylint_reason = detect_hollow_dylint_pass(
        prepared,
        &status,
        &session.repo_root,
        captured_stderr_for_diagnosis.as_deref(),
    );
    let effective_exit_code = if hollow_dylint_reason.is_some() {
        1
    } else {
        strip_outcome.effective_exit_code(&status)
    };
    let porcelain_report = porcelain::captured_run_report(
        porcelain_log.as_ref(),
        &porcelain::command_string(&prepared.args),
        &status,
        effective_exit_code,
        captured_stderr_for_diagnosis.as_deref(),
        deferred_cache_lines,
    );

    // Send BuildSessionEnd before the success/failure branches do any
    // further work. Best-effort — never affects the build's own outcome.
    // soldr#1536: the daemon acknowledges once the finalized aggregate
    // and every session event are durable; on any error we fall back to
    // the direct SQLite finalization below.
    let ended_at_ms = current_unix_ms();
    let (daemon_finalized, end_stats) =
        end_build_session(paths, &session, effective_exit_code, ended_at_ms);
    profile.mark("build_session_end");
    if let Some(warning) = &prepared.unrecorded_debug_warning {
        warning.record(paths);
    }
    let post_cargo_result = publish_cargo_outputs(
        &status,
        &strip_outcome,
        cargo_artifact_paths.as_deref(),
        prepared,
        normalized.trampoline_plan.as_deref(),
        captured_stderr_for_diagnosis.as_deref(),
    )
    .await;

    profile.mark("publish_outputs");
    let finish_result = prepared.cache_plan.finish_zccache_session(
        setup.command_lifetime_shutdown_timeout,
        end_stats,
        &prepared.args,
        status.success(),
    );
    profile.mark("finish_zccache_session");
    finalize_session_logs_and_stats(
        prepared,
        &mut session,
        effective_exit_code,
        ended_at_ms,
        daemon_finalized,
        captured_stderr_for_diagnosis.as_deref(),
        compile_fallback_log,
        &mut profile,
    );
    // History is now copied, sanitized, indexed, and marked complete. Keep the
    // lease through that publication boundary so migration GC cannot remove a
    // half-written archive.
    if session.daemon_attached {
        crate::cache_lib::build_active::set(false);
    }
    session.drop_leases();
    run_post_build_gc_hooks(paths, prepared, daemon_finalized);
    profile.finish_labeled("cargo post-exit", "gc_hooks");
    finish_result?;
    post_cargo_result?;
    strip_outcome.into_result()?;
    if let Some(reason) = hollow_dylint_reason {
        return Err(SoldrError::Other(reason));
    }
    maybe_write_dylint_marker(&status, prepared)?;
    if !status.success() {
        if let Some(retried) = maybe_retry_without_zthreads(
            captured_stderr_for_diagnosis.as_deref(),
            &setup.zthreads_retry_context,
            normalized.explicit_toolchain.as_deref(),
        ) {
            return retried;
        }
    }
    emit_final_reports(
        &status,
        prepared,
        session.started_at_ms,
        porcelain_report.as_ref(),
    );
    drop(normalized);
    Ok(status.code().unwrap_or(1))
}

/// Detect a hollow `cargo-dylint` exit-0 pass where no libraries ran despite
/// declared `[workspace.metadata.dylint].libraries` (soldr#4175).
fn detect_hollow_dylint_pass(
    prepared: &PreparedCargo,
    status: &std::process::ExitStatus,
    repo_root: &std::path::Path,
    captured_output: Option<&str>,
) -> Option<String> {
    (prepared.dylint_entrypoint && status.success())
        .then(|| crate::dylint_libraries::hollow_pass_reason(repo_root, captured_output))
        .flatten()
}

#[expect(
    clippy::too_many_arguments,
    reason = "post-build finalizer coordinates prepared state, daemon metrics, and log sinks"
)]
fn finalize_session_logs_and_stats(
    prepared: &PreparedCargo,
    session: &mut FrontDoorBuildSession,
    effective_exit_code: i32,
    ended_at_ms: i64,
    daemon_finalized: bool,
    captured_stderr: Option<&str>,
    compile_fallback_log: Option<std::path::PathBuf>,
    profile: &mut crate::startup_profile::WrapperProfile,
) {
    let build_log_paths =
        session.persist_history(prepared, effective_exit_code, ended_at_ms, daemon_finalized);
    profile.mark("persist_history");
    let build_log = session.write_build_log(
        prepared,
        ended_at_ms,
        effective_exit_code,
        captured_stderr
            .map(fingerprint_noise::extract_dirty_records)
            .unwrap_or_default(),
    );
    profile.mark("write_build_log");
    finish_tail_and_emit_stats(prepared, session);
    profile.mark("tail_and_stats");
    if !prepared.porcelain {
        log_summary::emit_session_log_summary(
            &log_summary::SessionLogs {
                build_log,
                build_log_paths,
                compile_fallback_log,
            },
            effective_exit_code,
        );
    }
}

/// Best-effort post-build registry touch + auto-GC sweeper trigger. Extracted
/// so `complete_cargo_run` stays within clippy's `too_many_lines` ceiling.
fn run_post_build_gc_hooks(paths: &SoldrPaths, prepared: &PreparedCargo, daemon_finalized: bool) {
    if !prepared.build_like_cargo {
        return;
    }
    if daemon_finalized {
        if let Some(target_dir) = prepared.cache_plan.target_dir_for_hooks(&prepared.args) {
            if target_dir.is_dir() {
                crate::daemon::client::record_target_touch_or_fallback(paths, &target_dir);
            }
        }
    }
    gc::maybe_spawn_auto_gc_sweeper(paths);
}

/// The run's last words: the `cargo install` notice (soldr#3960), then the
/// single porcelain JSON line, emitted last (after every early `?` and after
/// the retry decision) so the caller always sees it exactly once.
fn emit_final_reports(
    status: &std::process::ExitStatus,
    prepared: &PreparedCargo,
    started_at_ms: i64,
    porcelain_report: Option<&porcelain::PorcelainReport>,
) {
    if status.success() {
        install_notice::report_with_root(
            &prepared.args,
            prepared.install_root.as_deref(),
            started_at_ms,
            prepared.porcelain,
        );
    }
    if let Some(report) = porcelain_report {
        porcelain::emit(report);
    }
}

/// After a successful cargo run, embed packed DWARF and refresh the `cargo
/// run` trampoline sidecar; after a failed one, prune orphan `.rmeta`s.
async fn publish_cargo_outputs(
    status: &std::process::ExitStatus,
    strip_outcome: &strip_diagnostics::StripOutcome,
    cargo_artifact_paths: Option<&[String]>,
    prepared: &PreparedCargo,
    trampoline_plan: Option<&FellThroughPlan>,
    captured_stderr: Option<&str>,
) -> Result<(), SoldrError> {
    if let Ok(successful_args) =
        crate::core::SuccessfulBuildOutput::from_exit_status(*status, prepared.args.as_slice())
    {
        if strip_outcome.permits_artifact_publication() {
            // soldr#4488 / soldr#5656: pre-place validated toolchain-suffixed
            // lint cdylibs via same-dir temp+rename before returning to
            // cargo-dylint so upstream's post-build `copy_library` sees
            // identical bytes and never truncates the shared `.so` inode.
            if !prepared.dylint_dependency_cook
                && crate::dylint_library_cache::is_nested_library_build_with_scope(
                    &prepared.args,
                    prepared.dylint_plan.is_some(),
                )
            {
                crate::dylint_library_uplift::preplace_suffixed_libraries_for_successful_build(
                    successful_args,
                    prepared
                        .dylint_plan
                        .as_ref()
                        .map(|plan| plan.channel.as_str()),
                );
            }
            // soldr#5667 / soldr#5656: only stamp `.soldr-source-digest-<pkg>`
            // after Cargo exits 0 and a validated cdylib exporting
            // `dylint_version` is verified present on disk.
            if let Some(guard) = prepared.dylint_nested_library_build.as_ref() {
                guard.commit_freshness_stamps();
            }
            if let Some(paths) = cargo_artifact_paths {
                darwin_embed::embed_packed_dwarf_for_artifacts(
                    prepared
                        .cache_plan
                        .target_dir_for_hooks(&prepared.args)
                        .as_deref(),
                    paths,
                )
                .await?;
            }
            if let Some(plan) = trampoline_plan {
                refresh_sidecar_after_cargo(plan);
            }
        }
    } else if !status.success() {
        // A non-zero cargo exit can leave orphan `.rmeta` files (rmeta
        // emitted, then rustc aborted before the `.rlib` codegen pass)
        // in `target/<triple>/<profile>/deps/`. Subsequent invocations
        // then fail with `E0463: can't find crate` because cargo passes
        // `--extern X=orphan.rmeta` to dependents and rustc cannot link
        // an rmeta-only crate. Sweep them so the next build rebuilds
        // cleanly. See soldr#410.
        maybe_prune_orphan_rmetas(prepared);
        diagnose_cargo_failure(captured_stderr, prepared.cargo_job_budget.as_ref());
    }
    Ok(())
}

fn maybe_write_dylint_marker(
    status: &std::process::ExitStatus,
    prepared: &PreparedCargo,
) -> Result<(), SoldrError> {
    if status.success() && prepared.dylint_entrypoint {
        if let Some(plan) = prepared.dylint_plan.as_ref() {
            crate::dylint_toolchain::write_success_marker(plan)?;
        }
    }
    Ok(())
}

fn maybe_prune_orphan_rmetas(prepared: &PreparedCargo) {
    if orphan_rmeta::should_prune_orphan_rmetas(&prepared.args) {
        if let Some(target_dir) = prepared.cache_plan.target_dir_for_hooks(&prepared.args) {
            orphan_rmeta::prune_orphan_rmetas_after_failed_build(&target_dir);
        }
    }
}

/// After cargo fails, look at whatever stderr we captured for a
/// recognizable build-script-spawn-ENOENT pattern (#422 — minimal
/// Rust containers without a host C toolchain). The capture
/// source is the diagnostic-tail buffer. TTY users captured
/// nothing — they see cargo's own error untouched and skip this
/// path.
fn diagnose_cargo_failure(
    captured_stderr: Option<&str>,
    cargo_job_budget: Option<&job_budget::AppliedCargoJobBudget>,
) {
    let Some(stderr_text) = captured_stderr else {
        return;
    };
    if let Some(diagnostic) =
        cargo_job_budget.and_then(|budget| budget.diagnose_failure(stderr_text))
    {
        eprintln!("{diagnostic}");
    }
    if let Some(diag) = crate::cargo_diagnostics::detect_build_script_failure(stderr_text) {
        let rendered = crate::cargo_diagnostics::render_diagnosis(&diag);
        let stderr = std::io::stderr();
        let _ = stderr.lock().write_all(rendered.as_bytes());
    }
}

/// A failed build whose `-Zthreads` diagnostic matches retries once without
/// the flag on a stable toolchain; otherwise the config hint is printed.
/// `None` means no retry happened.
fn maybe_retry_without_zthreads(
    captured_stderr: Option<&str>,
    zthreads_retry_context: &ZthreadsRetryContext,
    explicit_toolchain: Option<&str>,
) -> Option<Result<i32, SoldrError>> {
    if let Some(plan) = zthreads_fallback::plan_from_environment() {
        if zthreads_fallback::diagnostic_matches(captured_stderr.unwrap_or_default())
            && !resolved_toolchain_is_nightly(explicit_toolchain)
        {
            emit_zthreads_fallback_warning(&plan.value);
            return Some(retry_zthreads_without_flag(
                zthreads_retry_context,
                explicit_toolchain,
                &plan,
            ));
        }
    } else if !env_flag_truthy(zthreads_fallback::ATTEMPTED_ENV)
        && zthreads_fallback::diagnostic_matches(captured_stderr.unwrap_or_default())
    {
        eprintln!("{}", zthreads_fallback::render_config_hint());
    }
    None
}

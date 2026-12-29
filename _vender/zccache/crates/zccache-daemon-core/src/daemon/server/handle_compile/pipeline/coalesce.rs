//! Singleflight compile coalescing for concurrent identical misses (BS-04).
//!
//! Mirrors `handle_exec_coalescing.rs`: bounded, drop-safe, lost-wakeup-free
//! singleflight coalescing keyed on typed [`CoalesceKey`] covering
//! `(logical_context_key, source_file_hash)` plus sorted direct extern hashes
//! for `rustc`.
//!
//! Safety guarantees (`A4-01`, `A4-02`, `A4-12`):
//! - Atomic in-place `DepGraph::rebase_cold_instance_in_place` replaces
//!   evict+reregister, eliminating sibling-waiter races, O(N) depgraph scans,
//!   split-brain `context_key`, and `rustc_check_metadata_compat` erasure.
//! - RAII [`CoalesceLeaderGuard`] guarantees slot cleanup and marks the slot
//!   `Published` vs `Abandoned` on drop/cancel/panic.
//! - Waiters waking on `Abandoned` re-enter atomic single-leader re-election
//!   (bounded) instead of thundering-herding N duplicate compilers.
//! - Recursive child compiles (proc-macro / build-script spawned beneath this
//!   daemon) bypass coalescing immediately instead of deadlocking for 120s.

use super::super::super::*;
use super::super::hit_branches::{try_depgraph_cached_hit, DepgraphHitProbe};
use super::hash_verify::{hash_and_verify, HashSourceOutcome, HashVerifyInput, HashVerifyOutcome};
use dashmap::mapref::entry::Entry;

const COMPILE_COALESCE_WAIT_ENV: &str = "ZCCACHE_COMPILE_COALESCE_WAIT_MS";
const COMPILE_COALESCE_WAIT_DEFAULT_MS: u64 = 120_000;
const DYLINT_CACHE_INPUT_HASH_ENV: &str = "ZCCACHE_DYLINT_CACHE_INPUT_HASH";
const MAX_REELECTION_ATTEMPTS: usize = 2;

/// RAII singleflight leader guard (`A4-02` / `A4-12`).
///
/// Unless [`Self::mark_published`] is called before drop, dropping the guard
/// (normal failure, cancellation, or unwind) marks the slot `Abandoned` so
/// waiting peers re-elect a single replacement leader rather than stamping
/// into a thundering herd.
pub(super) struct CoalesceLeaderGuard {
    state: Arc<SharedState>,
    key: CoalesceKey,
    slot: Arc<InFlightCompileSlot>,
    published: bool,
}

impl CoalesceLeaderGuard {
    pub(super) fn mark_published(&mut self) {
        self.published = true;
    }
}

impl Drop for CoalesceLeaderGuard {
    fn drop(&mut self) {
        let outcome = if self.published {
            CoalesceSlotOutcome::Published
        } else {
            CoalesceSlotOutcome::Abandoned
        };
        self.slot.finish(outcome);
        // Only remove our own slot (by Arc identity) so a slow owner can never
        // displace a newer owner's entry, then wake all waiting peers.
        let removed = self
            .state
            .in_flight_compiles
            .remove_if(&self.key, |_, existing| Arc::ptr_eq(existing, &self.slot));
        if removed.is_some() {
            self.slot.notify.notify_waiters();
        }
    }
}

pub(super) enum CompileCoalesceOutcome {
    /// Proceed with running the compiler. Holds the singleflight owner guard
    /// when this task is the leader (`Some`), or `None` when coalescing was
    /// skipped or a waiter fell back after leader failure/divergence/timeout.
    Proceed(Option<CoalesceLeaderGuard>),
    /// A peer compiled and published the artifact; materialized as a cache hit.
    Hit(Box<Response>),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CoalesceWaitOutcome {
    Woken,
    SlotResolved,
    TimedOut,
}

pub(super) struct CompileCoalesceInput<'a> {
    pub(super) state: &'a Arc<SharedState>,
    pub(super) sid: &'a SessionId,
    pub(super) context_key: ContextKey,
    pub(super) published_compat_key: Option<ContextKey>,
    pub(super) hash_map: &'a mut HashMap<NormalizedPath, ContentHash>,
    pub(super) source_path: &'a NormalizedPath,
    pub(super) output_path: &'a NormalizedPath,
    pub(super) cwd_path: &'a NormalizedPath,
    pub(super) ctx: &'a CompileContext,
    pub(super) compiler_path: &'a Path,
    pub(super) effective_args: &'a [String],
    pub(super) cwd: &'a Path,
    pub(super) request_cache_key_root: &'a Option<NormalizedPath>,
    pub(super) client_env: Option<&'a [(String, String)]>,
    pub(super) dep_flags: Option<&'a UserDepFlags>,
    pub(super) is_rustc: bool,
    pub(super) rustc_extern_paths: &'a [NormalizedPath],
    pub(super) rustc_current_externs: &'a [(String, NormalizedPath)],
    pub(super) worktree_bound: bool,
    pub(super) compile_start: Instant,
    pub(super) snap_clock: Clock,
    pub(super) parse_args_ns: u64,
    pub(super) build_context_ns: u64,
}

fn compile_coalesce_wait_budget() -> Duration {
    std::env::var(COMPILE_COALESCE_WAIT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_millis(COMPILE_COALESCE_WAIT_DEFAULT_MS))
}

/// Detect whether the incoming request was spawned recursively from beneath a
/// child of this daemon (e.g., a proc-macro, build script, or nested wrapper
/// invoked by the in-flight leader) so it bypasses coalescing immediately
/// instead of deadlocking for the full 120s wait budget (`A4-02`).
pub(super) fn is_recursive_compile_descendant(
    slot: &InFlightCompileSlot,
    waiter_sid: &SessionId,
    client_env: Option<&[(String, String)]>,
) -> bool {
    let Some(env) = client_env else {
        return false;
    };
    let lookup = |name: &str| {
        env.iter()
            .rev()
            .find_map(|(k, v)| (k == name).then_some(v.as_str()))
    };
    let daemon_pid = std::process::id();
    let daemon_pid_str = daemon_pid.to_string();
    if lookup(crate::daemon::lineage::ENV_DAEMON_PID) == Some(daemon_pid_str.as_str()) {
        return true;
    }
    if lookup(crate::daemon::lineage::ENV_SESSION_ID)
        .and_then(|raw| raw.parse::<SessionId>().ok())
        .is_some_and(|env_sid| env_sid == slot.leader_session_id || env_sid == *waiter_sid)
    {
        return true;
    }
    if let Some(lineage) = lookup(crate::daemon::lineage::ENV_LINEAGE) {
        let leader_pid_str = slot.leader_client_pid.map(|pid| pid.to_string());
        for hop in lineage.split('>') {
            if hop == daemon_pid_str {
                return true;
            }
            if leader_pid_str.as_deref() == Some(hop) {
                return true;
            }
        }
    }
    false
}

/// Compute the typed singleflight [`CoalesceKey`] for a compile miss:
/// `(logical_context_key, source_file_hash[, sorted direct rustc extern hashes])`.
///
/// Returns `None` if the source file (or a direct rustc extern) cannot be
/// hashed, in which case coalescing is skipped and the compile proceeds
/// normally.
#[allow(clippy::too_many_arguments)]
pub(super) fn compute_compile_coalesce_key(
    state: &SharedState,
    logical_context_key: ContextKey,
    source_path: &NormalizedPath,
    is_rustc: bool,
    rustc_current_externs: &[(String, NormalizedPath)],
    client_env: Option<&[(String, String)]>,
    hash_map: &mut HashMap<NormalizedPath, ContentHash>,
    snap_clock: Clock,
) -> Option<CoalesceKey> {
    let source_hash = if let Some(&existing) = hash_map.get(source_path) {
        existing
    } else {
        let hashed = hash_file(&state.cache_system, source_path, snap_clock).ok()?;
        hash_map.insert(source_path.clone(), hashed);
        hashed
    };

    let mut hasher = crate::hash::StreamHasher::new();
    hasher.update(b"zccache-compile-coalesce-v1\0");
    hasher.update(logical_context_key.hash().as_bytes());
    hasher.update(source_hash.as_bytes());
    hasher.update(&[u8::from(is_rustc)]);

    if is_rustc {
        if let Some(dylint_hash) = client_env.and_then(|env| {
            env.iter().find_map(|(name, value)| {
                (name == DYLINT_CACHE_INPUT_HASH_ENV).then_some(value.as_str())
            })
        }) {
            hasher.update(b"dylint\0");
            hasher.update(dylint_hash.as_bytes());
            hasher.update(&[0]);
        }
        let mut extern_hashes: Vec<(&str, [u8; 32])> =
            Vec::with_capacity(rustc_current_externs.len());
        for (name, path) in rustc_current_externs {
            let hash = if let Some(&existing) = hash_map.get(path) {
                existing
            } else {
                let hashed =
                    hash_dependency(&state.cache_system, &state.pch_source_map, path, snap_clock)
                        .ok()?;
                hash_map.insert(path.clone(), hashed);
                hashed
            };
            extern_hashes.push((name.as_str(), *hash.as_bytes()));
        }
        extern_hashes.sort_unstable();
        for (name, hash_bytes) in extern_hashes {
            hasher.update(name.as_bytes());
            hasher.update(&[0]);
            hasher.update(&hash_bytes);
        }
    }

    Some(CoalesceKey::from_hash(hasher.finalize()))
}

/// Wait for an in-flight compile owner, closing both lost-wakeup and
/// slot-replacement races (identical pattern to `handle_exec_coalescing.rs`).
pub(super) async fn coalesce_wait_slot(
    in_flight: &DashMap<CoalesceKey, Arc<InFlightCompileSlot>>,
    key: CoalesceKey,
    slot: Arc<InFlightCompileSlot>,
    budget: Duration,
) -> CoalesceWaitOutcome {
    let notified = slot.notify.notified();
    let mut notified = std::pin::pin!(notified);
    notified.as_mut().enable();

    let still_ours = in_flight
        .get(&key)
        .is_some_and(|cur| Arc::ptr_eq(cur.value(), &slot));
    if !still_ours {
        return CoalesceWaitOutcome::SlotResolved;
    }

    let deadline = kernal_api::async_engine::sleep(budget);
    let mut deadline = std::pin::pin!(deadline);
    match kernal_api::fair_race!((notified.as_mut()), (deadline.as_mut())).await {
        kernal_api::async_engine::FairRace2::First(()) => CoalesceWaitOutcome::Woken,
        kernal_api::async_engine::FairRace2::Second(()) => CoalesceWaitOutcome::TimedOut,
    }
}

/// Attempt singleflight compile coalescing right before spawning the compiler.
pub(super) async fn enter_compile_coalesce(
    input: CompileCoalesceInput<'_>,
) -> CompileCoalesceOutcome {
    let CompileCoalesceInput {
        state,
        sid,
        context_key,
        published_compat_key,
        hash_map,
        source_path,
        output_path,
        cwd_path,
        ctx,
        compiler_path,
        effective_args,
        cwd,
        request_cache_key_root,
        client_env,
        dep_flags,
        is_rustc,
        rustc_extern_paths,
        rustc_current_externs,
        worktree_bound,
        compile_start,
        snap_clock,
        parse_args_ns,
        build_context_ns,
    } = input;

    let logical_context_key = state
        .dep_graph
        .load()
        .logical_context_key(&context_key)
        .unwrap_or(context_key);

    let Some(coalesce_key) = compute_compile_coalesce_key(
        state,
        logical_context_key,
        source_path,
        is_rustc,
        rustc_current_externs,
        client_env,
        hash_map,
        snap_clock,
    ) else {
        return CompileCoalesceOutcome::Proceed(None);
    };

    let total_budget = compile_coalesce_wait_budget();
    let wait_started = Instant::now();
    let waiter_client_pid = session_client_pid(state, sid);
    let mut reelections = 0usize;

    let existing_slot = loop {
        match state.in_flight_compiles.entry(coalesce_key) {
            Entry::Vacant(vacant) => {
                let slot = Arc::new(InFlightCompileSlot::new(
                    context_key,
                    *sid,
                    waiter_client_pid,
                ));
                vacant.insert(Arc::clone(&slot));
                return CompileCoalesceOutcome::Proceed(Some(CoalesceLeaderGuard {
                    state: Arc::clone(state),
                    key: coalesce_key,
                    slot,
                    published: false,
                }));
            }
            Entry::Occupied(occupied) => {
                let slot = Arc::clone(occupied.get());
                drop(occupied);

                if is_recursive_compile_descendant(&slot, sid, client_env) {
                    write_session_log(
                        &state.sessions,
                        sid,
                        &format!(
                            "[COALESCE_BYPASS_RECURSIVE] {} -> {} key={}",
                            source_path.display(),
                            output_path.display(),
                            &coalesce_key.to_hex()[..8],
                        ),
                    );
                    return CompileCoalesceOutcome::Proceed(None);
                }

                let remaining = total_budget.saturating_sub(wait_started.elapsed());
                if remaining.is_zero() {
                    tracing::warn!(
                        event = "in_flight_compile_wait_timeout",
                        key = %coalesce_key,
                        budget_ms = total_budget.as_millis() as u64,
                        "waited past compile coalesce budget for in-flight leader; compiling own copy (BS-04)"
                    );
                    return CompileCoalesceOutcome::Proceed(None);
                }

                let wait_outcome = coalesce_wait_slot(
                    &state.in_flight_compiles,
                    coalesce_key,
                    Arc::clone(&slot),
                    remaining,
                )
                .await;

                if wait_outcome == CoalesceWaitOutcome::TimedOut {
                    tracing::warn!(
                        event = "in_flight_compile_wait_timeout",
                        key = %coalesce_key,
                        budget_ms = total_budget.as_millis() as u64,
                        "waited past compile coalesce budget for in-flight leader; compiling own copy (BS-04)"
                    );
                    return CompileCoalesceOutcome::Proceed(None);
                }

                if slot.outcome() == CoalesceSlotOutcome::Abandoned {
                    // Leader was cancelled or failed without publishing an artifact.
                    // Loop back to atomic single-leader re-election so N waiters do
                    // not stampede into N simultaneous duplicate compilers (`A4-02`).
                    if reelections < MAX_REELECTION_ATTEMPTS {
                        reelections += 1;
                        continue;
                    }
                    return CompileCoalesceOutcome::Proceed(None);
                }

                break slot;
            }
        }
    };

    // Leader published. If this waiter belongs to a sibling worktree (distinct
    // instance key), atomically rebase our cold/stale instance in-place without
    // evicting it — O(1), race-free under concurrent sibling waiters, and
    // preserving `key_root` and `rustc_check_metadata_compat` (`A4-01`).
    let worktree_rebased = if context_key != existing_slot.leader_context_key {
        matches!(
            state.dep_graph.load().rebase_cold_instance_in_place(
                context_key,
                logical_context_key,
                is_rustc.then_some(rustc_current_externs),
                published_compat_key,
            ),
            crate::depgraph::RebaseOutcome::Rebased | crate::depgraph::RebaseOutcome::AlreadyWarm
        )
    } else {
        false
    };

    let recheck_clock = state.cache_system.current_clock();
    let HashSourceOutcome::Ready(HashVerifyOutcome {
        hash_map: rechecked_hashes,
        hash_source_ns,
        hash_headers_ns,
        depgraph_check_ns,
        verdict,
        ..
    }) = hash_and_verify(HashVerifyInput {
        state,
        sid,
        context_key,
        source_path,
        ctx,
        rustc_extern_paths,
        rustc_current_externs: is_rustc.then_some(rustc_current_externs),
        request_key_root: request_cache_key_root.as_deref(),
        client_env,
        snap_clock: recheck_clock,
    })
    else {
        return CompileCoalesceOutcome::Proceed(None);
    };

    // Merge freshly computed hashes so any fallback compile avoids re-hashing.
    hash_map.extend(rechecked_hashes);

    let artifact_key = match verdict {
        crate::depgraph::CacheVerdict::Hit { artifact_key }
        | crate::depgraph::CacheVerdict::SourceChanged { artifact_key } => artifact_key,
        _ => {
            write_session_log(
                &state.sessions,
                sid,
                &format!(
                    "[COALESCE_FALLBACK] {} -> {} (leader did not warm matching artifact)",
                    source_path.display(),
                    output_path.display(),
                ),
            );
            return CompileCoalesceOutcome::Proceed(None);
        }
    };

    let artifact_key_hex = artifact_key.hash().to_hex();
    match try_depgraph_cached_hit(DepgraphHitProbe {
        state,
        sid,
        context_key,
        artifact_key_hex: &artifact_key_hex,
        source_path,
        output_path,
        cwd_path,
        ctx,
        compiler_path,
        effective_args,
        cwd,
        request_cache_key_root,
        client_env,
        dep_flags,
        is_rustc,
        worktree_equivalent_context: worktree_rebased,
        worktree_bound,
        compile_start,
        parse_args_ns,
        build_context_ns,
        hash_source_ns,
        hash_headers_ns,
        depgraph_check_ns,
    })
    .await
    {
        Ok(response) => {
            write_session_log(
                &state.sessions,
                sid,
                &format!(
                    "[COALESCE_HIT] {} -> {} key={}",
                    source_path.display(),
                    output_path.display(),
                    &artifact_key_hex[..8],
                ),
            );
            record_session_stat(&state.sessions, sid, |t| {
                t.record_depgraph_hit_artifact_hit();
            });
            CompileCoalesceOutcome::Hit(Box::new(response))
        }
        Err(_) => {
            write_session_log(
                &state.sessions,
                sid,
                &format!(
                    "[COALESCE_FALLBACK] {} -> {} key={} (artifact materialization miss)",
                    source_path.display(),
                    output_path.display(),
                    &artifact_key_hex[..8],
                ),
            );
            CompileCoalesceOutcome::Proceed(None)
        }
    }
}

#[cfg(test)]
#[path = "coalesce_tests.rs"]
mod tests;

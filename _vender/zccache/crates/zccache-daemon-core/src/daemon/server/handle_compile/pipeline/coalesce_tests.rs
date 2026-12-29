//! Deterministic unit and end-to-end singleflight tests for compile coalescing (BS-04).

use super::*;

async fn guarded<F: std::future::Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("compile coalesce future hung")
}

fn test_ctx_key(label: &[u8]) -> ContextKey {
    ContextKey::from_raw(*crate::hash::hash_bytes(label).as_bytes())
}

fn test_coalesce_key(label: &[u8]) -> CoalesceKey {
    CoalesceKey::from_hash(crate::hash::hash_bytes(label))
}

fn test_slot(leader_context_key: ContextKey) -> Arc<InFlightCompileSlot> {
    Arc::new(InFlightCompileSlot::new(
        leader_context_key,
        "00000000-0000-0000-0000-000000000001".parse().unwrap(),
        Some(12345),
    ))
}

#[cfg(unix)]
fn test_session_config(worktree: &Path) -> crate::depgraph::SessionConfig {
    crate::depgraph::SessionConfig {
        client_pid: std::process::id(),
        working_dir: NormalizedPath::from(worktree),
        log_file: None,
        track_stats: false,
        journal_path: None,
        profile: false,
        private_env: Vec::new(),
        owner_pids: Vec::new(),
    }
}

#[tokio::test]
async fn slot_gone_resolves_without_waiting() {
    let map = DashMap::new();
    let slot = test_slot(test_ctx_key(b"ctx"));
    let key = test_coalesce_key(b"k");
    let outcome = guarded(coalesce_wait_slot(&map, key, slot, Duration::from_secs(30))).await;
    assert_eq!(outcome, CoalesceWaitOutcome::SlotResolved);
}

#[tokio::test]
async fn slot_replaced_resolves_without_waiting() {
    let map = DashMap::new();
    let leader_context_key = test_ctx_key(b"ctx");
    let old_slot = test_slot(leader_context_key);
    let key = test_coalesce_key(b"k");
    map.insert(key, test_slot(leader_context_key));
    let outcome = guarded(coalesce_wait_slot(
        &map,
        key,
        old_slot,
        Duration::from_secs(30),
    ))
    .await;
    assert_eq!(outcome, CoalesceWaitOutcome::SlotResolved);
}

#[tokio::test]
async fn owner_notification_wakes_waiter() {
    let map = DashMap::new();
    let slot = test_slot(test_ctx_key(b"ctx"));
    let key = test_coalesce_key(b"k");
    map.insert(key, Arc::clone(&slot));
    let waker = {
        let slot = Arc::clone(&slot);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            slot.notify.notify_waiters();
        })
    };
    let outcome = guarded(coalesce_wait_slot(&map, key, slot, Duration::from_secs(30))).await;
    assert_eq!(outcome, CoalesceWaitOutcome::Woken);
    waker.await.unwrap();
}

#[tokio::test]
async fn wedged_owner_times_out_bounded() {
    let map = DashMap::new();
    let slot = test_slot(test_ctx_key(b"ctx"));
    let key = test_coalesce_key(b"k");
    map.insert(key, Arc::clone(&slot));
    let outcome = guarded(coalesce_wait_slot(
        &map,
        key,
        slot,
        Duration::from_millis(50),
    ))
    .await;
    assert_eq!(outcome, CoalesceWaitOutcome::TimedOut);
}

#[tokio::test]
async fn coalesce_key_normalizes_extern_order_and_distinguishes_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let server = crate::daemon::server::tests::bind_isolated_server(temp.path());
    let state = server.state.as_ref();
    let src_a: NormalizedPath = temp.path().join("a.rs").into();
    let src_b: NormalizedPath = temp.path().join("b.rs").into();
    let ext_1: NormalizedPath = temp.path().join("libone.rlib").into();
    let ext_2: NormalizedPath = temp.path().join("libtwo.rlib").into();
    std::fs::write(&src_a, b"fn main() {}\n").unwrap();
    std::fs::write(&src_b, b"fn main() { println!(\"diff\"); }\n").unwrap();
    std::fs::write(&ext_1, b"extern-one").unwrap();
    std::fs::write(&ext_2, b"extern-two").unwrap();

    let logical = test_ctx_key(b"logical-ctx");
    let clock = state.cache_system.current_clock();

    let mut hm1 = HashMap::new();
    let k1 = compute_compile_coalesce_key(
        state,
        logical,
        &src_a,
        true,
        &[
            ("one".to_string(), ext_1.clone()),
            ("two".to_string(), ext_2.clone()),
        ],
        None,
        &mut hm1,
        clock,
    )
    .unwrap();

    let mut hm2 = HashMap::new();
    let k2 = compute_compile_coalesce_key(
        state,
        logical,
        &src_a,
        true,
        &[
            ("two".to_string(), ext_2.clone()),
            ("one".to_string(), ext_1.clone()),
        ],
        None,
        &mut hm2,
        clock,
    )
    .unwrap();
    assert_eq!(k1, k2, "extern ordering must not split coalesce key");

    let mut hm3 = HashMap::new();
    let k3 = compute_compile_coalesce_key(
        state,
        logical,
        &src_b,
        true,
        &[("one".to_string(), ext_1), ("two".to_string(), ext_2)],
        None,
        &mut hm3,
        clock,
    )
    .unwrap();
    assert_ne!(k1, k3, "distinct source bytes must not coalesce");
}

#[cfg(unix)]
fn find_executable_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(unix)]
fn worktree_compile_env(wt: &Path) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "ZCCACHE_WORKTREE_ROOT".to_string(),
            wt.to_string_lossy().into_owned(),
        ),
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
    ];
    for key in [
        "PATH",
        "HOME",
        "USER",
        "TMPDIR",
        "RUSTUP_HOME",
        "CARGO_HOME",
        "LD_LIBRARY_PATH",
    ] {
        if let Ok(value) = std::env::var(key) {
            env.push((key.to_string(), value));
        }
    }
    env
}

#[cfg(unix)]
fn write_counted_compiler_wrapper(
    dir: &Path,
    wrapper_name: &str,
    real_compiler: &Path,
    spawn_log: &Path,
    compile_marker: &str,
    delay_secs: &str,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let wrapper = dir.join(wrapper_name);
    let script = format!(
        "#!/bin/sh\n\
         for arg in \"$@\"; do\n\
           case \"$arg\" in\n\
             *{compile_marker}*)\n\
               printf 'spawn\\n' >> \"{spawn_log}\"\n\
               sleep {delay_secs}\n\
               break\n\
               ;;\n\
           esac\n\
         done\n\
         exec \"{real}\" \"$@\"\n",
        compile_marker = compile_marker,
        spawn_log = spawn_log.display(),
        delay_secs = delay_secs,
        real = real_compiler.display(),
    );
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    wrapper
}

/// BS-04: 4 concurrent identical cold `cc -c` compiles across 4 sibling
/// worktrees must spawn the compiler once and serve 3 waiters as cache hits.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_concurrent_identical_cc_compiles_across_worktrees_coalesce_to_one_spawn() {
    let Some(real_cc) = find_executable_in_path(&["clang", "gcc", "cc"]) else {
        eprintln!("SKIP cc coalesce test: no C compiler in PATH");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let server = crate::daemon::server::tests::bind_isolated_server(temp.path());
    let state = Arc::clone(&server.state);

    let bin_dir = temp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let spawn_log = temp.path().join("cc-spawns.log");
    let wrapper_name = real_cc
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clang");
    let wrapper = write_counted_compiler_wrapper(
        &bin_dir,
        wrapper_name,
        &real_cc,
        &spawn_log,
        "unit.c",
        "0.25",
    );

    let mut worktrees = Vec::new();
    for i in 0..4 {
        let wt = temp.path().join(format!("wt-{i}"));
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("unit.c"), "int answer(void) { return 42; }\n").unwrap();
        worktrees.push(wt);
    }

    let start_barrier = Arc::new(tokio::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for (i, wt) in worktrees.iter().cloned().enumerate() {
        let state = Arc::clone(&state);
        let wrapper = wrapper.clone();
        let barrier = Arc::clone(&start_barrier);
        handles.push(tokio::spawn(async move {
            let sid = state.sessions.create(test_session_config(&wt));
            let out = wt.join("unit.o");
            let args = vec![
                "-c".to_string(),
                wt.join("unit.c").to_string_lossy().into_owned(),
                "-o".to_string(),
                out.to_string_lossy().into_owned(),
            ];
            let env = worktree_compile_env(&wt);
            barrier.wait().await;
            let resp = crate::daemon::server::handle_compile::handle_compile(
                &state,
                &sid.to_string(),
                &args,
                &wt,
                &wrapper,
                Some(env),
                Vec::new(),
            )
            .await;
            (i, out, resp)
        }));
    }

    let mut hits = 0_usize;
    let mut misses = 0_usize;
    let mut outputs = Vec::new();
    for handle in handles {
        let (i, out, resp) = handle.await.expect("compile task join");
        match resp {
            Response::CompileResult {
                exit_code: 0,
                cached,
                ..
            } => {
                if cached {
                    hits += 1;
                } else {
                    misses += 1;
                }
                outputs.push((i, std::fs::read(&out).expect("output object must exist")));
            }
            other => panic!("worktree {i} compile failed: {other:?}"),
        }
    }

    let spawns = std::fs::read_to_string(&spawn_log)
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(
        spawns, 1,
        "expected exactly 1 C compiler spawn across 4 concurrent identical compiles, got {spawns}"
    );
    assert_eq!(misses, 1, "expected 1 leader miss");
    assert_eq!(hits, 3, "expected 3 coalesced cache hits");
    for (i, bytes) in &outputs[1..] {
        assert_eq!(
            bytes, &outputs[0].1,
            "worktree {i} object bytes differed from leader"
        );
    }
    assert!(
        state.in_flight_compiles.is_empty(),
        "in_flight_compiles must be empty after completion"
    );
}

/// BS-04: 4 concurrent identical cold `rustc` (`build_script_build`) compiles
/// across 4 sibling worktrees must spawn `rustc` once and serve 3 waiters as
/// cache hits with identical output bytes.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_concurrent_identical_rustc_compiles_across_worktrees_coalesce_to_one_spawn() {
    let Some(real_rustc) = crate::test_support::find_rustc() else {
        eprintln!("SKIP rustc coalesce test: no rustc available");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let server = crate::daemon::server::tests::bind_isolated_server(temp.path());
    let state = Arc::clone(&server.state);

    let bin_dir = temp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let spawn_log = temp.path().join("rustc-spawns.log");
    let wrapper = write_counted_compiler_wrapper(
        &bin_dir,
        "rustc",
        &real_rustc,
        &spawn_log,
        "build.rs",
        "0.25",
    );

    let mut worktrees = Vec::new();
    for i in 0..4 {
        let wt = temp.path().join(format!("wt-rs-{i}"));
        let out_dir = wt.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(wt.join("build.rs"), "fn main() {}\n").unwrap();
        worktrees.push((wt, out_dir));
    }

    let start_barrier = Arc::new(tokio::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for (i, (wt, out_dir)) in worktrees.into_iter().enumerate() {
        let state = Arc::clone(&state);
        let wrapper = wrapper.clone();
        let barrier = Arc::clone(&start_barrier);
        handles.push(tokio::spawn(async move {
            let sid = state.sessions.create(test_session_config(&wt));
            let args = vec![
                "--crate-name".to_string(),
                "build_script_build".to_string(),
                "--edition=2021".to_string(),
                wt.join("build.rs").to_string_lossy().into_owned(),
                "--crate-type".to_string(),
                "bin".to_string(),
                "--emit=dep-info,link".to_string(),
                "--out-dir".to_string(),
                out_dir.to_string_lossy().into_owned(),
                "--remap-path-prefix".to_string(),
                format!("{}=/worktree", wt.display()),
            ];
            let env = worktree_compile_env(&wt);
            barrier.wait().await;
            let resp = crate::daemon::server::handle_compile::handle_compile(
                &state,
                &sid.to_string(),
                &args,
                &wt,
                &wrapper,
                Some(env),
                Vec::new(),
            )
            .await;
            (i, out_dir.join("build_script_build"), resp)
        }));
    }

    let mut hits = 0_usize;
    let mut misses = 0_usize;
    let mut outputs = Vec::new();
    for handle in handles {
        let (i, out, resp) = handle.await.expect("rustc compile task join");
        match resp {
            Response::CompileResult {
                exit_code: 0,
                cached,
                ..
            } => {
                if cached {
                    hits += 1;
                } else {
                    misses += 1;
                }
                outputs.push((
                    i,
                    std::fs::read(&out).expect("build_script_build must exist"),
                ));
            }
            other => panic!("worktree {i} rustc compile failed: {other:?}"),
        }
    }

    let spawns = std::fs::read_to_string(&spawn_log)
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(
        spawns, 1,
        "expected exactly 1 rustc spawn across 4 concurrent identical compiles, got {spawns}"
    );
    assert_eq!(misses, 1, "expected 1 leader miss");
    assert_eq!(hits, 3, "expected 3 coalesced cache hits");
    for (i, bytes) in &outputs[1..] {
        assert_eq!(
            bytes, &outputs[0].1,
            "worktree {i} rustc binary bytes differed from leader"
        );
    }
    assert!(
        state.in_flight_compiles.is_empty(),
        "in_flight_compiles must be empty after completion"
    );
}

/// `A4-02`: dropping `CoalesceLeaderGuard` without `mark_published()` marks
/// the slot `Abandoned`, removes it from `in_flight_compiles`, and wakes
/// waiters so they enter single-leader re-election rather than thundering-herding.
#[tokio::test]
async fn abandoned_leader_guard_marks_abandoned_and_published_guard_marks_published() {
    let temp = tempfile::tempdir().unwrap();
    let server = crate::daemon::server::tests::bind_isolated_server(temp.path());
    let state = Arc::clone(&server.state);

    let key_abandoned = test_coalesce_key(b"abandoned-leader");
    let slot_abandoned = test_slot(test_ctx_key(b"ctx-abandoned"));
    state
        .in_flight_compiles
        .insert(key_abandoned, Arc::clone(&slot_abandoned));
    {
        let _guard = CoalesceLeaderGuard {
            state: Arc::clone(&state),
            key: key_abandoned,
            slot: Arc::clone(&slot_abandoned),
            published: false,
        };
        assert_eq!(slot_abandoned.outcome(), CoalesceSlotOutcome::InFlight);
    }
    assert_eq!(
        slot_abandoned.outcome(),
        CoalesceSlotOutcome::Abandoned,
        "dropping guard without mark_published must mark slot Abandoned"
    );
    assert!(!state.in_flight_compiles.contains_key(&key_abandoned));

    let key_published = test_coalesce_key(b"published-leader");
    let slot_published = test_slot(test_ctx_key(b"ctx-published"));
    state
        .in_flight_compiles
        .insert(key_published, Arc::clone(&slot_published));
    {
        let mut guard = CoalesceLeaderGuard {
            state: Arc::clone(&state),
            key: key_published,
            slot: Arc::clone(&slot_published),
            published: false,
        };
        guard.mark_published();
    }
    assert_eq!(
        slot_published.outcome(),
        CoalesceSlotOutcome::Published,
        "dropping guard after mark_published must mark slot Published"
    );
    assert!(!state.in_flight_compiles.contains_key(&key_published));
}

/// `A4-02`: a recursive child compile spawned beneath this daemon (carrying
/// `ZCCACHE_DAEMON_PID`, `ZCCACHE_SESSION_ID`, or `ZCCACHE_LINEAGE`) must be
/// detected immediately and bypass coalescing instead of deadlocking for 120s.
#[test]
fn recursive_descendant_detection_bypasses_self_deadlock() {
    let slot = test_slot(test_ctx_key(b"recursive-ctx"));
    let other_sid: SessionId = "00000000-0000-0000-0000-000000000099".parse().unwrap();
    let daemon_pid = std::process::id().to_string();

    // Unrelated peer without daemon lineage does NOT bypass.
    assert!(!is_recursive_compile_descendant(&slot, &other_sid, None));
    assert!(!is_recursive_compile_descendant(
        &slot,
        &other_sid,
        Some(&[("ZCCACHE_LINEAGE".to_string(), "111>222".to_string())])
    ));

    // Descendant carrying this daemon's PID in ZCCACHE_DAEMON_PID bypasses immediately.
    assert!(is_recursive_compile_descendant(
        &slot,
        &other_sid,
        Some(&[(
            crate::daemon::lineage::ENV_DAEMON_PID.to_string(),
            daemon_pid.clone(),
        )])
    ));

    // Descendant carrying the leader's client PID in ZCCACHE_LINEAGE bypasses immediately.
    assert!(is_recursive_compile_descendant(
        &slot,
        &other_sid,
        Some(&[(
            crate::daemon::lineage::ENV_LINEAGE.to_string(),
            "999>12345>55555".to_string(),
        )])
    ));

    // Descendant carrying this daemon's PID in ZCCACHE_LINEAGE bypasses immediately.
    assert!(is_recursive_compile_descendant(
        &slot,
        &other_sid,
        Some(&[(
            crate::daemon::lineage::ENV_LINEAGE.to_string(),
            format!("999>{daemon_pid}"),
        )])
    ));
}

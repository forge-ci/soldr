//! Unit coverage split from `auto.rs` for the soldr#2493
//! 1,000-line production-source ceiling.

use super::schedule::{sweep_lock, AUTO_GC_THROTTLE_SECONDS};
use super::*;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Backdate `path` so the sweep sees it as stale without sleeping.
fn age(path: &std::path::Path, older_than_ttl_by: Duration) {
    let when = SystemTime::now() - Duration::from_millis(SCRATCH_TTL_MS as u64) - older_than_ttl_by;
    kernal_api::fs::set_file_mtime(path, kernal_api::fs::FileTime::from_system_time(when))
        .expect("backdate scratch entry");
}

#[test]
fn aggressive_cargo_gc_uses_cargo_accepted_duration_syntax() {
    let ages = crate::cache_lib::auto_gc::CargoGcAgeSeconds {
        max_src: 604_800,
        max_crate: 1_209_600,
        max_index: 0,
        max_git_co: 604_800,
        max_git_db: 0,
        max_download: 0,
    };
    let args = aggressive_cargo_gc_args(&ages);
    assert_eq!(args.max_src_age.as_deref(), Some("604800 seconds"));
    assert_eq!(args.max_crate_age.as_deref(), Some("1209600 seconds"));
    assert_eq!(args.max_git_co_age.as_deref(), Some("604800 seconds"));
}

#[test]
fn sweep_reclaims_stale_entries_and_keeps_fresh_ones() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().to_path_buf());
    let scratch = crate::core::ensure_temp_root_for(&paths);

    let stale_dir = scratch.join("stale-dir");
    std::fs::create_dir_all(&stale_dir).expect("stale dir");
    let stale_file = scratch.join("stale-file");
    std::fs::write(&stale_file, b"x").expect("stale file");
    let fresh = scratch.join("fresh-file");
    std::fs::write(&fresh, b"x").expect("fresh file");

    age(&stale_dir, Duration::from_secs(60));
    age(&stale_file, Duration::from_secs(60));

    let removed = sweep_stale_scratch(&paths, now_ms());

    assert_eq!(removed, 2, "both backdated entries must be reclaimed");
    assert!(!stale_dir.exists(), "stale directory must be removed");
    assert!(!stale_file.exists(), "stale file must be removed");
    assert!(
        fresh.exists(),
        "an entry inside the TTL must survive -- the sweep must never race \
             an in-flight download or a running test"
    );
}

#[test]
fn sweep_is_a_no_op_when_scratch_does_not_exist() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("never-created"));
    assert_eq!(sweep_stale_scratch(&paths, now_ms()), 0);
}

#[test]
fn scratch_root_tracks_the_cache_volume() {
    // The reason scratch is pinned at all: temp -> cache renames are only
    // atomic while both live on one filesystem. It sits *beside* the cache
    // rather than inside it, which is precisely why this sweep has to
    // exist -- nothing that walks `<cache>/**` will ever reclaim it.
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().to_path_buf());
    let scratch = crate::core::temp_root_for(&paths);
    assert!(scratch.starts_with(&paths.root), "same volume as the cache");
    assert!(!scratch.starts_with(&paths.cache), "but outside the cache");
}

#[test]
fn offline_cook_gc_requires_and_releases_root_ownership() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    let config = crate::core::CookConfig {
        max_total_gb: 1,
        ..crate::core::CookConfig::default()
    };

    let owner = crate::daemon::lifecycle::RootOwnershipGuard::try_acquire(&paths)
        .expect("acquire owner")
        .expect("root is initially unowned");
    assert!(
        run_offline_cook_gc(&paths, &config)
            .expect("offline cook probe")
            .is_none(),
        "the offline pass must not become a second state.sqlite3 owner"
    );
    drop(owner);
    assert!(
        run_offline_cook_gc(&paths, &config)
            .expect("offline cook pass")
            .is_some(),
        "the pass must resume after daemon ownership is released"
    );
}

#[test]
fn offline_event_prune_requires_and_releases_root_ownership() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    let owner = crate::daemon::lifecycle::RootOwnershipGuard::try_acquire(&paths)
        .expect("acquire owner")
        .expect("root is initially unowned");
    assert_eq!(
        run_offline_daemon_event_prune(&paths, 0).expect("offline event probe"),
        None
    );
    drop(owner);
    assert_eq!(
        run_offline_daemon_event_prune(&paths, 0).expect("offline event prune"),
        Some(0)
    );
}

#[test]
fn sweeper_spawn_declares_the_soldr_identity_and_the_self_spawn_edge() {
    // A cargo-named multicall hardlink must not re-enter as `cargo gc`.
    let cmd = sweeper_command(std::path::PathBuf::from("/shims/v1/abc/cargo"));
    let args: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["gc", "auto-sweep"]);
    let env = |key: &str| {
        cmd.get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(key))
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    };
    assert_eq!(
        env(crate::multicall::SHIM_ARGV0_ENV).as_deref(),
        Some("soldr")
    );
    assert_eq!(
        env(soldr_core::self_relocate::SELF_SPAWN_EDGE_ENV_VAR).as_deref(),
        Some("1")
    );
}

#[test]
fn stale_target_eviction_is_on_by_default_at_3_days() {
    let config = crate::core::AutoGcConfig::default();
    assert_eq!(config.stale_target_days, 3);
    assert!(config.dedupe_targets);
    assert_eq!(stale_target_age_secs(&config), Some(3 * 86_400));
    let off = crate::core::AutoGcConfig {
        stale_target_days: 0,
        ..crate::core::AutoGcConfig::default()
    };
    assert_eq!(stale_target_age_secs(&off), None);
}

#[test]
fn stale_target_defaults_survive_partial_config_toml() {
    let config: crate::core::SoldrConfig =
        toml::from_str("[auto_gc]\nmin_age_secs = 7200\n").unwrap();
    assert_eq!(config.auto_gc.stale_target_days, 3);
    assert!(config.auto_gc.dedupe_targets);
}

#[test]
fn default_gc_roots_cover_dev_and_agent_worktrees() {
    let home = std::path::Path::new("/home/u");
    assert_eq!(
        super::super::purge::default_gc_dev_roots(home),
        vec![home.join("dev"), home.join(".clud").join("worktrees")]
    );
}

#[test]
fn stale_target_pass_evicts_idle_target_under_default_clud_worktrees_root() {
    let home = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let workspace = home.path().join(".clud").join("worktrees").join("agent-wt");
    let target = workspace.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(workspace.join("Cargo.toml"), b"[package]\nname = \"x\"\n").unwrap();
    let blob = std::fs::File::create(target.join("debug").join("dep.rlib")).unwrap();
    blob.set_len(300 * 1024 * 1024).unwrap();
    let old = SystemTime::now() - Duration::from_secs(30 * 86_400);
    for p in [
        target.join("debug").join("dep.rlib"),
        target.join("debug"),
        target.clone(),
    ] {
        kernal_api::fs::set_file_mtime(&p, kernal_api::fs::FileTime::from_system_time(old))
            .unwrap();
    }
    let root = home.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    let roots = super::super::purge::default_gc_dev_roots(home.path());
    std::fs::write(
        root.join("config.toml"),
        format!(
            "[gc]\nallowlist_roots = [{}]\n",
            roots
                .iter()
                .map(|r| format!("{:?}", r.to_string_lossy().replace('\\', "/")))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
    .unwrap();
    let paths = SoldrPaths::with_root(root.clone());
    let log = root.join("auto_gc.log");

    crate::cli_runtime::drive_sync(
        run_stale_target_pass(&paths, &crate::core::AutoGcConfig::default(), &log),
        crate::platform::wait::PROBE,
    )
    .expect("drive");

    assert!(
        !target.exists(),
        "idle agent-worktree target should be evicted"
    );
    assert!(workspace.join("Cargo.toml").exists(), "workspace untouched");
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("stale-targets days=3"), "{text}");
    assert!(text.contains("dedupe-targets"), "{text}");
}

#[test]
fn stale_target_age_converts_days_and_honors_floor() {
    let config = crate::core::AutoGcConfig {
        stale_target_days: 7,
        ..crate::core::AutoGcConfig::default()
    };
    assert_eq!(stale_target_age_secs(&config), Some(7 * 86_400));
    let floored = crate::core::AutoGcConfig {
        stale_target_days: 1,
        min_age_secs: 3 * 86_400,
        ..crate::core::AutoGcConfig::default()
    };
    assert_eq!(stale_target_age_secs(&floored), Some(3 * 86_400));
}

#[test]
fn stale_target_pass_prunes_orphan_store_without_workspace_targets() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("soldr");
    let orphan = root.join("target-store/hard/unused");
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, b"unused dedupe artifact").unwrap();
    let empty = tmp.path().join("empty-dev");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(
        root.join("config.toml"),
        format!("[gc]\nallowlist_roots = [{:?}]\n", empty.to_string_lossy()),
    )
    .unwrap();
    let paths = SoldrPaths::with_root(root.clone());
    crate::cli_runtime::drive_sync(
        run_stale_target_pass(
            &paths,
            &crate::core::AutoGcConfig::default(),
            &root.join("gc.log"),
        ),
        crate::platform::wait::PROBE,
    )
    .expect("drive");
    if std::fs::metadata(&root)
        .ok()
        .and_then(|m| crate::platform::fs::identity::hardlink_identity(&m))
        .is_some()
    {
        assert!(!orphan.exists(), "no target references this store blob");
    }
}

#[test]
fn stale_target_pass_evicts_idle_discovered_target_once_per_day() {
    let home = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let dev = home.path().join("dev");
    let workspace = dev.join("idle-worktree");
    let target = workspace.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(workspace.join("Cargo.toml"), b"[package]\nname = \"x\"\n").unwrap();
    let blob = std::fs::File::create(target.join("debug").join("dep.rlib")).unwrap();
    blob.set_len(300 * 1024 * 1024).unwrap();
    let old = SystemTime::now() - Duration::from_secs(30 * 86_400);
    for p in [
        target.join("debug").join("dep.rlib"),
        target.join("debug"),
        target.clone(),
    ] {
        kernal_api::fs::set_file_mtime(&p, kernal_api::fs::FileTime::from_system_time(old))
            .unwrap();
    }
    let root = home.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("config.toml"),
        format!(
            "[gc]\nallowlist_roots = [{:?}]\n",
            dev.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    let paths = SoldrPaths::with_root(root.clone());
    let log = root.join("auto_gc.log");
    let config = crate::core::AutoGcConfig {
        stale_target_days: 14,
        ..crate::core::AutoGcConfig::default()
    };

    crate::cli_runtime::drive_sync(
        run_stale_target_pass(&paths, &config, &log),
        crate::platform::wait::PROBE,
    )
    .expect("drive");

    assert!(!target.exists(), "idle target should be evicted");
    assert!(workspace.join("Cargo.toml").exists(), "workspace untouched");
    assert!(stale_target_marker_path(&paths).exists());
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("stale-targets days=14"), "{text}");
}

#[test]
fn sweep_requests_share_a_cooldown_after_launch_failure() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temporary GC root");
    let marker = root.path().join("marker");
    let launches = std::cell::Cell::new(0);
    request_sweep(&marker, || {
        launches.set(launches.get() + 1);
        Err(std::io::Error::other("mock spawn failure"))
    });
    request_sweep(&marker, || {
        launches.set(launches.get() + 1);
        Ok(())
    });
    assert_eq!(launches.get(), 1);
    let expired = SystemTime::now() - Duration::from_secs(AUTO_GC_THROTTLE_SECONDS + 1);
    kernal_api::fs::set_file_mtime(&marker, kernal_api::fs::FileTime::from_system_time(expired))
        .expect("expire marker");
    request_sweep(&marker, || {
        launches.set(launches.get() + 1);
        Ok(())
    });
    assert_eq!(launches.get(), 2);
}

#[test]
fn sweep_requests_coalesce_while_worker_is_running() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temporary GC root");
    let marker = root.path().join("marker");
    let worker = sweep_lock(&marker).expect("reserve worker lock");
    request_sweep(&marker, || panic!("a running sweep owns the lock"));
    assert!(!marker.exists());
    drop(worker);

    let launched = std::cell::Cell::new(false);
    request_sweep(&marker, || {
        launched.set(true);
        Ok(())
    });
    assert!(launched.get());
}

#[test]
fn active_build_deferral_keeps_cooldown() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temporary GC root");
    let marker = root.path().join("marker");
    let log = root.path().join("logs/auto-gc.log");
    request_sweep(&marker, || {
        defer_for_active_build(&log, "mock");
        Ok(())
    });
    request_sweep(&marker, || panic!("deferral must preserve cooldown"));
    assert!(std::fs::read_to_string(log).unwrap().contains("stage=mock"));
}

#[test]
fn worker_admission_does_not_take_the_build_lease() {
    use crate::cache_lib::build_active::BuildRootLease;

    let root = kernal_api::fs::TemporaryDirectory::new().expect("temporary GC root");
    let paths = SoldrPaths::with_root(root.path().to_path_buf());
    let marker = crate::cache_lib::auto_gc_throttle_marker_path(&paths);
    let worker = sweep_lock(&marker).expect("reserve worker lock");
    let build = BuildRootLease::acquire(&paths).expect("build can start during a sweep");
    let log = root.path().join("logs/auto-gc.log");
    assert!(try_target_maintenance(&paths, &log).is_none());
    assert!(std::fs::read_to_string(&log)
        .unwrap()
        .contains("build_active"));
    drop(build);
    assert!(try_target_maintenance(&paths, &log).is_some());
    drop(worker);
}

#[test]
fn long_sweep_starts_cooldown_when_it_finishes() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temporary GC root");
    let marker = root.path().join("marker");
    touch_auto_gc_marker(&marker).unwrap();
    run_reserved_sweep(&marker, || {
        let expired = SystemTime::now() - Duration::from_secs(AUTO_GC_THROTTLE_SECONDS + 1);
        kernal_api::fs::set_file_mtime(
            &marker,
            kernal_api::fs::FileTime::from_system_time(expired),
        )
        .unwrap();
        request_sweep(&marker, || panic!("worker holds the lock"));
    });
    request_sweep(&marker, || panic!("completed sweep refreshed cooldown"));
}

#[test]
fn target_used_after_planning_is_not_evicted() {
    use crate::cache_lib::gc::GcOptions;
    use crate::cache_lib::target_registry::{current_unix_seconds, TargetRow};

    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let target = root.path().join("target");
    std::fs::create_dir_all(&target).unwrap();
    age(&target, Duration::from_secs(1));
    let options = GcOptions {
        older_than_seconds: 3600,
        larger_than_bytes: 0,
        dev_roots: vec![root.path().to_path_buf()],
        dry_run: false,
    };
    assert!(target_still_cold(&target, &options, || Ok(vec![])));
    assert!(!target_still_cold(&target, &options, || Ok(vec![
        TargetRow {
            path: target.clone(),
            last_used: current_unix_seconds().unwrap(),
        }
    ])));
    assert!(!target_still_cold(&target, &options, || Err(
        crate::core::SoldrError::Other("mock registry was unavailable".into())
    )));
}

fn make_old_pressure_target(
    dev: &std::path::Path,
    name: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let ws = dev.join(name);
    let target = ws.join("target");
    std::fs::create_dir_all(target.join("debug/deps")).unwrap();
    std::fs::create_dir_all(target.join("x86_64-unknown-linux-gnu/debug")).unwrap();
    std::fs::write(ws.join("Cargo.toml"), b"[package]\nname = \"x\"\n").unwrap();
    let rmeta = target.join("debug/deps/libzccache_core.rmeta");
    let blob = std::fs::File::create(&rmeta).unwrap();
    blob.set_len(300 * 1024 * 1024).unwrap();
    (target, rmeta)
}

fn hold_test_cargo_lock(path: &std::path::Path) -> kernal_api::platform::fs::OwnedFileLock {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .unwrap();
    kernal_api::platform::fs::try_lock_exclusive_owned(file).unwrap()
}

fn backdate_pressure_target(target: &std::path::Path, ft: kernal_api::fs::FileTime) {
    for rel in [
        ".cargo-lock",
        "debug/deps/libzccache_core.rmeta",
        "debug/deps",
        "debug",
        "x86_64-unknown-linux-gnu/debug/.cargo-lock",
        "x86_64-unknown-linux-gnu/debug",
        "x86_64-unknown-linux-gnu",
        "",
    ] {
        let p = if rel.is_empty() {
            target.to_path_buf()
        } else {
            target.join(rel)
        };
        if p.exists() {
            kernal_api::fs::set_file_mtime(&p, ft).unwrap();
        }
    }
}

/// soldr#4487: auto-GC tier-2 target purge under simulated disk pressure must
/// never delete or mutate files inside a target directory with a held
/// `.cargo-lock` OS flock (whether top-level `target/.cargo-lock` or nested
/// `target/<triple>/debug/.cargo-lock`), while still reclaiming an unlocked
/// stale target directory (including one with a leftover unlocked `.cargo-lock`).
#[test]
fn auto_gc_under_pressure_preserves_locked_targets_and_reclaims_unlocked_stale_target() {
    let home = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let dev = home.path().join("dev");
    let root = home.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("config.toml"),
        format!(
            "[gc]\nallowlist_roots = [{:?}]\n",
            dev.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let old_time = SystemTime::now() - Duration::from_secs(30 * 86_400);
    let old_ft = kernal_api::fs::FileTime::from_system_time(old_time);
    let old_unix = old_time.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;

    let (locked_top_target, locked_top_rmeta) = make_old_pressure_target(&dev, "locked-top");
    let (locked_nested_target, locked_nested_rmeta) =
        make_old_pressure_target(&dev, "locked-nested");
    let (unlocked_stale_target, unlocked_stale_rmeta) =
        make_old_pressure_target(&dev, "unlocked-stale");

    let _top_guard = hold_test_cargo_lock(&locked_top_target.join(".cargo-lock"));
    let _nested_guard = hold_test_cargo_lock(
        &locked_nested_target.join("x86_64-unknown-linux-gnu/debug/.cargo-lock"),
    );
    std::fs::write(unlocked_stale_target.join(".cargo-lock"), b"").unwrap();

    for target in [
        &locked_top_target,
        &locked_nested_target,
        &unlocked_stale_target,
    ] {
        backdate_pressure_target(target, old_ft);
    }

    let paths = SoldrPaths::with_root(root.clone());
    let log = root.join("logs/auto-gc.log");
    let workspace_targets = vec![
        locked_top_target.clone(),
        locked_nested_target.clone(),
        unlocked_stale_target.clone(),
    ];
    let discovered_rows: Vec<_> = workspace_targets
        .iter()
        .map(|path| crate::cache_lib::target_registry::TargetRow {
            path: path.clone(),
            last_used: old_unix,
        })
        .collect();

    let outcome = run_soldr_target_purge_background(
        &paths,
        &workspace_targets,
        discovered_rows,
        3600,
        Some(&log),
    );

    assert_eq!(
        outcome.candidates, 1,
        "only the unlocked stale target may qualify under disk pressure: {outcome:?}"
    );
    assert_eq!(outcome.skipped, 2, "both locked targets must be skipped");
    assert!(
        outcome.reclaimed >= 300 * 1024 * 1024,
        "unlocked stale target bytes must be reclaimed: {outcome:?}"
    );
    assert!(
        locked_top_rmeta.exists(),
        "top-level locked target files must remain intact"
    );
    assert!(
        locked_nested_rmeta.exists(),
        "nested-locked target files must remain intact"
    );
    assert!(
        !unlocked_stale_target.exists() && !unlocked_stale_rmeta.exists(),
        "unlocked stale target must be removed even with leftover .cargo-lock"
    );
}

/// soldr#4209: cross-root target passes serialize on `gc-target-pass.lock`
/// outside `build-leases/` (so `any_active` never mistakes a target pass for an
/// active build), and a concurrent second sweep logs `target_pass_in_flight`
/// without consuming the daily throttle marker.
#[test]
fn stale_target_pass_defers_when_target_pass_lock_is_held() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temp GC root");
    let paths = SoldrPaths::with_root(root.path().to_path_buf());
    let log = root.path().join("logs/auto-gc.log");

    let held = try_target_pass_lock(&paths, &log).expect("acquire target pass lock");
    assert!(
        !crate::cache_lib::build_active::any_active(&paths).expect("probe build activity"),
        "gc-target-pass.lock must live outside build-leases/ so builds and probes never see it as an active build"
    );

    crate::cli_runtime::drive_sync(
        run_stale_target_pass(&paths, &crate::core::AutoGcConfig::default(), &log),
        crate::platform::wait::PROBE,
    )
    .expect("drive");
    let text = std::fs::read_to_string(&log).expect("read auto-gc log");
    assert!(
        text.contains("deferred reason=target_pass_in_flight"),
        "expected target_pass_in_flight deferral in log, got:\n{text}"
    );
    assert!(
        !stale_target_marker_path(&paths).exists(),
        "deferred pass must not consume the daily stale-target marker"
    );
    drop(held);
}

/// #4489 Acceptance Criterion #4:
/// - Target idle 3 days + 1 minute (measured by soldr's last-build record, even
///   if directory mtime was touched to now) -> fully removed!
/// - Target idle 2 days + 23 hours -> NOT removed (eligible for keep-latest prune only)!
/// - Pinned target (`.soldr-gc-pin`) idle > 3 days -> preserved!
#[test]
fn stale_target_3day_uses_last_build_record_not_dir_mtime_and_respects_pin() {
    use crate::cache_lib::target_inventory::{TargetInventory, GC_PIN_FILE};

    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let dev = tmp.path().join("dev");
    let root = tmp.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("config.toml"),
        format!(
            "[gc]\nallowlist_roots = [{:?}]\n",
            dev.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let make_target = |name: &str| {
        let ws = dev.join(name);
        let target = ws.join("target");
        std::fs::create_dir_all(target.join("debug")).unwrap();
        std::fs::write(ws.join("Cargo.toml"), b"[package]\nname = \"x\"\n").unwrap();
        std::fs::write(target.join("debug").join("app.rlib"), vec![0u8; 4096]).unwrap();
        (ws, target)
    };

    let (stale_ws, stale_target) = make_target("idle-3d-1m");
    let (_almost_ws, almost_target) = make_target("idle-2d-23h");
    let (_pinned_ws, pinned_target) = make_target("pinned-stale");
    std::fs::write(pinned_target.join(GC_PIN_FILE), b"").unwrap();

    // Touch directory mtime of `stale_target` to NOW — proves Spec §2 measures
    // idle age from soldr's last_build_unix, NOT directory mtime!
    let now_ft = kernal_api::fs::FileTime::from_system_time(SystemTime::now());
    kernal_api::fs::set_file_mtime(&stale_target, now_ft).unwrap();

    let paths = SoldrPaths::with_root(root.clone());
    let db_path = crate::cache_lib::targets_db_path(&paths);
    let now = 1_800_000_000_i64;
    let three_days = 3 * 86_400;

    {
        let inv = TargetInventory::open(&db_path).unwrap();
        inv.record_build(&stale_target, "vol-1", now - three_days - 60, 4096, false)
            .unwrap();
        inv.record_build(
            &almost_target,
            "vol-1",
            now - (2 * 86_400 + 23 * 3_600),
            4096,
            false,
        )
        .unwrap();
        inv.record_build(
            &pinned_target,
            "vol-1",
            now - three_days - 3600,
            4096,
            false,
        )
        .unwrap();
    }

    let log = root.join("logs/auto-gc.log");
    let report = reclaim_stale_targets_and_private_roots(&paths, three_days as u64, now, &log);

    assert!(
        !stale_target.exists(),
        "target idle 3d+1m by last_build_unix must be fully removed even with fresh dir mtime: {report:?}"
    );
    assert!(
        stale_ws.join("Cargo.toml").exists(),
        "workspace source must never be touched"
    );
    assert!(
        almost_target.exists(),
        "target idle 2d23h must NOT be removed by 3-day stale tier"
    );
    assert!(
        pinned_target.exists(),
        "pinned target (.soldr-gc-pin) must be preserved"
    );
    assert!(report.removed_targets.contains(&stale_target));
    assert!(report
        .skipped_targets
        .iter()
        .any(|(p, r)| p == &pinned_target && r == "pinned"));
}

/// #4489 Spec §2 & §4: idle registered private `SOLDR_CACHE_DIR` roots are
/// reclaimed after the 3-day threshold, while active roots and roots holding a
/// live build lease are preserved.
#[test]
fn stale_target_pass_reclaims_idle_private_soldr_roots_and_preserves_leased_roots() {
    use crate::cache_lib::build_active::BuildRootLease;
    use crate::cache_lib::target_inventory::TargetInventory;

    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let active_root = tmp.path().join("active-soldr");
    let idle_private = tmp.path().join("repo/.git/private-cache");
    let leased_private = tmp.path().join("scratch/leased-soldr-root");
    let fresh_private = tmp.path().join("scratch/fresh-soldr-root");
    for dir in [&active_root, &idle_private, &leased_private, &fresh_private] {
        std::fs::create_dir_all(dir.join("cache")).unwrap();
    }
    let dev = tmp.path().join("dev");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(
        active_root.join("config.toml"),
        format!(
            "[gc]\nallowlist_roots = [{:?}]\n",
            dev.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let paths = SoldrPaths::with_root(active_root.clone());
    let leased_paths = SoldrPaths::with_root(leased_private.clone());
    let _active_lease = BuildRootLease::acquire(&leased_paths).expect("lease on private root");

    let db_path = crate::cache_lib::targets_db_path(&paths);
    let now = 1_800_000_000_i64;
    let three_days = 3 * 86_400;
    {
        let inv = TargetInventory::open(&db_path).unwrap();
        inv.record_private_root(&active_root, now - three_days - 120, 1024)
            .unwrap();
        inv.record_private_root(&idle_private, now - three_days - 120, 20_000)
            .unwrap();
        inv.record_private_root(&leased_private, now - three_days - 120, 20_000)
            .unwrap();
        inv.record_private_root(&fresh_private, now - 3600, 20_000)
            .unwrap();
    }

    let log = active_root.join("logs/auto-gc.log");
    let report = reclaim_stale_targets_and_private_roots(&paths, three_days as u64, now, &log);

    assert!(
        !idle_private.exists(),
        "idle private SOLDR_CACHE_DIR root must be reclaimed: {report:?}"
    );
    assert!(active_root.exists(), "active root must never be deleted");
    assert!(
        leased_private.exists(),
        "private root with active BuildRootLease must be preserved"
    );
    assert!(
        fresh_private.exists(),
        "recently used private root must be preserved"
    );
    assert_eq!(report.removed_private_roots, vec![idle_private]);
}

/// #4489 Spec §0 & §2: an active host-wide `BuildRootLease` (e.g. a build
/// running in checkout A) MUST NOT prevent `run_auto_gc_background` from
/// reclaiming an idle stale target in checkout B!
#[test]
fn active_host_build_lease_does_not_block_stale_target_reclaim_of_idle_checkout() {
    use crate::cache_lib::build_active::BuildRootLease;
    use crate::cache_lib::target_inventory::TargetInventory;

    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let dev = tmp.path().join("dev");
    let root = tmp.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("config.toml"),
        format!(
            "[gc]\nallowlist_roots = [{:?}]\n[auto_gc]\nenabled = false\ndedupe_targets = false\n",
            dev.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let (active_target, active_rmeta) = make_old_pressure_target(&dev, "checkout-a");
    let (idle_target, _idle_rmeta) = make_old_pressure_target(&dev, "checkout-b");
    let _cargo_lock_a = hold_test_cargo_lock(&active_target.join(".cargo-lock"));

    let paths = SoldrPaths::with_root(root.clone());
    // Hold a host-wide BuildRootLease simulating an active build on checkout A!
    let _host_build_lease = BuildRootLease::acquire(&paths).expect("acquire host BuildRootLease");

    let db_path = crate::cache_lib::targets_db_path(&paths);
    let old_unix = crate::cache_lib::target_inventory::current_unix_seconds().unwrap() - 4 * 86_400;
    {
        let inv = TargetInventory::open(&db_path).unwrap();
        inv.record_build(&active_target, "vol-1", old_unix, 300 * 1024 * 1024, false)
            .unwrap();
        inv.record_build(&idle_target, "vol-1", old_unix, 300 * 1024 * 1024, false)
            .unwrap();
    }

    let log = root.join("logs/auto-gc.log");
    crate::cli_runtime::drive_sync(
        run_auto_gc_background(paths, log.clone()),
        crate::platform::wait::PROBE,
    )
    .expect("drive");

    assert!(
        !idle_target.exists(),
        "idle checkout B must be reclaimed even while host-wide BuildRootLease is held on checkout A"
    );
    assert!(
        active_rmeta.exists(),
        "checkout A with live .cargo-lock must be preserved"
    );
}

#[test]
fn auto_gc_config_max_total_gb_defaults_to_zero_and_parses_from_toml() {
    let default_cfg = crate::core::AutoGcConfig::default();
    assert_eq!(default_cfg.max_total_gb, 0);
    let parsed: crate::core::SoldrConfig =
        toml::from_str("[auto_gc]\nmax_total_gb = 250\n").unwrap();
    assert_eq!(parsed.auto_gc.max_total_gb, 250);
}

#[test]
fn enumerate_and_quota_probe_account_for_sdk_and_broker_copies() {
    use crate::cache_lib::auto_gc::{AutoGcPath, AutoGcPathKind, DiskFreeProbe, GIB};

    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let root = tmp.path().join(".soldr");
    let sdk_dir = root.join("sdk").join("x86_64-pc-windows-msvc");
    let broker_dir = tmp.path().join("broker-copies");
    std::fs::create_dir_all(&sdk_dir).unwrap();
    std::fs::create_dir_all(&broker_dir).unwrap();
    std::fs::write(sdk_dir.join("sdk.bin"), vec![0u8; 4096]).unwrap();
    std::fs::write(broker_dir.join("soldr.bin"), vec![0u8; 8192]).unwrap();

    let mut paths = SoldrPaths::with_root(root.clone());
    paths.shared_tools_root = root.clone();
    let enumerated = enumerate_auto_gc_paths(&paths);
    assert!(
        enumerated
            .iter()
            .any(|p| p.kind == AutoGcPathKind::SoldrSdk && p.path == root.join("sdk")),
        "expected SoldrSdk in enumerated auto-GC paths: {enumerated:?}"
    );

    let probe = QuotaAwareVolumeProbe::new(
        1,
        vec![
            AutoGcPath {
                kind: AutoGcPathKind::SoldrSdk,
                path: root.join("sdk"),
            },
            AutoGcPath {
                kind: AutoGcPathKind::BrokerCopies,
                path: broker_dir.clone(),
            },
        ],
    );
    let headroom = probe
        .quota_headroom_bytes(&root)
        .expect("quota headroom for 1 GiB cap");
    assert!(
        headroom <= GIB - 12_288,
        "SDK (4 KiB) + broker copies (8 KiB) must reduce quota headroom below 1 GiB: {headroom}"
    );
    assert!(
        QuotaAwareVolumeProbe::new(0, Vec::new())
            .quota_headroom_bytes(&root)
            .is_none(),
        "max_total_gb = 0 disables quota headroom"
    );
}

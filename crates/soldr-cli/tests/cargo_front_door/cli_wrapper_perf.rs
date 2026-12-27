//! Regression coverage for wrapper target-registry routing (soldr#474,
//! soldr#440, soldr#2249).
//!
//! Asserts that `record_target_dir_in_registry` always routes through the
//! daemon-owned path (`DaemonFirst`) rather than opening `targets.sqlite3`
//! directly, short-circuits on `SOLDR_TARGET_REGISTRY_RECORDED` memo hits
//! (`MemoSkipped`), and stays within a coarse latency budget.

use crate::common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use soldr_cli::compile_dispatch::build_compile_request;
use soldr_cli::core::EnvKey;
use soldr_cli::wrapper_target::{record_target_dir_in_registry, TargetTouchPath};
use soldr_core::test_util::TEST_PROCESS_ENV_LOCK as ENV_LOCK;

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("soldr-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

struct EnvScope {
    keys: Vec<EnvKey>,
    prior: Vec<Option<OsString>>,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl EnvScope {
    fn set(pairs: &[(EnvKey, &Path)]) -> Self {
        Self::set_strs(
            &pairs
                .iter()
                .map(|(k, v)| (*k, v.as_os_str().to_os_string()))
                .collect::<Vec<_>>(),
        )
    }

    fn set_strs(pairs: &[(EnvKey, OsString)]) -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut prior = Vec::with_capacity(pairs.len());
        let mut keys = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            prior.push(k.get_os());
            k.set_var(v);
            keys.push(*k);
        }
        for key in [
            EnvKey::SoldrBuildSessionId,
            EnvKey::SoldrTargetRegistryRecorded,
            EnvKey::CargoTargetDir,
        ] {
            if !keys.contains(&key) {
                prior.push(key.get_os());
                key.remove_var();
                keys.push(key);
            }
        }
        Self {
            keys,
            prior,
            _guard: guard,
        }
    }

    fn add(mut self, key: EnvKey, value: &str) -> Self {
        if !self.keys.contains(&key) {
            self.prior.push(key.get_os());
            self.keys.push(key);
        }
        key.set_var(value);
        self
    }

    fn remove(mut self, key: EnvKey) -> Self {
        if !self.keys.contains(&key) {
            self.prior.push(key.get_os());
            self.keys.push(key);
        }
        key.remove_var();
        self
    }
}

impl Drop for EnvScope {
    fn drop(&mut self) {
        for (k, p) in self.keys.iter().zip(self.prior.iter()) {
            match p {
                Some(v) => k.set_var(v),
                None => k.remove_var(),
            }
        }
    }
}

fn rustc_args_for(target_root: &Path, crate_name: &str) -> Vec<String> {
    let target = target_root.join("target");
    std::fs::create_dir_all(&target).expect("seed target dir");
    vec![
        "--crate-name".to_string(),
        crate_name.to_string(),
        "--out-dir".to_string(),
        target.join("debug").join("deps").display().to_string(),
        "--emit".to_string(),
        "dep-info,link".to_string(),
    ]
}

#[test]
fn session_compile_request_carries_lifecycle_on_compile_connection() {
    let cache_root = unique_temp_dir("compile-lifecycle-cache");
    let home_root = unique_temp_dir("compile-lifecycle-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let workspace = unique_temp_dir("compile-lifecycle-workspace");
    let _scope = EnvScope::set(&[
        (EnvKey::SoldrCacheDir, cache_root.as_path()),
        (EnvKey::Home, home_root.as_path()),
        (EnvKey::Userprofile, home_root.as_path()),
    ])
    .add(EnvKey::SoldrBuildSessionId, "4242");

    let mut argv = vec!["/toolchain/bin/rustc".to_string()];
    argv.extend(rustc_args_for(&workspace, "demo_crate"));
    let request = build_compile_request(&argv);
    let lifecycle = request.lifecycle.expect("session lifecycle metadata");
    assert_eq!(lifecycle.session_id, 4242);
    assert_eq!(lifecycle.crate_name, "demo_crate");
    assert!(lifecycle.target_dir.ends_with("target"));
    assert!(lifecycle.started_at_ms > 0);
}

#[test]
fn standalone_compile_request_has_no_lifecycle_metadata() {
    let workspace = unique_temp_dir("compile-no-lifecycle-workspace");
    let _scope = EnvScope::set_strs(&[]).remove(EnvKey::SoldrBuildSessionId);
    let mut argv = vec!["/toolchain/bin/rustc".to_string()];
    argv.extend(rustc_args_for(&workspace, "demo_crate"));
    assert!(build_compile_request(&argv).lifecycle.is_none());
}

#[test]
fn embedded_wrapper_path_has_no_standalone_compile_telemetry_calls() {
    let manifest = common::crate_root();
    for relative in ["src/wrapper.rs", "src/wrapper_target.rs"] {
        let source = std::fs::read_to_string(manifest.join(relative)).expect("read wrapper source");
        assert!(
            !source.contains("record_compile("),
            "{relative} must not reopen daemon IPC for standalone compile telemetry; \
             lifecycle metadata belongs on CompileRequest"
        );
        assert!(
            !source.contains("record_compile_end_for_wrapper"),
            "{relative} must not restore the post-compile telemetry connection"
        );
    }
}

#[test]
fn fast_path_when_no_session_id() {
    let cache_root = unique_temp_dir("perf-fast-cache");
    let home_root = unique_temp_dir("perf-fast-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let workspace = unique_temp_dir("perf-fast-workspace");
    let _scope = EnvScope::set(&[
        (EnvKey::SoldrCacheDir, cache_root.as_path()),
        (EnvKey::Home, home_root.as_path()),
        (EnvKey::Userprofile, home_root.as_path()),
    ])
    .remove(EnvKey::SoldrBuildSessionId);

    let args = rustc_args_for(&workspace, "demo_crate");
    let path = record_target_dir_in_registry(&args);
    assert_eq!(
        path,
        TargetTouchPath::DaemonFirst,
        "without SOLDR_BUILD_SESSION_ID the wrapper must still use the daemon-owned path",
    );

    // Deterministic fast-path verification (soldr#5668): repeated calls with
    // no session ID must stay on the daemon-first route without opening
    // `targets.sqlite3` directly or spawning a local broker/daemon state DB
    // (replaces the 4x-flaked wall-clock `< 2000ms` assertion).
    for _ in 0..5 {
        assert_eq!(
            record_target_dir_in_registry(&args),
            TargetTouchPath::DaemonFirst,
            "repeated fast-path calls must remain on the daemon-first route"
        );
    }
    assert!(
        !cache_root.join("targets.sqlite3").exists(),
        "fast path must not open or create targets.sqlite3 directly"
    );
}

#[test]
fn slow_path_when_session_id_set() {
    let cache_root = unique_temp_dir("perf-slow-cache");
    let home_root = unique_temp_dir("perf-slow-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let workspace = unique_temp_dir("perf-slow-workspace");
    let _scope = EnvScope::set(&[
        (EnvKey::SoldrCacheDir, cache_root.as_path()),
        (EnvKey::Home, home_root.as_path()),
        (EnvKey::Userprofile, home_root.as_path()),
    ])
    .add(EnvKey::SoldrBuildSessionId, "1234567890123456789");

    let args = rustc_args_for(&workspace, "demo_crate");
    let path = record_target_dir_in_registry(&args);
    assert_eq!(
        path,
        TargetTouchPath::DaemonFirst,
        "with SOLDR_BUILD_SESSION_ID set the wrapper must take the daemon-first path",
    );
}

#[test]
fn wrapper_without_a_session_never_opens_state_db_directly() {
    let cache_root = unique_temp_dir("perf-fast-write-cache");
    let home_root = unique_temp_dir("perf-fast-write-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let workspace = unique_temp_dir("perf-fast-write-workspace");
    let _scope = EnvScope::set(&[
        (EnvKey::SoldrCacheDir, cache_root.as_path()),
        (EnvKey::Home, home_root.as_path()),
        (EnvKey::Userprofile, home_root.as_path()),
    ])
    .remove(EnvKey::SoldrBuildSessionId);

    let args = rustc_args_for(&workspace, "demo_crate");
    let expected_target = workspace.join("target");
    assert!(expected_target.exists(), "test seeded target dir");

    let path = record_target_dir_in_registry(&args);
    assert_eq!(path, TargetTouchPath::DaemonFirst);
    assert!(
        !cache_root.join("targets.sqlite3").exists(),
        "a wrapper with no build session must wait for the bounded daemon lifecycle instead of opening targets.sqlite3 directly; target was {}",
        expected_target.display(),
    );
}

#[test]
fn memo_path_skips_target_registry_when_env_matches_resolved_target() {
    // Issue #440: when the cargo front door has already recorded the
    // target dir for the build session (signalled via
    // SOLDR_TARGET_REGISTRY_RECORDED), the wrapper must return
    // MemoSkipped and skip the target registry entirely. Verifies the
    // registry stays empty after a memo hit so we know the write was
    // actually skipped, not just no-op'd.
    use soldr_cli::cache_lib::target_registry::TargetRegistry;

    let cache_root = unique_temp_dir("perf-memo-cache");
    let home_root = unique_temp_dir("perf-memo-home");

    // soldr#3193: stop the broker this HOME spawns when the test ends.

    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let workspace = unique_temp_dir("perf-memo-workspace");
    // Seed the target dir so the resolver's canonicalization
    // succeeds, but DO NOT prepopulate the registry — we want to
    // prove the memo path never touches `targets.sqlite3`.
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).expect("seed target");
    let canon = std::fs::canonicalize(&target).unwrap_or_else(|_| target.clone());

    let _scope = EnvScope::set(&[
        (EnvKey::SoldrCacheDir, cache_root.as_path()),
        (EnvKey::Home, home_root.as_path()),
        (EnvKey::Userprofile, home_root.as_path()),
    ])
    .remove(EnvKey::SoldrBuildSessionId)
    .add(
        EnvKey::SoldrTargetRegistryRecorded,
        canon.to_string_lossy().as_ref(),
    );

    let args = rustc_args_for(&workspace, "demo_crate");
    let path = record_target_dir_in_registry(&args);
    assert_eq!(
        path,
        TargetTouchPath::MemoSkipped,
        "matching memo env var must short-circuit the target registry write",
    );

    // Critical: the registry must be empty because the memo path
    // skipped both any direct `targets.sqlite3` write and the daemon
    // target-touch IPC. The cargo front door is responsible for the
    // one-time upsert in production; the test simulates that by not
    // touching the registry itself.
    let registry_path = cache_root.join("targets.sqlite3");
    if registry_path.exists() {
        let registry = TargetRegistry::open(&registry_path).expect("open registry");
        let rows = registry.list().expect("list rows");
        assert!(
            rows.is_empty(),
            "memo path must NOT write to targets.sqlite3; got rows: {rows:?}",
        );
    }
}

#[test]
fn memo_path_falls_through_when_env_path_does_not_match() {
    // Defensive: if SOLDR_TARGET_REGISTRY_RECORDED points at a
    // different dir than the wrapper-resolved target, the memo must
    // NOT short-circuit. Falling through preserves correctness when
    // the env var was leaked across worktrees (e.g. nested cargo).
    let cache_root = unique_temp_dir("perf-memo-mismatch-cache");
    let home_root = unique_temp_dir("perf-memo-mismatch-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let workspace = unique_temp_dir("perf-memo-mismatch-workspace");
    let unrelated = unique_temp_dir("perf-memo-mismatch-other");
    let _scope = EnvScope::set(&[
        (EnvKey::SoldrCacheDir, cache_root.as_path()),
        (EnvKey::Home, home_root.as_path()),
        (EnvKey::Userprofile, home_root.as_path()),
    ])
    .remove(EnvKey::SoldrBuildSessionId)
    .add(
        EnvKey::SoldrTargetRegistryRecorded,
        unrelated.to_string_lossy().as_ref(),
    );

    let args = rustc_args_for(&workspace, "demo_crate");
    let path = record_target_dir_in_registry(&args);
    assert_eq!(
        path,
        TargetTouchPath::DaemonFirst,
        "memo env pointing at an unrelated dir must NOT short-circuit",
    );
}

#[test]
fn no_target_path_when_args_lack_workspace_target() {
    let cache_root = unique_temp_dir("perf-no-target-cache");
    let home_root = unique_temp_dir("perf-no-target-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let _scope = EnvScope::set(&[
        (EnvKey::SoldrCacheDir, cache_root.as_path()),
        (EnvKey::Home, home_root.as_path()),
        (EnvKey::Userprofile, home_root.as_path()),
    ])
    .remove(EnvKey::SoldrBuildSessionId);

    // No --out-dir → can't resolve a workspace target.
    let args = vec!["--crate-name".to_string(), "demo_crate".to_string()];
    let path = record_target_dir_in_registry(&args);
    assert_eq!(
        path,
        TargetTouchPath::NoTarget,
        "without a resolvable workspace target the wrapper must short-circuit before touching targets.sqlite3",
    );
}

//! `soldr gc roots` and the leaked test-fixture sweep (soldr#4828).

use crate::common::*;
use serde_json::Value;
use soldr_cli::core::CommandEnvExt as _;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

fn age_tree(root: &Path, time: SystemTime) {
    for entry in fs::read_dir(root).expect("read fixture dir").flatten() {
        let path = entry.path();
        if entry.file_type().expect("file type").is_dir() {
            age_tree(&path, time);
        } else {
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(time))
                .expect("age fixture file");
        }
    }
}

fn roots_json(home: &Path, cache_root: &Path, temp: &Path, purge: bool) -> Value {
    let mut command = isolated_soldr_command();
    command
        .args(["gc", "roots", "--json"])
        .env_key(soldr_cli::core::EnvKey::Home, home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, home)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, cache_root)
        .env_key(soldr_cli::core::EnvKey::Tmpdir, temp)
        .env_key(soldr_cli::core::EnvKey::Temp, temp)
        .env_key(soldr_cli::core::EnvKey::Tmp, temp);
    if purge {
        command.arg("--purge");
    }
    let output = command.output().expect("run soldr gc roots");
    assert!(
        output.status.success(),
        "gc roots failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("gc roots JSON")
}

fn verdict_for(report: &Value, name: &str) -> Option<String> {
    report["roots"].as_array()?.iter().find_map(|row| {
        row["path"]
            .as_str()
            .filter(|path| path.ends_with(name))
            .and_then(|_| row["verdict"].as_str().map(str::to_owned))
    })
}

#[test]
fn gc_roots_reports_then_purges_an_idle_scope_and_keeps_the_active_root() {
    let base = unique_temp_dir("gc-roots");
    let home = base.join("home");
    let temp = base.join("tmp");
    let cache_root = base.join("active-root");
    let default_root = home.join(".soldr");
    for dir in [&home, &temp, &cache_root, &default_root.join("cache")] {
        fs::create_dir_all(dir).expect("create fixture dir");
    }
    fs::write(default_root.join("state.sqlite3"), b"db").expect("seed default root");
    let scope = default_root.join("scopes").join("idle-worktree-4828");
    fs::create_dir_all(scope.join("cache")).expect("seed scope");
    fs::write(scope.join("state.sqlite3"), b"db").expect("seed scope db");
    age_tree(
        &scope,
        SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60),
    );

    let report = roots_json(&home, &cache_root, &temp, false);
    assert_eq!(report["mode"], "roots");
    assert_eq!(
        verdict_for(&report, "idle-worktree-4828").as_deref(),
        Some("reclaimable"),
        "{report:#}"
    );
    assert!(scope.is_dir(), "report mode must not delete");

    let purged = roots_json(&home, &cache_root, &temp, true);
    assert!(!scope.exists(), "idle scope was not reclaimed: {purged:#}");
    assert!(cache_root.is_dir(), "the invoking root is protected");
    assert!(
        default_root.is_dir(),
        "the default root is never a candidate"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn leaked_fixture_names_parse_only_the_unique_temp_dir_shape() {
    assert_eq!(
        leaked_fixture_pid("soldr-gc-obs-1234-7-1797091286292300224"),
        Some(1234)
    );
    assert_eq!(leaked_fixture_pid("soldr-1000"), None);
    assert_eq!(leaked_fixture_pid("soldr-gate-1000-8cc76525d6"), None);
    assert_eq!(leaked_fixture_pid("soldr-4743"), None);
    assert_eq!(leaked_fixture_pid("other-x-1-2-1797091286292300224"), None);
}

#[test]
fn leaked_fixture_sweep_removes_dead_process_dirs_only() {
    let temp = unique_temp_dir("leak-sweep");
    let own = std::process::id();
    // 4194305 is above the largest Linux pid_max (2^22), so never live.
    let dead = temp.join("soldr-gc-obs-4194305-0-1797091286292300224");
    let mine = temp.join(format!("soldr-gc-obs-{own}-0-1797091286292300224"));
    let unrelated = temp.join("soldr-gate-1000-8cc76525d6");
    for dir in [&dead, &mine, &unrelated] {
        fs::create_dir_all(dir.join("cache")).expect("seed dir");
    }
    let later = SystemTime::now() + Duration::from_secs(60 * 60);
    assert_eq!(sweep_leaked_temp_dirs(&temp, own, later), 1);
    assert!(!dead.exists());
    assert!(mine.is_dir());
    assert!(unrelated.is_dir());
    // Too recent: kept even when the creator is gone.
    fs::create_dir_all(&dead).expect("reseed");
    assert_eq!(sweep_leaked_temp_dirs(&temp, own, SystemTime::now()), 0);
    let _ = fs::remove_dir_all(&temp);
}

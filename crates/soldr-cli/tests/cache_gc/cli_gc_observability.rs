//! End-to-end regression tests for soldr#3978 & soldr#4489 Spec §5:
//! - `soldr gc purge` reports grouped + per-entry skip reasons (human & JSON).
//! - `soldr gc list` reports configured thresholds, per-dir age + eligibility /
//!   skip reason, and grouped skip counts (human & JSON).
//! - `soldr gc status` reports last maintenance/auto-gc pass, 24h reclaimed
//!   bytes, top candidates, skip reasons, and zero-reclaimed / build_active
//!   warnings (human & JSON).

use crate::common;
use crate::common::{toml_string, unique_temp_dir};
use serde_json::Value;
use soldr_cli::core::CommandEnvExt as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn soldr_command(soldr_bin: &Path) -> Command {
    let mut command = Command::new(soldr_bin);
    common::scrub_outer_soldr_env(&mut command);
    command.env_remove_key(soldr_cli::core::EnvKey::SoldrScope);
    command
}

struct ObservabilityFixture {
    cache_root: PathBuf,
    cargo_home: PathBuf,
    rustup_home: PathBuf,
    eligible_target: PathBuf,
    young_target: PathBuf,
    pinned_target: PathBuf,
    missing_target: PathBuf,
}

fn backdate(path: &Path, seconds_ago: u64) {
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds_ago);
    kernal_api::fs::set_file_mtime(path, kernal_api::fs::FileTime::from_system_time(when))
        .expect("backdate target mtime");
}

fn create_target_dir(dev_root: &Path, name: &str, bytes: usize) -> (PathBuf, PathBuf) {
    let workspace = dev_root.join(name);
    let target = workspace.join("target");
    fs::create_dir_all(&target).expect("mkdir target");
    fs::write(target.join("CACHEDIR.TAG"), b"Signature: 8a477f597d28d172").expect("write tag");
    fs::write(target.join("artifact.bin"), vec![0u8; bytes]).expect("write artifact");
    (workspace, target)
}

fn seed_observability_fixture(label: &str) -> ObservabilityFixture {
    let cache_root = unique_temp_dir(label);
    let cargo_home = unique_temp_dir(&format!("{label}-cargo"));
    let rustup_home = unique_temp_dir(&format!("{label}-rustup"));
    let dev_root = cache_root.join("dev-root");
    fs::create_dir_all(&dev_root).expect("mkdir dev-root");
    fs::write(
        cache_root.join("config.toml"),
        format!("[gc]\nallowlist_roots = [\"{}\"]\n", toml_string(&dev_root)),
    )
    .expect("write config.toml");

    let now = soldr_cli::cache_lib::target_registry::current_unix_seconds().expect("clock");
    let old_secs = 20 * 86_400;

    // 1. Eligible target: cold + cargo marker + inside allowlist.
    let (_, eligible_target) = create_target_dir(&dev_root, "eligible-repo", 2048);
    backdate(&eligible_target, old_secs);

    // 2. Young target: fresh mtime & registry stamp.
    let (_, young_target) = create_target_dir(&dev_root, "young-repo", 2048);

    // 3. Pinned target: cold + cargo marker, but carries `.soldr-gc-pin`.
    let (pinned_ws, pinned_target) = create_target_dir(&dev_root, "pinned-repo", 2048);
    fs::write(
        pinned_ws.join(soldr_cli::cache_lib::target_registry::GC_PIN_MARKER),
        b"pinned for regression test",
    )
    .expect("write pin marker");
    backdate(&pinned_target, old_secs);

    // 4. Missing target: registered in SQLite, never created on disk.
    let missing_target = dev_root.join("missing-repo").join("target");

    {
        let registry = soldr_cli::cache_lib::target_registry::TargetRegistry::open(
            &cache_root.join("targets.sqlite3"),
        )
        .expect("open registry");
        registry
            .upsert_with_time(&eligible_target, now - old_secs as i64)
            .expect("upsert eligible");
        registry
            .upsert_with_time(&young_target, now - 60)
            .expect("upsert young");
        registry
            .upsert_with_time(&pinned_target, now - old_secs as i64)
            .expect("upsert pinned");
        registry
            .upsert_with_time(&missing_target, now - old_secs as i64)
            .expect("upsert missing");
    }

    ObservabilityFixture {
        cache_root,
        cargo_home,
        rustup_home,
        eligible_target,
        young_target,
        pinned_target,
        missing_target,
    }
}

#[test]
fn gc_purge_human_and_json_report_skip_reasons_and_counts_for_fixture() {
    // Human mode against fresh fixture.
    let f_human = seed_observability_fixture("gc-obs-purge-human");
    let out = soldr_command(&common::soldr_bin())
        .args([
            "gc",
            "purge",
            "--all",
            "--older-than",
            "10d",
            "--larger-than",
            "1B",
        ])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &f_human.cache_root)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &f_human.cargo_home)
        .env_key(soldr_cli::core::EnvKey::RustupHome, &f_human.rustup_home)
        .output()
        .expect("run soldr gc purge");
    assert!(
        out.status.success(),
        "gc purge failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("1 candidate dir, 2 skipped (pinned=1, young=1), 1 dropped missing"),
        "purge summary line must name grouped skip reasons and dropped missing:\n{stderr}"
    );
    assert!(
        stderr.contains("thresholds: older_than=10d0h larger_than=1 B"),
        "purge output must print active thresholds:\n{stderr}"
    );
    assert!(stderr.contains("reason=young"), "{stderr}");
    assert!(stderr.contains("reason=pinned"), "{stderr}");
    assert!(
        !f_human.eligible_target.exists(),
        "eligible target must be deleted"
    );
    assert!(f_human.young_target.exists(), "young target must survive");
    assert!(f_human.pinned_target.exists(), "pinned target must survive");
    assert!(!f_human.missing_target.exists());

    // JSON mode against an identical fixture.
    let f_json = seed_observability_fixture("gc-obs-purge-json");
    let out_json = soldr_command(&common::soldr_bin())
        .args([
            "gc",
            "purge",
            "--all",
            "--json",
            "--older-than",
            "10d",
            "--larger-than",
            "1B",
        ])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &f_json.cache_root)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &f_json.cargo_home)
        .env_key(soldr_cli::core::EnvKey::RustupHome, &f_json.rustup_home)
        .output()
        .expect("run soldr gc purge --json");
    assert!(
        out_json.status.success(),
        "gc purge --json failed:\n{}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let json: Value = serde_json::from_slice(&out_json.stdout).expect("valid purge JSON");
    assert_eq!(json["schema_version"], 3);
    assert_eq!(json["candidate_count"], 1);
    assert_eq!(json["skipped_count"], 2);
    assert_eq!(json["dropped_missing"], 1);
    assert_eq!(json["skip_reasons"]["young"], 1);
    assert_eq!(json["skip_reasons"]["pinned"], 1);
    let skipped = json["skipped"].as_array().expect("skipped array");
    assert_eq!(skipped.len(), 2);
    assert!(
        skipped.iter().any(|e| e["skip_reason"] == "young"),
        "expected per-entry young skip_reason: {skipped:?}"
    );
    assert!(
        skipped.iter().any(|e| e["skip_reason"] == "pinned"),
        "expected per-entry pinned skip_reason: {skipped:?}"
    );
    assert!(!f_json.eligible_target.exists());
    assert!(f_json.young_target.exists());
    assert!(f_json.pinned_target.exists());
}

#[test]
fn gc_list_human_and_json_report_thresholds_and_skip_reasons_for_fixture() {
    // Human mode against fresh fixture.
    let f_human = seed_observability_fixture("gc-obs-list-human");
    let out = soldr_command(&common::soldr_bin())
        .args([
            "gc",
            "list",
            "--kind",
            "cargo_target",
            "--older-than",
            "10d",
            "--larger-than",
            "1B",
        ])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &f_human.cache_root)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &f_human.cargo_home)
        .env_key(soldr_cli::core::EnvKey::RustupHome, &f_human.rustup_home)
        .output()
        .expect("run soldr gc list");
    assert!(
        out.status.success(),
        "gc list failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("thresholds: purge_older_than=10d0h"),
        "{stdout}"
    );
    assert!(stdout.contains("auto_gc_stale_target_days=3"), "{stdout}");
    assert!(stdout.contains("auto_gc_min_age=1h0m"), "{stdout}");
    assert!(
        stdout.contains("1 eligible, 2 skipped (pinned=1, young=1)"),
        "{stdout}"
    );
    assert!(stdout.contains("status=eligible"), "{stdout}");
    assert!(stdout.contains("status=skipped:young"), "{stdout}");
    assert!(stdout.contains("status=skipped:pinned"), "{stdout}");
    assert!(
        stdout.contains("pruned 1 missing row from registry"),
        "{stdout}"
    );

    // JSON mode against an identical fixture.
    let f_json = seed_observability_fixture("gc-obs-list-json");
    let out_json = soldr_command(&common::soldr_bin())
        .args([
            "gc",
            "list",
            "--json",
            "--kind",
            "cargo_target",
            "--older-than",
            "10d",
            "--larger-than",
            "1B",
        ])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &f_json.cache_root)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &f_json.cargo_home)
        .env_key(soldr_cli::core::EnvKey::RustupHome, &f_json.rustup_home)
        .output()
        .expect("run soldr gc list --json");
    assert!(
        out_json.status.success(),
        "gc list --json failed:\n{}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let json: Value = serde_json::from_slice(&out_json.stdout).expect("valid list JSON");
    assert_eq!(json["schema_version"], 3);
    assert_eq!(json["pruned_missing"], 1);
    assert_eq!(json["eligible_target_count"], 1);
    assert_eq!(json["skipped_target_count"], 2);
    assert_eq!(json["skip_reasons"]["young"], 1);
    assert_eq!(json["skip_reasons"]["pinned"], 1);
    assert_eq!(json["thresholds"]["purge_older_than_human"], "10d0h");
    assert_eq!(json["thresholds"]["auto_gc_stale_target_days"], 3);
    assert_eq!(json["thresholds"]["auto_gc_min_age_secs"], 3600);
    let entries = json["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 3);
    assert!(entries.iter().any(|e| e["eligible"] == true));
    assert!(entries.iter().any(|e| e["skip_reason"] == "young"));
    assert!(entries.iter().any(|e| e["skip_reason"] == "pinned"));
}

#[test]
fn gc_status_human_and_json_report_passes_skip_reasons_and_build_active_warning() {
    let fixture = seed_observability_fixture("gc-obs-status");
    let now = soldr_cli::cache_lib::target_registry::current_unix_seconds().expect("clock");

    // Seed an auto-gc.log showing recent build_active deferrals and 0 reclaimed.
    let logs_dir = fixture.cache_root.join("logs");
    fs::create_dir_all(&logs_dir).expect("mkdir logs");
    fs::write(
        logs_dir.join("auto-gc.log"),
        format!(
            "{} auto-gc status=deferred reason=build_active stage=preamble\n",
            now - 120
        ),
    )
    .expect("write auto-gc.log");

    // Human output.
    let out = soldr_command(&common::soldr_bin())
        .args(["gc", "status"])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &fixture.cache_root)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &fixture.cargo_home)
        .env_key(soldr_cli::core::EnvKey::RustupHome, &fixture.rustup_home)
        .output()
        .expect("run soldr gc status");
    assert!(
        out.status.success(),
        "gc status failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("soldr gc status: registry:"), "{stdout}");
    assert!(stdout.contains("deferred=1 (build_active=1)"), "{stdout}");
    assert!(stdout.contains("1 missing"), "{stdout}");
    assert!(stdout.contains("pinned=1"), "{stdout}");
    assert!(stdout.contains("young=1"), "{stdout}");
    assert!(stdout.contains("WARNING:"), "{stdout}");
    assert!(stdout.contains("build_active"), "{stdout}");

    // JSON output (and verify `gc status` was read-only and did not prune missing row).
    let out_json = soldr_command(&common::soldr_bin())
        .args(["gc", "status", "--json"])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &fixture.cache_root)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &fixture.cargo_home)
        .env_key(soldr_cli::core::EnvKey::RustupHome, &fixture.rustup_home)
        .output()
        .expect("run soldr gc status --json");
    assert!(
        out_json.status.success(),
        "gc status --json failed:\n{}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let json: Value = serde_json::from_slice(&out_json.stdout).expect("valid status JSON");
    assert_eq!(json["mode"], "status");
    assert_eq!(json["registered_count"], 3);
    assert_eq!(json["missing_count"], 1);
    assert_eq!(json["skip_reasons"]["pinned"], 1);
    assert_eq!(json["skip_reasons"]["young"], 1);
    assert_eq!(json["auto_gc_log"]["deferred_build_active_24h"], 1);
    assert!(
        !json["warnings"].as_array().unwrap().is_empty(),
        "expected build_active warning in JSON: {json}"
    );
}

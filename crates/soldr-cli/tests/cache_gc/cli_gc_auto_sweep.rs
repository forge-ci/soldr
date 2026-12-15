//! Issue #1286 (F5): regression coverage for the auto-GC starvation fix.
//!
//! Before the fix, the auto-GC orchestrator was kicked at build START —
//! microseconds after `build_active::set(true)` — so every tick
//! deferred with `reason=build_active` and the sweep never executed on
//! machines that only invoke soldr for builds (observed locally: days
//! of continuous deferrals and a 36 GB cache). The fix spawns a
//! detached `soldr gc auto-sweep` process at build END, and the sweep
//! itself now records an `auto-gc status=run stage=start` line so
//! "ran but found nothing" and "never ran" are distinguishable.

use soldr_cli::core::CommandEnvExt as _;
use std::process::Command;

use crate::common;

#[test]
fn gc_auto_sweep_runs_and_logs_start_line() {
    let cache_root = kernal_api::fs::TemporaryDirectory::new().expect("cache tempdir");
    let home_root = kernal_api::fs::TemporaryDirectory::new().expect("home tempdir");
    // soldr#3193: declared after the dirs so it drops before them and
    // `broker stop` still resolves the fixture endpoint.
    let _broker = crate::common::BrokerHomeGuard::new(cache_root.path(), home_root.path());

    let out = Command::new(common::soldr_bin())
        .args(["gc", "auto-sweep"])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, cache_root.path())
        .env_key(soldr_cli::core::EnvKey::Home, home_root.path())
        .env_key(soldr_cli::core::EnvKey::Userprofile, home_root.path())
        .env_remove_key(soldr_cli::core::EnvKey::RustcWrapper)
        .output()
        .expect("run soldr gc auto-sweep");
    assert!(
        out.status.success(),
        "auto-sweep must exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let log = cache_root.path().join("logs").join("auto-gc.log");
    let content = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        content.contains("status=run stage=start"),
        "auto-gc.log must record that the sweep STARTED (not just \
         deferrals); log content: {content:?}"
    );
    assert!(
        !content.contains("reason=build_active"),
        "a standalone auto-sweep process must not consider a build \
         active; log content: {content:?}"
    );
}

#[test]
fn gc_auto_sweep_reclaims_stale_scratch_while_another_build_is_active() {
    let cache_root = kernal_api::fs::TemporaryDirectory::new().expect("cache tempdir");
    let home_root = kernal_api::fs::TemporaryDirectory::new().expect("home tempdir");
    let _broker = crate::common::BrokerHomeGuard::new(cache_root.path(), home_root.path());

    let paths = soldr_cli::core::SoldrPaths::with_root(cache_root.path().to_path_buf());
    paths.ensure_dirs().expect("ensure dirs");

    // Hold a live build-activity lease to simulate a concurrent build on
    // another checkout (#5003).
    let _active_lease = soldr_cli::cache_lib::build_active::BuildActivityLease::acquire(&paths, 1)
        .expect("acquire active build lease");

    // Plant a >24h stale scratch entry under `<cache>/tmp`.
    let tmp_root = soldr_cli::core::temp_root_for(&paths);
    std::fs::create_dir_all(&tmp_root).expect("create scratch tmp root");
    let stale_scratch = tmp_root.join("stale-5003-scratch");
    std::fs::write(&stale_scratch, b"stale").expect("write stale scratch");
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
    kernal_api::fs::set_file_mtime(
        &stale_scratch,
        kernal_api::fs::FileTime::from_system_time(old_time),
    )
    .expect("backdate stale scratch");

    let out = Command::new(common::soldr_bin())
        .args(["gc", "auto-sweep"])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, cache_root.path())
        .env_key(soldr_cli::core::EnvKey::Home, home_root.path())
        .env_key(soldr_cli::core::EnvKey::Userprofile, home_root.path())
        .env_remove_key(soldr_cli::core::EnvKey::RustcWrapper)
        .output()
        .expect("run soldr gc auto-sweep under active build lease");
    assert!(
        out.status.success(),
        "auto-sweep must exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !stale_scratch.exists(),
        "build-safe stale scratch entry must be reclaimed even while an unrelated build is active"
    );
}

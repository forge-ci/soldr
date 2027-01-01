//! Which registered targets the default and configured allowlists let the
//! pressure tier reclaim. Everything goes through the production entry point
//! on a temporary soldr root.

use super::*;
use crate::cache_lib::target_registry::GC_PIN_MARKER;

struct LowDisk;

impl DiskFreeProbe for LowDisk {
    fn free_bytes(&self, _path: &Path) -> Option<u64> {
        Some(80 * GIB)
    }

    fn capacity_bytes(&self, _path: &Path) -> Option<u64> {
        Some(1000 * GIB)
    }
}

struct OneVolume;

impl VolumeProbe for OneVolume {
    fn volume_key(&self, _path: &Path) -> Option<String> {
        Some("vol-x".to_string())
    }
}

struct Fixture {
    temp: kernal_api::fs::TemporaryDirectory,
    paths: SoldrPaths,
}

impl Fixture {
    fn new() -> Self {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join(".soldr"));
        std::fs::create_dir_all(&paths.root).unwrap();
        Self { temp, paths }
    }

    /// A target cargo made, idle for a day and registered.
    fn cargo_target(&self, parent: &Path) -> PathBuf {
        let target = parent.join("target");
        std::fs::create_dir_all(target.join("debug")).unwrap();
        std::fs::write(target.join(".rustc_info.json"), b"{}").unwrap();
        std::fs::write(target.join("debug/artifact.rlib"), vec![0u8; 2048]).unwrap();
        self.register(&target);
        target
    }

    fn register(&self, target: &Path) {
        let now = super::super::inventory_sync::now_unix_or_zero();
        let inventory =
            TargetInventory::open(&crate::cache_lib::targets_db_path(&self.paths)).unwrap();
        inventory
            .record_build(target, "vol-x", now - 86_400, 4096, false)
            .unwrap();
    }

    fn reclaim(&self) -> PressureVolumeReport {
        let log = self.paths.root.join("logs/auto-gc.log");
        run_pressure_reclaim_for_volume(
            &self.paths,
            VolumePressureRequest {
                volume_key: "vol-x",
                probe_path: &self.paths.root,
                log_path: Some(&log),
                exclude_tree: None,
            },
            &AutoGcConfig::default(),
            &LowDisk,
            &OneVolume,
        )
    }
}

#[test]
fn an_idle_target_under_the_soldr_root_is_reclaimed() {
    let fixture = Fixture::new();
    let target = fixture.cargo_target(&fixture.paths.root.join("cargo-target/ws"));
    let report = fixture.reclaim();
    assert!(!target.exists(), "{report:?}");
}

fn skip_reason<'r>(report: &'r PressureVolumeReport, target: &Path) -> Option<&'r str> {
    report
        .skipped_targets
        .iter()
        .find(|(path, _)| path == target)
        .map(|(_, reason)| reason.as_str())
}

#[test]
fn by_default_a_cargo_made_target_outside_the_dev_roots_is_reclaimed() {
    let fixture = Fixture::new();
    let target = fixture.cargo_target(&fixture.temp.path().join("elsewhere"));
    let report = fixture.reclaim();
    assert!(!target.exists(), "{report:?}");
}

/// `debug`, `release` and `doc` occur in ordinary directories, and a source
/// tree may have been used as `CARGO_TARGET_DIR`.
#[test]
fn outside_the_allowlist_a_directory_cargo_did_not_clearly_make_is_kept() {
    let fixture = Fixture::new();
    let project = fixture.temp.path().join("project");
    std::fs::create_dir_all(project.join("doc")).unwrap();
    fixture.register(&project);
    let source_tree = fixture.cargo_target(&fixture.temp.path().join("checkout"));
    std::fs::write(source_tree.join("Cargo.toml"), b"[package]").unwrap();
    let plain = fixture.temp.path().join("notes");
    std::fs::create_dir_all(&plain).unwrap();
    fixture.register(&plain);
    let report = fixture.reclaim();
    for kept in [&project, &source_tree, &plain] {
        assert!(kept.exists(), "{report:?}");
        assert_eq!(skip_reason(&report, kept), Some("outside_allowlist"));
    }
}

#[test]
fn configured_roots_stay_authoritative_outside_the_soldr_root() {
    let fixture = Fixture::new();
    let allowed = fixture.temp.path().join("allowed");
    std::fs::write(
        fixture.paths.root.join("config.toml"),
        format!("[gc]\nallowlist_roots = ['{}']\n", allowed.display()),
    )
    .unwrap();
    let inside = fixture.cargo_target(&allowed.join("ws"));
    let outside = fixture.cargo_target(&fixture.temp.path().join("elsewhere"));
    let own = fixture.cargo_target(&fixture.paths.root.join("cargo-target/ws"));
    let report = fixture.reclaim();
    assert!(!inside.exists(), "{report:?}");
    assert!(!own.exists(), "{report:?}");
    assert!(outside.exists(), "{report:?}");
}

#[test]
fn an_unreadable_config_allows_nothing_outside_the_soldr_root() {
    let fixture = Fixture::new();
    std::fs::write(fixture.paths.root.join("config.toml"), b"not toml [").unwrap();
    let outside = fixture.cargo_target(&fixture.temp.path().join("elsewhere"));
    let report = fixture.reclaim();
    assert!(outside.exists(), "{report:?}");
}

#[test]
fn lock_pin_and_lease_are_honoured_in_the_new_locations() {
    let fixture = Fixture::new();
    let own = fixture.paths.root.join("cargo-target");
    let locked = fixture.cargo_target(&own.join("locked"));
    let pinned = fixture.cargo_target(&fixture.temp.path().join("pinned"));
    let leased = fixture.cargo_target(&own.join("leased"));
    std::fs::write(pinned.join(GC_PIN_MARKER), b"").unwrap();
    let lock = std::fs::File::create(locked.join("debug/.cargo-lock")).unwrap();
    let _lock = try_lock_exclusive_owned(lock).unwrap();
    let _use = crate::cache_lib::artifact_lease::acquire_use(&leased).unwrap();
    let report = fixture.reclaim();
    for kept in [&locked, &pinned, &leased] {
        assert!(kept.exists(), "{report:?}");
    }
    assert_eq!(skip_reason(&report, &locked), Some("active_cargo_lock"));
    assert_eq!(skip_reason(&report, &pinned), Some("pinned"));
}

#[test]
fn a_pass_logs_what_it_declined_and_how_many_bytes() {
    let fixture = Fixture::new();
    let pinned = fixture.cargo_target(&fixture.temp.path().join("pinned"));
    std::fs::write(pinned.join(GC_PIN_MARKER), b"").unwrap();
    fixture.reclaim();
    let log = std::fs::read_to_string(fixture.paths.root.join("logs/auto-gc.log")).unwrap();
    assert!(
        log.contains(
            "action=skip_summary volume=vol-x reasons=pinned:count=1,bytes=4096,unsized=0"
        ),
        "{log}"
    );
}

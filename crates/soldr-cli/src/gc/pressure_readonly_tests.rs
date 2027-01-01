//! A read-only directory left inside a target (a test fixture's leftovers)
//! must not keep the whole target on disk.

use super::*;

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

#[test]
fn a_read_only_directory_does_not_keep_a_target() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join(".soldr"));
    std::fs::create_dir_all(&paths.root).unwrap();
    std::fs::write(
        paths.root.join("config.toml"),
        format!("[gc]\nallowlist_roots = ['{}']\n", temp.path().display()),
    )
    .unwrap();
    let target = temp.path().join("ws/target");
    let leftover = target.join("tmp/fixture/wt/target");
    std::fs::create_dir_all(leftover.join("debug")).unwrap();
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(target.join("debug/artifact.rlib"), vec![0u8; 2048]).unwrap();
    std::fs::write(leftover.join("debug/file"), b"x").unwrap();
    for dir in [leftover.join("debug"), leftover.clone()] {
        let mut permissions = std::fs::metadata(&dir).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&dir, permissions).unwrap();
    }
    let now = super::super::inventory_sync::now_unix_or_zero();
    TargetInventory::open(&crate::cache_lib::targets_db_path(&paths))
        .unwrap()
        .record_build(&target, "vol-x", now - 86_400, 4096, false)
        .unwrap();

    let report = run_pressure_reclaim_for_volume(
        &paths,
        VolumePressureRequest {
            volume_key: "vol-x",
            probe_path: &paths.root,
            log_path: None,
            exclude_tree: None,
        },
        &AutoGcConfig::default(),
        &LowDisk,
        &OneVolume,
    );

    assert!(!target.exists(), "{report:?}");
}

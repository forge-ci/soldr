use super::{audit_forward, audit_reverse, materialize_block_tree, TargetLayoutKind};
use std::collections::BTreeMap;
use std::fs;
use std::time::{Duration, SystemTime};

#[test]
fn materialize_block_tree_commits_fingerprints_last_and_restores_writable_files() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let src = tmp.path().join("block-src");
    let dst = tmp.path().join("target");

    let out_dir = src.join("debug/build/demo/0123456789abcdef/out");
    let fp_dir = src.join("debug/.fingerprint/demo-0123456789abcdef");
    fs::create_dir_all(&out_dir).unwrap();
    fs::create_dir_all(&fp_dir).unwrap();
    fs::write(out_dir.join("libdemo.rlib"), b"rlib-bytes").unwrap();
    fs::write(fp_dir.join("invoked.timestamp"), b"").unwrap();
    fs::write(fp_dir.join("lib-demo"), b"deadbeef").unwrap();

    let report = materialize_block_tree(&src, &dst).expect("materialize");
    assert_eq!(report.fingerprint_dirs_committed_last, 1);
    assert_eq!(report.files_copied_or_reflinked, 3);
    assert!(dst
        .join("debug/build/demo/0123456789abcdef/out/libdemo.rlib")
        .is_file());
    assert!(dst
        .join("debug/.fingerprint/demo-0123456789abcdef/lib-demo")
        .is_file());
}

#[test]
fn forward_audit_detects_new_layout_path_leak_and_mtime_skew() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let repo = tmp.path().join("repo");
    let src_file = repo.join("src/lib.rs");
    fs::create_dir_all(src_file.parent().unwrap()).unwrap();
    fs::write(&src_file, "pub fn hi() {}\n").unwrap();

    let target = repo.join("target");
    let out_dir = target.join("debug/build/demo/0123456789abcdef/out");
    let fp_dir = target.join("debug/.fingerprint/demo-0123456789abcdef");
    fs::create_dir_all(&out_dir).unwrap();
    fs::create_dir_all(&fp_dir).unwrap();

    let invoked = fp_dir.join("invoked.timestamp");
    fs::write(&invoked, b"").unwrap();
    let old = SystemTime::now() - Duration::from_secs(600);
    let _ = zccache::core::mtime::stamp_mtime(
        &invoked,
        zccache::core::mtime::FileTime::from_system_time(old),
    );

    fs::write(
        fp_dir.join("lib-demo.d"),
        format!(
            "demo.rlib: {} /other/checkout/target/debug/build/demo/out/gen.rs\n",
            src_file.display()
        ),
    )
    .unwrap();

    let cargo_home = tmp.path().join("cargo-home");
    fs::create_dir_all(&cargo_home).unwrap();

    let report = audit_forward(&target, &cargo_home, Some(&repo));
    assert_eq!(report.layout, TargetLayoutKind::NewLayout);
    assert_eq!(report.fingerprint_units, 1);
    assert!(report.findings.iter().any(|f| f.kind == "path_leak"));
    assert!(report.findings.iter().any(|f| f.kind == "mtime_skew"));
}

#[test]
fn reverse_audit_surfaces_cargo_dirty_despite_zccache_hit() {
    let cargo_dirty = BTreeMap::from([
        ("alpha".into(), "mtime changed on src/lib.rs".into()),
        ("beta".into(), "env var RUSTFLAGS changed".into()),
        ("gamma".into(), "source file edited".into()),
    ]);
    let soldr_outcomes = BTreeMap::from([
        ("alpha".into(), "hit".into()),
        ("beta".into(), "hit".into()),
        ("gamma".into(), "miss".into()),
    ]);

    let report = audit_reverse(&cargo_dirty, &soldr_outcomes);
    assert_eq!(report.cargo_dirty_count, 3);
    assert_eq!(report.soldr_hit_count, 2);
    assert_eq!(report.anomalies.len(), 2);
    assert_eq!(report.anomalies[0].crate_name, "alpha");
    assert_eq!(
        report.anomalies[0].classification,
        soldr_core::core::ReverseAnomalyClassification::MtimeSkewFalseDirty
    );
    assert_eq!(report.anomalies[1].crate_name, "beta");
    assert_eq!(
        report.anomalies[1].classification,
        soldr_core::core::ReverseAnomalyClassification::EnvNoiseFalseDirty
    );
}

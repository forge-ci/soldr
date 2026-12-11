use super::*;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn mkdir_with_file(path: &Path) {
    std::fs::create_dir_all(path.join("shims")).unwrap();
    std::fs::write(path.join("shims").join("rustc"), b"x").unwrap();
}

#[test]
fn parses_version_dir_names() {
    assert_eq!(
        parse_version_dir("v0.9.46"),
        Some(semver::Version::new(0, 9, 46))
    );
    let dev = format!("v0.9.46-{}", "a".repeat(64));
    assert_eq!(
        parse_version_dir(&dev),
        Some(semver::Version::new(0, 9, 46))
    );
    assert_eq!(parse_version_dir("v0.9.46-beta"), None);
    assert_eq!(parse_version_dir("verdicts"), None);
    assert_eq!(parse_version_dir("bin"), None);
}

#[test]
fn derives_tool_families() {
    assert_eq!(tool_family("llvm-21.1.5").as_deref(), Some("llvm"));
    assert_eq!(tool_family("llvm-21.1.5-r2").as_deref(), Some("llvm"));
    assert_eq!(
        tool_family("cargo-nextest-0.9.140").as_deref(),
        Some("cargo-nextest")
    );
    assert_eq!(tool_family("clang-shim"), None);
    assert_eq!(tool_family("rustup"), None);
    assert_eq!(tool_family("dylint-link-6.2.0"), None);
    assert_eq!(tool_family("cargo-dylint-6.0.3"), None);
}

#[test]
fn keeps_current_and_previous_and_reclaims_older_when_stale() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
    for v in ["v0.9.40", "v0.9.46", "v0.9.47", "v0.9.48"] {
        mkdir_with_file(&tmp.path().join(v));
    }
    let dev = format!("v0.9.48-{}", "b".repeat(64));
    mkdir_with_file(&tmp.path().join(&dev));
    std::fs::create_dir_all(tmp.path().join("verdicts")).unwrap();

    // Fresh: nothing is old enough to reclaim.
    let report = sweep_stale_versions(&paths, "0.9.48", SystemTime::now(), 14 * DAY);
    assert!(report.version_dirs_removed.is_empty());

    // A year on, only the non-current, non-previous dirs go.
    let later = SystemTime::now() + 365 * DAY;
    let mut report = sweep_stale_versions(&paths, "0.9.48", later, 14 * DAY);
    report.version_dirs_removed.sort();
    assert_eq!(report.version_dirs_removed, vec!["v0.9.40", "v0.9.46"]);
    assert!(tmp.path().join("v0.9.47").is_dir());
    assert!(tmp.path().join("v0.9.48").is_dir());
    assert!(tmp.path().join(&dev).is_dir());
    assert!(tmp.path().join("verdicts").is_dir());
}

#[test]
fn reclaims_superseded_tool_revisions() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
    let bin = tmp.path().join("bin");
    let old = bin.join("llvm-21.1.4");
    let mid = bin.join("llvm-21.1.5");
    let new = bin.join("llvm-21.1.5-r2");
    for (i, dir) in [&old, &mid, &new].into_iter().enumerate() {
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let f = dir.join("bin").join("clang");
        std::fs::write(&f, b"x").unwrap();
        let t = kernal_api::fs::FileTime::from_unix_time(1_000_000 + i as i64 * 1000, 0);
        for p in [f.clone(), dir.join("bin"), dir.to_path_buf()] {
            kernal_api::fs::set_file_times(&p, t, t).unwrap();
        }
    }
    std::fs::write(bin.join("llvm-21.1.4.lock"), b"").unwrap();
    std::fs::create_dir_all(bin.join("dylint-link-6.0.3")).unwrap();
    std::fs::create_dir_all(bin.join("dylint-link-6.2.0")).unwrap();
    std::fs::create_dir_all(bin.join("dylint-link-6.3.0")).unwrap();

    let later = SystemTime::now() + 365 * DAY;
    let report = sweep_stale_versions(&paths, "0.9.48", later, 14 * DAY);
    // 21.1.5 is superseded by 21.1.5-r2; 21.1.4 survives as the second
    // live release in the family.
    assert_eq!(report.tool_revisions_removed, vec!["llvm-21.1.5"]);
    assert!(!mid.exists());
    assert!(old.is_dir() && new.is_dir());
    assert!(bin.join("llvm-21.1.4.lock").exists());
    assert!(bin.join("dylint-link-6.0.3").is_dir());
}

#[test]
fn splits_packaging_revisions() {
    assert_eq!(split_revision("llvm-21.1.5-r2"), ("llvm-21.1.5", 2));
    assert_eq!(split_revision("llvm-21.1.5"), ("llvm-21.1.5", 0));
}

#[test]
fn directory_reads_do_not_extend_version_retention() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let old = tmp.path().join("v0.9.40");
    mkdir_with_file(&old);
    let before = SystemTime::now() - 30 * DAY;
    let old_stamp = kernal_api::fs::FileTime::from_system_time(before);
    let now_stamp = kernal_api::fs::FileTime::from_system_time(SystemTime::now());
    kernal_api::fs::set_file_times(old.join("shims/rustc"), old_stamp, old_stamp).unwrap();
    for dir in [&old, &old.join("shims")] {
        // A previous GC walk has read these directories, not used the tools.
        kernal_api::fs::set_file_times(dir, now_stamp, old_stamp).unwrap();
    }
    assert!(is_stale(&old, SystemTime::now(), 14 * DAY));
    let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
    mkdir_with_file(&tmp.path().join("v0.9.47"));
    mkdir_with_file(&tmp.path().join("v0.9.48"));
    let report = sweep_stale_versions(&paths, "0.9.48", SystemTime::now(), 14 * DAY);
    assert_eq!(report.version_dirs_removed, vec!["v0.9.40"]);
}

#[test]
fn recently_executed_tool_still_protects_old_version() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    mkdir_with_file(tmp.path());
    let before = kernal_api::fs::FileTime::from_system_time(SystemTime::now() - 30 * DAY);
    for path in [tmp.path().to_path_buf(), tmp.path().join("shims")] {
        kernal_api::fs::set_file_times(path, before, before).unwrap();
    }
    kernal_api::fs::set_file_times(
        tmp.path().join("shims/rustc"),
        kernal_api::fs::FileTime::now(),
        before,
    )
    .unwrap();
    assert!(!is_stale(tmp.path(), SystemTime::now(), 14 * DAY));
}

#[test]
fn last_used_stamp_keeps_an_old_but_running_version() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
    for v in ["v0.9.40", "v0.9.46", "v0.9.48"] {
        mkdir_with_file(&tmp.path().join(v));
    }
    let later = SystemTime::now() + 365 * DAY;
    // v0.9.40 is still being run by a pinned job: its wrappers refresh the stamp.
    touch_last_used_at(&tmp.path().join("v0.9.40"), later);
    let report = sweep_stale_versions(&paths, "0.9.48", later, 14 * DAY);
    assert!(tmp.path().join("v0.9.40").is_dir(), "{report:?}");
    assert_eq!(report.version_dirs_removed, Vec::<String>::new());
}

#[test]
fn stamp_is_refreshed_at_most_hourly_and_never_creates_the_version_dir() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let missing = tmp.path().join("v0.9.1");
    touch_last_used_at(&missing, SystemTime::now());
    assert!(!missing.exists());

    let dir = tmp.path().join("v0.9.2");
    std::fs::create_dir_all(&dir).unwrap();
    let t0 = SystemTime::now();
    touch_last_used_at(&dir, t0);
    let stamp = dir.join(LAST_USED_STAMP);
    let first = std::fs::metadata(&stamp).unwrap().modified().unwrap();
    touch_last_used_at(&dir, first + Duration::from_secs(60));
    assert_eq!(
        std::fs::metadata(&stamp).unwrap().modified().unwrap(),
        first
    );
    touch_last_used_at(&dir, first + 2 * STAMP_REFRESH);
    assert!(std::fs::metadata(&stamp).unwrap().modified().unwrap() > first);
}

#[test]
fn a_version_whose_binary_is_running_is_in_use() {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    // Only hosts with procfs can answer "yes"; elsewhere the scan says no.
    if Path::new("/proc/self/exe").exists() {
        assert!(executed_by_live_process(dir));
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    assert!(!executed_by_live_process(tmp.path()));
}

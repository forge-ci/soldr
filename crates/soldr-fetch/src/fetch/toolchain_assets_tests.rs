use super::*;

fn default_list() -> Vec<AssetSpec> {
    enumerate(HOST_LINUX_X86_64, &[], false).expect("enumerate")
}

fn find<'a>(list: &'a [AssetSpec], asset: &str, target: Option<&str>) -> &'a AssetSpec {
    list.iter()
        .find(|spec| spec.asset == asset && spec.target.as_deref() == target)
        .unwrap_or_else(|| panic!("missing {asset} {target:?}"))
}

#[test]
fn default_list_covers_fetched_linux_assets_and_excludes_apple() {
    let list = default_list();
    assert_eq!(
        find(&list, "llvm", None).install_rel_path,
        "bin/llvm-21.1.5-r2"
    );
    assert_eq!(
        find(&list, "llvm-tools", None).install_rel_path,
        "bin/syslib/llvm-tools/20.1.7/linux-x64-gnu"
    );
    assert_eq!(
        find(&list, "zstd", Some("x86_64-pc-windows-msvc")).install_rel_path,
        "bin/syslib/zstd/1.5.7/windows-x64"
    );
    assert_eq!(
        find(&list, "xwin", Some("x86_64-pc-windows-msvc")).install_rel_path,
        "sdk/x86_64-pc-windows-msvc/xwin/2026-06-22"
    );
    find(
        &list,
        "gnu-linux-toolchain",
        Some("x86_64-unknown-linux-gnu"),
    );
    find(&list, "reld", None);
    for spec in &list {
        assert!(!spec.asset.contains("apple") && !spec.asset.contains("swift"));
        assert!(
            spec.install_rel_path.starts_with("bin/") || spec.install_rel_path.starts_with("sdk/"),
            "{}",
            spec.install_rel_path
        );
    }
    let mut keys: Vec<_> = list.iter().map(AssetSpec::key).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), list.len(), "identity must be unique");
}

#[test]
fn all_targets_is_a_superset_of_the_default_list() {
    let all = enumerate(HOST_LINUX_X86_64, &[], true).unwrap();
    for spec in default_list() {
        assert!(
            all.contains(&spec),
            "{} missing from all-targets",
            spec.asset
        );
    }
    assert!(all
        .iter()
        .any(|s| s.target.as_deref() == Some("aarch64-unknown-linux-gnu")));
}

#[test]
fn rejects_unknown_host_and_target() {
    assert!(enumerate("darwin-arm64", &[], false).is_err());
    assert!(enumerate(HOST_LINUX_X86_64, &["wasm32-unknown-unknown".into()], false).is_err());
}

#[test]
fn file_selection_narrows_but_never_adds() {
    let all = enumerate(HOST_LINUX_X86_64, &[], true).unwrap();
    let cmake = find(&all, "cmake", None).clone();
    let body = serde_json::to_string(&serde_json::json!({ "assets": [cmake] })).unwrap();
    assert_eq!(select_from_file(&all, &body).unwrap(), vec![cmake.clone()]);

    let mut bogus = cmake;
    bogus.version = "0.0.0".into();
    bogus.url = Some("https://example.invalid/x".into());
    let body = serde_json::to_string(&vec![bogus]).unwrap();
    assert!(select_from_file(&all, &body).is_err());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn materialize_uses_the_install_layout_and_checks_stamps() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let wanted: Vec<AssetSpec> = default_list()
        .into_iter()
        .filter(|s| matches!(s.asset.as_str(), "cmake" | "zstd" | "sqlite" | "llvm-tools"))
        .collect();
    assert!(wanted.len() >= 4);
    // Pre-stamp every bundle: ensure_syslib_bundle serves a stamped hit with
    // no network, so this proves the spec paths are the paths the installer uses.
    for spec in &wanted {
        let dir = root.path().join(&spec.install_rel_path);
        std::fs::create_dir_all(dir.join("package")).unwrap();
        std::fs::write(dir.join(&spec.stamp), "ok").unwrap();
    }
    let done = materialize(root.path(), &wanted)
        .await
        .expect("materialize");
    assert_eq!(done.len(), wanted.len());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn materialize_fails_when_the_stamp_is_missing() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let mut spec = default_list()
        .into_iter()
        .find(|s| s.asset == "cmake")
        .unwrap();
    let real = root.path().join(&spec.install_rel_path);
    std::fs::create_dir_all(real.join("package")).unwrap();
    std::fs::write(real.join(".complete"), "ok").unwrap();
    spec.stamp = "no-such-stamp".into();
    let err = materialize(root.path(), &[spec]).await.unwrap_err();
    assert!(err.to_string().contains("no-such-stamp"), "{err}");
}

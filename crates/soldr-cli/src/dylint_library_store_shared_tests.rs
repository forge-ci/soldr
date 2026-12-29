//! Tests for LINT-03 / LINT-04 shared closure store keys and aliasing
//! (soldr#5767).

use super::*;

/// LINT-03 (soldr#5767): bare `nightly-YYYY-MM-DD` and host-qualified
/// `nightly-YYYY-MM-DD-<host>` must hash and name the exact same single-triple
/// store directory.
#[test]
fn lint_03_bare_and_host_qualified_channel_share_single_triple_store_dir() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("workspace");
    super::tests::workspace(&root);
    let store = tmp.path().join("store");
    let triple = "x86_64-unknown-linux-gnu";
    let bare = store_dir_for_target(&store, &root, "nightly-2026-11-13", triple).unwrap();
    let qualified = store_dir_for_target(
        &store,
        &root,
        "nightly-2026-11-13-x86_64-unknown-linux-gnu",
        triple,
    )
    .unwrap();
    assert_eq!(bare, qualified, "host-qualified channel split store key");
    let name = qualified.file_name().unwrap().to_string_lossy();
    assert!(
        !name.contains(&format!("{triple}-{triple}")),
        "double host-triple in store dir name: {name}"
    );
}

/// LINT-04 (soldr#5767): distinct lint libraries in the same closure store
/// alias onto one `<store>/shared` build directory so shared registry crates
/// compile once instead of N times.
#[test]
fn lint_04_distinct_closure_libraries_alias_to_one_shared_target_dir() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    let target = tmp.path().join("wt/target");
    if link_libraries_dir(&target, &store).is_err() {
        return;
    }
    seed::record_libraries(
        &store,
        &[
            PathBuf::from("dylints/lint_a"),
            PathBuf::from("dylints/lint_b"),
        ],
    )
    .unwrap();
    let canonical_store = store.canonicalize().unwrap();
    let expected_shared = canonical_store.join("shared");
    let args_a = vec![
        "build".into(),
        "--release".into(),
        "--target-dir".into(),
        target
            .join("dylint/libraries/lint_a-1111111111111111")
            .to_string_lossy()
            .into_owned(),
    ];
    let args_b = vec![
        "build".into(),
        "--release".into(),
        "--target-dir".into(),
        target
            .join("dylint/libraries/lint_b-2222222222222222")
            .to_string_lossy()
            .into_owned(),
    ];
    let rewritten_a = prepare_nested_library_target_args(&paths, &args_a, true).unwrap();
    let rewritten_b = prepare_nested_library_target_args(&paths, &args_b, true).unwrap();
    assert_eq!(rewritten_a[3], expected_shared.to_string_lossy());
    assert_eq!(rewritten_b[3], expected_shared.to_string_lossy());
}

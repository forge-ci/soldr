//! Tests for LINT-03 shared closure store keys (soldr#5767).
//!
//! LINT-04 alias test lives in `dylint_library_store_hardening_tests.rs`.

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

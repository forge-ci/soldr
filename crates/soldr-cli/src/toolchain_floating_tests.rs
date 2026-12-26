use super::*;
use crate::fetch::DylintDriverRoot;

#[test]
fn multi_bundle_driver_versions_coexist_without_clash() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().to_path_buf());

    let v66 =
        driver_version_for_channel("nightly-2026-11-13-x86_64-unknown-linux-gnu", &paths).unwrap();
    let v62 =
        driver_version_for_channel("nightly-2026-08-15-x86_64-unknown-linux-gnu", &paths).unwrap();

    assert_eq!(v66, DylintDriverVersion::new(6, 6, 0));
    assert_eq!(v62, DylintDriverVersion::new(6, 2, 0));

    let root_66 = DylintDriverRoot::soldr_owned(&paths.root, v66);
    let root_62 = DylintDriverRoot::soldr_owned(&paths.root, v62);
    assert_ne!(root_66.path(), root_62.path());
    assert!(root_66.path().ends_with("v6.6.0"));
    assert!(root_62.path().ends_with("v6.2.0"));

    assert!(is_known_published_driver_nightly(
        "nightly-2026-11-13",
        &paths
    ));
    assert!(is_known_published_driver_nightly(
        "nightly-2026-08-15",
        &paths
    ));
    assert!(!is_known_published_driver_nightly(
        "nightly-2020-01-01",
        &paths
    ));
}

#[test]
fn resolve_dylint_floating_override_returns_none_without_policy() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        temp.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n",
    )
    .unwrap();
    let paths = SoldrPaths::with_root(temp.path().join(".soldr"));
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let selection = rt
        .block_on(resolve_dylint_floating_override(temp.path(), &paths))
        .unwrap();
    assert!(selection.is_none());
}

#[test]
fn maybe_dylint_upgrade_advisory_warns_for_legacy_library_pin() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        temp.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\nchannel = \"floating\"\n",
    )
    .unwrap();
    let paths = SoldrPaths::with_root(temp.path().join(".soldr"));

    let advisory = maybe_dylint_upgrade_advisory(temp.path(), "nightly-2026-08-15", &paths)
        .expect("legacy bundle pin should emit upgrade advisory");
    assert!(advisory.contains("6.6.0-nightly-2026-11-13"), "{advisory}");

    assert_eq!(
        maybe_dylint_upgrade_advisory(temp.path(), "nightly-2026-11-13", &paths),
        None
    );
}

#[test]
fn dylint_toolchain_resolve_plan_uses_floating_channel_when_policy_present() {
    let _env = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\nchannel = \"floating\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\n",
    )
    .unwrap();

    let soldr_root = temp.path().join("soldr-root");
    let paths = SoldrPaths::with_root(soldr_root.clone());
    let manifest_body = serde_json::json!({
        "schema_version": 1,
        "revision": "2026-12-26-test",
        "default_channel": "floating",
        "channels": {
            "floating": {
                "rust": { "channel": "1.101.0", "msrv_train": "1.101" },
                "dylint_bundle": "6.6.0-nightly-2026-11-13"
            }
        },
        "dylint_bundles": {
            "6.6.0-nightly-2026-11-13": {
                "cargo_dylint_version": "6.6.0",
                "dylint_link_version": "6.6.0",
                "dylint_linting_version": "6.6.0",
                "dylint_testing_version": "6.6.0",
                "nightly": "nightly-2026-11-13",
                "rustc_release": "1.102.0-nightly",
                "rustc_commit_hash": "0123456789abcdef0123456789abcdef01234567",
                "status": "active"
            }
        }
    })
    .to_string();
    let sha = crate::core::toolchain_channels::sha256_hex(manifest_body.as_bytes());
    crate::fetch::toolchain_channels::write_cache_record(
        &crate::fetch::toolchain_channels::toolchain_channels_cache_file(&paths),
        &sha,
        &manifest_body,
        std::time::SystemTime::now(),
    )
    .unwrap();

    let _root_guard = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrCacheDir, &soldr_root);
    let _no_rustup = crate::EnvVarGuard::remove(crate::core::EnvKey::RustupToolchain);
    let _no_dylint = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintToolchain);
    let _no_cfg = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintConfiguredToolchain);
    let _no_prep = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintPreparedIdentity);

    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let plan = rt
        .block_on(crate::dylint_toolchain::resolve_plan(None, &workspace))
        .expect("floating dylint plan should resolve without network");
    assert_eq!(plan.channel, "nightly-2026-11-13");
    assert_eq!(plan.compiler_release, "1.102.0-nightly");
    assert_eq!(
        plan.compiler_commit,
        "0123456789abcdef0123456789abcdef01234567"
    );
    assert_eq!(
        plan.provenance,
        crate::dylint_toolchain::ChannelProvenance::FloatingChannel
    );
}

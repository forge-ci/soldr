use super::*;
use crate::core::{
    embedded_toolchain_channels_manifest, embedded_toolchain_channels_sha256, resolve_toolchain,
    ManifestSource, ToolchainResolutionInputs,
};

fn resolved_canary() -> ResolvedToolchain {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();
    resolve_toolchain(
        &ToolchainResolutionInputs {
            cli_channel: Some("canary".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .unwrap()
}

#[test]
fn sync_check_detects_drift_without_modifying_disk_then_apply_updates_cleanly() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cargo_toml = "[workspace]\nmembers = []\n\n[workspace.package]\nrust-version = \"1.100\"\n\n[workspace.metadata.dylint]\nlibraries = [{ path = \"dylints/*\" }]\n";
    let root_tc = "# keep this comment\n[toolchain]\nchannel = \"1.100.1\"\nprofile = \"minimal\"\ncomponents = [\"rustfmt\", \"clippy\"]\n\n[soldr.test]\nskip_unchanged = true\n";
    std::fs::write(dir.path().join("Cargo.toml"), cargo_toml).unwrap();
    std::fs::write(dir.path().join("rust-toolchain.toml"), root_tc).unwrap();

    let lib = dir.path().join("dylints/demo_lint");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::write(
        lib.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"nightly-2026-08-15\"\n",
    )
    .unwrap();
    std::fs::write(
        lib.join("Cargo.toml"),
        "[package]\nname = \"demo_lint\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndylint_linting = \"=6.2.0\"\n\n[dev-dependencies]\ndylint_testing = { version = \"=6.2.0\" }\n",
    )
    .unwrap();

    let resolved = resolved_canary();

    // --check reports all 5 drifted fields and leaves every file untouched.
    let drift = sync_workspace_files(dir.path(), &resolved, true, true).unwrap();
    assert_eq!(drift.len(), 5, "{drift:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rust-toolchain.toml")).unwrap(),
        root_tc
    );

    // Apply updates all files while preserving comments and unrelated sections.
    let applied = sync_workspace_files(dir.path(), &resolved, true, false).unwrap();
    assert_eq!(applied.len(), 5);

    let updated_root_tc = std::fs::read_to_string(dir.path().join("rust-toolchain.toml")).unwrap();
    assert!(updated_root_tc.contains("# keep this comment"));
    assert!(updated_root_tc.contains("channel = \"1.101.0\""));
    assert!(updated_root_tc.contains("skip_unchanged = true"));

    let updated_cargo = std::fs::read_to_string(dir.path().join("Cargo.toml")).unwrap();
    assert!(updated_cargo.contains("rust-version = \"1.101\""));

    let updated_lib_tc = std::fs::read_to_string(lib.join("rust-toolchain.toml")).unwrap();
    assert!(updated_lib_tc.contains("channel = \"nightly-2026-11-13\""));

    let updated_lib_cargo = std::fs::read_to_string(lib.join("Cargo.toml")).unwrap();
    assert!(updated_lib_cargo.contains("dylint_linting = \"=6.6.0\""));
    assert!(updated_lib_cargo.contains("version = \"=6.6.0\""));

    // Second --check reports zero drift.
    let clean = sync_workspace_files(dir.path(), &resolved, true, true).unwrap();
    assert!(clean.is_empty(), "{clean:?}");
}

#[test]
fn sync_in_returns_nonzero_on_drift_in_check_mode_and_zero_when_in_sync() {
    // Hold the shared process-env lock and isolate SOLDR_CACHE_DIR so
    // sibling tests writing synthetic toolchain-channels manifests (e.g.
    // `toolchain_floating_tests`) cannot race with our offline resolution.
    let _env = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let _cache_dir = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrCacheDir,
        dir.path().join(".soldr-cache"),
    );
    let _catalogue_url =
        crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrToolchainCatalogueUrl);
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\nchannel = \"canary\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\n",
    )
    .unwrap();

    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut check_out = Vec::new();
    let check_code = rt
        .block_on(run_toolchain_sync_in(
            dir.path(),
            &ToolchainSyncArgs {
                mode: SyncMode::Check,
                channel: None,
                bump_msrv: false,
                offline: true,
                format: SyncOutputFormat::Json,
            },
            &mut check_out,
        ))
        .unwrap();
    assert_eq!(check_code, 1);
    let check_doc: serde_json::Value = serde_json::from_slice(&check_out).unwrap();
    assert_eq!(check_doc["in_sync"], false);
    assert_eq!(check_doc["updated"], false);

    let mut apply_out = Vec::new();
    let apply_code = rt
        .block_on(run_toolchain_sync_in(
            dir.path(),
            &ToolchainSyncArgs {
                mode: SyncMode::Apply,
                channel: None,
                bump_msrv: false,
                offline: true,
                format: SyncOutputFormat::Json,
            },
            &mut apply_out,
        ))
        .unwrap();
    assert_eq!(apply_code, 0);

    let mut clean_out = Vec::new();
    let clean_code = rt
        .block_on(run_toolchain_sync_in(
            dir.path(),
            &ToolchainSyncArgs {
                mode: SyncMode::Check,
                channel: None,
                bump_msrv: false,
                offline: true,
                format: SyncOutputFormat::Json,
            },
            &mut clean_out,
        ))
        .unwrap();
    assert_eq!(clean_code, 0);
}

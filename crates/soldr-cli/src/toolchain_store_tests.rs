use super::*;
use clap::Parser;

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn same(a: &Path, b: &Path) -> bool {
    crate::platform::fs::identity::same_file(a, b)
}

#[test]
fn dedupe_links_extra_homes_and_deduplicates_duplicate_paths() {
    // soldr#5208: assert linking, not the host's workspace mount type.
    soldr_cache::toolchain_store::test_support::assume_writable_sources();
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = root.path().join("store");
    let base_home = root.path().join("base-rustup");
    let extra_home = root.path().join("extra-rustup");
    let missing_home = root.path().join("does-not-exist");
    let file_not_dir = root.path().join("not-a-dir");
    write(&file_not_dir, b"plain file");

    let payload = b"shared-rustc-binary".repeat(32);
    let base_tc = base_home.join("toolchains/1.95.0-x86_64-unknown-linux-gnu");
    let extra_tc = extra_home.join("toolchains/1.95.0-x86_64-unknown-linux-gnu");
    write(&base_tc.join("bin/rustc"), &payload);
    write(&extra_tc.join("bin/rustc"), &payload);
    write(&extra_tc.join("lib/libextra.rlib"), b"extra-only");

    // Pass base_home again via a non-normalized `..` spelling, plus duplicate
    // extra_home, a missing path, and a regular file path.
    let base_alias = base_home.join("toolchains").join("..");
    let extra_alias = extra_home.join(".");
    let report = dedupe_homes(
        &store,
        vec![base_home.clone()],
        &[
            base_alias,
            extra_home.clone(),
            extra_alias,
            missing_home,
            file_not_dir,
        ],
    );

    assert_eq!(
        report.homes.len(),
        2,
        "duplicate base/extra aliases and missing/non-dir paths must be skipped"
    );
    assert_eq!(report.homes[0].rustup_home, base_home);
    assert_eq!(report.homes[1].rustup_home, extra_home);

    assert_eq!(report.homes[0].stats.files, 1);
    assert_eq!(report.homes[0].stats.new_objects, 1);
    assert_eq!(report.homes[0].stats.deduplicated_files, 0);

    assert_eq!(report.homes[1].stats.files, 2);
    assert_eq!(report.homes[1].stats.deduplicated_files, 1);
    assert_eq!(
        report.homes[1].stats.deduplicated_bytes,
        payload.len() as u64
    );
    assert_eq!(report.homes[1].stats.new_objects, 1);

    assert_eq!(report.total.files, 3);
    assert_eq!(report.total.deduplicated_files, 1);
    assert_eq!(report.total.new_objects, 2);
    assert!(same(
        &base_tc.join("bin/rustc"),
        &extra_tc.join("bin/rustc")
    ));

    // Verify JSON report shape preserves schema_version=1 and includes extra home.
    let value = serde_json::to_value(&report).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["homes"].as_array().unwrap().len(), 2);
    assert_eq!(value["total"]["deduplicated_files"], 1);
}

#[test]
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn cli_parses_repeatable_dedupe_extra_flags() {
    let cli = crate::cli_args::Cli::try_parse_from([
        "soldr",
        "toolchain",
        "dedupe",
        "--json",
        "--extra",
        "/tmp/rustup-a",
        "--extra",
        "/tmp/rustup-b",
    ])
    .expect("dedupe --extra must parse");

    match cli.command {
        crate::cli_args::Commands::Toolchain {
            subcommand: crate::cli_args::ToolchainSubcommand::Dedupe { json, extra },
        } => {
            assert!(json);
            assert_eq!(
                extra,
                vec![
                    PathBuf::from("/tmp/rustup-a"),
                    PathBuf::from("/tmp/rustup-b"),
                ]
            );
        }
        _ => panic!("expected ToolchainSubcommand::Dedupe"),
    }
}

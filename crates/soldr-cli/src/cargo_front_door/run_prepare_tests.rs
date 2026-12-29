use super::{append_child_cargo_args_with_mirror, prepared_nightly_covers_library_manifest};
use std::ffi::OsStr;
use std::process::Command;

fn child_args(args: &[&str], mirror: Option<&str>) -> Vec<String> {
    let owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    let mut command = Command::new("cargo");
    append_child_cargo_args_with_mirror(&mut command, &owned, mirror.map(OsStr::new));
    command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn forge_cargo_mirror_config_omitted_when_unset_or_empty() {
    let args = ["--config", "net.retry=0", "build", "--workspace"];
    assert_eq!(child_args(&args, None), args);
    assert_eq!(child_args(&args, Some("")), args);
}

#[test]
fn forge_cargo_mirror_config_precedes_explicit_cargo_config() {
    assert_eq!(
        child_args(
            &["--config", "net.retry=0", "build", "--workspace"],
            Some("/tmp/forge mirror.toml"),
        ),
        vec![
            "--config",
            "/tmp/forge mirror.toml",
            "--config",
            "net.retry=0",
            "build",
            "--workspace",
        ]
    );
}

#[test]
fn forge_cargo_mirror_config_follows_nextest_build_verbs_and_precedes_overrides() {
    for verb in ["run", "list", "archive"] {
        assert_eq!(
            child_args(
                &[
                    "nextest",
                    "--color",
                    "never",
                    verb,
                    "--workspace",
                    "--config",
                    "net.retry=0",
                ],
                Some("/tmp/forge mirror.toml"),
            ),
            vec![
                "nextest",
                "--color",
                "never",
                verb,
                "--config",
                "/tmp/forge mirror.toml",
                "--workspace",
                "--config",
                "net.retry=0",
            ]
        );
    }
    assert_eq!(
        child_args(
            &["nextest", "show-config", "version"],
            Some("/tmp/forge mirror.toml"),
        ),
        vec![
            "--config",
            "/tmp/forge mirror.toml",
            "nextest",
            "show-config",
            "version",
        ]
    );
}

#[test]
fn forge_cargo_mirror_config_joins_post_subcommand_configs_to_prevent_cargo_drop() {
    // Regression for soldr#5688: Cargo silently drops pre-subcommand `--config`
    // whenever any post-subcommand `--config` (such as target_lifecycle's lzma
    // override) is present. Keep `<mirror>` and all other `--config` flags
    // together on the post-subcommand side, with `<mirror>` first so explicit
    // caller overrides still take precedence.
    for verb in ["build", "clippy", "test", "check"] {
        assert_eq!(
            child_args(
                &[
                    verb,
                    "--config",
                    "target.x86_64-unknown-linux-gnu.lzma.rustc-link-lib=[\"static=lzma\"]",
                    "--workspace",
                ],
                Some("/tmp/forge mirror.toml"),
            ),
            vec![
                verb,
                "--config",
                "/tmp/forge mirror.toml",
                "--config",
                "target.x86_64-unknown-linux-gnu.lzma.rustc-link-lib=[\"static=lzma\"]",
                "--workspace",
            ]
        );
    }

    // Leading pre-subcommand `--config` flags are hoisted after `<mirror>` so
    // they survive alongside post-subcommand `--config` flags and still
    // override `<mirror>`.
    assert_eq!(
        child_args(
            &[
                "--config",
                "net.retry=0",
                "test",
                "--config",
                "target.x86_64-unknown-linux-gnu.lzma.rustc-link-lib=[\"static=lzma\"]",
                "--workspace",
            ],
            Some("/tmp/forge mirror.toml"),
        ),
        vec![
            "test",
            "--config",
            "/tmp/forge mirror.toml",
            "--config",
            "net.retry=0",
            "--config",
            "target.x86_64-unknown-linux-gnu.lzma.rustc-link-lib=[\"static=lzma\"]",
            "--workspace",
        ]
    );
}

#[test]
fn forge_cargo_mirror_config_deduplicates_when_already_passed_after_subcommand() {
    // Regression for soldr#5798: `_build-and-test.yml` forwards
    // `--config "$FORGE_CARGO_MIRROR_CONFIG"` after `build` so pre-0.9.71
    // bootstrap binaries cannot lose it to Cargo's global `--config` drop.
    // On >= 0.9.71, `append_child_cargo_args_with_mirror` must not duplicate
    // the identical mirror `--config` entry.
    assert_eq!(
        child_args(
            &[
                "build",
                "--profile",
                "dev",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--config",
                "/tmp/forge mirror.toml",
                "--config",
                "target.x86_64-unknown-linux-gnu.lzma.rustc-link-lib=[\"static=lzma\"]",
            ],
            Some("/tmp/forge mirror.toml"),
        ),
        vec![
            "build",
            "--profile",
            "dev",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--config",
            "/tmp/forge mirror.toml",
            "--config",
            "target.x86_64-unknown-linux-gnu.lzma.rustc-link-lib=[\"static=lzma\"]",
        ]
    );

    assert_eq!(
        child_args(
            &[
                "--config",
                "net.retry=0",
                "build",
                "--config=/tmp/forge mirror.toml",
                "--workspace",
            ],
            Some("/tmp/forge mirror.toml"),
        ),
        vec![
            "build",
            "--config",
            "net.retry=0",
            "--config=/tmp/forge mirror.toml",
            "--workspace",
        ]
    );
}

#[test]
fn prepared_dylint_nightly_only_reuses_covered_library_manifests() {
    use crate::core::RustToolchainManifest;

    let channel = "nightly-2026-08-15-x86_64-unknown-linux-gnu";
    let manifest = RustToolchainManifest {
        channel: Some("nightly-2026-08-15".into()),
        profile: Some("minimal".into()),
        components: Some(vec!["rustc-dev".into(), "rust-src".into()]),
        ..RustToolchainManifest::default()
    };
    assert!(prepared_nightly_covers_library_manifest(channel, &manifest));
    for override_manifest in [
        RustToolchainManifest {
            channel: Some("nightly-2026-08-16".into()),
            ..manifest.clone()
        },
        RustToolchainManifest {
            channel: Some("nightly-2026-08-15-aarch64-unknown-linux-gnu".into()),
            ..manifest.clone()
        },
        RustToolchainManifest {
            components: Some(vec!["rustfmt".into()]),
            ..manifest.clone()
        },
        RustToolchainManifest {
            targets: Some(vec!["wasm32-unknown-unknown".into()]),
            ..manifest.clone()
        },
        RustToolchainManifest {
            profile: Some("complete".into()),
            ..manifest.clone()
        },
    ] {
        assert!(!prepared_nightly_covers_library_manifest(
            channel,
            &override_manifest
        ));
    }
}

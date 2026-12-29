use crate::common;
use soldr_cli::core::CommandEnvExt as _;

use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn version_command_prints_workspace_version() {
    let output = Command::new(common::soldr_bin())
        .arg("version")
        .output()
        .expect("failed to run soldr version");

    assert!(output.status.success(), "version command failed");

    // The binary under build reports its own display version (a patched build
    // appends `+<SOLDR_VERSION_SUFFIX>`) and, when stamped, its commit.
    let mut expected = format!("soldr {}", soldr_core::core::version());
    if let Some(commit) = soldr_core::core::build_commit() {
        expected.push_str(&format!("\ncommit {commit}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), expected);
}

#[test]
fn version_command_emits_versioned_json() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = temp.path().join("selected-root");
    let output = Command::new(common::soldr_bin())
        .args(["version", "--json"])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &root)
        .output()
        .expect("failed to run soldr version --json");

    assert!(output.status.success(), "version --json command failed");

    let json: Value =
        serde_json::from_slice(&output.stdout).expect("version --json did not return JSON");
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["command"], "version");
    assert_eq!(json["soldr_version"], soldr_core::core::version());
    assert_eq!(PathBuf::from(json["root_dir"].as_str().unwrap()), root);
}

#[test]
fn help_lists_phase_one_command_surface() {
    let output = Command::new(common::soldr_bin())
        .arg("--help")
        .output()
        .expect("failed to run soldr --help");

    assert!(output.status.success(), "help command failed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("status"), "help output missing status");
    assert!(stdout.contains("clean"), "help output missing clean");
    assert!(stdout.contains("purge"), "help output missing purge");
    assert!(stdout.contains("config"), "help output missing config");
    assert!(stdout.contains("cache"), "help output missing cache");
    assert!(stdout.contains("version"), "help output missing version");
    assert!(stdout.contains("cargo"), "help output missing cargo");
    assert!(stdout.contains("rustup"), "help output missing rustup");
    assert!(
        stdout.contains("toolchain"),
        "help output missing toolchain"
    );
}

#[test]
fn non_compiling_cli_commands_never_stage_or_spawn_broker() {
    let home = common::unique_temp_dir("dispatch-no-broker-home");
    let cache_root = home.join("cache");
    let broker_dir = home.join(".soldr").join("broker");
    let workspace = common::workspace_root();

    // Tiny formatted crate in a pin-free temp directory so `cargo fmt -- --check`
    // and `cargo metadata` run in milliseconds without touching the outer repo.
    let tiny_crate = home.join("tiny-crate");
    std::fs::create_dir_all(tiny_crate.join("src")).expect("create tiny crate src");
    std::fs::write(
        tiny_crate.join("Cargo.toml"),
        "[package]\nname = \"tiny-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write tiny Cargo.toml");
    std::fs::write(tiny_crate.join("src").join("lib.rs"), "pub fn ok() {}\n")
        .expect("write tiny lib.rs");

    // Preserve the host rustup/cargo homes so overriding HOME isolates the
    // broker directory without hiding the installed Rust toolchain.
    let host_rustup_home = soldr_cli::core::EnvKey::RustupHome
        .get_os()
        .map(PathBuf::from)
        .or_else(|| soldr_platform::host::dirs::home().map(|dir| dir.join(".rustup")));
    let host_cargo_home = soldr_cli::core::EnvKey::CargoHome
        .get_os()
        .map(PathBuf::from)
        .or_else(|| soldr_platform::host::dirs::home().map(|dir| dir.join(".cargo")));

    let run_isolated = |args: &[&str], cwd: &std::path::Path| {
        let mut cmd = Command::new(common::soldr_bin());
        common::scrub_outer_soldr_env(&mut cmd);
        cmd.args(args)
            .current_dir(cwd)
            .env_key(soldr_cli::core::EnvKey::Home, &home)
            .env_key(soldr_cli::core::EnvKey::Userprofile, &home)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &cache_root)
            .env_key(soldr_cli::core::EnvKey::SoldrNoBootstrap, "1");
        if let Some(rustup_home) = &host_rustup_home {
            cmd.env_key(soldr_cli::core::EnvKey::RustupHome, rustup_home);
        }
        if let Some(cargo_home) = &host_cargo_home {
            cmd.env_key(soldr_cli::core::EnvKey::CargoHome, cargo_home);
        }
        cmd.output()
            .unwrap_or_else(|err| panic!("failed to run soldr {args:?}: {err}"))
    };

    let cases: &[(&[&str], &std::path::Path)] = &[
        (&["version", "--json"], &home),
        (&["doctor", "--json"], &home),
        (&["config"], &home),
        (&["gc", "--json"], &home),
        (&["status", "--json"], &home),
        (&["toolchain", "homes", "--json"], &home),
        // Pass `--skip-attested-lint` so planning does not try to resolve the
        // Dylint nightly via `rust-nightly-versions.v1.json` when running in
        // environments without the Dylint nightly installed (e.g. `Setup soldr
        // action smoke`) while `scrub_outer_soldr_env` sets `SOLDR_MANIFEST_DISABLE=1`.
        (
            &[
                "ci-test",
                "--explain-plan",
                "--skip-attested-lint",
                "--format",
                "json",
            ],
            workspace.as_path(),
        ),
        (&["cargo", "--version"], tiny_crate.as_path()),
        (&["cargo", "fmt", "--", "--check"], tiny_crate.as_path()),
        (
            &["cargo", "metadata", "--no-deps", "--format-version", "1"],
            tiny_crate.as_path(),
        ),
    ];

    for (args, cwd) in cases {
        let out = run_isolated(args, cwd);
        assert!(
            out.status.success(),
            "soldr {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            !broker_dir.join("soldr-broker").exists()
                && !broker_dir.join("soldr-broker.exe").exists(),
            "soldr {args:?} must not stage a broker binary in {}",
            broker_dir.display()
        );
        assert!(
            !broker_dir.join("broker-spawn.log").exists(),
            "soldr {args:?} must not spawn a broker in {}",
            broker_dir.display()
        );
    }

    let status = run_isolated(&["broker", "status"], &home);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(status.status.success(), "broker status failed: {combined}");
    assert!(
        combined.contains("not running"),
        "no broker may be running after non-compiling commands: {combined}"
    );
}

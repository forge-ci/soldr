//! Explain-plan coverage for canonical selection, without compiling fixtures.
use crate::common::*;
use serde_json::{json, Value};
use soldr_cli::core::CommandEnvExt as _;

fn plan(selection: &str) -> Value {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(dir.path().join("dylints/lint")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), format!(
        "[workspace]\nmembers = []\n[workspace.metadata.dylint]\nlibraries = [{{path = 'dylints/*'}}]\n[workspace.metadata.soldr.cargo]\n{selection}"
    )).unwrap();
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = '1.98.1'",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("dylints/lint/Cargo.toml"),
        "[package]\nname = 'lint'\nversion = '0.1.0'",
    )
    .unwrap();
    let blessed_nightly = soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY;
    std::fs::write(
        dir.path().join("dylints/lint/rust-toolchain.toml"),
        format!("[toolchain]\nchannel = '{blessed_nightly}'"),
    )
    .unwrap();
    let host = soldr_cli::pyo3_detect::host_triple();
    let channel = format!("{blessed_nightly}-{host}");
    let output = isolated_soldr_command()
        .current_dir(dir.path())
        .args(["ci-test", "--explain-plan", "--format", "json"])
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredToolchain,
            &channel,
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredRustcRelease,
            "1.89.0-nightly",
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredRustcCommitHash,
            "0123456789abcdef0123456789abcdef01234567",
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintPreparedIdentity,
            format!("{channel}|1.89.0-nightly|0123456789abcdef0123456789abcdef01234567"),
        )
        .env_key(soldr_cli::core::EnvKey::NextestTestThreads, "4")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn command<'a>(plan: &'a Value, name: &str) -> &'a Value {
    &plan["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stage| stage["name"] == name)
        .unwrap()["command"]
}

#[test]
fn canonical_profile_plan_json_emits_one_selection_and_the_declared_clippy_tail() {
    let plan = plan("features = ['b', 'a']\npackages = ['a', 'b']\ndefault-features = false\nclippy-args = ['-W', 'clippy::all']");
    let host = plan["host_triple"].as_str().unwrap();
    assert_eq!(
        command(&plan, "clippy"),
        &json!([
            "soldr",
            "cargo",
            "clippy",
            "-p",
            "a",
            "-p",
            "b",
            "--features",
            "a,b",
            "--no-default-features",
            "--all-targets",
            "--target",
            host,
            "--",
            "-W",
            "clippy::all"
        ])
    );
    assert_eq!(
        command(&plan, "nextest-compile"),
        &json!([
            "soldr",
            "cargo",
            "nextest",
            "run",
            "-p",
            "a",
            "-p",
            "b",
            "--features",
            "a,b",
            "--no-default-features",
            "--all-targets",
            "--target",
            host,
            "--no-run"
        ])
    );
    assert_eq!(
        command(&plan, "nextest"),
        &json!([
            "soldr",
            "cargo",
            "nextest",
            "run",
            "-p",
            "a",
            "-p",
            "b",
            "--features",
            "a,b",
            "--no-default-features",
            "--all-targets",
            "--target",
            host,
            "--no-fail-fast",
            "--test-threads",
            "4"
        ])
    );
    assert_eq!(
        plan["scope"],
        json!({"packages": ["a", "b"], "features": ["a", "b"], "all_features": false, "no_default_features": true})
    );
}

#[test]
fn canonical_profile_implicit_host_plan_reports_the_actual_artifact_tree() {
    let plan = plan("target = 'implicit'\ndev-targets = false");
    let args = command(&plan, "nextest").as_array().unwrap();
    assert!(!args.iter().any(|arg| arg == "--target"));
    assert!(args.iter().any(|arg| arg == "--bins"));
    let domains = plan["domains"].as_array().unwrap();
    for domain in domains
        .iter()
        .filter(|domain| domain["id"] == "stable" || domain["id"] == "rustdoc")
    {
        assert!(domain["target_directory"]
            .as_str()
            .unwrap()
            .ends_with("target"));
    }
}

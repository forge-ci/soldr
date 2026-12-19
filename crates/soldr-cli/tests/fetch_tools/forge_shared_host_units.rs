//! Forge and LLVM builds share the units that generate no backend code
//! (soldr#5173).
//!
//! Build scripts and proc-macros run on the host with rustc's own backend, so
//! their output is the same under both backends. Soldr used to mark a Forge
//! build with `--cfg=soldr_forge_<digest>` in RUSTFLAGS, which changed Cargo's
//! `-C metadata` and fingerprint for every unit: switching backends rebuilt
//! (and re-keyed) the whole graph, and every plugin bump did the same. The
//! backend now reaches only the code-generating units, and Cargo still never
//! treats a unit built by one backend as fresh for the other.
//!
//! Network-touching: the pinned Forge plugin comes from the catalogue. Opt in
//! with `SOLDR_TEST_NETWORK=1 soldr cargo nextest run -p soldr-cli --test fetch_tools --run-ignored all -E 'test(/^forge_shared_host_units::/)'`.

use crate::common;
use soldr_cli::core::{CommandEnvExt as _, EnvKey};
use std::path::Path;

const CHANNEL: &str = "1.100.1";

fn enabled() -> bool {
    if EnvKey::SoldrTestNetwork.get_os().is_none() {
        eprintln!("skipping: SOLDR_TEST_NETWORK not set");
        return false;
    }
    use soldr_platform::host::facts::{arch, os, HostArch, HostOs};
    if os() != HostOs::Linux || !matches!(arch(), HostArch::X86_64 | HostArch::Aarch64) {
        eprintln!("skipping: Forge is selected by default only on GNU Linux hosts");
        return false;
    }
    true
}

/// Build with `backend` and return the crate names rustc compiled.
fn build(project: &Path, backend: &str) -> Vec<String> {
    let output = common::isolated_soldr_command()
        .args(["cargo", "build", "-v"])
        .current_dir(project)
        .env_key(EnvKey::SoldrCodegenBackend, backend)
        .env_remove_key(EnvKey::SoldrManifestDisable)
        .output()
        .expect("run soldr cargo build");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{backend} build failed:\n{stderr}");
    assert!(
        stderr.contains(&format!("codegen backend={backend}")),
        "{backend} was not selected:\n{stderr}"
    );
    stderr
        .lines()
        .filter(|line| line.contains("Running `"))
        .filter_map(|line| {
            let rest = line.split("--crate-name ").nth(1)?;
            Some(rest.split_whitespace().next()?.to_owned())
        })
        .collect()
}

#[test]
#[ignore = "network-touching; opt in with SOLDR_TEST_NETWORK=1 and --run-ignored all"]
fn switching_backends_rebuilds_only_code_generating_units() {
    if !enabled() {
        return;
    }
    let project = common::unique_temp_dir("forge-shared-host-units");
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"shared_units\"\nversion = \"0.0.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        project.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel = \"{CHANNEL}\"\nprofile = \"minimal\"\n"),
    )
    .unwrap();
    std::fs::write(
        project.join("build.rs"),
        "fn main() { println!(\"cargo:rustc-env=SHARED_UNITS=1\"); }\n",
    )
    .unwrap();
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("src").join("lib.rs"),
        "pub fn answer() -> &'static str { env!(\"SHARED_UNITS\") }\n",
    )
    .unwrap();

    let first = build(&project, "llvm");
    assert!(first.iter().any(|c| c == "build_script_build"), "{first:?}");
    assert!(first.iter().any(|c| c == "shared_units"), "{first:?}");

    let forge = build(&project, "forge");
    assert_eq!(
        forge,
        vec!["shared_units".to_string()],
        "a backend switch must rebuild the code-generating unit and reuse the build script"
    );
    assert!(
        build(&project, "forge").is_empty(),
        "a second Forge build is fresh"
    );
    assert_eq!(
        build(&project, "llvm"),
        vec!["shared_units".to_string()],
        "Cargo must never treat a Forge unit as fresh for LLVM"
    );
}

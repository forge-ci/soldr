//! Forge builds a `staticlib` with `lto = "thin"` (soldr#5174).
//!
//! Forge v0.2.2 refused `-C lto` for `staticlib`/`cdylib` crates, which made
//! consumers such as obs-rust/obs-studio pin LLVM per target. v0.2.3 compiles
//! them natively (0xtlt/forge#1450). This builds such a crate through the
//! managed front door with Forge required, so a pin that regresses to a
//! plugin without native LTO fails here instead of downstream.
//!
//! Network-touching: the pinned plugin comes from the soldr-toolchain
//! catalogue on first use. Opt in with
//! `SOLDR_TEST_NETWORK=1 soldr cargo nextest run -p soldr-cli --test fetch_tools --run-ignored all -E 'test(/^forge_staticlib_lto::/)'`.

use crate::common;
use soldr_cli::core::{CommandEnvExt as _, EnvKey};

/// Soldr's own pinned compiler; every Forge pin row covers it.
const CHANNEL: &str = "1.100.1";
const SYMBOL: &[u8] = b"soldr_forge_lto_probe";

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

#[test]
#[ignore = "network-touching; opt in with SOLDR_TEST_NETWORK=1 and --run-ignored all"]
fn forge_builds_a_thin_lto_staticlib() {
    if !enabled() {
        return;
    }
    let project = common::unique_temp_dir("forge-staticlib-lto");
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"forge_lto_probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [lib]\ncrate-type = [\"staticlib\"]\n\n[profile.release]\nlto = \"thin\"\n",
    )
    .unwrap();
    std::fs::write(
        project.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel = \"{CHANNEL}\"\nprofile = \"minimal\"\n"),
    )
    .unwrap();
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("src").join("lib.rs"),
        "#[no_mangle]\npub extern \"C\" fn soldr_forge_lto_probe(x: u32) -> u32 { (1..=x).sum() }\n",
    )
    .unwrap();

    let mut command = common::isolated_soldr_command();
    let output = command
        .args(["cargo", "build", "--release"])
        .current_dir(&project)
        .env_key(EnvKey::SoldrCodegenBackend, "forge")
        // The plugin comes from the real catalogue (see the module docs).
        .env_remove_key(EnvKey::SoldrManifestDisable)
        .output()
        .expect("run soldr cargo build --release");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "Forge staticlib LTO build failed with {}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stderr.contains("codegen backend=forge"),
        "Forge was not selected:\n{stderr}"
    );
    let archive = project
        .join("target")
        .join("release")
        .join("libforge_lto_probe.a");
    let bytes = std::fs::read(&archive)
        .unwrap_or_else(|e| panic!("read {}: {e}", archive.display()));
    assert!(
        bytes.windows(SYMBOL.len()).any(|w| w == SYMBOL),
        "{} does not export {}",
        archive.display(),
        String::from_utf8_lossy(SYMBOL)
    );
}

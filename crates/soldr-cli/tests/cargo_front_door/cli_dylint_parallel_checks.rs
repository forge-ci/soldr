//! soldr#5338: Dylint checks that share one lint-library store entry overlap.

use soldr_cli::core::{CommandEnvExt as _, EnvKey};

use crate::common::{fake_script_path, isolated_soldr_command, prepend_to_path, unique_temp_dir};
use std::fs;
use std::path::{Path, PathBuf};

fn blessed_dylint_nightly() -> &'static str {
    soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY
}

fn write_script(path: &Path, body: &str) {
    fs::write(path, body).expect("write fake tool");
    soldr_platform::fs::permissions::make_executable(path).expect("chmod fake tool");
}

fn pinned_dylint_version() -> &'static str {
    soldr_cli::fetch::known_tools::lookup_by_crate("cargo-dylint")
        .and_then(|spec| spec.pinned_version)
        .expect("cargo-dylint must have a registry pin")
}

/// One checkout declaring the lint library `one`. Every checkout made here
/// resolves to the same store entry; `source` is only in the lint's `src/`.
fn checkout(root: &Path, name: &str, source: &str) -> PathBuf {
    let project = root.join(name);
    let lint = project.join("lints/one");
    fs::create_dir_all(lint.join("src")).expect("create lint dir");
    fs::write(
        project.join("Cargo.toml"),
        "[workspace]\nmembers = [\"lints/one\"]\n[workspace.metadata.dylint]\nlibraries = [{ path = \"lints/one\" }]\n",
    )
    .expect("write workspace manifest");
    fs::write(
        lint.join("Cargo.toml"),
        "[package]\nname = \"one\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write lint manifest");
    fs::write(lint.join("src/lib.rs"), source).expect("write lint source");
    // soldr#5656: dylint_library_store_handoff validates every published cdylib
    // with `ValidatedDylintLibrary` before publishing & releasing the store lock,
    // so the fake `cargo-dylint` must copy a real ELF cdylib exporting
    // `dylint_version` (distinguished per pass via its payload bytes).
    fs::write(
        lint.join("built.so"),
        soldr_core::test_util::synthetic_elf_cdylib(true, source.as_bytes()),
    )
    .expect("write synthetic lint cdylib");
    project
}

/// Fake Cargo, cargo-dylint and rustc. The fake build publishes the lint's
/// source as the library. The fake check waits for the peer's check to start,
/// then records which library bytes `DYLINT_LIBS` names.
fn install_tools(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let tools = root.join("tools");
    fs::create_dir_all(&tools).expect("create fake tool dir");
    let cargo = fake_script_path(&tools, "cargo");
    let rustc = fake_script_path(&tools, "rustc");
    let cargo_dylint = fake_script_path(&tools, "cargo-dylint");
    write_script(
        &cargo,
        &r#"#!/bin/sh
case "$1" in
  metadata)
    printf '{"packages":[{"id":"one","name":"one","version":"0.1.0","source":null,"manifest_path":"%s/lints/one/Cargo.toml"}],"workspace_members":["one"],"workspace_default_members":["one"],"resolve":{"nodes":[{"id":"one","dependencies":[]}]},"target_directory":"%s/target","version":1,"workspace_root":"%s"}\n' "$PWD" "$PWD" "$PWD"
    ;;
  dylint) exec "@DYLINT@" "$@" ;;
  check)
    name=$(basename "$PWD")
    [ "$name" = a ] && peer=b || peer=a
    : > "@ROOT@/$name.checking"
    waited=0
    while [ ! -e "@ROOT@/$peer.checking" ] && [ "$waited" -lt 400 ]; do
      sleep 0.1
      waited=$((waited + 1))
    done
    [ -e "@ROOT@/$peer.checking" ] && echo overlap > "@ROOT@/$name.result" || echo alone > "@ROOT@/$name.result"
    library=${DYLINT_LIBS#*\"}
    cp "${library%%\"*}" "@ROOT@/$name.loaded"
    ;;
esac
"#
        .replace("@DYLINT@", &cargo_dylint.display().to_string())
        .replace("@ROOT@", &root.display().to_string()),
    );
    let dylint_version = pinned_dylint_version();
    let lint_lib = format!("libone@{}.so", blessed_dylint_nightly());
    write_script(
        &cargo_dylint,
        &r#"#!/bin/sh
case "$1 $2" in
  "dylint --version"|"--version "*) printf 'cargo-dylint @DYLINT_VERSION@\n'; exit 0 ;;
  "--help "*) exit 0 ;;
esac
release="$PWD/target/dylint/libraries/one/release"
mkdir -p "$release"
cp "$PWD/lints/one/built.so" "$release/.staged.$$"
mv "$release/.staged.$$" "$release/@LINT@"
DYLINT_LIBS="[\"$release/@LINT@\"]" cargo check --workspace
"#
        .replace("@DYLINT_VERSION@", dylint_version)
        .replace("@LINT@", &lint_lib),
    );
    write_script(
        &fake_script_path(&tools, "dylint-link"),
        "#!/bin/sh\nexit 0\n",
    );
    write_script(
        &rustc,
        r#"#!/bin/sh
if [ "${1:-}" = "-vV" ]; then
  printf 'rustc 1.89.0-nightly\nrelease: 1.89.0-nightly\ncommit-hash: 0123456789abcdef0123456789abcdef01234567\nhost: x86_64-unknown-linux-gnu\n'
fi
exit 0
"#,
    );
    (tools, cargo, rustc)
}

/// Two passes build the lint libraries one after the other, but must run
/// their checks at the same time, and each must load the library it built.
/// The lint sources differ on purpose: they are not part of the store key, so
/// the second build replaces the first pass's library in the store.
#[test]
fn checks_sharing_a_library_store_overlap_and_load_their_own_build() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-parallel-checks");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let (tools, cargo, rustc) = install_tools(&root);
    let channel = format!(
        "{}-{}",
        blessed_dylint_nightly(),
        soldr_cli::pyo3_detect::host_triple()
    );
    let driver = root.join("drivers").join(&channel).join("dylint-driver");
    fs::create_dir_all(driver.parent().expect("driver parent")).expect("create driver dir");
    let dylint_version = pinned_dylint_version();
    write_script(
        &driver,
        &format!("#!/bin/sh\nprintf 'dylint-driver {dylint_version}\\n'\n"),
    );

    let passes = ["a", "b"].map(|name| {
        let project = checkout(&root, name, &format!("// lint of {name}\n"));
        isolated_soldr_command()
            .current_dir(&project)
            .args(["--no-cache", "cargo", "dylint", "--all"])
            .env_key(EnvKey::Home, root.join("home"))
            .env_key(EnvKey::SoldrHome, root.join("soldr-home"))
            .env_key(EnvKey::SoldrCacheDir, root.join("cache"))
            .env_key(EnvKey::SoldrSharedToolsDir, "off")
            .env_key(EnvKey::SoldrAttestOffline, "1")
            .env_key(EnvKey::SoldrTestCargoBin, &cargo)
            .env_key(EnvKey::SoldrTestRustcBin, &rustc)
            .env_key(EnvKey::DylintDriverPath, root.join("drivers"))
            .env_key(EnvKey::SoldrDylintConfiguredToolchain, &channel)
            .env_key(EnvKey::SoldrDylintConfiguredRustcRelease, "1.89.0-nightly")
            .env_key(
                EnvKey::SoldrDylintConfiguredRustcCommitHash,
                "0123456789abcdef0123456789abcdef01234567",
            )
            .env_key(
                EnvKey::SoldrDylintPreparedIdentity,
                format!("{channel}|1.89.0-nightly|0123456789abcdef0123456789abcdef01234567"),
            )
            .env_key(EnvKey::SoldrTestForbidSourceBuild, "1")
            .env_key(EnvKey::SoldrAllowUnpinned, "1")
            .env_key(EnvKey::Path, prepend_to_path(&tools))
            .env_remove_key(EnvKey::ZccacheDisable)
            .env_remove_key(EnvKey::SoldrCacheEnabled)
            .env_remove_key(EnvKey::RustcWrapper)
            .env_remove_key(EnvKey::CargoTargetDir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn soldr cargo dylint")
    });
    for pass in passes {
        let output = pass.wait_with_output().expect("dylint pass");
        assert!(
            output.status.success(),
            "dylint pass failed\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let read = |name: &str| fs::read_to_string(root.join(name)).expect("read check record");
    for name in ["a", "b"] {
        assert_eq!(
            read(&format!("{name}.result")),
            "overlap\n",
            "pass {name} ran its whole check while the other pass was locked out"
        );
        let expected_lib = soldr_core::test_util::synthetic_elf_cdylib(
            true,
            format!("// lint of {name}\n").as_bytes(),
        );
        assert_eq!(
            fs::read(root.join(format!("{name}.loaded"))).expect("read loaded library"),
            expected_lib,
            "pass {name} loaded a library another pass built"
        );
    }
}

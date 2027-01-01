use crate::common;
use soldr_cli::core::CommandEnvExt as _;

use crate::common::{fake_script_path, isolated_soldr_command, prepend_to_path, unique_temp_dir};
use std::fs;
use std::path::{Path, PathBuf};

fn write_script(path: &Path, body: String) {
    fs::write(path, body).expect("write fake tool");
    soldr_platform::fs::permissions::make_executable(path).expect("chmod fake tool");
}

fn pinned_dylint_version() -> &'static str {
    soldr_cli::fetch::known_tools::lookup_by_crate("cargo-dylint")
        .and_then(|spec| spec.pinned_version)
        .expect("cargo-dylint must have a registry pin")
}

fn blessed_dylint_nightly() -> &'static str {
    soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY
}

fn install_dylint_toolchain(root: &Path, nightly: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let tools = root.join("tools");
    fs::create_dir_all(&tools).expect("create fake tool dir");
    let log = root.join("tool.log");
    let cargo = fake_script_path(&tools, "cargo");
    let rustc = fake_script_path(&tools, "rustc");
    let zccache = fake_script_path(&tools, "zccache");
    let cargo_dylint = fake_script_path(&tools, "cargo-dylint");
    let dylint_link = fake_script_path(&tools, "dylint-link");
    let dylint_driver = fake_script_path(&tools, "dylint-driver");

    write_script(
        &cargo,
        format!(
            r#"#!/bin/sh
echo "cargo argv=$* wrapper=${{RUSTC_WRAPPER:-}}" >> "{log}"
if [ "$1" = "metadata" ]; then
  printf '{{"packages":[],"workspace_members":[],"workspace_default_members":[],"resolve":null,"target_directory":"target","version":1,"workspace_root":"."}}\n'
  exit 0
fi
exec "{cargo_dylint}" "$@"
"#,
            log = log.display(),
            cargo_dylint = cargo_dylint.display(),
        ),
    );
    let dylint_version = pinned_dylint_version();
    write_script(
        &cargo_dylint,
        format!(
            r#"#!/bin/sh
echo "cargo-dylint argv=$* wrapper=${{RUSTC_WRAPPER:-}}" >> "{log}"
if [ "${{1:-}}" = "dylint" ] && [ "${{2:-}}" = "--version" ]; then
  printf 'cargo-dylint {dylint_version}\n'
  exit 0
fi
case "${{1:-}}" in
  --version) printf 'cargo-dylint {dylint_version}\n'; exit 0 ;;
  --help) exit 0 ;;
esac
echo "dylint-env home=${{DYLINT_HOME:-<unset>}} path=${{DYLINT_DRIVER_PATH:-<unset>}}" >> "{log}"
echo "cargo-dylint pair wrapper=${{RUSTC_WRAPPER:-<unset>}} mirror=${{SOLDR_EFFECTIVE_RUSTC_WRAPPER:-<unset>}}" >> "{log}"
case "${{RUSTC_WRAPPER:-}}" in
  /*/soldr-dylint) ;;
  *) echo "RUSTC_WRAPPER is not an absolute soldr-dylint path: ${{RUSTC_WRAPPER:-}}" >&2; exit 91 ;;
esac
if [ "${{DYLINT_TEST_FAIL:-0}}" != "1" ]; then
  "$RUSTC_WRAPPER" "$RUSTC" --crate-name dylint_direct --emit link direct.rs || exit $?
fi
RUSTC_WORKSPACE_WRAPPER="{driver}" \
  "$RUSTC_WRAPPER" "{driver}" "$RUSTC" --crate-name dylint_nested --emit link nested.rs
"#,
            log = log.display(),
            driver = dylint_driver.display(),
            dylint_version = dylint_version,
        ),
    );
    write_script(
        &zccache,
        format!(
            r#"#!/bin/sh
echo "zccache compiler=$1 argv=$*" >> "{log}"
compiler="$1"
shift
exec "$compiler" "$@"
"#,
            log = log.display(),
        ),
    );
    write_script(&dylint_link, "#!/bin/sh\nexit 0\n".to_string());
    write_script(
        &dylint_driver,
        format!(
            r#"#!/bin/sh
echo "dylint-driver argv=$*" >> "{log}"
compiler="$1"
shift
exec "$compiler" "$@"
"#,
            log = log.display(),
        ),
    );
    write_script(
        &rustc,
        format!(
            r#"#!/bin/sh
echo "rustc argv=$*" >> "{log}"
if [ "${{1:-}}" = "-vV" ]; then
  printf 'rustc 1.89.0-nightly\nrelease: 1.89.0-nightly\ncommit-hash: 0123456789abcdef0123456789abcdef01234567\nhost: x86_64-unknown-linux-gnu\n'
  exit 0
fi
if [ "${{DYLINT_TEST_FAIL:-0}}" = "1" ]; then
  echo "dylint nested diagnostic on stdout"
  echo "dylint nested diagnostic on stderr" >&2
  exit 7
fi
echo "dylint compile diagnostic on stdout"
echo "dylint compile diagnostic on stderr" >&2
output_path=
crate_name=rust_out
emit_link=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) shift; output_path=$1 ;;
    --crate-name) shift; crate_name=$1 ;;
    --emit) shift; case "$1" in *link*) emit_link=1 ;; esac ;;
  esac
  shift
done
if [ -z "$output_path" ] && [ "$emit_link" = "1" ]; then
  output_path=$crate_name
fi
if [ -n "$output_path" ]; then
  mkdir -p "$(dirname "$output_path")"
  : > "$output_path"
fi
"#,
            log = log.display(),
        ),
    );

    let driver_root = root.join("drivers");
    let driver_channel = format!("{nightly}-{}", soldr_cli::pyo3_detect::host_triple());
    let prebuilt_driver = driver_root.join(driver_channel).join("dylint-driver");
    fs::create_dir_all(prebuilt_driver.parent().expect("driver parent"))
        .expect("create prebuilt driver dir");
    write_script(
        &prebuilt_driver,
        format!("#!/bin/sh\nprintf 'dylint-driver {dylint_version}\\n'\n"),
    );

    (cargo, rustc, zccache, driver_root)
}

fn dylint_command(root: &Path) -> std::process::Command {
    dylint_command_for_channel(root, blessed_dylint_nightly())
}

fn dylint_command_for_channel(root: &Path, nightly: &str) -> std::process::Command {
    let (cargo, rustc, _zccache, driver_root) = install_dylint_toolchain(root, nightly);
    let channel = format!("{nightly}-{}", soldr_cli::pyo3_detect::host_triple());
    let identity = format!("{channel}|1.89.0-nightly|0123456789abcdef0123456789abcdef01234567");
    let mut command = isolated_soldr_command();
    command
        .current_dir(root)
        .env_key(
            soldr_cli::core::EnvKey::Path,
            prepend_to_path(&root.join("tools")),
        )
        .env_key(soldr_cli::core::EnvKey::Home, root.join("home"))
        .env_key(soldr_cli::core::EnvKey::Userprofile, root.join("home"))
        .env_key(soldr_cli::core::EnvKey::SoldrHome, root.join("soldr-home"))
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root.join("cache"))
        .env_key(soldr_cli::core::EnvKey::SoldrSharedToolsDir, "off")
        // Block live tool downloads so a stale fake cargo-dylint version fails
        // loudly and immediately instead of fetching from the network (soldr#5394).
        .env_key(soldr_cli::core::EnvKey::SoldrAttestOffline, "1")
        .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, cargo)
        .env_key(soldr_cli::core::EnvKey::SoldrTestRustcBin, rustc)
        .env_key(soldr_cli::core::EnvKey::DylintDriverPath, driver_root)
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredToolchain,
            channel,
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
            identity,
        )
        // Dylint containment tripwire (soldr#2436): any surviving implicit
        // source-build path fails with a distinctive message instead of
        // silently compiling.
        .env_key(soldr_cli::core::EnvKey::SoldrTestForbidSourceBuild, "1");
    command
}

fn install_conflicting_rustup(root: &Path) -> PathBuf {
    let tools = root.join("tools");
    fs::create_dir_all(&tools).expect("create fake tool dir");
    let rustup = fake_script_path(&tools, "rustup");
    let rustc = fake_script_path(&tools, "rustc");
    let log = root.join("tool.log");
    write_script(
        &rustup,
        format!(
            r#"#!/bin/sh
echo "rustup argv=$*" >> "{log}"
case "${{1:-}}" in
  which) printf '%s\n' "{rustc}"; exit 0 ;;
  toolchain)
    case "${{2:-}}" in
      install)
        channel="${{3:-}}"
        if [ "${{4:-}}" != "--profile" ] || [ "${{5:-}}" != "minimal" ] || [ "${{6:-}}" != "--no-self-update" ]; then
          echo "unexpected fake rustup install invocation: $*" >&2
          exit 87
        fi
        toolchain_dir="$RUSTUP_HOME/toolchains/$channel"
        mkdir -p "$toolchain_dir/bin" "$toolchain_dir/lib/rustlib"
        : > "$toolchain_dir/bin/rustc"
        : > "$toolchain_dir/lib/rustlib/multirust-channel-manifest.toml"
        mkdir -p "$toolchain_dir/lib/rustlib/{host}/lib"
        printf '%s\n' "rustc-dev-{host}" > "$toolchain_dir/lib/rustlib/components"
        : > "$toolchain_dir/lib/rustlib/{host}/lib/libcore-0123456789abcdef.rlib"
        : > "$toolchain_dir/lib/rustlib/{host}/lib/libstd-0123456789abcdef.rlib"
        : > "$toolchain_dir/lib/rustlib/{host}/lib/librustc_data_structures-0123456789abcdef.rmeta"
        : > "$toolchain_dir/lib/rustlib/{host}/lib/librustc_driver-0123456789abcdef.so"
        exit 0
        ;;
    esac
    ;;
  component)
    case "${{2:-}}" in
      list) printf '%s\n' 'rustc-dev-x86_64-unknown-linux-gnu'; exit 0 ;;
      add)
        echo "error: failed to install component: 'rust-src', detected conflict: 'library/.cargo/config.toml'" >&2
        exit 101
        ;;
    esac
    ;;
esac
echo "unexpected fake rustup invocation: $*" >&2
exit 87
"#,
            log = log.display(),
            rustc = rustc.display(),
            host = soldr_cli::pyo3_detect::host_triple(),
        ),
    );
    rustup
}

#[test]
fn dylint_front_door_preserves_direct_and_nested_compiler_chains() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-wrapper-success");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let output = dylint_command(&root)
        .args(["cargo", "dylint", "--all"])
        .output()
        .expect("run soldr cargo dylint");

    assert!(
        output.status.success(),
        "soldr cargo dylint failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let log = fs::read_to_string(root.join("tool.log")).expect("read fake tool log");
    assert!(
        log.contains("cargo-dylint argv=dylint --all"),
        "logical cargo-dylint argv was not preserved: {log}"
    );
    assert!(
        log.lines().any(|line| line.contains("cargo-dylint")
            && line.contains("wrapper=/")
            && line.contains("/soldr-dylint")),
        "cargo-dylint did not receive an absolute dedicated wrapper: {log}"
    );
    assert!(
        log.contains("dylint-driver argv=") && log.contains("dylint_nested"),
        "Dylint driver was not executed with the nested rustc invocation: {log}"
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("dylint compile diagnostic on stdout")
            && String::from_utf8_lossy(&output.stderr)
                .contains("dylint compile diagnostic on stderr"),
        "successful compiler diagnostics were not replayed"
    );
}

/// soldr#2634: the dylint branch re-points `RUSTC_WRAPPER` at the dedicated
/// `soldr-dylint` shim AFTER the cache plan already stamped the rustc shim
/// into the soldr#2545 effective-wrapper mirror. If only `RUSTC_WRAPPER`
/// moves, every nested front-door re-entry under cargo-dylint (its `cargo
/// metadata` probe first) fails the drift guard — and cargo-dylint swallows
/// that as "No libraries were found", exiting 0 having linted nothing.
#[test]
fn dylint_wrapper_shim_keeps_the_effective_mirror_paired() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-wrapper-mirror");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let output = dylint_command(&root)
        .args(["cargo", "dylint", "--all"])
        .output()
        .expect("run soldr cargo dylint");

    assert!(
        output.status.success(),
        "soldr cargo dylint failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let log = fs::read_to_string(root.join("tool.log")).expect("read fake tool log");
    let pairs: Vec<&str> = log
        .lines()
        .filter(|line| line.starts_with("cargo-dylint pair "))
        .collect();
    assert!(
        !pairs.is_empty(),
        "no wrapper/mirror pair line in fake tool log: {log}"
    );
    for pair in pairs {
        let field = |name: &str| {
            pair.split_whitespace()
                .find_map(|token| token.strip_prefix(name))
                .unwrap_or_else(|| panic!("no `{name}` field in pair line: {pair}"))
        };
        let wrapper = field("wrapper=");
        let mirror = field("mirror=");
        assert!(
            wrapper.ends_with("soldr-dylint"),
            "cargo-dylint did not receive the dedicated wrapper shim: {pair}"
        );
        assert_eq!(
            wrapper, mirror,
            "the soldr#2545 effective-wrapper mirror must move together with \
             RUSTC_WRAPPER when the dylint shim is applied: {pair}"
        );
    }
}

#[test]
fn dylint_front_door_preserves_failing_nested_diagnostics_and_exit() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-wrapper-failure");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let output = dylint_command(&root)
        .args(["dylint", "--all"])
        .env_key(soldr_cli::core::EnvKey::DylintTestFail, "1")
        .output()
        .expect("run failing soldr dylint");

    assert_eq!(output.status.code(), Some(7));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("dylint nested diagnostic on stdout"),
        "failing stdout diagnostic was not replayed"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("dylint nested diagnostic on stderr"),
        "failing stderr diagnostic was not replayed"
    );
    let log = fs::read_to_string(root.join("tool.log")).expect("read fake tool log");
    assert!(
        log.contains("cargo-dylint argv=dylint --all")
            && log.contains("dylint-driver argv=")
            && log.contains("dylint_nested"),
        "top-level soldr dylint did not preserve the nested failure chain: {log}"
    );
}

/// soldr#2947: rustup itself can fail a required Dylint component add with a
/// conflict. Its live stderr is the evidence for the narrowly conditional
/// reset instruction; Soldr must not auto-uninstall a user toolchain or append
/// the generic "Soldr fault" annotation.
#[test]
fn dylint_component_conflict_preserves_rustup_stderr_and_names_reset() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-component-conflict");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let channel = format!(
        "{}-{}",
        blessed_dylint_nightly(),
        soldr_cli::pyo3_detect::host_triple()
    );
    let rustup = install_conflicting_rustup(&root);
    let rustup_home = root.join("rustup-home");
    let output = dylint_command(&root)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrDylintPreparedIdentity)
        .env_key(soldr_cli::core::EnvKey::SoldrTestRustupBin, rustup)
        .env_key(soldr_cli::core::EnvKey::RustupHome, &rustup_home)
        .args(["dylint", "--all"])
        .output()
        .expect("run soldr dylint with a conflicting rustup component");

    // The command surface retains its established error exit, while the
    // rustup child status is preserved in the Dylint diagnostic below.
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("detected conflict"),
        "live rustup stderr was not relayed: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "rustup failed to add rust-src to {channel} (exit 101)"
        )),
        "rustup's exit status was not preserved: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "If rustup output above says `detected conflict`, run `soldr rustup toolchain uninstall {channel}` then rerun `soldr dylint`."
        )),
        "missing exact conflict remedy: {stderr}"
    );
    assert!(
        !stderr.contains("this is a fault in soldr itself"),
        "a child-explained rustup failure must not be annotated as a Soldr fault: {stderr}"
    );
    let log = fs::read_to_string(root.join("tool.log")).expect("read fake tool log");
    assert!(
        log.contains(&format!(
            "rustup argv=toolchain install {channel} --profile minimal --no-self-update"
        )),
        "the cold Dylint path must install the qualified nightly before adding components: {log}"
    );
    assert!(
        log.contains("rustup argv=component add --toolchain") && log.contains(" rust-src"),
        "the required rust-src add did not reach fake rustup: {log}"
    );
    assert!(
        !log.contains("toolchain uninstall"),
        "Soldr must only instruct the operator; it must not uninstall automatically: {log}"
    );
}

/// soldr#6026: a soldr pinned to another Dylint used to overwrite the driver
/// its caller shares with other tools.
#[test]
fn mismatched_caller_driver_is_left_alone_and_soldrs_own_is_used() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-foreign-driver");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let mut command = dylint_command(&root);
    let nightly = blessed_dylint_nightly();
    let channel = format!("{nightly}-{}", soldr_cli::pyo3_detect::host_triple());
    let caller = root.join("drivers").join(&channel);
    let foreign = "#!/bin/sh\nprintf 'dylint-driver 6.6.0\\n'\n";
    write_script(&caller.join("dylint-driver"), foreign.to_string());
    // A local tool store serves soldr's own driver without the network.
    let version = pinned_dylint_version();
    let store = root.join("store");
    let stored = store.join(format!("dylint-driver-{version}-{nightly}"));
    fs::create_dir_all(&stored).expect("create tool store");
    write_script(
        &stored.join("dylint-driver"),
        format!("#!/bin/sh\nprintf 'dylint-driver {version}\\n'\n"),
    );
    command
        .env_key(soldr_cli::core::EnvKey::SoldrToolchainLower, &store)
        .env_key(soldr_cli::core::EnvKey::SoldrManifestDisable, "1");

    let output = command
        .args(["cargo", "dylint", "--all"])
        .output()
        .expect("run soldr cargo dylint");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        fs::read_to_string(caller.join("dylint-driver")).expect("read caller driver"),
        foreign,
        "the caller's driver was replaced"
    );
    let names: Vec<_> = fs::read_dir(&caller)
        .expect("list caller directory")
        .map(|entry| entry.expect("caller entry").file_name())
        .collect();
    assert_eq!(names, ["dylint-driver"], "nothing may be added either");
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("leaving it unchanged").count(),
        1,
        "soldr must say once which driver it uses: {stderr}"
    );
    let log = fs::read_to_string(root.join("tool.log")).expect("read fake tool log");
    let home = root
        .join("cache/dylint/homes")
        .join(format!("v{version}"))
        .display()
        .to_string();
    assert!(
        log.contains(&format!("dylint-env home={home} path=<unset>")),
        "cargo-dylint must get soldr's own home: {log}"
    );
}

#[test]
fn missing_prebuilt_driver_fails_before_cargo_dylint_launch() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-missing-prebuilt");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    // Exercise a missing driver for a published channel. An unpublished
    // nightly triggers the separate clud pin check before this refusal.
    let mut command =
        dylint_command_for_channel(&root, soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY);
    fs::remove_dir_all(root.join("drivers")).expect("remove prebuilt driver fixture");
    // soldr#3163: with the prebuilt driver gone, soldr asks the toolchain
    // catalogue for one before refusing. Left enabled, this test downloaded
    // the real catalogue, and ran out the full 45 s retry budget against an
    // unreachable one. The behaviour under test is the refusal when no driver
    // is available, so keep the catalogue out of it.
    command.env_key(soldr_cli::core::EnvKey::SoldrManifestDisable, "1");
    // soldr#3163: the same path also runs `rustup component add rustc-dev` and
    // `llvm-tools-preview` for the fixture's nightly. The fixture fakes cargo,
    // rustc and the driver but not rustup, so on any host without that exact
    // nightly (every CI runner) the real rustup installed it: ~1.6 GB, 28-39 s
    // on every gate, 58 s locally with only that toolchain removed. A fake
    // rustup keeps the test on the refusal it asserts.
    let fake_rustup = root.join("tools").join("rustup");
    write_script(
        &fake_rustup,
        format!(
            "#!/bin/sh\necho \"rustup argv=$*\" >> \"{}\"\nexit 0\n",
            root.join("tool.log").display()
        ),
    );
    command.env_key(soldr_cli::core::EnvKey::SoldrTestRustupBin, &fake_rustup);
    // Isolate RUSTUP_HOME so fallback driver compilation cannot discover a
    // real host nightly toolchain and build dylint-driver from source.
    command.env_key(soldr_cli::core::EnvKey::RustupHome, root.join("rustup"));

    // Under default StrictBlessed (POL-TOOLCHAIN-STRICT-Q1-2027, soldr#5469),
    // a missing prebuilt driver fails fast with the conformance diagnostic
    // before cargo-dylint launches.
    let strict_output = command
        .args(["dylint", "--all"])
        .output()
        .expect("run soldr dylint without a prebuilt driver (strict)");
    assert_eq!(strict_output.status.code(), Some(1));
    let strict_stderr = String::from_utf8_lossy(&strict_output.stderr);
    assert!(
        strict_stderr.contains("POL-TOOLCHAIN-STRICT-Q1-2027"),
        "expected strict conformance refusal when prebuilt driver is absent: {strict_stderr}"
    );
    let strict_log = fs::read_to_string(root.join("tool.log")).unwrap_or_default();
    let strict_lint_launch = strict_log.lines().any(|line| {
        line.starts_with("cargo-dylint argv=dylint ")
            && !line.starts_with("cargo-dylint argv=dylint --version ")
    });
    assert!(
        !strict_lint_launch,
        "cargo-dylint lint execution must not launch under strict conformance refusal: {strict_log}"
    );

    // Opt out via soldr.toml to exercise the Tier 2/3 missing-driver refusal
    // path while still forbidding cargo-dylint execution.
    fs::write(
        root.join("soldr.toml"),
        "[toolchain]\nconformance = \"allow-unblessed\"\n",
    )
    .expect("write soldr.toml allow-unblessed opt-out");

    let output = command
        .output()
        .expect("run soldr dylint without a prebuilt driver");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    // soldr#2945: the message no longer blames the host or the Dylint
    // version. It could not: 6.0.3 publishes a driver for all eight supported
    // triples, and the real cause was soldr asking for a *nightly* nobody has
    // ever built one for. The driver identity is what is missing, so that is
    // what the assertion pins.
    assert!(
        stderr.contains("no usable Dylint driver for"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("Corrective action:"),
        "unexpected stderr: {stderr}"
    );
    let log = fs::read_to_string(root.join("tool.log")).unwrap_or_default();
    let lint_launch = log.lines().any(|line| {
        line.starts_with("cargo-dylint argv=dylint ")
            && !line.starts_with("cargo-dylint argv=dylint --version ")
    });
    assert!(
        !lint_launch,
        "cargo-dylint lint execution must not launch when its driver is absent: {log}"
    );
}

/// A driver whose version probe hangs must be killed and reaped within the
/// probe's deadline and its one retry — bounded failure, no orphaned child,
/// no compiler process spawned (soldr#2436, soldr#5394).
///
/// The fake `cargo-dylint` on `PATH` reports the pinned version and network
/// downloads are disabled, so the whole command completes in seconds without
/// touching the network.
#[test]
fn hanging_driver_probe_is_killed_and_reaped() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-hang-probe");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let mut command = dylint_command(&root);
    // 1 s, then the 2 s retry, keeps the bounded-failure check fast.
    command
        .env_key(soldr_cli::core::EnvKey::SoldrDylintProbeTimeoutSecs, "1")
        .env_key(soldr_cli::core::EnvKey::RustupHome, root.join("rustup"))
        .env_key(soldr_cli::core::EnvKey::SoldrManifestDisable, "1");
    let channel = format!(
        "{}-{}",
        blessed_dylint_nightly(),
        soldr_cli::pyo3_detect::host_triple()
    );
    let hung_driver = root.join("drivers").join(channel).join("dylint-driver");
    // `exec` keeps the driver a single process, so its recorded pid is the one
    // the probe has to kill.
    let started_pids = root.join("driver.pids");
    write_script(
        &hung_driver,
        format!(
            "#!/bin/sh\necho $$ >> \"{}\"\nexec sleep 600\n",
            started_pids.display()
        ),
    );

    command.args(["dylint", "--all"]);
    let output = soldr_platform::wait::output_for(&mut command, std::time::Duration::from_secs(60))
        .expect("soldr dylint must not wait for its hanging driver");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("ignoring cargo-dylint"),
        "fake cargo-dylint on PATH must match the known_tools pin without triggering a download: {stderr}"
    );
    assert!(
        !root.join("soldr-home").exists(),
        "no tool downloads may land under soldr-home during the fake-PATH probe"
    );
    let cache_bin_entries: Vec<_> = fs::read_dir(root.join("cache").join("bin"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        cache_bin_entries.is_empty(),
        "no tool downloads may land under cache/bin during the fake-PATH probe: {cache_bin_entries:?}"
    );
    // The pid file was last written when the retry's driver started. 1 s plus
    // the 2 s retry; 30 s leaves a 10x scheduler margin.
    let since_last_start = fs::metadata(&started_pids)
        .and_then(|meta| meta.modified())
        .expect("the probe must start the driver")
        .elapsed()
        .unwrap_or_default();

    assert_eq!(output.status.code(), Some(1));
    assert!(
        since_last_start < std::time::Duration::from_secs(30),
        "hanging probe must fail bounded, took {since_last_start:?} after the driver started"
    );
    assert!(
        stderr.contains("version probe exceeded the 1-second deadline and the 2-second retry"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        !stderr.contains("test tripwire"),
        "the source-build chokepoint must not be reached: {stderr}"
    );

    // Reap check (Linux): no driver process may survive, not even as a zombie.
    // /proc lookup, runtime-branched — no cfg.
    let pids = fs::read_to_string(&started_pids).expect("driver pids");
    let survivors: Vec<&str> = pids
        .lines()
        .filter(|pid| std::path::Path::new("/proc").join(pid).exists())
        .collect();
    assert!(
        survivors.is_empty(),
        "hung driver processes must be killed and reaped: {survivors:?}"
    );
}

/// An inherited Dylint scope is trusted — a recursive invocation whose parent
/// already established the scope must NOT re-run the driver preflight (its
/// parent owns that verdict), while the entrypoint case without a driver stays
/// a hard failure (covered by
/// `missing_prebuilt_driver_fails_before_cargo_dylint_launch` above; soldr#2436).
#[test]
fn inherited_dylint_scope_skips_the_driver_preflight() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-inherited-scope");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let mut command = dylint_command(&root);
    fs::remove_dir_all(root.join("drivers")).expect("remove prebuilt driver fixture");
    let channel = format!(
        "{}-{}",
        blessed_dylint_nightly(),
        soldr_cli::pyo3_detect::host_triple()
    );

    let output = command
        .env_key(soldr_cli::core::EnvKey::SoldrDylintToolchain, channel)
        .args(["cargo", "dylint", "--all"])
        .output()
        .expect("run recursive soldr cargo dylint with inherited scope");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("is not built for this machine"),
        "inherited scope must not re-run the driver preflight: {stderr}"
    );
    assert!(
        !stderr.contains("test tripwire"),
        "inherited scope must not reach a source-build chokepoint: {stderr}"
    );
    assert!(
        output.status.success(),
        "inherited-scope invocation failed\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&output.stdout),
    );
}

/// One successful fake-tool dylint run must leave the prepared marker behind
/// so the second run takes the warm path (cached identity, no catalogue fetch;
/// soldr#2436).
#[test]
fn dylint_run_writes_the_prepared_marker_for_the_warm_path() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-wrapper-marker");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let output = dylint_command(&root)
        .args(["cargo", "dylint", "--all"])
        .output()
        .expect("run soldr cargo dylint");
    assert!(
        output.status.success(),
        "soldr cargo dylint failed\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // SoldrPaths roots at SOLDR_CACHE_DIR (= <root>/cache in this harness);
    // prepare_resolved derives the marker name from the configured release
    // (1.89.0-nightly -> "1.89").
    let marker = root
        .join("cache")
        .join("dylint")
        .join("prepared")
        .join("v1")
        .join("1.89.identity");
    assert!(
        marker.is_file(),
        "the prepared marker must exist after a successful dylint run \
         (looked at {}); without it every run repeats the cold catalogue \
         fetch + verification",
        marker.display()
    );
}

/// soldr#2634 finding 3: a shim whose dispatch fails prints its own
/// diagnostic and exits non-zero. The soldr#2024 exit annotation must NOT
/// follow it — "soldr emitted no diagnostic" directly under a printed
/// diagnostic turns a clear error into a self-contradictory one.
#[test]
fn shim_dispatch_failure_is_not_annotated_as_silent() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-shim-spoke");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let shim = root.join("soldr-dylint");
    std::fs::hard_link(common::soldr_bin(), &shim)
        .or_else(|_| std::fs::copy(common::soldr_bin(), &shim).map(|_| ()))
        .expect("materialize soldr-dylint shim name");
    soldr_platform::fs::permissions::make_executable(&shim).expect("chmod shim");

    let mut command = std::process::Command::new(&shim);
    common::scrub_outer_soldr_env(&mut command);
    // No broker, no session env, no daemon: dispatch must fail.
    command
        .arg("/no/such/rustc")
        .arg("--crate-name")
        .arg("probe")
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root.join("cache"))
        .env_key(soldr_cli::core::EnvKey::Home, root.join("home"))
        .env_key(soldr_cli::core::EnvKey::Userprofile, root.join("home"));
    let output = command.output().expect("run soldr-dylint shim");

    assert!(
        !output.status.success(),
        "dispatch against a nonexistent rustc with no route must fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("wrapper dispatch failed"),
        "the shim must explain its failure: {stderr}"
    );
    assert!(
        !stderr.contains("soldr emitted no diagnostic"),
        "the soldr#2024 silent-exit annotation must not contradict the \
         diagnostic printed right above it: {stderr}"
    );
}

fn install_nested_no_cache_tools(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let tools = root.join("tools");
    fs::create_dir_all(&tools).expect("create fake tool dir");
    let log = root.join("tool.log");
    let cargo = fake_script_path(&tools, "cargo");
    let rustc = fake_script_path(&tools, "rustc");
    let cargo_dylint = fake_script_path(&tools, "cargo-dylint");
    let dylint_link = fake_script_path(&tools, "dylint-link");

    write_script(
        &cargo,
        format!(
            r#"#!/bin/sh
echo "cargo argv=$* cache=${{SOLDR_CACHE_ENABLED:-<unset>}} wrapper=${{RUSTC_WRAPPER:-<unset>}}" >> "{log}"
if [ "$1" = "metadata" ]; then
  printf '{{"packages":[],"workspace_members":[],"workspace_default_members":[],"resolve":null,"target_directory":"target","version":1,"workspace_root":"."}}\n'
  exit 0
fi
if [ "$1" = "dylint" ]; then
  exec "{cargo_dylint}" "$@"
fi
exit 0
"#,
            log = log.display(),
            cargo_dylint = cargo_dylint.display(),
        ),
    );
    let dylint_version = pinned_dylint_version();
    write_script(
        &cargo_dylint,
        format!(
            r#"#!/bin/sh
echo "cargo-dylint argv=$* cache=${{SOLDR_CACHE_ENABLED:-<unset>}} wrapper=${{RUSTC_WRAPPER:-<unset>}}" >> "{log}"
if [ "${{1:-}}" = "dylint" ] && [ "${{2:-}}" = "--version" ]; then
  printf 'cargo-dylint {dylint_version}\n'
  exit 0
fi
case "${{1:-}}" in
  --version) printf 'cargo-dylint {dylint_version}\n'; exit 0 ;;
  --help) exit 0 ;;
esac
cargo check --workspace
"#,
            log = log.display(),
            dylint_version = dylint_version,
        ),
    );
    write_script(&dylint_link, "#!/bin/sh\nexit 0\n".to_string());
    write_script(
        &rustc,
        r#"#!/bin/sh
if [ "${1:-}" = "-vV" ]; then
  printf 'rustc 1.89.0-nightly\nrelease: 1.89.0-nightly\ncommit-hash: 0123456789abcdef0123456789abcdef01234567\nhost: x86_64-unknown-linux-gnu\n'
  exit 0
fi
exit 0
"#
        .to_string(),
    );
    (tools, cargo, rustc, log)
}

/// soldr#4447: `soldr --no-cache cargo dylint ...` sets `SOLDR_CACHE_ENABLED=0`
/// on `cargo-dylint`. When `cargo-dylint` invokes nested `cargo` through the
/// Dylint child shim dir (without `--no-cache` on argv and without
/// `ZCCACHE_DISABLE`), the nested Cargo front door must preserve
/// `SOLDR_CACHE_ENABLED=0` and must NOT re-enable the cache or inject
/// `soldr-dylint` as `RUSTC_WRAPPER`.
#[test]
fn nested_dylint_cargo_preserves_explicit_no_cache() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    let root = unique_temp_dir("dylint-nested-no-cache");
    let _broker = crate::common::BrokerHomeGuard::new(&root.join("cache"), &root.join("home"));
    let (tools, cargo, rustc, log) = install_nested_no_cache_tools(&root);

    let project = root.join("project");
    fs::create_dir_all(&project).expect("create project dir");
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");

    let channel = format!(
        "{}-{}",
        blessed_dylint_nightly(),
        soldr_cli::pyo3_detect::host_triple()
    );
    let identity = format!("{channel}|1.89.0-nightly|0123456789abcdef0123456789abcdef01234567");
    let driver_root = root.join("drivers");
    let prebuilt_driver = driver_root.join(&channel).join("dylint-driver");
    fs::create_dir_all(prebuilt_driver.parent().expect("driver parent"))
        .expect("create prebuilt driver dir");
    let dylint_version = pinned_dylint_version();
    write_script(
        &prebuilt_driver,
        format!("#!/bin/sh\nprintf 'dylint-driver {dylint_version}\\n'\n"),
    );

    let output = isolated_soldr_command()
        .current_dir(&project)
        .args(["--no-cache", "cargo", "dylint", "--all"])
        .env_key(soldr_cli::core::EnvKey::Home, root.join("home"))
        .env_key(soldr_cli::core::EnvKey::Userprofile, root.join("home"))
        .env_key(soldr_cli::core::EnvKey::SoldrHome, root.join("soldr-home"))
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root.join("cache"))
        .env_key(soldr_cli::core::EnvKey::SoldrSharedToolsDir, "off")
        .env_key(soldr_cli::core::EnvKey::SoldrAttestOffline, "1")
        .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, &cargo)
        .env_key(soldr_cli::core::EnvKey::SoldrTestRustcBin, &rustc)
        .env_key(soldr_cli::core::EnvKey::DylintDriverPath, &driver_root)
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
            &identity,
        )
        .env_key(soldr_cli::core::EnvKey::SoldrTestForbidSourceBuild, "1")
        .env_key(soldr_cli::core::EnvKey::SoldrAllowUnpinned, "1")
        .env_key(soldr_cli::core::EnvKey::Path, prepend_to_path(&tools))
        .env_remove_key(soldr_cli::core::EnvKey::ZccacheDisable)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrCacheEnabled)
        .env_remove_key(soldr_cli::core::EnvKey::RustcWrapper)
        .output()
        .expect("run soldr --no-cache cargo dylint");

    assert!(
        output.status.success(),
        "soldr --no-cache cargo dylint failed\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let trace = fs::read_to_string(&log).expect("read tool.log");
    let nested_line = trace
        .lines()
        .find(|line| line.starts_with("cargo argv=check"))
        .unwrap_or_else(|| panic!("expected nested cargo check invocation in log:\n{trace}"));
    assert!(
        nested_line.contains("cache=0"),
        "nested Dylint Cargo must keep SOLDR_CACHE_ENABLED=0, got:\n{trace}"
    );
    assert!(
        nested_line.contains("wrapper=<unset>"),
        "nested Dylint Cargo must not inject soldr-dylint RUSTC_WRAPPER under --no-cache, got:\n{trace}"
    );
}

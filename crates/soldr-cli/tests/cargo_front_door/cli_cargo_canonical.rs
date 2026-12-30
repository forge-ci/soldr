//! Canonical Cargo policy runs before the compiling child (soldr#4195).
use crate::common::*;
use soldr_cli::core::CommandEnvExt as _;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

// Explicit-host builds prepare the target before reaching our fake Cargo.
// Seed the same sealed offline layout as the wheel fixtures.
fn seed_host_bundle(root: &std::path::Path, host: &str) {
    use soldr_cli::fetch::gnu_linux_toolchain::{
        GnuLinuxToolchainTarget, GNU_LINUX_TOOLCHAIN_VERSION,
    };
    let Some(target) = GnuLinuxToolchainTarget::for_triple(host) else {
        return;
    };
    let bundle = root
        .join("soldr-cache/bin/syslib/gnu-linux-toolchain")
        .join(GNU_LINUX_TOOLCHAIN_VERSION)
        .join(target.slug());
    let prefix = target.compiler_prefix();
    let package = bundle.join("package");
    let bin = package.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for dir in ["include", "lib"] {
        fs::create_dir_all(package.join(prefix).join("sysroot/usr").join(dir)).unwrap();
    }
    for tool in ["gcc", "g++", "ar", "ranlib", "ld", "readelf"] {
        write_fake_script(&bin.join(format!("{prefix}-{tool}")), "#!/bin/sh\nexit 0\n");
    }
    soldr_cli::fetch::syslib_common::seal_gnu_linux_bundle(&bundle).unwrap();
}

struct Fixture {
    root: PathBuf,
    log: PathBuf,
    command: Command,
}

impl Fixture {
    fn new(enforce: &str, unify: &str, channel: &str) -> Self {
        let root = unique_temp_dir("canonical-profile");
        for name in ["a", "b"] {
            let member = root.join(name);
            fs::create_dir_all(member.join("src")).unwrap();
            fs::write(
                member.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            )
            .unwrap();
            fs::write(member.join("src/lib.rs"), "").unwrap();
        }
        fs::write(root.join("Cargo.toml"), format!("[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n[workspace.metadata.soldr.cargo]\nenforce = \"{enforce}\"\nunify = \"{unify}\"\ntarget = \"implicit\"\n")).unwrap();
        let log = root.join("cargo.log");
        let metadata_path = root.join("metadata.json");
        let root_text = root.to_string_lossy().replace('\\', "/");
        let packages = ["a", "b"].iter().map(|name| serde_json::json!({
            "name": name, "id": name, "version": "0.1.0", "features": {},
            "targets": [], "dependencies": [], "manifest_path": root.join(name).join("Cargo.toml"),
        })).collect::<Vec<_>>();
        let metadata = serde_json::json!({
            "packages": packages, "workspace_members": ["a", "b"], "workspace_default_members": ["a", "b"],
            "resolve": null, "target_directory": format!("{root_text}/target"), "version": 1,
            "workspace_root": root_text, "metadata": null,
        });
        fs::write(&metadata_path, metadata.to_string()).unwrap();
        let tools = root.join("tools");
        fs::create_dir_all(&tools).unwrap();
        let cargo = fake_script_path(&tools, "cargo");
        let windows = matches!(
            soldr_platform::host::facts::os(),
            soldr_platform::host::facts::HostOs::Windows
        );
        let body = if windows {
            "@echo off\nif \"%1\"==\"metadata\" (\n  type \"%CANONICAL_METADATA%\"\n  exit /b 0\n)\necho %*>>\"%CANONICAL_LOG%\"\necho unify=%CARGO_RESOLVER_FEATURE_UNIFICATION%>>\"%CANONICAL_LOG%\"\nexit /b 0\n"
        } else {
            "#!/bin/sh\nif [ \"$1\" = metadata ]; then cat \"$CANONICAL_METADATA\"; exit 0; fi\nprintf '%s\\n' \"$*\" \"unify=${CARGO_RESOLVER_FEATURE_UNIFICATION-}\" >> \"$CANONICAL_LOG\"\nexit 0\n"
        };
        write_fake_script(&cargo, body);
        let (_, rustc, _) = install_fake_toolchain(&root.join("rustc.log"));
        let rustup_home = root.join("rustup-home");
        let host = soldr_cli::core::TargetTriple::host().unwrap().triple();
        seed_host_bundle(&root, &host);
        seed_fake_toolchain_dir(
            &rustup_home
                .join("toolchains")
                .join(format!("{channel}-{host}")),
            b"fake-rustc",
            b"rustc-test-host\n",
        );
        seed_rust_toolchain_toml(
            &root,
            &format!("[toolchain]\nchannel = \"{channel}\"\nprofile = \"minimal\"\n"),
        );
        let rustup = install_logging_fake_rustup(&root.join("rustup.log"));
        let path = std::env::join_paths(
            std::iter::once(tools.clone()).chain(std::env::split_paths(&isolated_test_path())),
        )
        .unwrap();
        let mut command = isolated_soldr_command();
        command
            .current_dir(&root)
            .env_key(
                soldr_cli::core::EnvKey::SoldrCacheDir,
                root.join("soldr-cache"),
            )
            .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, &cargo)
            .env_key(soldr_cli::core::EnvKey::SoldrTestRustcBin, &rustc)
            .env_key(soldr_cli::core::EnvKey::SoldrTestRustupBin, &rustup)
            .env_key(soldr_cli::core::EnvKey::RustupHome, &rustup_home)
            .env_key(soldr_cli::core::EnvKey::CanonicalMetadata, &metadata_path)
            .env_key(soldr_cli::core::EnvKey::CanonicalLog, &log)
            .env_key(soldr_cli::core::EnvKey::CargoTargetDir, root.join("target"))
            .env_key(soldr_cli::core::EnvKey::Path, path)
            .env_key(soldr_cli::core::EnvKey::SoldrUseLegacyVendoredSys, "1")
            .env_key(soldr_cli::core::EnvKey::SoldrUseSystemCmake, "1")
            .env_key(soldr_cli::core::EnvKey::SoldrLinker, "default")
            .env_key(soldr_cli::core::EnvKey::NoColor, "1")
            .env_remove_key(soldr_cli::core::EnvKey::SoldrRoot)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrCanonical)
            .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
            .env_remove_key(soldr_cli::core::EnvKey::RustcWrapper)
            .env_remove_key(soldr_cli::core::EnvKey::CargoBuildTarget)
            .env_remove_key(soldr_cli::core::EnvKey::CargoResolverFeatureUnification);
        Self { root, log, command }
    }

    fn run(&mut self, args: &[&str]) -> Output {
        let output = self.command.args(args).output().unwrap();
        assert!(output.status.code().is_some(), "{output:?}");
        output
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

#[test]
fn canonical_refuse_exits_two_without_spawning_compiling_cargo() {
    let mut fixture = Fixture::new("refuse", "off", "1.98.1");
    let output = fixture.run(&["cargo", "test", "-p", "a"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        fixture.log().is_empty(),
        "compiling child was spawned: {}",
        fixture.log()
    );
    assert!(
        stderr.contains("soldr: error: off-profile cargo invocation refused (soldr#4195)"),
        "{stderr}"
    );
    assert!(
        stderr.contains("    differs in: packages (-p a vs --workspace)"),
        "{stderr}"
    );
    assert!(
        stderr.contains("soldr cargo nextest run --workspace --all-targets -E 'package(a)'"),
        "{stderr}"
    );
}

#[test]
fn canonical_warn_spawns_original_selection_and_prints_header() {
    let mut fixture = Fixture::new("warn", "off", "1.98.1");
    let output = fixture.run(&["cargo", "test", "-p", "a"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("soldr: warning: off-profile cargo invocation (soldr#4195)"),
        "{stderr}"
    );
    assert!(fixture.log().contains("test -p a"), "{}", fixture.log());
    assert!(!fixture.log().contains("--workspace"), "{}", fixture.log());
}

#[test]
fn canonical_environment_override_off_spawns_and_refuse_blocks_shorthand() {
    let mut fixture = Fixture::new("refuse", "off", "1.98.1");
    fixture
        .command
        .env_key(soldr_cli::core::EnvKey::SoldrCanonical, "off");
    let output = fixture.run(&["cargo", "test", "-p", "a"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("off-profile"));
    assert!(fixture.log().contains("test -p a"));
    let mut fixture = Fixture::new("warn", "off", "1.98.1");
    fixture
        .command
        .env_key(soldr_cli::core::EnvKey::SoldrCanonical, "refuse");
    // soldr#4811 promoted `soldr test` to a first-class subcommand; use a bare
    // Cargo shorthand (`check`) to verify SOLDR_CANONICAL=refuse blocks shorthands.
    let output = fixture.run(&["check", "-p", "a"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(fixture.log().is_empty());
}

#[test]
fn canonical_unification_nightly_auto_and_explicit_workspace_reach_child() {
    for (unify, channel) in [("auto", "nightly-2026-08-15"), ("workspace", "1.98.1")] {
        let mut fixture = Fixture::new("refuse", unify, channel);
        let output = fixture.run(&["cargo", "test", "-p", "a"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(!stderr.contains("off-profile"), "{stderr}");
        let log = fixture.log();
        let unify_pos = log.find("-Zfeature-unification");
        let sub_pos = log.find("test -p a");
        assert!(
            unify_pos.is_some() && sub_pos.is_some() && unify_pos < sub_pos,
            "{log}"
        );
        assert!(log.contains("unify=workspace"), "{log}");
    }
}

#[test]
fn canonical_unification_auto_stable_and_off_never_emit_unstable_flag() {
    for (unify, channel) in [("auto", "1.98.1"), ("off", "nightly-2026-08-15")] {
        let mut fixture = Fixture::new("refuse", unify, channel);
        let output = fixture.run(&["cargo", "test", "--workspace"]);
        assert!(output.status.success(), "{output:?}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("off-profile"),
            "{output:?}"
        );
        assert!(
            !fixture.log().contains("-Zfeature-unification"),
            "{}",
            fixture.log()
        );
        assert!(
            !fixture.log().contains("unify=workspace"),
            "{}",
            fixture.log()
        );
    }
}

#[test]
fn canonical_all_members_and_declared_alternate_are_accepted() {
    let mut fixture = Fixture::new("refuse", "off", "1.98.1");
    let output = fixture.run(&["cargo", "test", "-p", "a", "-p", "b"]);
    assert!(output.status.success(), "{output:?}");
    let mut fixture = Fixture::new("refuse", "off", "1.98.1");
    let manifest = fixture.root.join("Cargo.toml");
    let mut body = fs::read_to_string(&manifest).unwrap();
    body.push_str("\n[workspace.metadata.soldr.cargo.alternates.focused]\npackages = [\"a\"]\n");
    fs::write(manifest, body).unwrap();
    let output = fixture.run(&["cargo", "test", "-p", "a"]);
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn canonical_uncached_and_non_compiling_commands_bypass_policy() {
    for args in [
        vec!["--no-cache", "cargo", "test", "-p", "a"],
        vec!["cargo", "metadata", "--no-deps"],
        vec!["cargo", "tree"],
    ] {
        let mut fixture = Fixture::new("refuse", "off", "1.98.1");
        let output = fixture.run(&args);
        assert!(output.status.success(), "{output:?}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("off-profile"),
            "{output:?}"
        );
    }
}

#[test]
fn canonical_explicit_host_accepts_cargo_build_target_environment() {
    let mut fixture = Fixture::new("refuse", "off", "1.98.1");
    let manifest = fixture.root.join("Cargo.toml");
    let body = fs::read_to_string(&manifest)
        .unwrap()
        .replace("target = \"implicit\"", "target = \"explicit-host\"");
    fs::write(manifest, body).unwrap();
    fixture.command.env_key(
        soldr_cli::core::EnvKey::CargoBuildTarget,
        soldr_cli::core::TargetTriple::host().unwrap().triple(),
    );
    let output = fixture.run(&["cargo", "test", "--workspace"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("off-profile"),
        "{output:?}"
    );
}

#[test]
fn canonical_empty_wrapper_bypasses_enforcement() {
    let mut fixture = Fixture::new("refuse", "off", "1.98.1");
    fixture
        .command
        .env_key(soldr_cli::core::EnvKey::RustcWrapper, "");
    let output = fixture.run(&["cargo", "test", "-p", "a"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("off-profile"),
        "{output:?}"
    );
    assert!(fixture.log().contains("test -p a"));
}

#[test]
fn canonical_uncached_invocations_keep_the_profile_unification_mode() {
    for empty_wrapper in [false, true] {
        let mut fixture = Fixture::new("refuse", "auto", "nightly-2026-08-15");
        let args = if empty_wrapper {
            fixture
                .command
                .env_key(soldr_cli::core::EnvKey::RustcWrapper, "");
            vec!["cargo", "test", "-p", "a"]
        } else {
            vec!["--no-cache", "cargo", "test", "-p", "a"]
        };
        let output = fixture.run(&args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(!stderr.contains("off-profile"), "{stderr}");
        let log = fixture.log();
        let unify_pos = log.find("-Zfeature-unification");
        let sub_pos = log.find("test -p a");
        assert!(
            unify_pos.is_some() && sub_pos.is_some() && unify_pos < sub_pos,
            "{log}"
        );
        assert!(log.contains("unify=workspace"), "{log}");
    }
}

#[test]
fn runner_mirror_config_precedes_explicit_cargo_config() {
    let mut fixture = Fixture::new("warn", "off", "1.98.1");
    let runner_config = fixture.root.join("runner mirror.toml");
    fixture.command.env_key(
        soldr_cli::core::EnvKey::ForgeCargoMirrorConfig,
        &runner_config,
    );

    let output = fixture.run(&["cargo", "--config", "net.retry=0", "build", "--workspace"]);
    assert!(output.status.success(), "{output:?}");
    let log = fixture.log();
    let runner = log.find(runner_config.to_str().unwrap()).unwrap();
    let explicit = log.find("net.retry=0").unwrap();
    assert!(runner < explicit, "{log}");
}

#[test]
fn runner_mirror_config_reaches_nextest_build_command() {
    let mut fixture = Fixture::new("warn", "off", "1.98.1");
    let tools = fixture.root.join("tools");
    let nextest = fake_script_path(&tools, "cargo-nextest");
    let windows = matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    );
    write_fake_script(
        &nextest,
        if windows {
            "@echo off\nexit /b 0\n"
        } else {
            "#!/bin/sh\nexit 0\n"
        },
    );
    let runner_config = fixture.root.join("runner mirror.toml");
    fixture.command.env_key(
        soldr_cli::core::EnvKey::ForgeCargoMirrorConfig,
        &runner_config,
    );

    let output = fixture.run(&[
        "cargo",
        "nextest",
        "run",
        "--workspace",
        "--config",
        "net.retry=0",
    ]);
    assert!(output.status.success(), "{output:?}");
    let log = fixture.log();
    let nextest = log.find("nextest run --config").unwrap();
    let runner = log.find(runner_config.to_str().unwrap()).unwrap();
    let explicit = log.find("net.retry=0").unwrap();
    assert!(nextest < runner && runner < explicit, "{log}");
}

struct ManagedLintCanonicalFixture {
    root: PathBuf,
    _broker: crate::common::BrokerHomeGuard,
    cargo: PathBuf,
    rustc: PathBuf,
    rustup: PathBuf,
    rustup_home: PathBuf,
    metadata_path: PathBuf,
    log: PathBuf,
    path: std::ffi::OsString,
}

impl ManagedLintCanonicalFixture {
    fn manifest_body(enforce: &str, target: &str) -> String {
        format!(
            "[workspace]\n\
             members = [\"crates/soldr-platform\", \"crates/soldr-cli\"]\n\
             resolver = \"2\"\n\
             [workspace.metadata.soldr]\n\
             targets = [\n\
               \"x86_64-unknown-linux-gnu\",\n\
               \"aarch64-unknown-linux-gnu\",\n\
               \"x86_64-unknown-linux-musl\",\n\
             ]\n\
             [workspace.metadata.soldr.lint]\n\
             steps = [\"clippy\"]\n\
             [workspace.metadata.soldr.cargo]\n\
             enforce = \"{enforce}\"\n\
             packages = \"workspace\"\n\
             features = []\n\
             default-features = true\n\
             dev-targets = true\n\
             target = \"{target}\"\n\
             clippy-args = [\"-D\", \"warnings\"]\n\
             unify = \"off\"\n"
        )
    }

    fn new() -> Self {
        let root = unique_temp_dir("canonical-lint-managed");
        let broker =
            crate::common::BrokerHomeGuard::new(&root.join("soldr-cache"), &root.join("home"));
        for member in ["soldr-platform", "soldr-cli"] {
            let dir = root.join("crates").join(member);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(
                dir.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{member}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
                ),
            )
            .unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
        }
        fs::write(
            root.join("Cargo.toml"),
            Self::manifest_body("warn", "explicit-host"),
        )
        .unwrap();

        let log = root.join("cargo.log");
        let metadata_path = root.join("metadata.json");
        let root_text = root.to_string_lossy().replace('\\', "/");
        let packages = ["soldr-platform", "soldr-cli"]
            .iter()
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "id": name,
                    "version": "0.1.0",
                    "features": {},
                    "targets": [],
                    "dependencies": [],
                    "manifest_path": root.join("crates").join(name).join("Cargo.toml"),
                })
            })
            .collect::<Vec<_>>();
        let metadata = serde_json::json!({
            "packages": packages,
            "workspace_members": ["soldr-platform", "soldr-cli"],
            "workspace_default_members": ["soldr-platform", "soldr-cli"],
            "resolve": null,
            "target_directory": format!("{root_text}/target"),
            "version": 1,
            "workspace_root": root_text,
            "metadata": null,
        });
        fs::write(&metadata_path, metadata.to_string()).unwrap();

        let tools = root.join("tools");
        fs::create_dir_all(&tools).unwrap();
        let cargo = fake_script_path(&tools, "cargo");
        let windows = matches!(
            soldr_platform::host::facts::os(),
            soldr_platform::host::facts::HostOs::Windows
        );
        let body = if windows {
            "@echo off\nif \"%1\"==\"metadata\" (\n  type \"%CANONICAL_METADATA%\"\n  exit /b 0\n)\necho %*>>\"%CANONICAL_LOG%\"\nexit /b 0\n"
        } else {
            "#!/bin/sh\nif [ \"$1\" = metadata ]; then cat \"$CANONICAL_METADATA\"; exit 0; fi\nprintf '%s\\n' \"$*\" >> \"$CANONICAL_LOG\"\nexit 0\n"
        };
        write_fake_script(&cargo, body);
        let (_, rustc, _) = install_fake_toolchain(&root.join("rustc.log"));
        let rustup_home = root.join("rustup-home");
        let host = soldr_cli::core::TargetTriple::host().unwrap().triple();
        seed_host_bundle(&root, &host);
        let toolchain_dir = rustup_home.join("toolchains").join(format!(
            "{}-{host}",
            soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY
        ));
        seed_fake_toolchain_dir(&toolchain_dir, b"fake-rustc", b"rustc-test-host\n");
        seed_rust_toolchain_toml(
            &root,
            &format!(
                "[toolchain]\nchannel = '{}'\nprofile = 'minimal'\n",
                soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY
            ),
        );
        let rustup = install_logging_fake_rustup(&root.join("rustup.log"));
        let path = std::env::join_paths(
            std::iter::once(tools).chain(std::env::split_paths(&isolated_test_path())),
        )
        .unwrap();
        Self {
            root,
            _broker: broker,
            cargo,
            rustc,
            rustup,
            rustup_home,
            metadata_path,
            log,
            path,
        }
    }

    fn set_policy(&self, enforce: &str, target: &str) {
        fs::write(
            self.root.join("Cargo.toml"),
            Self::manifest_body(enforce, target),
        )
        .unwrap();
    }

    fn command(&self) -> Command {
        let mut cmd = isolated_soldr_command();
        cmd.current_dir(&self.root)
            .env_key(soldr_cli::core::EnvKey::Home, self.root.join("home"))
            .env_key(
                soldr_cli::core::EnvKey::SoldrHome,
                self.root.join("soldr-home"),
            )
            .env_key(
                soldr_cli::core::EnvKey::SoldrCacheDir,
                self.root.join("soldr-cache"),
            )
            .env_key(
                soldr_cli::core::EnvKey::SoldrToolchainStore,
                self.root.join("soldr-cache").join("toolchain-store"),
            )
            .env_key(soldr_cli::core::EnvKey::SoldrAutoGcDisabled, "1")
            .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, &self.cargo)
            .env_key(soldr_cli::core::EnvKey::SoldrTestRustcBin, &self.rustc)
            .env_key(soldr_cli::core::EnvKey::SoldrTestRustupBin, &self.rustup)
            .env_key(soldr_cli::core::EnvKey::RustupHome, &self.rustup_home)
            .env_key(
                soldr_cli::core::EnvKey::CanonicalMetadata,
                &self.metadata_path,
            )
            .env_key(soldr_cli::core::EnvKey::CanonicalLog, &self.log)
            .env_key(
                soldr_cli::core::EnvKey::CargoTargetDir,
                self.root.join("target"),
            )
            .env_key(soldr_cli::core::EnvKey::CargoNetOffline, "1")
            .env_key(soldr_cli::core::EnvKey::Path, &self.path)
            .env_key(soldr_cli::core::EnvKey::SoldrUseLegacyVendoredSys, "1")
            .env_key(soldr_cli::core::EnvKey::SoldrUseSystemCmake, "1")
            .env_key(soldr_cli::core::EnvKey::SoldrLinker, "default")
            .env_key(soldr_cli::core::EnvKey::NoColor, "1")
            .env_key(soldr_cli::core::EnvKey::SoldrTargetBlockFreeGb, "0")
            .env_remove_key(soldr_cli::core::EnvKey::SoldrRoot)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrCanonical)
            .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
            .env_remove_key(soldr_cli::core::EnvKey::RustcWrapper)
            .env_remove_key(soldr_cli::core::EnvKey::CargoBuildTarget);
        cmd
    }
}

/// forge-ci/soldr#5798 (Item #6): `soldr lint` internally constructs
/// orthogonal cross-target (`-p soldr-platform --lib`) and implicit-host
/// Clippy/Dylint commands. Those managed steps must produce zero `#4195`
/// off-profile warnings (and must not fail under `enforce = "refuse"`),
/// while genuine user off-profile `soldr cargo` invocations in the same
/// workspace still warn/refuse as designed.
#[test]
fn lint_managed_steps_silence_canonical_drift_while_user_cargo_still_enforces() {
    let fixture = ManagedLintCanonicalFixture::new();

    // 1. Under `enforce = "warn"`, `soldr lint rust --check` (both implicit-host
    // OrthogonalBatched clippy against `target = "explicit-host"` and narrowed
    // `-p soldr-platform --lib` clippy) must emit ZERO `#4195` warnings.
    for (target_mode, lint_args) in [
        (
            "explicit-host",
            vec!["lint", "rust", "--check", "--host-only"],
        ),
        (
            "implicit",
            vec![
                "lint",
                "rust",
                "--check",
                "--host-only",
                "-p",
                "soldr-platform",
                "--lib",
            ],
        ),
    ] {
        fixture.set_policy("warn", target_mode);
        let lint_warn = fixture.command().args(&lint_args).output().unwrap();
        let lint_warn_stderr = String::from_utf8_lossy(&lint_warn.stderr);
        assert!(
            lint_warn.status.success(),
            "soldr {lint_args:?} (target={target_mode}) failed under enforce=warn:\nstderr:\n{lint_warn_stderr}"
        );
        assert!(
            !lint_warn_stderr.contains("off-profile cargo invocation")
                && !lint_warn_stderr.contains("soldr#4195"),
            "soldr {lint_args:?} (target={target_mode}) emitted self-inflicted #4195 warning:\n{lint_warn_stderr}"
        );
    }

    // 2. Under `enforce = "refuse"` (and even with SOLDR_CANONICAL=refuse),
    // `soldr lint rust --check` must still succeed with zero `#4195` diagnostics.
    fixture.set_policy("refuse", "explicit-host");
    let lint_refuse = fixture
        .command()
        .env_key(soldr_cli::core::EnvKey::SoldrCanonical, "refuse")
        .args(["lint", "rust", "--check", "--host-only"])
        .output()
        .unwrap();
    let lint_refuse_stderr = String::from_utf8_lossy(&lint_refuse.stderr);
    assert!(
        lint_refuse.status.success(),
        "soldr lint rust --check must not refuse its own managed steps:\nstderr:\n{lint_refuse_stderr}"
    );
    assert!(
        !lint_refuse_stderr.contains("off-profile cargo invocation")
            && !lint_refuse_stderr.contains("soldr#4195"),
        "soldr lint emitted #4195 diagnostic under refuse:\n{lint_refuse_stderr}"
    );

    // 3. Genuine user off-profile invocation in the SAME workspace must still refuse (exit 2).
    let user_refuse = fixture
        .command()
        .args(["cargo", "clippy", "-p", "soldr-platform", "--lib"])
        .output()
        .unwrap();
    let user_refuse_stderr = String::from_utf8_lossy(&user_refuse.stderr);
    assert_eq!(
        user_refuse.status.code(),
        Some(2),
        "user off-profile clippy must still be refused:\n{user_refuse_stderr}"
    );
    assert!(
        user_refuse_stderr
            .contains("soldr: error: off-profile cargo invocation refused (soldr#4195)"),
        "{user_refuse_stderr}"
    );

    // 4. Under `enforce = "warn"`, genuine user off-profile invocation must still warn.
    fixture.set_policy("warn", "explicit-host");
    let user_warn = fixture
        .command()
        .args(["cargo", "clippy", "-p", "soldr-platform", "--lib"])
        .output()
        .unwrap();
    let user_warn_stderr = String::from_utf8_lossy(&user_warn.stderr);
    assert!(user_warn.status.success(), "{user_warn_stderr}");
    assert!(
        user_warn_stderr.contains("soldr: warning: off-profile cargo invocation (soldr#4195)"),
        "user off-profile clippy must still warn:\n{user_warn_stderr}"
    );
}

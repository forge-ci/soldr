//! soldr#3274: `dylint-link` is a transparent linker wrapper, so the generic
//! `--version` / `--help` probes a correct binary cannot pass were rejecting
//! Soldr's own managed pair on `x86_64-pc-windows-msvc`. These tests drive
//! `validate_dylint_path_binary` against shims that reproduce MSVC
//! `link.exe`'s response shape.
//!
//! The fixtures are `#!/bin/sh` scripts, so each test returns early on a
//! Windows host. That gate is a **runtime** host check, not `#[cfg(unix)]`:
//! host `cfg` outside `soldr-platform` is denied by the #2493 boundary
//! (`dylints/soldr_dylints` and
//! `.github/scripts/platform_cfg_boundary_ratchet.py`), and this module
//! previously carried `#[cfg(all(test, unix))]` in `mod.rs` — see soldr#3284.
//!
//! The behaviour under test is platform-independent: it is decided entirely by
//! exit status plus captured output, and the predicate itself
//! (`dylint_link_help_output_is_valid`) is unit-tested host-agnostically in
//! `soldr-fetch`.

use super::*;

/// Whether this host can run the `#!/bin/sh` fixtures below.
fn shell_fixtures_supported() -> bool {
    crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows
}

/// Write an executable `#!/bin/sh` shim that emits `payload` on stdout and
/// exits 1, mirroring how a real `dylint-link` surfaces its linker's reply.
fn write_shim(dir: &Path, name: &str, payload: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!("#!/bin/sh\ncat <<'EOF'\n{payload}\nEOF\nexit 1\n"),
    )
    .unwrap();
    let source = std::fs::metadata(&path).unwrap().permissions();
    crate::platform::fs::permissions::make_executable_from(&path, &source).unwrap();
    path
}

const MSVC_BANNER: &str = "Microsoft (R) Incremental Linker Version 14.44.35207.1\n\
Copyright (C) Microsoft Corporation.  All rights reserved.\n\n\
   usage: LINK [options] [files] [@commandfile]";

#[test]
fn dylint_link_exiting_one_with_the_msvc_banner_is_accepted() {
    if !shell_fixtures_supported() {
        return;
    }
    // The exact false negative from soldr#3274: a healthy managed
    // dylint-link forwards `/?` to link.exe, which prints its banner and
    // usage and exits non-zero. Rejecting that made `soldr cargo dylint`
    // unrunnable on Windows.
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let shim = write_shim(dir.path(), "dylint-link", MSVC_BANNER);

    validate_dylint_path_binary(&shim, "dylint-link", "6.0.3")
        .expect("a dylint-link that prints the MSVC banner and usage must be accepted");
}

#[test]
fn dylint_link_exiting_one_without_a_banner_is_still_rejected() {
    if !shell_fixtures_supported() {
        return;
    }
    // The #2432 binary-or-exit-1 invariant: a genuinely unusable pair still
    // fails with the actionable diagnostic.
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let shim = write_shim(dir.path(), "dylint-link", "LINK : fatal error LNK1181");

    let error = validate_dylint_path_binary(&shim, "dylint-link", "6.0.3")
        .expect_err("a dylint-link with no linker banner must be rejected");
    let message = error.to_string();
    assert!(message.contains("dylint-link"), "{message}");
    assert!(
        message.contains("Dylint v6.0.3 is not built for this machine"),
        "{message}"
    );
    assert!(message.contains("Corrective action:"), "{message}");
    assert!(
        message.contains(&shim.display().to_string()),
        "the diagnostic must name the rejected binary: {message}"
    );
}

#[test]
fn the_msvc_banner_allowance_does_not_leak_to_cargo_dylint() {
    if !shell_fixtures_supported() {
        return;
    }
    // `cargo-dylint` is an ordinary CLI; it must still be judged by a clean
    // `--version` / `--help` exit, so banner-shaped output buys it nothing.
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let shim = write_shim(dir.path(), "cargo-dylint", MSVC_BANNER);

    assert!(
        validate_dylint_path_binary(&shim, "cargo-dylint", "6.0.3").is_err(),
        "cargo-dylint must not be accepted on a linker banner"
    );
}

#[test]
fn a_healthy_unix_style_dylint_link_still_passes_on_version() {
    if !shell_fixtures_supported() {
        return;
    }
    // Unix linkers answer `--version` cleanly; that fast path must survive.
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = dir.path().join("dylint-link");
    std::fs::write(&path, "#!/bin/sh\necho 'dylint-link 6.0.3'\nexit 0\n").unwrap();
    let source = std::fs::metadata(&path).unwrap().permissions();
    crate::platform::fs::permissions::make_executable_from(&path, &source).unwrap();

    validate_dylint_path_binary(&path, "dylint-link", "6.0.3")
        .expect("a dylint-link that exits 0 on --version must be accepted");
}

/// soldr#3382: a broken PATH `cargo-dylint` used to be probed with both
/// streams nulled, so the error could only say "exited with 1". The error
/// now carries the component's own stderr.
#[test]
fn cargo_dylint_probe_failure_names_its_stderr() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let shim = crate::core::tool_output::write_fake_tool(
        dir.path(),
        "cargo-dylint",
        "",
        "MARKER_DYLINT_3382",
        1,
    );
    let error = validate_dylint_path_binary(&shim, "cargo-dylint", "6.0.3")
        .expect_err("a component exiting 1 must be rejected")
        .to_string();
    assert!(error.contains("MARKER_DYLINT_3382"), "{error}");
    assert!(error.contains("--version exited with"), "{error}");
}

mod subcommand_bootstrap_dylint_probe_tests {
    use super::*;
    use crate::EnvVarGuard;
    use crate::TEST_PROCESS_ENV_LOCK as ENV_LOCK;

    /// Real-shaped fake `cargo-dylint`: accepts `dylint --version` and `--help`,
    /// rejects bare `--version` with exit 2 and clap stderr, and logs every
    /// invocation's arguments to `log_file`.
    fn write_real_shaped_cargo_dylint(dir: &Path, version: &str, log_file: &Path) -> PathBuf {
        let path = dir.join("cargo-dylint");
        let script = format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{}'\n\
             if [ \"$1\" = \"dylint\" ] && [ \"$2\" = \"--version\" ]; then\n\
               printf 'cargo-dylint {version}\\n'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"--help\" ]; then\n\
               printf 'Usage: cargo <COMMAND>\\n'\n\
               exit 0\n\
             fi\n\
             printf \"error: unexpected argument '%s' found\\n\" \"$1\" >&2\n\
             exit 2\n",
            log_file.display(),
        );
        std::fs::write(&path, script).expect("write real-shaped cargo-dylint");
        crate::platform::fs::permissions::make_executable(&path)
            .expect("chmod real-shaped cargo-dylint");
        path
    }

    /// Test-double `cargo-dylint` that only accepts bare `--version` and
    /// rejects `dylint --version` with stderr noise.
    fn write_bare_version_only_cargo_dylint(dir: &Path, version: &str, log_file: &Path) -> PathBuf {
        let path = dir.join("cargo-dylint");
        let script = format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{}'\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               printf 'cargo-dylint {version}\\n'\n\
               exit 0\n\
             fi\n\
             printf \"error: unrecognized subcommand '%s'\\n\" \"$1\" >&2\n\
             exit 2\n",
            log_file.display(),
        );
        std::fs::write(&path, script).expect("write bare-version cargo-dylint");
        crate::platform::fs::permissions::make_executable(&path)
            .expect("chmod bare-version cargo-dylint");
        path
    }

    fn read_invocations(log_file: &Path) -> Vec<String> {
        std::fs::read_to_string(log_file)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn real_shaped_cargo_dylint_pin_and_validate_succeed_on_first_probe() {
        if !shell_fixtures_supported() {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let log_file = dir.path().join("invocations.log");
        let shim = write_real_shaped_cargo_dylint(dir.path(), "6.6.0", &log_file);

        let mut stderr = Vec::new();
        assert!(path_dylint_matches_pin_with_stderr(
            &shim,
            "6.6.0",
            &mut stderr
        ));
        assert!(
            stderr.is_empty(),
            "path_dylint_matches_pin must emit zero stderr on a matching real-shaped binary, got: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(
            read_invocations(&log_file),
            vec!["dylint --version".to_string()],
            "path_dylint_matches_pin must try `dylint --version` first and spawn only 1 probe"
        );

        std::fs::remove_file(&log_file).unwrap();
        stderr.clear();
        validate_dylint_path_binary_with_stderr(&shim, "cargo-dylint", "6.6.0", &mut stderr)
            .expect("validate_dylint_path_binary must accept real-shaped cargo-dylint");
        assert!(
            stderr.is_empty(),
            "validate_dylint_path_binary must emit zero stderr on a real-shaped binary, got: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(
            read_invocations(&log_file),
            vec!["dylint --version".to_string()],
            "validate_dylint_path_binary must try `dylint --version` first and spawn only 1 probe"
        );
    }

    #[test]
    fn ensure_known_subcommand_tool_probes_real_shaped_cargo_dylint_once() {
        if !shell_fixtures_supported() {
            return;
        }
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _toolchain_env = EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintToolchain);
        let _build_target = EnvVarGuard::remove(crate::core::EnvKey::CargoBuildTarget);
        let _force_managed =
            EnvVarGuard::remove(crate::core::EnvKey::SoldrForceManagedCargoSubcommands);

        let pinned = crate::fetch::known_tools::lookup_by_crate("cargo-dylint")
            .and_then(|spec| spec.pinned_version)
            .expect("cargo-dylint must have a registry pin");
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("soldr"));

        let bin_dir = tmp.path().join("path-bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let log_file = tmp.path().join("invocations.log");
        let _cargo_dylint = write_real_shaped_cargo_dylint(&bin_dir, pinned, &log_file);
        let dylint_link = bin_dir.join("dylint-link");
        std::fs::write(&dylint_link, "#!/bin/sh\nexit 0\n").unwrap();
        crate::platform::fs::permissions::make_executable(&dylint_link).unwrap();

        // Prepend `bin_dir` rather than replacing PATH so sibling tests running
        // concurrently still resolve `/usr/bin` utilities like `cat`.
        let mut path_entries = vec![bin_dir.clone()];
        if let Some(existing) = crate::core::EnvKey::Path.get_os() {
            path_entries.extend(std::env::split_paths(&existing));
        }
        let joined_path = std::env::join_paths(path_entries).expect("join PATH");
        let _path = EnvVarGuard::set(crate::core::EnvKey::Path, &joined_path);
        let _cargo_home = EnvVarGuard::set(
            crate::core::EnvKey::CargoHome,
            tmp.path().join("cargo-home"),
        );
        let _cwd = crate::CwdGuard::enter(&project);

        let args = vec!["dylint".to_string(), "--all".to_string()];
        kernal_api::rt::tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(ensure_known_subcommand_tool(&args, &paths))
            .expect("ensure_known_subcommand_tool");

        assert_eq!(
            read_invocations(&log_file),
            vec!["dylint --version".to_string()],
            "ensure_known_subcommand_tool must spawn only 1 cargo-dylint probe (skipping redundant re-validation)"
        );
    }

    #[test]
    fn bare_version_only_test_double_still_matches_and_validates_silently() {
        if !shell_fixtures_supported() {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let log_file = dir.path().join("invocations.log");
        let shim = write_bare_version_only_cargo_dylint(dir.path(), "6.6.0", &log_file);

        let mut stderr = Vec::new();
        assert!(path_dylint_matches_pin_with_stderr(
            &shim,
            "6.6.0",
            &mut stderr
        ));
        assert!(
            stderr.is_empty(),
            "buffered stderr from rejected `dylint --version` spelling must not be forwarded when `--version` succeeds, got: {}",
            String::from_utf8_lossy(&stderr)
        );

        stderr.clear();
        validate_dylint_path_binary_with_stderr(&shim, "cargo-dylint", "6.6.0", &mut stderr)
            .expect("bare --version fallback must still validate");
        assert!(
            stderr.is_empty(),
            "buffered stderr from rejected `dylint --version` spelling must not be forwarded on validate fallback, got: {}",
            String::from_utf8_lossy(&stderr)
        );
    }

    #[test]
    fn broken_cargo_dylint_forwards_buffered_stderr_when_all_probes_fail() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let shim = crate::core::tool_output::write_fake_tool(
            dir.path(),
            "cargo-dylint",
            "",
            "MARKER_DYLINT_5012_BROKEN",
            1,
        );

        let mut stderr = Vec::new();
        assert!(!path_dylint_matches_pin_with_stderr(
            &shim,
            "6.6.0",
            &mut stderr
        ));
        let forwarded = String::from_utf8_lossy(&stderr);
        assert!(
            forwarded.contains("MARKER_DYLINT_5012_BROKEN"),
            "all-failed pin probe must forward buffered stderr: {forwarded}"
        );

        stderr.clear();
        let error =
            validate_dylint_path_binary_with_stderr(&shim, "cargo-dylint", "6.6.0", &mut stderr)
                .expect_err("broken binary must fail validation")
                .to_string();
        let forwarded = String::from_utf8_lossy(&stderr);
        assert!(
            forwarded.contains("MARKER_DYLINT_5012_BROKEN"),
            "all-failed validation must forward buffered stderr: {forwarded}"
        );
        assert!(error.contains("MARKER_DYLINT_5012_BROKEN"), "{error}");
        assert!(error.contains("--version exited with"), "{error}");
    }
}

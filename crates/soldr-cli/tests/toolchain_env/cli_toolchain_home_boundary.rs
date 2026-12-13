use crate::common::*;
use soldr_cli::core::CommandEnvExt as _;
use std::fs;

#[test]
fn no_manifest_preserves_host_rustup_home_with_real_tool_overrides() {
    let cache_root = unique_temp_dir("cargo-real-tool-host-rustup-home");
    let log_path = cache_root.join("tool.log");
    let tool_dir = unique_temp_dir("cargo-real-tool-host-toolchain");
    let (cargo, rustc, _) = install_fake_version_toolchain(&tool_dir, &log_path);
    let explicit_cargo_home = unique_temp_dir("explicit-host-cargo-home");

    fs::create_dir_all(cache_root.join("cargo"))
        .expect("failed to create soldr-managed cargo home");
    fs::create_dir_all(cache_root.join("rustup"))
        .expect("failed to create soldr-managed rustup home");

    let output = isolated_soldr_command()
        .args(["--no-cache", "cargo", "--version"])
        .current_dir(&cache_root)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &cache_root)
        .env_key(soldr_cli::core::EnvKey::SoldrRealCargo, &cargo)
        .env_key(soldr_cli::core::EnvKey::SoldrRealRustc, &rustc)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &explicit_cargo_home)
        .env_key(soldr_cli::core::EnvKey::Path, isolated_test_path())
        .env_remove_key(soldr_cli::core::EnvKey::RustupHome)
        .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
        .output()
        .expect("failed to run soldr cargo --version without a toolchain manifest");

    assert!(
        output.status.success(),
        "host-toolchain cargo front door failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let log = fs::read_to_string(&log_path).expect("failed to read fake cargo log");
    let cargo_line = log
        .lines()
        .find(|line| line.starts_with("cargo "))
        .unwrap_or_else(|| panic!("real cargo override was not invoked: {log}"));
    assert!(
        path_display_variants(&explicit_cargo_home)
            .iter()
            .any(|path| cargo_line.contains(&format!("cargo_home={path}"))),
        "explicit host CARGO_HOME should reach cargo unchanged: {cargo_line}"
    );
    // With no explicit RUSTUP_HOME, the child may either inherit Rustup's
    // default behavior or receive an implicit repository/host home. In
    // particular, Windows temp directories live below the user profile,
    // so ancestor discovery can legitimately find the host's ~/.rustup.
    // The boundary contract is that a host binary never receives Soldr's
    // managed, potentially default-less Rustup home.
    let managed_rustup_home = cache_root.join("rustup");
    let inherited_managed_rustup_home = path_display_variants(&managed_rustup_home)
        .iter()
        .any(|path| cargo_line.contains(&format!("rustup_home={path}")));
    assert!(
        !inherited_managed_rustup_home,
        "a no-manifest host toolchain must not inherit Soldr's managed RUSTUP_HOME: {cargo_line}"
    );
}

#[test]
fn managed_toolchain_uses_host_cargo_home() {
    let home = unique_temp_dir("cargo-real-tool-managed-rustup-home");
    let cache_root = home.join(".soldr");
    let host_cargo_home = home.join(".cargo");
    fs::create_dir_all(&home).expect("create host home");
    let log_path = cache_root.join("tool.log");
    let managed_cargo_home = cache_root.join("cargo");
    let managed_cargo_bin = managed_cargo_home.join("bin");
    let managed_rustup_home = cache_root.join("rustup");
    fs::create_dir_all(&managed_cargo_bin).expect("failed to create managed cargo bin");
    fs::create_dir_all(&managed_rustup_home).expect("failed to create managed rustup home");
    let (cargo, rustc, _) = install_fake_version_toolchain(&managed_cargo_bin, &log_path);

    let output = isolated_soldr_command()
        .args(["--no-cache", "cargo", "--version"])
        .current_dir(&cache_root)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &cache_root)
        .env_key(soldr_cli::core::EnvKey::Home, &home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, &home)
        .env_key(soldr_cli::core::EnvKey::SoldrRealCargo, &cargo)
        .env_key(soldr_cli::core::EnvKey::SoldrRealRustc, &rustc)
        .env_key(soldr_cli::core::EnvKey::Path, isolated_test_path())
        .env_remove_key(soldr_cli::core::EnvKey::CargoHome)
        .env_remove_key(soldr_cli::core::EnvKey::RustupHome)
        .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
        .output()
        .expect("failed to run soldr cargo --version with managed tool binaries");

    assert!(
        output.status.success(),
        "managed-toolchain cargo front door failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let log = fs::read_to_string(&log_path).expect("failed to read fake cargo log");
    let cargo_line = log
        .lines()
        .find(|line| line.starts_with("cargo "))
        .unwrap_or_else(|| panic!("managed cargo override was not invoked: {log}"));
    assert!(
        path_display_variants(&host_cargo_home)
            .iter()
            .any(|path| cargo_line.contains(&format!("cargo_home={path}"))),
        "managed Cargo must receive the host CARGO_HOME: {cargo_line}"
    );
    assert!(
        path_display_variants(&managed_rustup_home)
            .iter()
            .any(|path| cargo_line.contains(&format!("rustup_home={path}"))),
        "managed Cargo must receive Soldr's managed RUSTUP_HOME: {cargo_line}"
    );

    fs::write(&log_path, "").expect("clear the build probe log");
    let install = isolated_soldr_command()
        .args(["--no-cache", "cargo", "install", "--list"])
        .current_dir(&cache_root)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &cache_root)
        .env_key(
            soldr_cli::core::EnvKey::CargoTargetDir,
            cache_root.join("install-target"),
        )
        .env_key(soldr_cli::core::EnvKey::Home, &home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, &home)
        .env_key(soldr_cli::core::EnvKey::SoldrRealCargo, &cargo)
        .env_key(soldr_cli::core::EnvKey::SoldrRealRustc, &rustc)
        .env_key(soldr_cli::core::EnvKey::Path, isolated_test_path())
        .env_remove_key(soldr_cli::core::EnvKey::CargoHome)
        .env_remove_key(soldr_cli::core::EnvKey::RustupHome)
        .output()
        .expect("probe the managed Cargo install destination");
    assert!(install.status.success(), "{install:?}");
    let log = fs::read_to_string(&log_path).expect("read managed install log");
    assert!(
        path_display_variants(&managed_cargo_home)
            .iter()
            .any(|path| {
                log.lines().any(|line| {
                    line.contains("args=install --list")
                        && line.contains(&format!("cargo_home={path}"))
                })
            }),
        "managed install keeps its previous destination: {log}"
    );
}

#[test]
fn cargo_fmt_host_toolchain_does_not_mix_in_managed_rustup_home() {
    let cache_root = unique_temp_dir("cargo-fmt-host-rustup-home");
    let log_path = cache_root.join("tool.log");
    let source_path = write_rustfmt_source(&cache_root);
    let (_rustup, cargo, rustc, rustfmt, _zccache) =
        install_fake_cargo_fmt_toolchain(&log_path, &source_path);
    let explicit_cargo_home = unique_temp_dir("cargo-fmt-explicit-host-cargo-home");

    fs::create_dir_all(cache_root.join("cargo"))
        .expect("failed to create soldr-managed cargo home");
    fs::create_dir_all(cache_root.join("rustup"))
        .expect("failed to create soldr-managed rustup home");

    let output = isolated_soldr_command()
        .args(["cargo", "fmt"])
        .current_dir(&cache_root)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &cache_root)
        .env_key(soldr_cli::core::EnvKey::SoldrRealCargo, &cargo)
        .env_key(soldr_cli::core::EnvKey::SoldrRealRustc, &rustc)
        .env_key(soldr_cli::core::EnvKey::SoldrRealRustfmt, &rustfmt)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &explicit_cargo_home)
        .env_key(soldr_cli::core::EnvKey::Path, isolated_test_path())
        .env_remove_key(soldr_cli::core::EnvKey::Rustfmt)
        .env_remove_key(soldr_cli::core::EnvKey::RustupHome)
        .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
        .env_remove_key(soldr_cli::core::EnvKey::ZccacheCacheDir)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrManagedZccacheCacheDir)
        .env_remove_key(soldr_cli::core::EnvKey::ZccacheDisable)
        .output()
        .expect("failed to run cargo fmt with a host-owned toolchain");

    assert!(
        output.status.success(),
        "host-toolchain cargo fmt failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let log = fs::read_to_string(&log_path).expect("failed to read fake rustfmt log");
    let rustfmt_line = log
        .lines()
        .find(|line| line.starts_with("rustfmt "))
        .unwrap_or_else(|| panic!("cargo fmt did not invoke rustfmt: {log}"));
    let managed_rustup_home = cache_root.join("rustup");
    let inherited_managed_rustup_home = path_display_variants(&managed_rustup_home)
        .iter()
        .any(|path| rustfmt_line.contains(&format!("rustup_home={path}")));
    assert!(
        !inherited_managed_rustup_home,
        "host rustfmt must not inherit Soldr's managed RUSTUP_HOME: {rustfmt_line}"
    );
}

#[test]
fn relative_managed_rustc_wrapper_uses_host_cargo_home() {
    let home = unique_temp_dir("relative-managed-rustc-wrapper");
    let cache_root = home.join(".soldr");
    let host_cargo_home = home.join(".cargo");
    fs::create_dir_all(&home).expect("create host home");
    let log_path = cache_root.join("tool.log");
    let managed_cargo_home = cache_root.join("cargo");
    let managed_cargo_bin = managed_cargo_home.join("bin");
    let managed_rustup_home = cache_root.join("rustup");
    fs::create_dir_all(&managed_cargo_bin).expect("failed to create managed cargo bin");
    fs::create_dir_all(&managed_rustup_home).expect("failed to create managed rustup home");
    let (_, rustc, _) = install_fake_version_toolchain(&managed_cargo_bin, &log_path);

    let relative_rustc = rustc
        .strip_prefix(&cache_root)
        .expect("managed rustc should be relative to the test root");
    let output = isolated_soldr_command()
        .arg(relative_rustc)
        .arg("--version")
        .current_dir(&cache_root)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &cache_root)
        .env_key(soldr_cli::core::EnvKey::Home, &home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, &home)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrTestRustcBin)
        .env_key(soldr_cli::core::EnvKey::Path, isolated_test_path())
        .env_remove_key(soldr_cli::core::EnvKey::CargoHome)
        .env_remove_key(soldr_cli::core::EnvKey::RustupHome)
        .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
        .output()
        .expect("failed to run relative managed rustc through the wrapper");

    assert!(
        output.status.success(),
        "relative managed rustc version probe failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let log = fs::read_to_string(&log_path).expect("failed to read fake rustc log");
    let rustc_line = log
        .lines()
        .find(|line| line.starts_with("rustc "))
        .unwrap_or_else(|| panic!("managed rustc version probe did not run: {log}"));
    assert!(
        path_display_variants(&host_cargo_home)
            .iter()
            .any(|path| rustc_line.contains(&format!("cargo_home={path}"))),
        "relative managed rustc must receive the host CARGO_HOME: {rustc_line}"
    );
    assert!(
        path_display_variants(&managed_rustup_home)
            .iter()
            .any(|path| rustc_line.contains(&format!("rustup_home={path}"))),
        "relative managed rustc must receive Soldr's managed RUSTUP_HOME: {rustc_line}"
    );
}

/// A project's `.cargo/config.toml` directory is Cargo's per-project config
/// dir, not a `CARGO_HOME`. With `CARGO_HOME` unset, soldr once exported the
/// project's `.cargo` as `CARGO_HOME`, so Cargo downloaded a full crates.io
/// registry cache into the repository (`<repo>/.cargo/registry`).
#[test]
fn a_project_cargo_config_dir_never_becomes_cargo_home() {
    let cache_root = unique_temp_dir("cargo-config-dir-not-home-cache");
    let log_path = cache_root.join("tool.log");
    let tool_dir = unique_temp_dir("cargo-config-dir-not-home-toolchain");
    let (cargo, rustc, _) = install_fake_version_toolchain(&tool_dir, &log_path);
    let project = unique_temp_dir("cargo-config-dir-not-home-project");
    let config_dir = project.join(".cargo");
    fs::create_dir_all(&config_dir).expect("failed to create project .cargo");
    fs::write(
        config_dir.join("config.toml"),
        "[alias]\nxtask = \"run -p xtask --\"\n",
    )
    .expect("failed to write project cargo config");

    let output = isolated_soldr_command()
        .args(["--no-cache", "cargo", "--version"])
        .current_dir(&project)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &cache_root)
        .env_key(soldr_cli::core::EnvKey::SoldrRealCargo, &cargo)
        .env_key(soldr_cli::core::EnvKey::SoldrRealRustc, &rustc)
        .env_key(soldr_cli::core::EnvKey::Path, isolated_test_path())
        .env_remove_key(soldr_cli::core::EnvKey::CargoHome)
        .env_remove_key(soldr_cli::core::EnvKey::RustupHome)
        .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
        .output()
        .expect("failed to run soldr cargo --version in a project with .cargo/config.toml");

    assert!(
        output.status.success(),
        "cargo front door failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let log = fs::read_to_string(&log_path).expect("failed to read fake cargo log");
    let cargo_line = log
        .lines()
        .find(|line| line.starts_with("cargo "))
        .unwrap_or_else(|| panic!("real cargo override was not invoked: {log}"));
    assert!(
        !path_display_variants(&config_dir)
            .iter()
            .any(|path| cargo_line.contains(&format!("cargo_home={path}"))),
        "a project's .cargo config dir must never be exported as CARGO_HOME: {cargo_line}"
    );
}

#[test]
fn cargo_home_is_independent_of_path_order() {
    // PATH discovery in this fixture uses executable shell scripts.
    if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
        return;
    }
    let home = unique_temp_dir("cargo-home-path-order");
    let state = home.join(".soldr");
    fs::create_dir_all(state.join("cargo")).expect("managed Cargo home");
    let tool_log = home.join("tool.log");
    let host_path = home.join("host-path");
    let managed_path = home.join("managed-path");
    for (path, toolchain_home) in [
        (&host_path, home.join(".rustup")),
        (&managed_path, state.join("rustup")),
    ] {
        let bin = toolchain_home.join("toolchains/fixture/bin");
        fs::create_dir_all(&bin).expect("fake toolchain bin");
        install_fake_version_toolchain(&bin, &tool_log);
        fs::create_dir_all(path).expect("fake rustup PATH directory");
        write_fake_script(
            &path.join("rustup"),
            &fake_rustup_script(&path.join("rustup.log"), &bin),
        );
    }
    let checkout = home.join("checkout");
    fs::create_dir_all(&checkout).expect("checkout");
    for (first, second) in [(&host_path, &managed_path), (&managed_path, &host_path)] {
        fs::write(&tool_log, "").expect("clear tool log");
        fs::write(first.join("rustup.log"), "").expect("clear rustup log");
        let path = std::env::join_paths(
            [first.clone(), second.clone()]
                .into_iter()
                .chain(std::env::split_paths(&isolated_test_path())),
        )
        .expect("fixture PATH");
        let output = isolated_soldr_command()
            .args(["--no-cache", "cargo", "--version"])
            .current_dir(&checkout)
            .env_key(soldr_cli::core::EnvKey::Home, &home)
            .env_key(soldr_cli::core::EnvKey::Userprofile, &home)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &state)
            .env_key(soldr_cli::core::EnvKey::Path, path)
            .env_remove_key(soldr_cli::core::EnvKey::CargoHome)
            .env_remove_key(soldr_cli::core::EnvKey::RustupHome)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrRealCargo)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrRealRustc)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrTestCargoBin)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrTestRustcBin)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrTestRustupBin)
            .output()
            .expect("run soldr cargo through PATH fixture");
        assert!(output.status.success(), "{output:?}");
        assert!(fs::read_to_string(first.join("rustup.log"))
            .expect("rustup log")
            .contains("which cargo"));
        let log = fs::read_to_string(&tool_log).expect("tool log");
        let expected = format!("cargo_home={} ", home.join(".cargo").display());
        assert!(
            log.lines()
                .any(|line| line.starts_with("cargo ") && line.contains(&expected)),
            "{log}"
        );
    }
}

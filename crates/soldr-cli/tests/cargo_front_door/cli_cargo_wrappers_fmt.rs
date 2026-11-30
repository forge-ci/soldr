#[test]
fn cargo_fmt_routes_rustfmt_through_zccache_formatter() {
    for (label, args) in [
        ("cargo-fmt", vec!["cargo", "fmt"]),
        ("bare-fmt", vec!["fmt"]),
    ] {
        let cache_root = unique_temp_dir(&format!("cargo-fmt-zccache-{label}"));
        // Put the project below the fake home so ancestor discovery stops
        // before it reaches the real user's home, even when TMPDIR is there.
        let project = cache_root.join("workspace");
        let cargo_bin = cache_root.join(".cargo").join("bin");
        fs::create_dir_all(&cargo_bin).expect("failed to create fake Cargo home");
        let no_default = "error: rustup could not choose a version of rustfmt to run, \
                          because one wasn't specified explicitly, and no default is configured.";
        let proxy = if matches!(
            soldr_platform::host::facts::os(),
            soldr_platform::host::facts::HostOs::Windows
        ) {
            format!("@echo off\necho {no_default} 1>&2\nexit /b 1\n")
        } else {
            format!("#!/bin/sh\necho \"{no_default}\" >&2\nexit 1\n")
        };
        write_fake_script(&fake_script_path(&cargo_bin, "rustfmt"), &proxy);

        let log_path = cache_root.join("tool.log");
        let source_path = write_rustfmt_source(&project);
        let (rustup, cargo, rustc, _rustfmt, _zccache) =
            install_fake_cargo_fmt_toolchain(&log_path, &source_path);

        let output = isolated_soldr_command()
            .args(args)
            .current_dir(&project)
            .env("HOME", &cache_root)
            .env("USERPROFILE", &cache_root)
            .env("SOLDR_CACHE_DIR", &cache_root)
            .env("SOLDR_TEST_CARGO_BIN", &cargo)
            .env("SOLDR_TEST_RUSTC_BIN", &rustc)
            .env("SOLDR_TEST_RUSTUP_BIN", &rustup)
            .env("PATH", isolated_test_path())
            .env_remove("RUSTFMT")
            .env_remove("SOLDR_SCOPE")
            .env_remove("CARGO_HOME")
            .env_remove("RUSTUP_HOME")
            .env_remove("RUSTUP_TOOLCHAIN")
            .env_remove("ZCCACHE_CACHE_DIR")
            .env_remove("SOLDR_MANAGED_ZCCACHE_CACHE_DIR")
            .env_remove("ZCCACHE_DISABLE")
            .output()
            .unwrap_or_else(|_| panic!("failed to run soldr {label} with fake tools"));

        assert!(
            output.status.success(),
            "cargo fmt route {label} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let log = fs::read_to_string(&log_path).expect("failed to read fake tool log");
        assert!(
            log.contains("cargo fmt rustfmt=") && log.contains("env_rustfmt="),
            "fake cargo fmt should receive an explicit RUSTFMT shim: {log}"
        );
        assert!(
            log.lines().any(|line| line.starts_with("rustfmt ")),
            "cargo fmt should invoke the selected toolchain's rustfmt: {log}"
        );
    }
}

#[test]
fn cargo_fmt_no_cache_leaves_rustfmt_direct() {
    let cache_root = unique_temp_dir("cargo-fmt-no-cache-direct");
    let log_path = cache_root.join("tool.log");
    let source_path = write_rustfmt_source(&cache_root);
    let (rustup, cargo, rustc, _rustfmt, _zccache) =
        install_fake_cargo_fmt_toolchain(&log_path, &source_path);

    let output = isolated_soldr_command()
        .args(["--no-cache", "cargo", "fmt"])
        .current_dir(&cache_root)
        .env("SOLDR_CACHE_DIR", &cache_root)
        .env("SOLDR_TEST_CARGO_BIN", &cargo)
        .env("SOLDR_TEST_RUSTC_BIN", &rustc)
        .env("SOLDR_TEST_RUSTUP_BIN", &rustup)
        .env("PATH", isolated_test_path())
        .env_remove("RUSTFMT")
        .env_remove("CARGO_HOME")
        .env_remove("RUSTUP_HOME")
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("ZCCACHE_CACHE_DIR")
        .env_remove("SOLDR_MANAGED_ZCCACHE_CACHE_DIR")
        .env_remove("ZCCACHE_DISABLE")
        .output()
        .expect("failed to run no-cache cargo fmt with fake tools");

    assert!(
        output.status.success(),
        "no-cache cargo fmt failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let log = fs::read_to_string(&log_path).expect("failed to read fake tool log");
    let rustfmt_line = log
        .lines()
        .find(|line| line.starts_with("rustfmt "))
        .unwrap_or_else(|| panic!("no-cache cargo fmt should invoke rustfmt directly: {log}"));
    assert!(
        path_display_variants(&source_path)
            .iter()
            .any(|path| rustfmt_line.contains(path)),
        "no-cache cargo fmt should pass the source path to direct rustfmt: {log}"
    );
    assert!(
        !log.contains("zccache wrapper"),
        "no-cache cargo fmt should not route rustfmt through zccache: {log}"
    );
}

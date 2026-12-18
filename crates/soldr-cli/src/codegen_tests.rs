use super::*;

#[test]
fn native_linux_includes_release_and_tests() {
    let host = "x86_64-unknown-linux-gnu";
    for verb in ["build", "test", "nextest", "run", "bench"] {
        for release in [false, true] {
            let args = if release {
                vec!["--release".into()]
            } else {
                vec![]
            };
            assert!(candidate("auto", verb, host, &args).unwrap());
            assert!(!candidate("llvm", verb, host, &args).unwrap());
            assert!(candidate("forge", verb, host, &args).unwrap());
        }
    }
    assert!(!candidate(
        "auto",
        "build",
        host,
        &["--target=wasm32-unknown-unknown".into()]
    )
    .unwrap());
}

#[test]
fn unsupported_hosts_and_overrides() {
    for host in [
        "x86_64-apple-darwin",
        "aarch64-pc-windows-msvc",
        "x86_64-unknown-linux-musl",
        // Upstream gates Windows behind FORGE_EXPERIMENTAL_WINDOWS (soldr#5161).
        "x86_64-pc-windows-msvc",
    ] {
        assert!(!candidate("auto", "test", host, &[]).unwrap());
        assert!(candidate("forge", "test", host, &[]).is_err());
        assert!(candidate("bogus", "test", host, &[]).is_err());
    }
}

/// macOS arm64 has a published plugin, but only explicit `forge` selects
/// it; `auto` stays on LLVM (soldr#5161).
#[test]
fn darwin_arm64_is_explicit_opt_in() {
    let host = "aarch64-apple-darwin";
    for verb in ["build", "test", "nextest", "run"] {
        assert!(
            !candidate("auto", verb, host, &[]).unwrap(),
            "{host} {verb}"
        );
        assert!(
            candidate("forge", verb, host, &[]).unwrap(),
            "{host} {verb}"
        );
        assert!(
            !candidate("llvm", verb, host, &[]).unwrap(),
            "{host} {verb}"
        );
    }
    assert!(candidate(
        "forge",
        "build",
        host,
        &["--target=wasm32-unknown-unknown".into()]
    )
    .is_err());
}

#[test]
fn host_helpers_do_not_load_the_plugin() {
    for (name, kind, expected) in [
        ("build_script_build", "bin", false),
        ("derive", "proc-macro", false),
        ("demo", "lib", true),
    ] {
        let args = [
            "--crate-name",
            name,
            "--crate-type",
            kind,
            "--emit=dep-info,link",
        ]
        .map(str::to_owned);
        assert_eq!(codegen_unit(&args), expected);
    }
}

#[test]
fn assembler_uses_only_the_driver_from_soldrs_native_cc_wrapper() {
    assert_eq!(
        assembler_driver("/some dir/zccache-soldr /usr/bin/cc"),
        Some("/usr/bin/cc")
    );
    assert_eq!(assembler_driver("ccache clang"), None);
    assert_eq!(assembler_driver("/usr/bin/cc"), None);
}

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
/// it; `auto` stays on LLVM (evaluated in soldr#5165).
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

const HOST: &str = "x86_64-unknown-linux-gnu";
const PLUGIN: &str = "nightly:/opt/rustc-codegen-forge-abc/librustc_codegen_forge.so";

fn lib_unit(extra: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = [
        "rustc",
        "--crate-name",
        "demo",
        "--edition=2021",
        "src/lib.rs",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata,link",
        "-C",
        "metadata=0123",
        "-C",
        "extra-filename=-0123",
        "--out-dir",
        "/w/target/debug/deps",
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args
}

/// soldr#5173: the backend no longer travels through a RUSTFLAGS `--cfg`
/// marker that re-keys every unit. The wrapper decides per unit: a
/// code-generating unit for the host gets the plugin with no marker at all.
#[test]
fn host_codegen_unit_gets_the_plugin_without_a_rustflags_marker() {
    let (args, unit) = inject_with(Cow::Owned(lib_unit(&[])), Some(PLUGIN), HOST);
    assert!(
        args.iter().any(
            |a| a == "-Zcodegen-backend=/opt/rustc-codegen-forge-abc/librustc_codegen_forge.so"
        ),
        "{args:?}"
    );
    assert!(
        unit.expect("a code-generating unit records its backend")
            .forge
    );
}

/// A unit built for another target (a build script's nested cargo, say)
/// never loads the host plugin.
#[test]
fn other_target_units_stay_on_llvm() {
    for target in [
        ["--target", "wasm32-unknown-unknown"].as_slice(),
        ["--target=aarch64-unknown-linux-gnu"].as_slice(),
    ] {
        let (args, unit) = inject_with(Cow::Owned(lib_unit(target)), Some(PLUGIN), HOST);
        assert!(
            !args.iter().any(|a| a.contains("codegen-backend")),
            "{args:?}"
        );
        assert!(!unit.expect("still a code-generating unit").forge);
    }
    let (args, _) = inject_with(
        Cow::Owned(lib_unit(&["--target", HOST])),
        Some(PLUGIN),
        HOST,
    );
    assert!(args.iter().any(|a| a.starts_with("-Zcodegen-backend=")));
}

/// Build scripts and proc-macros generate no code that depends on the
/// backend, so they carry no backend identity and are shared by Forge and
/// LLVM builds.
#[test]
fn host_helpers_carry_no_backend_identity() {
    for kind in [["--crate-type", "proc-macro"], ["--crate-type", "bin"]] {
        let mut args = lib_unit(&[]);
        let at = args.iter().position(|a| a == "lib").unwrap();
        args[at - 1] = kind[0].into();
        args[at] = kind[1].into();
        if kind[1] == "bin" {
            args[2] = "build_script_build".into();
        }
        let (out, unit) = inject_with(Cow::Owned(args), Some(PLUGIN), HOST);
        assert!(!out.iter().any(|a| a.contains("codegen-backend")));
        assert!(unit.is_none(), "{kind:?}");
    }
}

/// The identity is written into rustc's dep-info as an `env-dep`, which
/// Cargo fingerprints for that unit alone: switching backends rebuilds the
/// code-generating units and nothing else. The file is replaced, never
/// appended in place, so a dep-info hard-linked from the cache is untouched.
#[test]
fn dep_info_identity_replaces_the_file_and_is_idempotent() {
    let dir = kernal_api::fs::TemporaryDirectory::in_directory(std::env::temp_dir(), "codegen-d-")
        .unwrap();
    let out_dir = dir.path().join("deps");
    std::fs::create_dir_all(&out_dir).unwrap();
    let d = out_dir.join("demo-0123.d");
    std::fs::write(&d, "demo.rlib: src/lib.rs\n\nsrc/lib.rs:\n").unwrap();
    let cache_copy = dir.path().join("cached.d");
    std::fs::hard_link(&d, &cache_copy).unwrap();

    let mut args = lib_unit(&[]);
    let at = args
        .iter()
        .position(|a| a == "/w/target/debug/deps")
        .unwrap();
    args[at] = out_dir.to_string_lossy().into_owned();
    let (_, unit) = inject_with(Cow::Owned(args.clone()), Some(PLUGIN), HOST);
    let unit = unit.unwrap();
    unit.record_with(Some("forge:abc")).unwrap();
    unit.record_with(Some("forge:abc")).unwrap();
    let text = std::fs::read_to_string(&d).unwrap();
    assert_eq!(
        text.matches("# env-dep:SOLDR_CODEGEN_IDENTITY").count(),
        1,
        "{text}"
    );
    assert!(
        text.ends_with("# env-dep:SOLDR_CODEGEN_IDENTITY=forge:abc\n"),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(&cache_copy).unwrap(),
        "demo.rlib: src/lib.rs\n\nsrc/lib.rs:\n",
        "a hard-linked cache copy must not change"
    );

    let (_, llvm) = inject_with(Cow::Owned(args), None, HOST);
    llvm.unwrap().record_with(None).unwrap();
    let text = std::fs::read_to_string(&d).unwrap();
    assert!(!text.contains("=forge:abc"), "{text}");
    assert!(
        text.ends_with("# env-dep:SOLDR_CODEGEN_IDENTITY\n"),
        "{text}"
    );
}

/// `soldr cook` runs `cargo chef cook`; it must select the backend the build
/// after it uses, or the cooked units are rebuilt (soldr#5173).
#[test]
fn chef_cook_selects_like_the_build_that_follows() {
    let cook = ["cook".to_string(), "--release".to_string()];
    assert!(candidate("auto", "chef", HOST, &cook).unwrap());
    assert!(!candidate("auto", "chef", HOST, &["prepare".to_string()]).unwrap());
}

/// soldr#5671 (FLAKE-04): `clippy` and `check` compile host `[build-dependencies]`
/// libraries (such as `kernal_api` for `soldr-fetch/build.rs`) with
/// `--emit=dep-info,metadata,link`. Selecting the same backend as `nextest` /
/// `build` keeps those units fresh across `clippy` -> `nextest-compile`, while
/// metadata-only check units (`--emit=dep-info,metadata`) still skip the plugin.
#[test]
fn clippy_and_check_select_same_backend_as_nextest_without_touching_metadata_units() {
    for verb in ["clippy", "check"] {
        assert!(candidate("auto", verb, HOST, &[]).unwrap(), "{verb}");
        assert!(!candidate("llvm", verb, HOST, &[]).unwrap(), "{verb}");
        assert!(candidate("forge", verb, HOST, &[]).unwrap(), "{verb}");
    }

    let mut metadata_only = lib_unit(&[]);
    let emit_idx = metadata_only
        .iter()
        .position(|arg| arg.starts_with("--emit="))
        .expect("emit flag");
    metadata_only[emit_idx] = "--emit=dep-info,metadata".into();
    let (args, unit) = inject_with(Cow::Owned(metadata_only), Some(PLUGIN), HOST);
    assert!(
        !args.iter().any(|arg| arg.contains("codegen-backend")),
        "metadata-only units must never load the Forge plugin: {args:?}"
    );
    assert!(
        unit.is_none(),
        "metadata-only units must not stamp SOLDR_CODEGEN_IDENTITY"
    );
}

/// In a manylinux_2_28 container rustc cannot load the plugin and fails on
/// every unit, so `auto` has to use LLVM there and `forge` has to say why.
#[test]
fn a_host_with_an_older_glibc_does_not_get_the_plugin() {
    let plugin = crate::fetch::forge::Plugin {
        path: PathBuf::new(),
        digest: String::new(),
        requires: crate::fetch::forge::GlibcVersion::parse("2.34"),
    };
    let loads = |backend, host| plugin_loads(backend, &plugin, host);
    assert!(!loads(CodegenBackend::Auto, Some("2.28")).unwrap());
    let error = loads(CodegenBackend::Forge, Some("2.28")).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("needs glibc 2.34 and this host has 2.28"),
        "{error}"
    );
    for host in [Some("2.34"), Some("2.41"), None] {
        assert!(loads(CodegenBackend::Auto, host).unwrap(), "{host:?}");
    }
}

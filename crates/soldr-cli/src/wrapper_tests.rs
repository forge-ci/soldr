use super::*;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn nested_driver_build_is_detected_with_version_from_registry_path() {
    let detected = nested_dylint_driver_build(&args(&[
        "--crate-name",
        "dylint_driver",
        "--edition=2021",
        "/home/u/.cargo/registry/src/index.crates.io-abc/dylint_driver-6.0.2/src/main.rs",
        "--emit=link",
    ]));
    assert_eq!(detected.as_deref(), Some("6.0.2"));

    // `--crate-name=<value>` spelling.
    let detected =
        nested_dylint_driver_build(&args(&["--crate-name=dylint_driver", "src/main.rs"]));
    assert_eq!(detected.as_deref(), Some("unknown"));
}

#[test]
fn executing_the_driver_against_user_crates_is_not_a_driver_build() {
    // dylint RUNS the installed driver with the USER's crate names;
    // that must never trip the build guard (soldr#2484).
    assert_eq!(
        nested_dylint_driver_build(&args(
            &["--crate-name", "my_workspace_crate", "src/lib.rs",]
        )),
        None
    );
    // A crate merely depending on a path containing the string is
    // not the driver crate either.
    assert_eq!(
        nested_dylint_driver_build(&args(&[
            "--crate-name",
            "other",
            "/x/dylint_driver-6.0.2/vendored.rs",
        ])),
        None
    );
}

#[test]
fn nested_driver_diagnostic_names_version_preparation_and_opt_in() {
    let message = nested_dylint_driver_diagnostic("6.0.2");
    assert!(message.contains("dylint_driver v6.0.2"), "{message}");
    assert!(message.contains("soldr cargo dylint --all"), "{message}");
    assert!(
        message.contains("SOLDR_ALLOW_DYLINT_DRIVER_BUILD=1"),
        "{message}"
    );
    assert!(message.contains("DYLINT_DRIVER_PATH"), "{message}");
}

/// soldr#5186: a build-script feature probe (cap-primitives, cap-std,
/// rustix) runs `rustc --emit=metadata -o - -`. Only the trailing `-` is
/// the stdin source; `-o -` sends the rmeta to stdout. Replacing both made
/// rustc write its rmeta over the shared content-addressed source, so a
/// concurrent probe of the same feature read rmeta instead of Rust and
/// reported the feature missing.
#[test]
fn stdin_spill_replaces_the_source_operand_not_the_output_operand() {
    let probe = args(&[
        "soldr",
        "/toolchain/bin/rustc",
        "--crate-type=rlib",
        "--emit=metadata",
        "--target",
        "x86_64-pc-windows-gnu",
        "-o",
        "-",
        "-",
    ]);
    assert!(reads_stdin_source(&probe[2..]));
    let replaced = replace_stdin_source(&probe, "/tmp/soldr-stdin-abc.rs");
    assert_eq!(
        replaced[6..],
        args(&["-o", "-", "/tmp/soldr-stdin-abc.rs"])[..],
        "only the source operand may be redirected to the shared stdin file"
    );

    // `-o -` alone writes to stdout; the source is a real file, so stdin
    // is not read and nothing is replaced.
    let to_stdout = args(&["--emit=metadata", "-o", "-", "src/lib.rs"]);
    assert!(!reads_stdin_source(&to_stdout));
}

#[test]
fn stdin_source_path_is_content_addressed() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let bytes = format!("fn main() {{ let _ = {nonce}; }}\n");
    // soldr#2006: an explicit root, not the process-wide memoized one --
    // otherwise another test's TempDir can own it and delete it under us.
    let root = kernal_api::fs::TemporaryDirectory::new().expect("scratch root");
    let file = materialize_stdin_source_in(root.path(), bytes.as_bytes()).unwrap();
    let hash = zccache::hash::hash_bytes(bytes.as_bytes()).to_hex();
    let name = file.path().file_name().unwrap().to_string_lossy();

    assert_eq!(name.as_ref(), format!("soldr-stdin-{}.rs", &hash[..16]));
    assert_eq!(std::fs::read(file.path()).unwrap(), bytes.as_bytes());

    let same = materialize_stdin_source_in(root.path(), bytes.as_bytes()).unwrap();
    assert_eq!(same.path(), file.path());
}

#[test]
fn stdin_source_paths_do_not_collide_for_distinct_content() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    // soldr#2006: an explicit root, not the process-wide memoized one --
    // otherwise another test's TempDir can own it and delete it under us.
    let root = kernal_api::fs::TemporaryDirectory::new().expect("scratch root");
    let a = materialize_stdin_source_in(
        root.path(),
        format!("const A: u128 = {nonce};\n").as_bytes(),
    )
    .unwrap();
    let b = materialize_stdin_source_in(
        root.path(),
        format!("const B: u128 = {};\n", nonce + 1).as_bytes(),
    )
    .unwrap();

    assert_ne!(a.path(), b.path());
}

#[test]
fn stale_corrupt_full_hash_stdin_temp_file_is_replaced_atomically() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("scratch root");
    let bytes = b"fn main() { println!(\"hello 4100\"); }\n";
    let hex = zccache::hash::hash_bytes(bytes).to_hex();
    let short_path = root.path().join(format!("soldr-stdin-{}.rs", &hex[..16]));
    let full_path = root.path().join(format!("soldr-stdin-{hex}.rs"));
    std::fs::write(&short_path, b"different-short").unwrap();
    std::fs::write(&full_path, b"truncated-corrupt").unwrap();

    let file = materialize_stdin_source_in(root.path(), bytes).expect("heal stale temp");
    assert_eq!(file.path(), full_path.as_path());
    assert_eq!(std::fs::read(file.path()).unwrap(), bytes);
}

// -------- is_non_cacheable_rustc (issue #980, L2) --------

/// Build a wrapper-shaped argv: argv[0] is the soldr binary, argv[1]
/// is the tool path, argv[2..] are the rustc args under test.
fn wrapper_argv(rustc_args: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = vec!["soldr".into(), "rustc".into()];
    v.extend(rustc_args.iter().map(|s| (*s).to_string()));
    v
}

#[test]
fn nested_workspace_wrapper_drops_real_compiler_path() {
    let workspace_tool = format!("{}-{}", "clippy", "driver");
    let argv = vec![
        "soldr".into(),
        format!("C:/toolchain/{workspace_tool}.exe"),
        "C:/toolchain/rustc.exe".into(),
        "--crate-name".into(),
        "demo".into(),
        "src/lib.rs".into(),
    ];

    let normalized = normalize_nested_workspace_wrapper_args(&argv, &workspace_tool);

    assert_eq!(
        normalized.as_ref(),
        &[
            "soldr",
            &format!("C:/toolchain/{workspace_tool}.exe"),
            "--crate-name",
            "demo",
            "src/lib.rs",
        ]
    );
}

#[test]
fn wrapper_normalization_preserves_other_argument_shapes() {
    let workspace_tool = format!("{}-{}", "clippy", "driver");
    let direct_workspace_argv = vec![
        "soldr".into(),
        workspace_tool.clone(),
        "--crate-name".into(),
        "demo".into(),
        "src/lib.rs".into(),
    ];
    let rustc_argv = wrapper_argv(&["--crate-name", "demo", "src/lib.rs"]);
    let compiler_named_source_argv = vec![
        "soldr".into(),
        workspace_tool.clone(),
        format!("{}.rs", WRAPPER_PASSTHROUGH_TOOLS[0]),
        "--crate-name".into(),
        "demo".into(),
    ];

    assert!(matches!(
        normalize_nested_workspace_wrapper_args(&direct_workspace_argv, &workspace_tool),
        std::borrow::Cow::Borrowed(_)
    ));
    assert!(matches!(
        normalize_nested_workspace_wrapper_args(&rustc_argv, "rustc"),
        std::borrow::Cow::Borrowed(_)
    ));
    assert!(matches!(
        normalize_nested_workspace_wrapper_args(&compiler_named_source_argv, &workspace_tool),
        std::borrow::Cow::Borrowed(_)
    ));
}

#[test]
fn non_cacheable_print_mode_detected() {
    // `--print=cfg` is a metadata probe — never compiles, never
    // benefits from zccache.
    let argv = wrapper_argv(&["--print=cfg"]);
    assert!(is_non_cacheable_rustc(&argv));
}

#[test]
fn non_cacheable_emit_dep_info_only_detected() {
    // Cargo's dep-graph refresh: `--emit=dep-info` produces no
    // object code, so wrapper round-trip is wasted.
    let argv = wrapper_argv(&["--emit=dep-info", "--crate-name=foo"]);
    assert!(is_non_cacheable_rustc(&argv));
}

#[test]
fn cacheable_emit_link_metadata_not_flagged() {
    // A normal compile that emits link + metadata MUST still flow
    // through zccache.
    let argv = wrapper_argv(&["--emit=link,metadata"]);
    assert!(!is_non_cacheable_rustc(&argv));
}

#[test]
fn cacheable_no_emit_no_print_not_flagged() {
    // No `--emit`, no `--print` → normal compile, must remain
    // cacheable.
    let argv = wrapper_argv(&["src/lib.rs"]);
    assert!(!is_non_cacheable_rustc(&argv));
}

#[test]
fn clippy_driver_routes_through_embedded_zccache() {
    assert!(routes_through_embedded_zccache("rustc"));
    assert!(routes_through_embedded_zccache("clippy-driver"));
    assert!(!routes_through_embedded_zccache("rustfmt"));
    assert!(!routes_through_embedded_zccache("rustdoc"));
}

/// soldr#5798: build-script feature probes (stdin `-`, stdout `-o -`, and
/// non-link probes writing under `OUT_DIR`) deliberately exit non-zero on
/// stable Rust (E0554) and must bypass zccache instead of inflating
/// session `compile_errors`.
#[test]
fn build_script_feature_probes_are_classified_non_cacheable() {
    // cap-primitives / cap-std stdin + stdout probe.
    let cap_probe = wrapper_argv(&[
        "--crate-type=rlib",
        "--emit=metadata",
        "--target",
        "x86_64-unknown-linux-gnu",
        "-o",
        "-",
        "-",
    ]);
    assert!(is_non_cacheable_rustc(&cap_probe));

    // rustix stdin probe writing to OUT_DIR.
    let rustix_probe = wrapper_argv(&[
        "--crate-type=rlib",
        "--emit=metadata",
        "-o",
        "/target/debug/build/rustix-abc/out/rustix_test_can_compile",
        "-",
    ]);
    assert!(is_non_cacheable_rustc(&rustix_probe));

    // `-o -` with a file source is still non-cacheable (stdout output).
    let stdout_probe = wrapper_argv(&["--emit=metadata", "-o", "-", "probe.rs"]);
    assert!(is_non_cacheable_rustc(&stdout_probe));

    // proc-macro2 / thiserror / anyhow build.rs probes under $OUT_DIR/probe.
    let out_dir = std::path::Path::new("/target/debug/build/thiserror-123/out");
    let thiserror_probe = wrapper_argv(&[
        "--edition=2018",
        "--crate-name=thiserror",
        "--crate-type=lib",
        "--cap-lints=allow",
        "--emit=dep-info,metadata",
        "--out-dir",
        "/target/debug/build/thiserror-123/out/probe",
        "build/probe.rs",
    ]);
    assert!(is_build_script_probe_rustc(&thiserror_probe, Some(out_dir)));
    assert!(!is_build_script_probe_rustc(&thiserror_probe, None));

    // Normal Cargo crate compilation with OUT_DIR set in env (writes to
    // deps, carries -C metadata, and emits link) stays cacheable.
    let normal_crate = wrapper_argv(&[
        "--edition=2021",
        "--crate-name=thiserror",
        "--crate-type=lib",
        "--emit=dep-info,metadata,link",
        "-C",
        "metadata=abc123",
        "-C",
        "extra-filename=-abc123",
        "--out-dir",
        "/target/debug/deps",
        "src/lib.rs",
    ]);
    assert!(!is_build_script_probe_rustc(&normal_crate, Some(out_dir)));

    // Cargo `check` / pipelined metadata-only compile writes to deps, not OUT_DIR.
    let cargo_check = wrapper_argv(&[
        "--crate-name=thiserror",
        "--crate-type=lib",
        "--emit=dep-info,metadata",
        "-C",
        "metadata=abc123",
        "--out-dir",
        "/target/debug/deps",
        "src/lib.rs",
    ]);
    assert!(!is_build_script_probe_rustc(&cargo_check, Some(out_dir)));

    // Nested cargo check targeting a subdir of OUT_DIR still carries `-C metadata=`.
    let nested_cargo = wrapper_argv(&[
        "--crate-name=helper",
        "--crate-type=lib",
        "--emit=dep-info,metadata",
        "-C",
        "metadata=nested99",
        "--out-dir",
        "/target/debug/build/thiserror-123/out/nested/debug/deps",
        "src/lib.rs",
    ]);
    assert!(!is_build_script_probe_rustc(&nested_cargo, Some(out_dir)));

    // Nested rustc compile into OUT_DIR without `--emit` defaults to emitting
    // `link` (e.g. an rlib built from build.rs) and must stay routed through
    // the broker/zccache (soldr#5798 contributor_mode regression).
    let default_link_nested = wrapper_argv(&[
        "--crate-name",
        "nested",
        "--crate-type",
        "lib",
        "src/lib.rs",
        "--out-dir",
        "/target/debug/build/thiserror-123/out",
    ]);
    assert!(!is_build_script_probe_rustc(
        &default_link_nested,
        Some(out_dir)
    ));
}

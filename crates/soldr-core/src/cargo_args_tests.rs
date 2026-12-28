use super::*;

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_string()).collect()
}

/// forge-ci/soldr#5132: `target_arg_value` must stop at `--` for ordinary
/// Cargo invocations and ignore empty `--target=`.
#[test]
fn issue_5132_target_arg_value_stops_at_double_dash() {
    assert_eq!(
        target_arg_value(&argv(&["run", "--", "--target", "foo"])),
        None
    );
    assert_eq!(
        target_arg_value(&argv(&["run", "--", "--target=foo"])),
        None
    );
    assert_eq!(target_arg_value(&argv(&["build", "--target="])), None);
    assert_eq!(
        target_arg_value(&argv(&["build", "--target", "aarch64-apple-darwin"])),
        Some("aarch64-apple-darwin".to_string())
    );
    assert_eq!(
        target_arg_value(&argv(&[
            "dylint",
            "--all",
            "--",
            "--target",
            "aarch64-apple-darwin"
        ])),
        Some("aarch64-apple-darwin".to_string())
    );
    assert_eq!(
        target_arg_value(&argv(&[
            "dylint",
            "--all",
            "--",
            "--workspace",
            "--",
            "--target",
            "ignored"
        ])),
        None
    );
}

#[test]
fn parsed_cargo_invocation_honors_globals_profiles_and_separators() {
    let parsed = ParsedCargoInvocation::parse(&argv(&[
        "+nightly",
        "--manifest-path",
        "foo/Cargo.toml",
        "-j4",
        "--target-dir=/tmp/t",
        "build",
        "-r",
        "--target",
        "x86_64-pc-windows-msvc",
        "--target=aarch64-apple-darwin",
        "--target=",
        "--",
        "--profile",
        "ignored",
    ]));
    assert_eq!(parsed.toolchain.as_deref(), Some("nightly"));
    assert_eq!(
        parsed.subcommand,
        Some(CargoSubcommand::Builtin(BuiltinCargoVerb::Build))
    );
    assert_eq!(parsed.manifest_path.as_deref(), Some("foo/Cargo.toml"));
    assert_eq!(parsed.jobs.as_deref(), Some("4"));
    assert_eq!(parsed.target_dir.as_deref(), Some("/tmp/t"));
    assert_eq!(parsed.effective_profile(), Some(CargoProfile::Release));
    assert_eq!(
        parsed.targets,
        vec![
            "x86_64-pc-windows-msvc".to_string(),
            "aarch64-apple-darwin".to_string()
        ]
    );
    assert_eq!(parsed.single_target(), None);
}

#[test]
fn parsed_cargo_invocation_handles_nextest_cargo_profile_vs_nextest_profile() {
    let nextest_cargo = ParsedCargoInvocation::parse(&argv(&[
        "--manifest-path",
        "Cargo.toml",
        "nextest",
        "run",
        "--profile",
        "ci",
        "--cargo-profile",
        "ci-nextest",
    ]));
    assert_eq!(
        nextest_cargo.subcommand,
        Some(CargoSubcommand::Nextest(NextestVerb::Run))
    );
    assert_eq!(
        nextest_cargo.effective_profile(),
        CargoProfile::parse("ci-nextest")
    );
    assert!(nextest_cargo.is_executing_nextest_run());

    let nextest_default =
        ParsedCargoInvocation::parse(&argv(&["nextest", "run", "--profile", "perf"]));
    assert_eq!(
        nextest_default.effective_profile(),
        Some(CargoProfile::Test)
    );
}

#[test]
fn cargo_profile_mappings_match_cargo_rules() {
    assert_eq!(CargoProfile::Dev.target_dir_name(), "debug");
    assert_eq!(CargoProfile::Dev.cook_index_name(), "dev");
    assert_eq!(CargoProfile::Dev.env_segment(), "DEV");

    assert_eq!(CargoProfile::Test.target_dir_name(), "debug");
    assert_eq!(CargoProfile::Test.cook_index_name(), "dev");
    assert_eq!(CargoProfile::Test.env_segment(), "TEST");

    assert_eq!(CargoProfile::Release.target_dir_name(), "release");
    assert_eq!(CargoProfile::Release.cook_index_name(), "release");
    assert_eq!(CargoProfile::Release.env_segment(), "RELEASE");

    assert_eq!(CargoProfile::Bench.target_dir_name(), "release");
    assert_eq!(CargoProfile::Bench.cook_index_name(), "release");
    assert_eq!(CargoProfile::Bench.env_segment(), "BENCH");

    let custom = CargoProfile::parse("ci-nextest").expect("custom profile");
    assert_eq!(custom.target_dir_name(), "ci-nextest");
    assert_eq!(custom.cook_index_name(), "ci-nextest");
    assert_eq!(custom.env_segment(), "CI_NEXTEST");
    assert_eq!(CargoProfile::parse(""), None);
}

#[test]
fn cargo_subcommand_predicates_cover_watch_chef_dylint_and_unknown() {
    let watch_build = ParsedCargoInvocation::parse(&argv(&["watch", "-x", "build"]));
    let sub = watch_build.subcommand.expect("watch");
    assert!(sub.engages_build_hooks());
    assert!(sub.may_compile_unmediated());
    assert!(!sub.should_apply_rustfmt_shim());

    let watch_fmt = ParsedCargoInvocation::parse(&argv(&["watch", "-s", "cargo +nightly fmt"]));
    let sub = watch_fmt.subcommand.expect("watch fmt");
    assert!(!sub.engages_build_hooks());
    assert!(sub.may_compile_unmediated());
    assert!(sub.should_apply_rustfmt_shim());

    let chef_prepare = ParsedCargoInvocation::parse(&argv(&["chef", "prepare"]));
    let sub = chef_prepare.subcommand.expect("chef prepare");
    assert!(sub.engages_build_hooks());
    assert!(sub.is_metadata_only());
    assert_eq!(sub.default_profile(), None);

    let chef_cook = ParsedCargoInvocation::parse(&argv(&["chef", "cook"]));
    let sub = chef_cook.subcommand.expect("chef cook");
    assert!(sub.engages_build_hooks());
    assert!(!sub.is_metadata_only());
    assert_eq!(sub.default_profile(), Some(CargoProfile::Dev));

    let unknown = CargoSubcommand::from_token("future-plugin");
    assert!(!unknown.engages_build_hooks());
    assert!(unknown.may_compile_unmediated());
    assert!(!unknown.is_metadata_only());
    assert!(!unknown.builds_pyo3());
}

#[test]
fn non_compiling_commands_and_separator_adjacent_flags_stay_safe() {
    assert_eq!(
        ParsedCargoInvocation::parse(&argv(&["clean", "--release"])).effective_profile(),
        None
    );
    assert_eq!(
        ParsedCargoInvocation::parse(&argv(&["clean", "-r"])).effective_profile(),
        None
    );
    assert_eq!(
        ParsedCargoInvocation::parse(&argv(&["chef", "prepare", "--profile", "dev"]))
            .effective_profile(),
        None
    );
    assert_eq!(
        ParsedCargoInvocation::parse(&argv(&["nextest", "show-config"])).effective_profile(),
        None
    );
    assert_eq!(
        ParsedCargoInvocation::parse(&argv(&["nextest", "self"])).effective_profile(),
        None
    );

    // Value-taking flags directly before `--` must not skip over `--`.
    let leading = ParsedCargoInvocation::parse(&argv(&["--manifest-path", "--", "build"]));
    assert_eq!(leading.subcommand, None);
    assert_eq!(
        first_cargo_subcommand(&argv(&["--manifest-path", "--", "build"])),
        None
    );

    let nextest_sep =
        ParsedCargoInvocation::parse(&argv(&["nextest", "run", "--profile", "--", "--release"]));
    assert_eq!(nextest_sep.effective_profile(), Some(CargoProfile::Test));
}

#[test]
fn cargo_invocation_parses_packages_features_and_target_kinds() {
    let args = argv(&[
        "test",
        "--workspace",
        "-p",
        "alpha",
        "--package=beta",
        "-pgamma",
        "--exclude",
        "delta",
        "--exclude=epsilon",
        "-F",
        "feat1",
        "-Ffeat2,feat3",
        "--features=feat4",
        "--all-features",
        "--no-default-features",
        "--lib",
        "--bins",
        "--bin=cli",
        "--tests",
        "--test",
        "integration",
        "--benches",
        "--bench=micro",
        "--examples",
        "--example",
        "demo",
        "--all-targets",
        "--doc",
        "--",
        "-p",
        "post-sep-pkg",
        "-Fpost-sep-feat",
    ]);

    let inv = CargoInvocation::parse(&args);
    assert_eq!(
        inv.subcommand,
        Some(CargoSubcommand::Builtin(BuiltinCargoVerb::Test))
    );
    assert!(inv.packages.workspace);
    assert_eq!(inv.packages.packages, vec!["alpha", "beta", "gamma"]);
    assert_eq!(inv.packages.excludes, vec!["delta", "epsilon"]);
    assert!(inv.features.all_features);
    assert!(inv.features.no_default_features);
    assert_eq!(inv.features.features, vec!["feat1", "feat2,feat3", "feat4"]);
    assert_eq!(
        inv.features.split_feature_names(),
        vec!["feat1", "feat2", "feat3", "feat4"]
    );
    assert!(inv.target_kinds.lib());
    assert!(inv.target_kinds.bins());
    assert_eq!(inv.target_kinds.bin_names, vec!["cli"]);
    assert!(inv.target_kinds.tests());
    assert_eq!(inv.target_kinds.test_names, vec!["integration"]);
    assert!(inv.target_kinds.benches());
    assert_eq!(inv.target_kinds.bench_names, vec!["micro"]);
    assert!(inv.target_kinds.examples());
    assert_eq!(inv.target_kinds.example_names, vec!["demo"]);
    assert!(inv.target_kinds.all_targets());
    assert!(inv.target_kinds.doc());
}

#[test]
fn cargo_invocation_parses_paths_offline_format_and_separator() {
    let args = argv(&[
        "+nightly",
        "-C",
        "subdir",
        "--manifest-path=app/Cargo.toml",
        "--target-dir",
        "/tmp/out",
        "--config",
        "build.jobs=4",
        "test",
        "--offline",
        "--locked",
        "--frozen",
        "--message-format=json-render-diagnostics",
        "--color",
        "always",
        "--no-cache",
        "--target",
        "x86_64-unknown-linux-gnu",
        "-r",
        "--",
        "--target=aarch64-apple-darwin",
        "--config=net.offline=false",
        "--release",
        "--no-cache",
        "--offline",
        "--message-format=short",
    ]);

    let inv = CargoInvocation::parse(&args);
    assert_eq!(inv.toolchain.as_deref(), Some("nightly"));
    assert_eq!(inv.change_dir.as_deref(), Some(Path::new("subdir")));
    assert_eq!(
        inv.manifest_path.as_deref(),
        Some(Path::new("app/Cargo.toml"))
    );
    assert_eq!(inv.target_dir.as_deref(), Some(Path::new("/tmp/out")));
    assert_eq!(inv.config_overrides, vec!["build.jobs=4"]);
    assert!(inv.offline.offline);
    assert!(inv.offline.locked);
    assert!(inv.offline.frozen);
    assert_eq!(
        inv.message_format,
        Some(CargoMessageFormat::JsonRenderDiagnostics)
    );
    assert_eq!(inv.color, Some(CargoColorChoice::Always));
    assert!(inv.no_cache);
    assert_eq!(inv.explicit_profile, Some(CargoProfile::Release));
    assert_eq!(inv.effective_profile(), Some(CargoProfile::Release));
    assert_eq!(
        inv.targets,
        vec![crate::core::TargetSpec::parse("x86_64-unknown-linux-gnu").unwrap()]
    );
    let sep = args.iter().position(|a| a == "--").unwrap();
    assert_eq!(inv.passthrough_separator, Some(sep));
    assert_eq!(inv.passthrough_args(&args), &args[sep + 1..]);
}

#[test]
fn span_indexed_target_rewriters_never_cross_double_dash() {
    let args = argv(&[
        "run",
        "--target",
        "win-x64",
        "--target=mac-arm64",
        "--",
        "--target",
        "win-x64",
        "--target=mac-arm64",
    ]);
    let rewritten = rewrite_targets(&args, |raw| match raw {
        "win-x64" => Some("x86_64-pc-windows-msvc".into()),
        "mac-arm64" => Some("aarch64-apple-darwin".into()),
        _ => None,
    });
    assert_eq!(
        rewritten.as_ref(),
        &argv(&[
            "run",
            "--target",
            "x86_64-pc-windows-msvc",
            "--target=aarch64-apple-darwin",
            "--",
            "--target",
            "win-x64",
            "--target=mac-arm64",
        ])
    );

    let post_only = argv(&["run", "--", "--target=x86_64-unknown-linux-gnu.2.17"]);
    let stripped = strip_glibc_floors(&post_only);
    assert!(matches!(stripped, std::borrow::Cow::Borrowed(_)));
    assert_eq!(stripped.as_ref(), post_only.as_slice());

    let mixed = argv(&[
        "run",
        "--target",
        "x86_64-unknown-linux-gnu.2.17",
        "--",
        "--target",
        "x86_64-unknown-linux-gnu.2.17",
    ]);
    assert_eq!(
        strip_glibc_floors(&mixed).as_ref(),
        &argv(&[
            "run",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--",
            "--target",
            "x86_64-unknown-linux-gnu.2.17",
        ])
    );
}

#[test]
fn span_indexed_splice_and_config_helpers_never_cross_double_dash() {
    let (cleaned, changed) = strip_flag(
        &argv(&[
            "run",
            "--no-cache",
            "--color",
            "always",
            "--",
            "--no-cache",
            "--color",
            "never",
        ]),
        "--no-cache",
        false,
    );
    assert!(changed);
    assert_eq!(
        cleaned,
        argv(&[
            "run",
            "--color",
            "always",
            "--",
            "--no-cache",
            "--color",
            "never"
        ])
    );
    let (cleaned_val, changed_val) = strip_flag(&cleaned, "--color", true);
    assert!(changed_val);
    assert_eq!(
        cleaned_val,
        argv(&["run", "--", "--no-cache", "--color", "never"])
    );

    let (rest, configs) = extract_config_args(&argv(&[
        "run",
        "--config",
        "build.jobs=2",
        "--config=net.offline=true",
        "--",
        "--config",
        "app.toml",
        "--config=user",
    ]));
    assert_eq!(
        rest,
        argv(&["run", "--", "--config", "app.toml", "--config=user"])
    );
    assert_eq!(
        configs,
        argv(&["--config", "build.jobs=2", "--config=net.offline=true"])
    );

    let inserted = insert_before_separator(
        &argv(&["clippy", "--", "-D", "warnings"]),
        &argv(&["--workspace"]),
    );
    assert_eq!(
        inserted,
        argv(&["clippy", "--workspace", "--", "-D", "warnings"])
    );

    let with_fmt = with_message_format(
        &argv(&["clippy", "--", "--message-format=short"]),
        &CargoMessageFormat::JsonRenderDiagnostics,
    );
    assert_eq!(
        with_fmt,
        argv(&[
            "clippy",
            "--message-format=json-render-diagnostics",
            "--",
            "--message-format=short",
        ])
    );
    let already_has_fmt = with_message_format(
        &argv(&["clippy", "--message-format=short", "--", "-D", "warnings"]),
        &CargoMessageFormat::JsonRenderDiagnostics,
    );
    assert_eq!(
        already_has_fmt,
        argv(&["clippy", "--message-format=short", "--", "-D", "warnings"])
    );

    let nextest_inserted = insert_global_args(
        &argv(&["nextest", "run", "--workspace"]),
        &argv(&["--config", "build.jobs=2"]),
    );
    assert_eq!(
        nextest_inserted,
        argv(&["nextest", "run", "--config", "build.jobs=2", "--workspace"])
    );
}

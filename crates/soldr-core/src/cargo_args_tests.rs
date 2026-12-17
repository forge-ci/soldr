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

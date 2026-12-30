use super::*;

#[test]
fn canonical_channel_adds_the_host_once() {
    assert_eq!(
        canonical_channel("nightly-2026-05-28", "x86_64-unknown-linux-gnu"),
        "nightly-2026-05-28-x86_64-unknown-linux-gnu"
    );
    assert_eq!(
        canonical_channel(
            "nightly-2026-05-28-x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu"
        ),
        "nightly-2026-05-28-x86_64-unknown-linux-gnu"
    );
}

#[test]
fn policy_preflight_dependencies_follow_skip_attested_lint_mode() {
    assert_eq!(policy_preflight_dependencies(false), ["rustfmt", "lint-ci"]);
    assert!(policy_preflight_dependencies(true).is_empty());
}

/// soldr#4776: the ci-test Dylint stage checks the targets the manifest
/// declares, the same key `soldr lint` and `./push` read.
#[test]
fn dylint_stage_targets_follow_the_manifest() {
    // The nextest wrapper gives each test a private TMPDIR.
    let dir = std::env::temp_dir().join(format!("dylint-scope-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let manifest = dir.join("Cargo.toml");
    std::fs::write(&manifest, "[workspace]\nmembers = []\n").expect("write manifest");
    assert_eq!(
        dylint_target_args(&dir).expect("default scope"),
        ["--all-targets"]
    );
    std::fs::write(
        &manifest,
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.lint]\n\
         dylint_targets = [\"lib\", \"bins\"]\n",
    )
    .expect("write manifest");
    assert_eq!(
        dylint_target_args(&dir).expect("declared scope"),
        ["--lib", "--bins"]
    );
}

#[test]
fn this_workspace_dylints_only_libraries_and_binaries() {
    let dir = std::env::temp_dir().join(format!("dylint-workspace-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(
        dir.join("Cargo.toml"),
        include_str!("../../../../Cargo.toml"),
    )
    .expect("write workspace manifest");
    let args = dylint_target_args(&dir).expect("workspace scope");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(args, ["--lib", "--bins"]);
}

#[test]
fn skip_attested_lint_plan_runs_policy_preflight_before_nextest_compile() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("temp workspace");
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = []\n")
        .expect("write Cargo.toml");
    std::fs::write(dir.path().join("Cargo.lock"), "version = 4\n").expect("write Cargo.lock");
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\n",
    )
    .expect("write rust-toolchain.toml");

    let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("tokio runtime");
    let invocation = Invocation {
        explain: true,
        format: super::super::model::OutputFormat::Json,
        scope: super::super::model::Scope::default(),
        requested_target: None,
        no_run: false,
        skip_attested_lint: true,
        stage: None,
        nextest_profile: super::super::model::NextestProfileMode::Auto,
        receipt_path: None,
    };
    let plan = runtime
        .block_on(freeze_in(dir.path(), &invocation, true))
        .expect("freeze --skip-attested-lint plan");
    super::super::executor_contract::validate_executor_contract(&plan)
        .expect("executor contract accepts --skip-attested-lint plan");
    let names: Vec<&str> = plan.stages.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "cargo-deny-bans",
            "cargo-audit",
            "cargo-machete",
            "nextest-compile",
            "nextest",
        ]
    );
    for policy in &plan.stages[..3] {
        assert!(policy.depends_on.is_empty());
    }
    assert_eq!(
        plan.stages[3].depends_on,
        ["cargo-deny-bans", "cargo-audit", "cargo-machete"]
    );
    assert_eq!(plan.stages[4].depends_on, ["nextest-compile"]);
    assert_eq!(
        plan.domains.iter().map(|d| d.id).collect::<Vec<_>>(),
        ["stable"]
    );

    let no_run_invocation = Invocation {
        no_run: true,
        ..invocation
    };
    let no_run_plan = runtime
        .block_on(freeze_in(dir.path(), &no_run_invocation, true))
        .expect("freeze --no-run --skip-attested-lint plan");
    super::super::executor_contract::validate_executor_contract(&no_run_plan)
        .expect("executor contract accepts --no-run --skip-attested-lint plan");
    let names: Vec<&str> = no_run_plan.stages.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "cargo-deny-bans",
            "cargo-audit",
            "cargo-machete",
            "nextest-compile",
            "nextest-archive",
        ]
    );
    for policy in &no_run_plan.stages[..3] {
        assert!(policy.depends_on.is_empty());
    }
    assert_eq!(
        no_run_plan.stages[3].depends_on,
        ["cargo-deny-bans", "cargo-audit", "cargo-machete"]
    );
    assert_eq!(no_run_plan.stages[4].depends_on, ["nextest-compile"]);
}

fn fixture_stage_workspace() -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("temp workspace");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\
         [workspace.metadata.soldr.cargo]\n\
         packages = 'workspace'\n\
         dev-targets = true\n\
         target = 'explicit-host'\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(dir.path().join("Cargo.lock"), "version = 4\n").expect("write Cargo.lock");
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\n",
    )
    .expect("write rust-toolchain.toml");
    let guards_main = dir.path().join("crates/soldr-cli/tests/guards/main.rs");
    std::fs::create_dir_all(guards_main.parent().expect("guards dir")).expect("mkdir guards");
    std::fs::write(&guards_main, "fn main() {}\n").expect("write guards main");
    dir
}

fn stage_invocation(
    stage: Option<CiTestStageGroup>,
    nextest_profile: super::super::model::NextestProfileMode,
    no_run: bool,
) -> Invocation {
    Invocation {
        explain: true,
        format: super::super::model::OutputFormat::Json,
        scope: super::super::model::Scope::default(),
        requested_target: None,
        no_run,
        skip_attested_lint: false,
        stage,
        nextest_profile,
        receipt_path: None,
    }
}

fn freeze_valid(dir: &Path, invocation: &Invocation) -> CiTestPlan {
    let rt = kernal_api::rt::tokio::runtime::Runtime::new().expect("tokio runtime");
    let plan = rt
        .block_on(freeze_in(dir, invocation, true))
        .expect("freeze plan");
    super::super::executor_contract::validate_executor_contract(&plan).expect("executor contract");
    plan
}

fn stage_names(plan: &CiTestPlan) -> Vec<&str> {
    plan.stages.iter().map(|s| s.name.as_str()).collect()
}

#[test]
fn compile_and_policy_stage_plans_validate_contract_and_preserve_bare_json() {
    let dir = fixture_stage_workspace();
    let auto = super::super::model::NextestProfileMode::Auto;

    let compile = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::Compile), auto, false),
    );
    assert_eq!(compile.stage, Some(CiTestStageGroup::Compile));
    assert_eq!(stage_names(&compile), ["nextest-compile"]);
    assert!(compile.stages[0].depends_on.is_empty());

    let archive = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::Compile), auto, true),
    );
    assert_eq!(
        stage_names(&archive),
        ["nextest-compile", "nextest-archive"]
    );

    let policy = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::Policy), auto, false),
    );
    assert_eq!(stage_names(&policy), POLICY_STAGES);
    assert!(policy.stages.iter().all(|s| s.depends_on.is_empty()));

    let bare_skip = Invocation {
        skip_attested_lint: true,
        ..stage_invocation(None, auto, false)
    };
    let bare = freeze_valid(dir.path(), &bare_skip);
    let json = serde_json::to_value(&bare).expect("serialize bare plan");
    assert!(json.get("stage").is_none());
}

#[test]
fn unit_and_integration_stage_plans_form_exact_union() {
    let dir = fixture_stage_workspace();
    let auto = super::super::model::NextestProfileMode::Auto;
    let ci = super::super::model::NextestProfileMode::Ci;

    let unit = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::UnitTests), auto, false),
    );
    assert_eq!(stage_names(&unit), ["unit-lib-bins", "unit-guards"]);
    assert!(
        unit.stages[0].depends_on.is_empty(),
        "unit-lib-bins must have no upstream dependencies"
    );
    assert!(
        unit.stages[1].depends_on.is_empty(),
        "unit-guards must be independent of unit-lib-bins so unit binaries run in parallel"
    );
    let mut serial_unit = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::UnitTests), auto, false),
    );
    serial_unit.stages[1].depends_on = vec!["unit-lib-bins".into()];
    let serial_err = super::super::executor_contract::validate_executor_contract(&serial_unit)
        .expect_err("serial unit-guards dependency on unit-lib-bins must be rejected");
    assert!(
        serial_err.to_string().contains("unit-guards"),
        "{serial_err}"
    );
    let unit_cmd = &unit.stages[0].command;
    assert!(unit_cmd.contains(&"--lib".to_string()) && unit_cmd.contains(&"--bins".to_string()));
    for heavy in HEAVY_LIB_TEST_FILTERS {
        assert!(unit_cmd
            .windows(2)
            .any(|p| p[0] == "--skip" && p[1] == *heavy));
    }
    let guards_cmd = &unit.stages[1].command;
    assert!(guards_cmd
        .windows(2)
        .any(|p| p == ["--package", "soldr-cli"]));
    assert!(guards_cmd.windows(2).any(|p| p == ["--test", "guards"]));
    for guard in PROCESS_ISOLATED_GUARDS_TEST_FILTERS {
        assert!(guards_cmd
            .windows(2)
            .any(|p| p[0] == "--skip" && p[1] == *guard));
    }

    // soldr#5692: `--ci-profile` enables compact libtest `--quiet` on both
    // unit-lib-bins and unit-guards so 5,400+ passing unit tests do not spam
    // GitHub Actions step logs while still printing full failure diagnostics.
    let unit_ci = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::UnitTests), ci, false),
    );
    for stage in &unit_ci.stages {
        let sep = stage
            .command
            .iter()
            .position(|a| a == "--")
            .expect("libtest `--` separator");
        assert!(
            stage.command[sep + 1..].iter().any(|a| a == "--quiet"),
            "expected `--quiet` after `--` in {} under --ci-profile: {:?}",
            stage.name,
            stage.command
        );
    }

    let combined = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::Tests), ci, false),
    );
    assert_eq!(stage_names(&combined), ["nextest"]);
    assert!(combined.stages[0].executes_compiler);
    let cmd = &combined.stages[0].command;
    assert!(cmd.windows(2).any(|p| p == ["--profile", "ci"]));
    assert!(!cmd.iter().any(|a| a == "-E" || a == "--no-run"));

    let int = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::IntegrationTests), ci, false),
    );
    assert_eq!(stage_names(&int), ["nextest"]);
    let int_cmd = &int.stages[0].command;
    assert!(int_cmd.windows(2).any(|p| p == ["--profile", "ci"]));
    let pos = int_cmd.iter().position(|a| a == "-E").expect("-E filter");
    let expr = &int_cmd[pos + 1];
    assert!(expr.contains("kind(test) & !binary(guards)"));
    for guard in PROCESS_ISOLATED_GUARDS_TEST_FILTERS {
        assert!(expr.contains(&format!("test(~{guard})")));
    }
    for heavy in HEAVY_LIB_TEST_FILTERS {
        assert!(expr.contains(&format!("test(~{heavy})")));
    }
}

#[test]
fn lint_stage_plan_includes_only_lint_and_dylint_stages() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("temp workspace");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\
         [workspace.metadata.dylint]\n\
         libraries = [{ path = \"dylints/soldr_dylints\" }]\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(dir.path().join("Cargo.lock"), "version = 4\n").expect("write Cargo.lock");
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\n",
    )
    .expect("write rust-toolchain.toml");
    let dylint_dir = dir.path().join("dylints/soldr_dylints");
    std::fs::create_dir_all(&dylint_dir).expect("mkdir dylint");
    let channel = "nightly-2026-11-13";
    std::fs::write(
        dylint_dir.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel = \"{channel}\"\n"),
    )
    .expect("write dylint toolchain");

    let _env_lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let host = TargetTriple::host().expect("host triple").triple();
    let qualified = canonical_channel(channel, &host);
    let _g1 = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrDylintConfiguredToolchain,
        &qualified,
    );
    let _g2 = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrDylintConfiguredRustcRelease,
        "1.95.0-nightly",
    );
    let _g3 = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrDylintConfiguredRustcCommitHash,
        "0123456789abcdef0123456789abcdef01234567",
    );
    let _g4 = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrDylintPreparedIdentity,
        format!("{qualified}|1.95.0-nightly|0123456789abcdef0123456789abcdef01234567"),
    );

    let lint = freeze_valid(
        dir.path(),
        &stage_invocation(
            Some(CiTestStageGroup::Lint),
            super::super::model::NextestProfileMode::Auto,
            false,
        ),
    );
    assert_eq!(
        stage_names(&lint),
        [
            "rustfmt",
            "lint-ci",
            "clippy",
            "dylint-library-soldr_dylints",
            "dylint-workspace",
            "dylint-test-soldr_dylints",
        ]
    );
    assert_eq!(CiTestStageGroup::ALL.len(), 6);
}

/// soldr#5655 / forge-ci/ci.yml#764: `cargo-machete` must only pass
/// `--skip ./_vender` when a vendored crate tree exists in the workspace root;
/// external repositories without `_vender/` otherwise exit 2.
#[test]
fn cargo_machete_skips_vendored_crates_only_when_directory_exists() {
    let dir = fixture_stage_workspace();
    let auto = super::super::model::NextestProfileMode::Auto;

    let without_vendor = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::Policy), auto, false),
    );
    let machete_without = without_vendor
        .stages
        .iter()
        .find(|s| s.name == "cargo-machete")
        .expect("cargo-machete stage");
    assert_eq!(machete_without.command, ["soldr", "cargo", "machete"]);

    std::fs::create_dir_all(dir.path().join("_vender/zccache")).expect("mkdir _vender/zccache");
    std::fs::create_dir_all(dir.path().join("_vender/kernal-api"))
        .expect("mkdir _vender/kernal-api");
    let with_vendor = freeze_valid(
        dir.path(),
        &stage_invocation(Some(CiTestStageGroup::Policy), auto, false),
    );
    let machete_with = with_vendor
        .stages
        .iter()
        .find(|s| s.name == "cargo-machete")
        .expect("cargo-machete stage");
    assert_eq!(
        machete_with.command,
        ["soldr", "cargo", "machete", "--skip", "./_vender"]
    );
}

/// soldr#5499 / #5753 item #6: `soldr ci-test --explain-plan --format json`
/// must never fail offline on a missing/disabled `rust-nightly-versions.v1.json`
/// catalogue asset when no local nightly is installed.
#[test]
fn explain_plan_offline_resolves_declared_nightly_without_catalogue_asset_error() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n[workspace.metadata.dylint]\n\
         libraries = [{ path = \"dylints/soldr_dylints\" }]\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(dir.path().join("Cargo.lock"), "version = 4\n").expect("write Cargo.lock");
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\n",
    )
    .expect("write rust-toolchain.toml");
    let dylint_dir = dir.path().join("dylints/soldr_dylints");
    std::fs::create_dir_all(&dylint_dir).expect("mkdir dylint");
    std::fs::write(
        dylint_dir.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"nightly-2026-11-13\"\n",
    )
    .expect("write dylint toolchain");

    let empty_home = kernal_api::fs::TemporaryDirectory::new().expect("empty home");
    let _env_lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _g_disable = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrManifestDisable, "1");
    let _g_home = crate::EnvVarGuard::set(
        crate::core::EnvKey::RustupHome,
        empty_home.path().to_str().unwrap(),
    );
    let _g_root = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrRoot,
        empty_home.path().to_str().unwrap(),
    );
    let _g_tc = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintToolchain);
    let _g_cfg_tc = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintConfiguredToolchain);
    let _g_cfg_rel =
        crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintConfiguredRustcRelease);
    let _g_cfg_sha =
        crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintConfiguredRustcCommitHash);
    let _g_prep = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintPreparedIdentity);

    let mut invocation = stage_invocation(
        Some(CiTestStageGroup::Lint),
        super::super::model::NextestProfileMode::Auto,
        false,
    );
    invocation.explain = true;

    let plan = kernal_api::rt::tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(freeze_in(dir.path(), &invocation, true))
        .expect("--explain-plan must succeed offline without catalogue network access");
    let dylint_domain = plan
        .domains
        .iter()
        .find(|d| d.id == "dylint-libraries")
        .expect("dylint-libraries domain");
    assert!(
        dylint_domain.toolchain.starts_with("nightly-2026-11-13"),
        "expected nightly-2026-11-13, got {}",
        dylint_domain.toolchain
    );
    assert!(
        dylint_domain.compiler_release.is_some(),
        "compiler_release should be populated"
    );
}

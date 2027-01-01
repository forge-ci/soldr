use super::*;
use crate::ci_test::executor_contract::validate_executor_contract;
use crate::ci_test::model::{
    CiTestPlan, CiTestStageGroup, Invocation, NextestProfileMode, OutputFormat, Scope,
};
use crate::core::{EnvKey, TargetTriple};

const CHANNEL: &str = "nightly-2026-11-13";

/// A workspace whose lint settings are soldr's own, with `option` added.
fn workspace(option: &str) -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "Cargo.toml",
        &format!(
            "[workspace]\nmembers = []\n\
             [workspace.metadata.dylint]\n\
             libraries = [{{ path = \"dylints/soldr_dylints\" }}]\n\
             [workspace.metadata.soldr.lint]\n\
             dylint_targets = [\"lib\", \"bins\"]\n{option}\n\
             [workspace.metadata.soldr.cargo]\npackages = \"workspace\"\n\
             dev-targets = true\ntarget = \"explicit-host\"\n\
             clippy-args = [\"-D\", \"warnings\"]\n"
        ),
    );
    write("Cargo.lock", "version = 4\n");
    write(
        "rust-toolchain.toml",
        "[toolchain]\nchannel = \"1.100.1\"\n",
    );
    write(
        "dylints/soldr_dylints/rust-toolchain.toml",
        &format!("[toolchain]\nchannel = \"{CHANNEL}\"\n"),
    );
    dir
}

/// Freeze a plan offline and check it against the executor contract.
fn freeze(option: &str, adjust: impl FnOnce(&mut Invocation)) -> CiTestPlan {
    let host = TargetTriple::host().unwrap().triple();
    let qualified = format!("{CHANNEL}-{host}");
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let _guards = [
        (EnvKey::SoldrDylintConfiguredToolchain, qualified.clone()),
        (
            EnvKey::SoldrDylintConfiguredRustcRelease,
            "1.95.0-nightly".to_owned(),
        ),
        (
            EnvKey::SoldrDylintConfiguredRustcCommitHash,
            commit.to_owned(),
        ),
        (
            EnvKey::SoldrDylintPreparedIdentity,
            format!("{qualified}|1.95.0-nightly|{commit}"),
        ),
    ]
    .map(|(key, value)| crate::EnvVarGuard::set(key, value));
    let mut invocation = Invocation {
        explain: true,
        format: OutputFormat::Json,
        scope: Scope::default(),
        requested_target: None,
        no_run: false,
        skip_attested_lint: false,
        stage: None,
        nextest_profile: NextestProfileMode::Auto,
        receipt_path: None,
    };
    adjust(&mut invocation);
    let dir = workspace(option);
    let plan = kernal_api::rt::tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(crate::ci_test::plan::freeze_in(
            dir.path(),
            &invocation,
            true,
        ))
        .unwrap();
    validate_executor_contract(&plan).unwrap();
    plan
}

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const ON: &str = "clippy_in_dylint = true";

fn names(plan: &CiTestPlan) -> Vec<&str> {
    plan.stages
        .iter()
        .map(|stage| stage.name.as_str())
        .collect()
}

fn named<'a>(plan: &'a CiTestPlan, name: &str) -> &'a Stage {
    plan.stages.iter().find(|stage| stage.name == name).unwrap()
}

/// What runs and in which order, without the temporary directory's name.
fn work(plan: &CiTestPlan) -> String {
    let parts = (
        &plan.stages,
        &plan.compiler_execution_groups,
        &plan.subsumed_steps,
    );
    serde_json::to_string(&parts)
        .unwrap()
        .replace(&plan.workspace_root, "ROOT")
}

#[test]
fn without_the_option_the_plan_is_the_two_pass_plan() {
    let _lock = env_lock();
    let today = freeze("", |_| ());
    assert_eq!(
        names(&today),
        [
            "rustfmt",
            "lint-ci",
            "cargo-deny-bans",
            "cargo-audit",
            "cargo-machete",
            "clippy",
            "dylint-library-soldr_dylints",
            "dylint-workspace",
            "dylint-test-soldr_dylints",
            "nextest-compile",
            "nextest",
        ]
    );
    assert_eq!(named(&today, "nextest-compile").depends_on, ["clippy"]);
    assert_eq!(clippy_pass_of(&today.stages), ClippyPass::Separate);
    assert_eq!(
        work(&today),
        work(&freeze("clippy_in_dylint = false", |_| ()))
    );
    let _separate = crate::EnvVarGuard::set(EnvKey::SoldrLintSeparateClippy, "1");
    assert_eq!(work(&today), work(&freeze(ON, |_| ())));
}

#[test]
fn one_stage_runs_both_and_every_edge_follows_it() {
    let _lock = env_lock();
    let (today, plan) = (freeze("", |_| ()), freeze(ON, |_| ()));
    let without_clippy: Vec<_> = names(&today)
        .into_iter()
        .filter(|name| *name != "clippy")
        .collect();
    assert_eq!(names(&plan), without_clippy);

    let combined = named(&plan, COMBINED_STAGE);
    let separator = |args: &[String]| args.iter().position(|arg| arg == "--").unwrap();
    let (head, cargo) = combined.command.split_at(separator(&combined.command));
    assert_eq!(
        head[..4],
        ["soldr", "cargo", "dylint", "--with-clippy=lib,bins"]
    );
    let library = &named(&today, COMBINED_STAGE).command;
    // Each plan has its own temporary workspace, so compare file names.
    let file_names = |args: &[String]| -> Vec<String> {
        args.iter()
            .filter_map(|arg| arg.rsplit(['/', '\\']).next().map(str::to_owned))
            .collect()
    };
    assert_eq!(
        file_names(&head[4..]),
        file_names(&library[3..separator(library)]),
        "the frozen library selection is unchanged"
    );
    assert_eq!(head[4], "--no-build");
    let clippy = &named(&today, "clippy").command;
    assert_eq!(
        cargo[1..],
        clippy[3..separator(clippy)],
        "Clippy keeps its packages and targets"
    );

    let library = named(&plan, "dylint-library-soldr_dylints");
    assert_eq!(library.depends_on, named(&today, "clippy").depends_on);
    assert_eq!(combined.depends_on, [library.name.as_str()]);
    assert_eq!(named(&plan, "nextest-compile").depends_on, [COMBINED_STAGE]);
    assert!(plan
        .compiler_execution_groups
        .iter()
        .all(|group| !group.stages.iter().any(|stage| stage == "clippy")));
    assert_eq!(plan.subsumed_steps[0].subsumed_by, COMBINED_STAGE);
}

#[test]
fn compile_only_and_lint_plans_fold_too() {
    let _lock = env_lock();
    let archive = freeze(ON, |invocation| invocation.no_run = true);
    assert_eq!(
        named(&archive, "nextest-archive").depends_on,
        ["nextest-compile", COMBINED_STAGE]
    );
    let lint = freeze(ON, |invocation| {
        invocation.stage = Some(CiTestStageGroup::Lint);
    });
    assert_eq!(
        names(&lint),
        [
            "rustfmt",
            "lint-ci",
            "dylint-library-soldr_dylints",
            COMBINED_STAGE,
            "dylint-test-soldr_dylints",
        ]
    );
    assert_eq!(
        named(&lint, "dylint-library-soldr_dylints").depends_on,
        ["rustfmt", "lint-ci"]
    );
}

#[test]
fn a_cross_target_plan_keeps_two_passes() {
    // Clippy checks the requested target and Dylint checks the host.
    let _lock = env_lock();
    let host = TargetTriple::host().unwrap().triple();
    let cross = if host == "aarch64-apple-darwin" {
        "x86_64-pc-windows-msvc"
    } else {
        "aarch64-apple-darwin"
    };
    let plan = freeze(ON, |invocation| {
        invocation.no_run = true;
        invocation.requested_target = Some(cross.into());
    });
    assert!(names(&plan).contains(&"clippy"));
    assert_eq!(clippy_pass_of(&plan.stages), ClippyPass::Separate);
}

#[test]
fn a_plan_that_only_lost_clippy_is_refused() {
    let _lock = env_lock();
    let mut plan = freeze(ON, |_| ());
    for stage in &mut plan.stages {
        stage
            .command
            .retain(|arg| !arg.starts_with("--with-clippy"));
    }
    let error = validate_executor_contract(&plan).unwrap_err();
    assert!(error.to_string().contains("inventory drift"), "{error}");
}

//! End-to-end acceptance contract for the frozen `soldr ci-test` surface
//! (soldr#2867).
//!
//! These tests intentionally ask only for an explanation.  A plan must be
//! cheap and side-effect free: it is the integration seam that lets CI
//! validate its chosen domains and commands without compiling this workspace
//! (or installing Dylint/nextest) a second time.

use crate::common::*;
use serde_json::Value;
use soldr_cli::core::CommandEnvExt as _;
use std::process::{Command, Output};

const DYLINT_RELEASE: &str = "1.89.0-nightly";
const DYLINT_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn dylint_channel() -> String {
    let manifest: toml::Value = toml::from_str(include_str!(
        "../../../../dylints/soldr_dylints/rust-toolchain.toml"
    ))
    .expect("lint toolchain manifest");
    let channel = manifest["toolchain"]["channel"].as_str().unwrap();
    format!("{channel}-{}", soldr_cli::pyo3_detect::host_triple())
}

fn configure_dylint_identity(command: &mut Command) {
    let channel = dylint_channel();
    command
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredToolchain,
            &channel,
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredRustcRelease,
            DYLINT_RELEASE,
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredRustcCommitHash,
            DYLINT_COMMIT,
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintPreparedIdentity,
            format!("{channel}|{DYLINT_RELEASE}|{DYLINT_COMMIT}"),
        );
}

/// Invoke the side-effect-free plan surface with a deterministic Dylint
/// identity.  The exact host stable toolchain remains observable: hard-coding
/// it here would hide a real domain-selection regression whenever the
/// repository pin moves.
fn explain_plan_with_limits(
    extra: &[&str],
    cargo_build_jobs: Option<&str>,
    soldr_jobs: Option<&str>,
) -> Output {
    let mut command = isolated_soldr_command();
    command
        .current_dir(workspace_root())
        .args(["ci-test", "--explain-plan", "--format", "json"])
        .args(extra)
        // These tests pin the two-pass DAG, whatever this repository opted into.
        .env_key(soldr_cli::core::EnvKey::SoldrLintSeparateClippy, "1")
        .env_remove_key(soldr_cli::core::EnvKey::NextestTestThreads);
    // soldr#2885: an unset NEXTEST_TEST_THREADS is now measured from the
    // host's CPUs and memory. Pin a one-CPU, 16 GiB envelope so the frozen
    // argv below stays byte-for-byte deterministic on every machine; the
    // measured and explicit paths have their own tests further down.
    pin_admission_envelope(&mut command, Some("1"), Some("16384"));
    match cargo_build_jobs {
        Some(value) => command.env_key(soldr_cli::core::EnvKey::CargoBuildJobs, value),
        None => command.env_remove_key(soldr_cli::core::EnvKey::CargoBuildJobs),
    };
    match soldr_jobs {
        Some(value) => command.env_key(soldr_cli::core::EnvKey::SoldrJobs, value),
        None => command.env_remove_key(soldr_cli::core::EnvKey::SoldrJobs),
    };
    configure_dylint_identity(&mut command);
    command.output().expect("run soldr ci-test --explain-plan")
}

const ADMISSION_KNOBS: &[soldr_cli::core::EnvKey] = &[
    soldr_cli::core::EnvKey::SoldrCiTestLogicalCpus,
    soldr_cli::core::EnvKey::SoldrRunnerCpus,
    soldr_cli::core::EnvKey::SoldrNextestMaxThreads,
    soldr_cli::core::EnvKey::SetupSoldrPersistentDescriptor,
    soldr_cli::core::EnvKey::SoldrCiTestMemoryAvailableMib,
    soldr_cli::core::EnvKey::SoldrMemoryBudgetMib,
    soldr_cli::core::EnvKey::SoldrCiTestPerTestMemoryMib,
    soldr_cli::core::EnvKey::SoldrCiTestMemoryReserveMib,
    soldr_cli::core::EnvKey::SoldrCiTestTestMemoryCeilingMib,
];

fn pin_admission_envelope(command: &mut Command, cpus: Option<&str>, available_mib: Option<&str>) {
    for knob in ADMISSION_KNOBS {
        command.env_remove_key(*knob);
    }
    if let Some(cpus) = cpus {
        command.env_key(soldr_cli::core::EnvKey::SoldrCiTestLogicalCpus, cpus);
    }
    if let Some(available_mib) = available_mib {
        command.env_key(
            soldr_cli::core::EnvKey::SoldrCiTestMemoryAvailableMib,
            available_mib,
        );
    }
}

fn explain_plan(extra: &[&str]) -> Output {
    explain_plan_with_limits(extra, None, None)
}

fn plan_json(extra: &[&str]) -> Value {
    let output = explain_plan(extra);
    assert!(
        output.status.success(),
        "ci-test explain-plan failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "ci-test --explain-plan --format json must emit JSON: {error}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn object<'a>(value: &'a Value, key: &str) -> &'a serde_json::Map<String, Value> {
    value
        .get(key)
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("missing object field {key:?} in plan: {value}"))
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_else(|| panic!("missing array field {key:?} in plan: {value}"))
}

fn stage_names(plan: &Value) -> Vec<&str> {
    array(plan, "stages")
        .iter()
        .map(|stage| {
            stage
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("every stage needs a stable name: {stage}"))
        })
        .collect()
}

fn find_stage<'a>(plan: &'a Value, name: &str) -> &'a Value {
    array(plan, "stages")
        .iter()
        .find(|stage| stage.get("name").and_then(Value::as_str) == Some(name))
        .unwrap_or_else(|| panic!("missing required {name:?} stage in {plan}"))
}

#[test]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn ci_test_is_a_native_builtin_with_a_versioned_complete_plan_schema() {
    let plan = plan_json(&[]);

    assert_eq!(
        plan["schema_version"], 6,
        "the explain-plan schema is a public contract"
    );
    assert_eq!(plan["command"], "ci-test");

    // Every item below is frozen before the command starts compiler work.  Do
    // not collapse these into opaque strings: consumers must be able to tell
    // which compile domain owns an invalidation without parsing prose.
    assert!(plan.get("workspace_root").and_then(Value::as_str).is_some());
    let workspace_metadata = object(&plan, "workspace_metadata");
    for field in ["manifest_path", "lockfile_path", "fingerprint"] {
        assert!(
            workspace_metadata
                .get(field)
                .and_then(Value::as_str)
                .is_some(),
            "workspace metadata must freeze {field:?} so a plan reveals metadata drift"
        );
    }
    assert!(workspace_metadata
        .get("cargo_config")
        .and_then(Value::as_array)
        .is_some());
    assert!(plan.get("host_triple").and_then(Value::as_str).is_some());
    assert!(plan.get("scope").and_then(Value::as_object).is_some());
    assert!(plan.get("cook").is_some());
    let resource_limits = object(&plan, "resource_limits");
    assert_eq!(resource_limits["cargo_build_jobs"], Value::Null);
    assert_eq!(resource_limits["soldr_jobs"], Value::Null);
    assert_eq!(resource_limits["nextest_test_threads"], "1");
    let dylint_target_trees = object(&plan, "dylint_target_trees");
    for field in ["libraries", "analysis", "tests"] {
        assert!(
            dylint_target_trees
                .get(field)
                .and_then(Value::as_str)
                .is_some(),
            "the pinned nightly must name its separate {field:?} target tree"
        );
    }
    assert!(plan
        .get("compiler_execution_groups")
        .and_then(Value::as_array)
        .is_some());
    let observability = object(&plan, "observability");
    for field in [
        "freshness_authority",
        "zccache_counters",
        "stage_wall_time",
        "stage_bytes",
    ] {
        assert!(
            observability.get(field).and_then(Value::as_str).is_some(),
            "observability must freeze {field:?}: {observability:?}"
        );
    }

    let domains = array(&plan, "domains");
    let names: Vec<_> = domains
        .iter()
        .map(|domain| {
            let object = domain
                .as_object()
                .unwrap_or_else(|| panic!("domain must be an object: {domain}"));
            for field in [
                "family",
                "toolchain",
                "target_triple",
                "target_directory",
                "profile",
                "wrapper_identity",
            ] {
                assert!(
                    object.get(field).and_then(Value::as_str).is_some(),
                    "domain must freeze {field:?}: {object:?}"
                );
            }
            assert!(object.get("rustflags").is_some());
            assert!(object
                .get("cargo_config")
                .and_then(Value::as_array)
                .is_some());
            assert!(
                object.get("compiler_release").is_some()
                    || object.get("family").and_then(Value::as_str) != Some("dylint-nightly"),
                "the Dylint nightly must carry its exact compiler release"
            );
            assert!(
                object.get("compiler_commit").is_some()
                    || object.get("family").and_then(Value::as_str) != Some("dylint-nightly"),
                "the Dylint nightly must carry its exact compiler commit"
            );
            object
                .get("id")
                .and_then(Value::as_str)
                .expect("domain needs a stable name")
        })
        .collect();
    assert!(
        names.contains(&"stable"),
        "stable compiler domain missing: {domains:?}"
    );
    for domain in ["dylint-libraries", "dylint-analysis", "dylint-ui-tests"] {
        assert!(
            names.contains(&domain),
            "Dylint's pinned nightly domain {domain:?} is missing: {domains:?}"
        );
    }
    assert!(
        !names.contains(&"rustdoc"),
        "soldr#5300 removed the doctest stage and its rustdoc domain: {domains:?}"
    );
}

#[test]
fn ci_test_preserves_explicit_job_limits_exactly() {
    let output = explain_plan_with_limits(&[], Some("02"), Some("7"));
    assert!(
        output.status.success(),
        "ci-test explain-plan failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let plan: Value = serde_json::from_slice(&output.stdout).expect("JSON plan");
    let resource_limits = object(&plan, "resource_limits");
    assert_eq!(resource_limits["cargo_build_jobs"], "02");
    assert_eq!(resource_limits["soldr_jobs"], "7");
}

#[test]
fn no_cache_is_restricted_to_test_harnesses() {
    use soldr_cli::core::EnvKey;
    for harness in [false, true] {
        let mut command = isolated_soldr_command();
        command.current_dir(workspace_root()).args([
            "--no-cache",
            "ci-test",
            "--explain-plan",
            "--format",
            "json",
        ]);
        command
            .env_key(EnvKey::SoldrCacheEnabled, "0")
            .env_remove_key(EnvKey::SoldrRustcWrapper)
            .env_remove_key(EnvKey::NextestTestName);
        if harness {
            command.env_key(EnvKey::NextestTestName, "test_cache_control");
        }
        configure_dylint_identity(&mut command);
        let output = command.output().expect("run no-cache explain plan");
        assert!(
            output.status.success(),
            "no-cache explain failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let plan: Value = serde_json::from_slice(&output.stdout).expect("no-cache plan JSON");
        let expected = if harness {
            "disabled"
        } else {
            "soldr-managed-zccache"
        };
        let domains = array(&plan, "domains");
        assert!(!domains.is_empty());
        for domain in domains {
            assert_eq!(domain["wrapper_identity"], expected);
        }
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn ci_test_prescribes_the_ci_dag_and_exactly_one_nextest_test_compilation() {
    let plan = plan_json(&[]);
    let host = plan["host_triple"]
        .as_str()
        .expect("host triple is required in the frozen plan");
    let stages = stage_names(&plan);
    assert_eq!(
        stages,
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
        ],
        "the prescribed host-validation order is a frozen native-ci contract"
    );

    // soldr#5629: `lint-ci` must stay strictly scan-only (`--ci-only`); bare
    // `soldr lint` would re-run the entire multi-target Rust + Python lint
    // suite inside `lint-ci`.
    let lint_ci = find_stage(&plan, "lint-ci");
    assert_eq!(lint_ci["domain"], "policy");
    assert_eq!(lint_ci["executes_compiler"], false);
    assert_eq!(
        lint_ci["command"],
        serde_json::json!(["soldr", "lint", "--ci-only"]),
        "lint-ci must run scan-only `soldr lint --ci-only`, never full `soldr lint`"
    );

    let nextest_compile = find_stage(&plan, "nextest-compile");
    assert_eq!(nextest_compile["domain"], "stable");
    assert_eq!(
        nextest_compile["command"],
        serde_json::json!([
            "soldr",
            "cargo",
            "nextest",
            "run",
            "--workspace",
            "--all-targets",
            "--target",
            host,
            "--no-run"
        ]),
        "the sole test-profile compile feeds Nextest execution; do not pass --test-threads to --no-run or insert a dev-profile warm-up"
    );
    assert_eq!(nextest_compile["executes_compiler"], true);
    assert_eq!(
        nextest_compile["depends_on"],
        serde_json::json!(["clippy"]),
        "Nextest compilation must become ready immediately after Clippy"
    );
    let nextest = find_stage(&plan, "nextest");
    assert_eq!(nextest["domain"], "stable");
    assert_eq!(nextest["executes_compiler"], false);
    assert_eq!(
        nextest["depends_on"],
        serde_json::json!(["nextest-compile"])
    );
    let run_args = nextest["command"].as_array().expect("Nextest run argv");
    let compile_args = nextest_compile["command"]
        .as_array()
        .expect("Nextest compile argv");
    let compile_without_no_run: Vec<_> = compile_args
        .iter()
        .filter(|arg| arg.as_str() != Some("--no-run"))
        .cloned()
        .collect();
    // soldr#3100 + soldr#5437: the run stage alone carries `--no-fail-fast`
    // and `--test-threads <n>`; strip them so the binary selection is still
    // compared verbatim.
    assert!(run_args
        .iter()
        .any(|arg| arg.as_str() == Some("--no-fail-fast")));
    assert!(run_args
        .iter()
        .any(|arg| arg.as_str() == Some("--test-threads")));
    assert!(!compile_args
        .iter()
        .any(|arg| arg.as_str() == Some("--no-fail-fast")));
    assert!(!compile_args
        .iter()
        .any(|arg| arg.as_str() == Some("--test-threads")));
    let mut run_selection = Vec::new();
    let mut iter = run_args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            Some("--no-fail-fast") => {}
            Some("--test-threads") => {
                let _ = iter.next();
            }
            _ => run_selection.push(arg.clone()),
        }
    }
    assert_eq!(
        compile_without_no_run, run_selection,
        "Nextest execution must select exactly the binaries compiled by nextest-compile"
    );
    assert!(
        !array(&plan, "stages").iter().any(|stage| {
            stage
                .get("command")
                .and_then(Value::as_array)
                .is_some_and(|argv| argv.iter().any(|arg| arg.as_str() == Some("--profile=dev")))
        }),
        "a dev-profile test warm-up would compile every test a second time"
    );

    let clippy = find_stage(&plan, "clippy");
    assert_eq!(clippy["domain"], "stable");
    assert_eq!(
        clippy["depends_on"],
        serde_json::json!(["cargo-deny-bans", "cargo-audit", "cargo-machete"]),
        "clippy must wait on the policy preflight group so advisory/ban failures short-circuit before compiling"
    );
    assert_eq!(
        clippy["command"],
        serde_json::json!([
            "soldr",
            "cargo",
            "clippy",
            "--workspace",
            "--all-targets",
            "--target",
            host,
            "--",
            "-D",
            "warnings"
        ])
    );
    let dylint = find_stage(&plan, "dylint-workspace");
    assert_eq!(dylint["domain"], "dylint-analysis");
    let built = std::path::Path::new(plan["dylint_target_trees"]["libraries"].as_str().unwrap())
        .join("release")
        .join(format!(
            "{}soldr_dylints@{}{}",
            std::env::consts::DLL_PREFIX,
            dylint_channel(),
            std::env::consts::DLL_SUFFIX
        ));
    assert_eq!(dylint["command"][3], "--no-build");
    assert_eq!(dylint["command"][4], "--lib-path");
    assert_eq!(dylint["command"][5], built.to_str().unwrap());
    let library = "dylint-library-soldr_dylints";
    assert_eq!(
        find_stage(&plan, library)["depends_on"],
        serde_json::json!(["clippy"])
    );
    // soldr#5466: `dylint-cook-*` is retired; `dylint-workspace` follows the
    // library stage directly and UI tests reuse the prebuilt cdylib.
    assert!(!stages.iter().any(|name| name.starts_with("dylint-cook-")));
    assert_eq!(dylint["depends_on"], serde_json::json!([library]));
    let ui_test = "dylint-test-soldr_dylints";
    assert_eq!(
        find_stage(&plan, ui_test)["depends_on"],
        serde_json::json!(["dylint-workspace"])
    );
    for policy in ["cargo-deny-bans", "cargo-audit", "cargo-machete"] {
        assert_eq!(
            find_stage(&plan, policy)["depends_on"],
            serde_json::json!(["rustfmt", "lint-ci"]),
            "{policy} runs at preflight right after rustfmt + lint-ci before any compiler work"
        );
    }

    for stage in array(&plan, "stages") {
        assert!(
            stage.get("working_directory").and_then(Value::as_str).is_some(),
            "each command must freeze its working directory so nextest config discovery survives re-orchestration: {stage}"
        );
        let metrics = object(stage, "metrics");
        assert!(metrics.contains_key("wall_time_ms"));
        assert!(metrics.contains_key("bytes"));
        assert!(metrics.contains_key("zccache_counters"));
    }

    let subsumed = array(&plan, "subsumed_steps");
    assert!(
        subsumed.iter().any(|step| {
            step.get("name").and_then(Value::as_str) == Some("cargo check")
                && step.get("subsumed_by").and_then(Value::as_str) == Some("clippy")
        }),
        "cargo check must be reported as subsumed by clippy, never scheduled as compiler work: {subsumed:?}"
    );
}

#[test]
fn ci_test_preserves_scope_and_exposes_incompatible_overrides_as_domains_or_errors() {
    let scoped = plan_json(&["--package", "soldr-cli", "--all-features"]);
    let scope = object(&scoped, "scope");
    assert_eq!(
        scope.get("packages"),
        Some(&serde_json::json!(["soldr-cli"]))
    );
    assert_eq!(scope.get("all_features"), Some(&Value::Bool(true)));
    assert_eq!(scope.get("no_default_features"), Some(&Value::Bool(false)));
    for stage_name in ["clippy", "nextest-compile", "nextest", "dylint-workspace"] {
        let command = find_stage(&scoped, stage_name)["command"]
            .as_array()
            .expect("scoped stage command");
        assert!(command.iter().any(|arg| arg == "--package"));
        assert!(command.iter().any(|arg| arg == "soldr-cli"));
        assert!(
            !command.iter().any(|arg| arg == "--workspace"),
            "package scope must not retain workspace-wide selection: {command:?}"
        );
    }

    let no_default_features = plan_json(&["--no-default-features"]);
    assert_eq!(
        object(&no_default_features, "scope").get("no_default_features"),
        Some(&Value::Bool(true)),
        "--no-default-features is an allowed Cargo scope selector"
    );

    // Cargo configs and copied CI commands commonly spell the native host
    // explicitly. That must retain the stable domain rather than produce a
    // false incompatible-override error or a redundant target tree.
    let host = scoped["host_triple"]
        .as_str()
        .expect("host triple in explain plan")
        .to_owned();
    let explicit_host = plan_json(&["--target", &host]);
    assert!(
        array(&explicit_host, "domains").iter().all(|domain| {
            domain.get("target_triple").and_then(Value::as_str) == Some(host.as_str())
        }),
        "an explicit host target must preserve the frozen stable host domains: {explicit_host}"
    );

    let foreign = if host == "aarch64-apple-darwin" {
        "x86_64-pc-windows-msvc"
    } else {
        "aarch64-apple-darwin"
    };
    let compile_only = plan_json(&["--no-run", "--target", foreign]);
    assert_eq!(compile_only["target_triple"], foreign);
    assert_eq!(compile_only["no_run"], true);
    assert!(compile_only["archive_file"]
        .as_str()
        .is_some_and(|path| path.ends_with(&format!("{foreign}-tests.tar.zst"))));
    assert!(find_stage(&compile_only, "nextest-archive")["command"]
        .as_array()
        .is_some_and(|args| args.iter().any(|arg| arg == foreign)));
    assert_eq!(
        find_stage(&compile_only, "nextest-archive")["depends_on"],
        serde_json::json!(["nextest-compile", "dylint-workspace"])
    );
    // soldr#3460: no UI tests run on the compile-only path, so nothing is
    // cooked for them and analysis follows the libraries directly.
    assert!(!stage_names(&compile_only)
        .iter()
        .any(|name| name.starts_with("dylint-cook-")));
    assert_eq!(
        find_stage(&compile_only, "dylint-workspace")["depends_on"],
        serde_json::json!(["dylint-library-soldr_dylints"])
    );
    assert!(array(&compile_only, "domains")
        .iter()
        .any(|domain| domain["id"] == "stable" && domain["target_triple"] == foreign));
    assert!(array(&compile_only, "domains")
        .iter()
        .any(|domain| domain["id"] == "dylint-analysis" && domain["target_triple"] == host));
    assert!(array(&compile_only, "stages").iter().all(|stage| {
        stage["name"] != "nextest"
            && !stage["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("dylint-test-"))
    }));

    let overridden = explain_plan(&["--target", foreign]);
    assert!(!overridden.status.success());
    let stderr = String::from_utf8_lossy(&overridden.stderr);
    assert!(
        stderr.contains(foreign) && stderr.contains("--no-run"),
        "{stderr}"
    );

    if host.ends_with("-unknown-linux-gnu") || host.ends_with("-unknown-linux-musl") {
        let other_abi = if host.ends_with("-unknown-linux-gnu") {
            host.replace("-unknown-linux-gnu", "-unknown-linux-musl")
        } else {
            host.replace("-unknown-linux-musl", "-unknown-linux-gnu")
        };
        let output = explain_plan(&["--target", &other_abi]);
        assert!(
            !output.status.success(),
            "ABI compatibility needs an executor"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&other_abi) && stderr.contains("--no-run"),
            "{stderr}"
        );
    }

    let duplicate = explain_plan(&["--target", &host, "--target", foreign]);
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("only one --target"));
}

#[test]
fn ci_test_human_explain_plan_renders_the_same_named_domains_and_stages() {
    let mut command = isolated_soldr_command();
    command
        .current_dir(workspace_root())
        .args(["ci-test", "--explain-plan"])
        .env_key(soldr_cli::core::EnvKey::SoldrLintSeparateClippy, "1");
    configure_dylint_identity(&mut command);
    let output = command.output().expect("run human ci-test plan");
    assert!(
        output.status.success(),
        "human plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for required in [
        "soldr ci-test plan v6",
        "nextest admission: requested NEXTEST_TEST_THREADS=",
        "stable",
        "dylint-libraries",
        "dylint-analysis",
        "dylint-ui-tests",
        "rustfmt",
        "nextest",
    ] {
        assert!(
            stdout.contains(required),
            "human plan omitted {required:?}: {stdout}"
        );
    }
}

#[test]
fn ci_test_help_and_plan_never_take_fetch_or_bare_cargo_paths() {
    let help = isolated_soldr_command()
        .arg("--help")
        .output()
        .expect("run soldr --help");
    assert!(help.status.success());
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("ci-test"),
        "ci-test must be clap-captured before External can fetch a crate"
    );

    let output = explain_plan(&[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "native plan must succeed: {stderr}"
    );
    assert!(
        !stderr.contains("fetching ci-test") && !stderr.contains("cargo ci-test"),
        "ci-test is native orchestration, not a fetched tool or a bare-cargo passthrough: {stderr}"
    );
}

#[test]
fn typo_of_cargo_test_suggests_test_not_the_new_ci_test_verb() {
    let output = isolated_soldr_command()
        .arg("tset")
        // Strict mode makes an accidental external-tool fall-through fail
        // before any network download; the assertion is only about the hint.
        .env_key(soldr_cli::core::EnvKey::SoldrTrustMode, "strict")
        .output()
        .expect("run typo through soldr");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("test"),
        "a typo of cargo's test shorthand must retain its existing hint: {stderr}"
    );
    assert!(
        !stderr.contains("ci-test"),
        "adding ci-test must not steal fuzzy suggestions for cargo test: {stderr}"
    );
}

// soldr#2885: memory-aware Nextest admission. `--explain-plan` must show both
// the value Nextest will run with and the measurements it was derived from.

const MIB: u64 = 1024 * 1024;

fn admission_plan(
    cpus: &str,
    available_mib: &str,
    explicit_threads: Option<&str>,
    extra_env: &[(soldr_cli::core::EnvKey, &str)],
) -> (Value, String) {
    let mut command = isolated_soldr_command();
    command
        .current_dir(workspace_root())
        .args(["ci-test", "--explain-plan", "--format", "json"])
        .env_remove_key(soldr_cli::core::EnvKey::CargoBuildJobs)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrJobs);
    pin_admission_envelope(&mut command, Some(cpus), Some(available_mib));
    match explicit_threads {
        Some(value) => command.env_key(soldr_cli::core::EnvKey::NextestTestThreads, value),
        None => command.env_remove_key(soldr_cli::core::EnvKey::NextestTestThreads),
    };
    for (key, value) in extra_env {
        command.env_key(*key, value);
    }
    configure_dylint_identity(&mut command);
    let output = command.output().expect("run soldr ci-test --explain-plan");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "ci-test explain-plan failed\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&output.stdout),
    );
    let plan = serde_json::from_slice(&output.stdout).expect("JSON plan");
    (plan, stderr)
}

fn nextest_test_threads_argument(plan: &Value) -> String {
    let argv = find_stage(plan, "nextest")["command"]
        .as_array()
        .expect("Nextest argv")
        .clone();
    let position = argv
        .iter()
        .position(|arg| arg.as_str() == Some("--test-threads"))
        .expect("the Nextest stage always names its test concurrency");
    argv[position + 1]
        .as_str()
        .expect("string argument")
        .to_owned()
}

#[test]
fn unset_test_threads_are_measured_from_cpus_and_available_memory() {
    // The idle Docker Desktop envelope from the soldr#2885 report: 4 CPUs and
    // 7.756 GiB visible. The old fixed floor ran one test at a time here.
    let (plan, _) = admission_plan("4", "7942", None, &[]);
    assert_eq!(nextest_test_threads_argument(&plan), "4");
    assert_eq!(
        object(&plan, "resource_limits")["nextest_test_threads"],
        "4"
    );
    let admission = object(&plan, "test_admission");
    assert_eq!(admission["source"], "measured");
    assert_eq!(admission["requested_test_threads"], Value::Null);
    assert_eq!(admission["effective_test_threads"], "4");
    assert_eq!(admission["logical_cpus"], 4);
    assert_eq!(
        admission["memory_source"],
        "SOLDR_CI_TEST_MEMORY_AVAILABLE_MIB"
    );
    assert_eq!(admission["memory_available_bytes"], 7942 * MIB);
    assert_eq!(admission["per_test_budget_bytes"], 1024 * MIB);
    assert_eq!(admission["reserve_bytes"], 2048 * MIB);
    assert_eq!(admission["memory_capacity_tests"], 5);
    assert_eq!(admission["warning"], Value::Null);
}

#[test]
fn constrained_memory_lowers_the_measured_admission_below_the_cpu_count() {
    for (available_mib, expected) in [("6200", "4"), ("3500", "1"), ("1000", "1")] {
        let (plan, _) = admission_plan("8", available_mib, None, &[]);
        assert_eq!(
            nextest_test_threads_argument(&plan),
            expected,
            "{available_mib} MiB available on 8 CPUs"
        );
        assert_eq!(object(&plan, "test_admission")["source"], "measured");
    }
}

#[test]
fn explicit_test_threads_stay_authoritative_and_warn_when_memory_cannot_hold_them() {
    let (plan, stderr) = admission_plan("8", "4096", Some("8"), &[]);
    assert_eq!(
        nextest_test_threads_argument(&plan),
        "8",
        "an explicit NEXTEST_TEST_THREADS is never silently rewritten"
    );
    let admission = object(&plan, "test_admission");
    assert_eq!(admission["source"], "explicit");
    assert_eq!(admission["requested_test_threads"], "8");
    assert_eq!(admission["effective_test_threads"], "8");
    assert_eq!(admission["memory_capacity_tests"], 2);
    let warning = admission["warning"]
        .as_str()
        .expect("an unsafe explicit value carries an actionable warning");
    assert!(warning.contains("NEXTEST_TEST_THREADS=8"), "{warning}");
    assert!(warning.contains("at most 2"), "{warning}");
    assert!(
        stderr.contains(warning),
        "the warning must also reach the operator on stderr:\n{stderr}"
    );

    let (plan, stderr) = admission_plan("8", "4096", Some("2"), &[]);
    assert_eq!(nextest_test_threads_argument(&plan), "2");
    assert_eq!(object(&plan, "test_admission")["warning"], Value::Null);
    assert!(!stderr.contains("NEXTEST_TEST_THREADS="), "{stderr}");
}

#[test]
fn runtime_pressure_marks_and_the_per_test_ceiling_are_frozen_into_the_plan() {
    let (plan, _) = admission_plan("4", "7942", None, &[]);
    let admission = object(&plan, "test_admission");
    assert_eq!(admission["pause_below_available_bytes"], 1024 * MIB);
    assert_eq!(admission["resume_at_available_bytes"], 2048 * MIB);
    assert_eq!(admission["per_test_ceiling_bytes"], 4096 * MIB);

    let (plan, _) = admission_plan(
        "4",
        "7942",
        None,
        &[
            (
                soldr_cli::core::EnvKey::SoldrCiTestTestMemoryCeilingMib,
                "0",
            ),
            (soldr_cli::core::EnvKey::SoldrCiTestPerTestMemoryMib, "512"),
        ],
    );
    let admission = object(&plan, "test_admission");
    assert_eq!(admission["per_test_ceiling_bytes"], Value::Null);
    assert_eq!(admission["per_test_budget_bytes"], 512 * MIB);
    assert_eq!(admission["pause_below_available_bytes"], 512 * MIB);
    assert_eq!(admission["resume_at_available_bytes"], 1024 * MIB);
}

#[test]
fn high_cpu_hosts_and_runner_hints_bound_automatic_test_threads() {
    // 64-CPU / 90 GiB Dell soft-mode container is automatically capped at 16 (soldr#5686).
    let (plan, _) = admission_plan("64", "92160", None, &[]);
    assert_eq!(nextest_test_threads_argument(&plan), "16");
    assert_eq!(object(&plan, "test_admission")["source"], "measured");

    // Host/runner env can raise the automatic cap (still bounded by memory).
    let (plan, _) = admission_plan(
        "64",
        "92160",
        None,
        &[(soldr_cli::core::EnvKey::SoldrNextestMaxThreads, "24")],
    );
    assert_eq!(nextest_test_threads_argument(&plan), "24");

    let (plan, _) = admission_plan(
        "64",
        "92160",
        None,
        &[(soldr_cli::core::EnvKey::SoldrMemoryBudgetMib, "6144")],
    );
    assert_eq!(nextest_test_threads_argument(&plan), "4");
    assert_eq!(
        object(&plan, "test_admission")["memory_source"],
        "SOLDR_MEMORY_BUDGET_MIB"
    );

    // SOLDR_RUNNER_CPUS caps logical_cpus when SOLDR_CI_TEST_LOGICAL_CPUS is unset.
    let mut command = isolated_soldr_command();
    command
        .current_dir(workspace_root())
        .args(["ci-test", "--explain-plan", "--format", "json"])
        .env_remove_key(soldr_cli::core::EnvKey::CargoBuildJobs)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrJobs)
        .env_remove_key(soldr_cli::core::EnvKey::NextestTestThreads);
    pin_admission_envelope(&mut command, None, Some("92160"));
    command.env_key(soldr_cli::core::EnvKey::SoldrRunnerCpus, "4");
    configure_dylint_identity(&mut command);
    let output = command.output().expect("run soldr ci-test --explain-plan");
    assert!(output.status.success());
    let plan: Value = serde_json::from_slice(&output.stdout).expect("JSON plan");
    assert_eq!(nextest_test_threads_argument(&plan), "4");
    assert_eq!(object(&plan, "test_admission")["logical_cpus"], 4);
}

#[test]
fn ci_test_skip_attested_lint_runs_policy_preflight_before_nextest_compile() {
    // Default plan has 11 stages (dylint-cook-soldr_dylints retired in soldr#5466).
    let default_plan = plan_json(&[]);
    assert_eq!(default_plan["skip_attested_lint"], Value::Bool(false));
    assert_eq!(stage_names(&default_plan).len(), 11);

    // --skip-attested-lint omits rustfmt, lint-ci, clippy, and all dylint-* stages,
    // runs the policy preflight group as roots, and gates nextest-compile behind it.
    let skipped = plan_json(&["--skip-attested-lint"]);
    assert_eq!(skipped["skip_attested_lint"], Value::Bool(true));
    assert_eq!(
        stage_names(&skipped),
        [
            "cargo-deny-bans",
            "cargo-audit",
            "cargo-machete",
            "nextest-compile",
            "nextest",
        ]
    );
    for policy in ["cargo-deny-bans", "cargo-audit", "cargo-machete"] {
        assert_eq!(
            find_stage(&skipped, policy)["depends_on"],
            serde_json::json!([]),
            "{policy} must be a root stage when --skip-attested-lint is passed"
        );
    }
    assert_eq!(
        find_stage(&skipped, "nextest-compile")["depends_on"],
        serde_json::json!(["cargo-deny-bans", "cargo-audit", "cargo-machete"]),
        "nextest-compile must wait on policy preflight when --skip-attested-lint is passed"
    );
    assert_eq!(
        find_stage(&skipped, "nextest")["depends_on"],
        serde_json::json!(["nextest-compile"])
    );
    let domain_ids: Vec<&str> = array(&skipped, "domains")
        .iter()
        .filter_map(|domain| domain["id"].as_str())
        .collect();
    assert_eq!(domain_ids, ["stable"]);

    // --no-run --skip-attested-lint runs policy preflight -> nextest-compile -> nextest-archive.
    let host = skipped["host_triple"].as_str().expect("host triple");
    let no_run_skipped = plan_json(&["--no-run", "--skip-attested-lint", "--target", host]);
    assert_eq!(no_run_skipped["skip_attested_lint"], Value::Bool(true));
    assert_eq!(no_run_skipped["no_run"], Value::Bool(true));
    assert_eq!(
        stage_names(&no_run_skipped),
        [
            "cargo-deny-bans",
            "cargo-audit",
            "cargo-machete",
            "nextest-compile",
            "nextest-archive",
        ]
    );
    for policy in ["cargo-deny-bans", "cargo-audit", "cargo-machete"] {
        assert_eq!(
            find_stage(&no_run_skipped, policy)["depends_on"],
            serde_json::json!([])
        );
    }
    assert_eq!(
        find_stage(&no_run_skipped, "nextest-compile")["depends_on"],
        serde_json::json!(["cargo-deny-bans", "cargo-audit", "cargo-machete"])
    );
    assert_eq!(
        find_stage(&no_run_skipped, "nextest-archive")["depends_on"],
        serde_json::json!(["nextest-compile"])
    );
}

#[test]
fn ci_test_headless_exclude_soldr_ui_preserves_workspace_and_fmt() {
    // soldr#5475: headless CI runs pass `--no-default-features --exclude soldr-ui`
    // so Clippy, Dylint workspace analysis, and Nextest all exclude `soldr-ui`
    // while keeping `--workspace` selection and `rustfmt --all` intact.
    let headless = plan_json(&["--no-default-features", "--exclude", "soldr-ui"]);
    let headless_scope = object(&headless, "scope");
    assert_eq!(
        headless_scope.get("no_default_features"),
        Some(&Value::Bool(true))
    );
    assert_eq!(
        headless_scope.get("exclude"),
        Some(&serde_json::json!(["soldr-ui"]))
    );
    for stage_name in ["clippy", "dylint-workspace", "nextest-compile", "nextest"] {
        let command = find_stage(&headless, stage_name)["command"]
            .as_array()
            .expect("headless stage command");
        assert!(
            command.iter().any(|arg| arg == "--workspace"),
            "{stage_name} must retain --workspace when --exclude is used: {command:?}"
        );
        assert!(
            command
                .windows(2)
                .any(|pair| pair[0] == "--exclude" && pair[1] == "soldr-ui"),
            "{stage_name} must forward --exclude soldr-ui: {command:?}"
        );
        assert!(
            command.iter().any(|arg| arg == "--no-default-features"),
            "{stage_name} must forward --no-default-features: {command:?}"
        );
    }
    let fmt_cmd = find_stage(&headless, "rustfmt")["command"]
        .as_array()
        .expect("rustfmt command");
    assert!(
        !fmt_cmd.iter().any(|arg| arg == "--exclude"),
        "cargo fmt does not accept --exclude: {fmt_cmd:?}"
    );
}

/// soldr#6015: this repository and its lint library share the driver's nightly.
#[test]
fn this_repository_runs_clippy_inside_dylint() {
    for extra in [
        &[][..],
        &["--no-default-features", "--exclude", "soldr-ui"][..],
    ] {
        let mut command = isolated_soldr_command();
        command
            .current_dir(workspace_root())
            .args(["ci-test", "--explain-plan", "--format", "json"])
            .args(extra)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrLintSeparateClippy);
        configure_dylint_identity(&mut command);
        let output = command.output().expect("run soldr ci-test --explain-plan");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let plan: Value = serde_json::from_slice(&output.stdout).expect("JSON plan");
        assert_eq!(
            stage_names(&plan),
            [
                "rustfmt",
                "lint-ci",
                "cargo-deny-bans",
                "cargo-audit",
                "cargo-machete",
                "dylint-library-soldr_dylints",
                "dylint-workspace",
                "dylint-test-soldr_dylints",
                "nextest-compile",
                "nextest",
            ]
        );
        let command = array(find_stage(&plan, "dylint-workspace"), "command");
        for expected in ["--with-clippy=lib,bins", "--all-targets", "--workspace"] {
            assert!(
                command.iter().any(|arg| arg == expected),
                "{expected} missing from {command:?}"
            );
        }
        assert_eq!(
            find_stage(&plan, "nextest-compile")["depends_on"],
            serde_json::json!(["dylint-workspace"])
        );
    }
}

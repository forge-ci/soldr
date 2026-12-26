//! Workspace capability declarations and tree-bound lint evidence.
use crate::core::CommandEnvExt as _;
use crate::core::{SoldrError, SoldrPaths};
use crate::lint_steps::{self, PlannedStep};
use crate::lint_steps_parallel::{self, AttestationChild, ParallelStepResult, WaveMode};
use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Deserialize)]
struct Declaration {
    schema: u32,
    checks: Vec<Check>,
    #[serde(flatten)]
    unknown: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Deserialize)]
struct Check {
    id: String,
    step: String,
    scope: Option<String>,
    targets: Option<String>,
    #[serde(flatten)]
    unknown: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ClientCheck {
    id: String,
    hosts: Vec<String>,
}

#[derive(Debug)]
struct Work {
    check: ClientCheck,
    args: Vec<String>,
}

#[derive(Serialize)]
struct ClientWork {
    v: u32,
    kind: crate::core::LintAttestStep,
    checks: Vec<ClientCheck>,
    digest: String,
}

#[derive(Debug, Serialize)]
struct ResultRow {
    id: String,
    ok: bool,
    secs: f64,
    key: String,
    // Absent for ordinary results; explicitly identifies an inapplicable lane.
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
}

impl ResultRow {
    fn for_consumer(id: String, result: Option<&ParallelStepResult>) -> Self {
        let (mut code, secs, key) = result.map_or((75, 0.0, String::new()), |result| {
            (
                result.outcome.exit_code,
                result.outcome.duration_ms as f64 / 1000.0,
                result.evidence_key.clone(),
            )
        });
        if code == 0 && key.trim().is_empty() {
            eprintln!("soldr: no verdict key for {id:?}; evidence cannot claim a pass");
            code = 1;
        }
        Self {
            id,
            ok: code == 0,
            secs,
            key,
            exit_code: (code == 75).then_some(75),
        }
    }
}

#[derive(Serialize)]
struct PythonResult {
    check: String,
    exit_code: i32,
    secs: f64,
}

#[derive(Serialize)]
struct Evidence {
    v: u32,
    tree: String,
    host: String,
    soldr: &'static str,
    results: Vec<ResultRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    python: Vec<PythonResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    checks: Vec<crate::lint_checks::CheckAttestRow>,
    autofixed: Vec<String>,
}

fn error(message: impl std::fmt::Display) -> SoldrError {
    SoldrError::Other(format!("lint attest: {message}"))
}

/// Read the nearest workspace, even when invoked from a member directory.
/// This deliberately avoids Cargo metadata, toolchain probes and compilers.
fn workspace(start: &Path) -> Result<(PathBuf, toml::Value), SoldrError> {
    for dir in start.ancestors() {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file() {
            let text = std::fs::read_to_string(&manifest).map_err(error)?;
            let value: toml::Value = toml::from_str(&text).map_err(error)?;
            if value.get("workspace").is_some() {
                return Ok((dir.to_path_buf(), value));
            }
        }
    }
    Err(error("a workspace Cargo.toml is required"))
}

fn parse(value: &toml::Value, host: &str) -> Result<(Vec<Work>, Vec<String>), SoldrError> {
    let metadata = value
        .get("workspace")
        .and_then(|v| v.get("metadata"))
        .and_then(|v| v.get("soldr"));
    let Some(table) = metadata.and_then(|v| v.get("attest")) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let declaration: Declaration = table.clone().try_into().map_err(error)?;
    if declaration.schema != 1 {
        return Err(error("attest.schema must be 1"));
    }
    let targets: Vec<String> = match metadata.and_then(|v| v.get("targets")) {
        Some(v) => v.clone().try_into().map_err(error)?,
        None => Vec::new(),
    };
    let targets: Vec<String> = targets
        .iter()
        .map(|target| {
            crate::target_alias::resolve_soldr_target_for_host(target, host)
                .map(|v| v.rust_triple.triple())
                .map_err(|err| err.into_soldr_error(crate::target_alias::TargetSurface::Lint))
        })
        .collect::<Result<_, _>>()?;
    let mut warnings: Vec<String> = declaration
        .unknown
        .keys()
        .map(|key| format!("unknown attest key {key:?}"))
        .collect();
    let mut work = Vec::new();
    let mut ids = BTreeSet::new();
    for check in declaration.checks {
        warnings.extend(
            check
                .unknown
                .keys()
                .map(|key| format!("unknown attest check key {key:?} in {:?}", check.id)),
        );
        if check.id.is_empty()
            || check.id.chars().any(char::is_whitespace)
            || !matches!(check.step.as_str(), "fmt" | "clippy" | "dylint" | "test")
            || check.scope.as_deref().is_some_and(|v| v != "all-targets")
            || check.targets.as_deref().is_some_and(|v| v != "cross")
        {
            return Err(error(format!("malformed check {:?}", check.id)));
        }
        let target_id = check.id.contains("{target}");
        let host_id = check.id.contains("{host}");
        if target_id != (check.targets.as_deref() == Some("cross"))
            || (target_id && host_id)
            || (check.step == "fmt" && (target_id || check.scope.is_some()))
        {
            return Err(error(format!(
                "incompatible scope/targets in {:?}",
                check.id
            )));
        }
        let expanded = check
            .id
            .replace("{host}", host)
            .replace("{target}", "target");
        if expanded.contains(['{', '}']) {
            return Err(error(format!("unknown id placeholder in {:?}", check.id)));
        }
        let expansions: Vec<Option<&String>> = if target_id {
            targets.iter().map(Some).collect()
        } else {
            vec![None]
        };
        for target in expansions {
            let id = check
                .id
                .replace("{host}", host)
                .replace("{target}", target.map_or("", String::as_str));
            if !ids.insert(id.clone()) {
                return Err(error(format!("duplicate expanded check id {id:?}")));
            }
            // Cross compilation is possible anywhere; target tests require a native host.
            let hosts = match (check.step.as_str(), target, host_id) {
                ("test", Some(target), _) => vec![target.clone()],
                (_, _, true) => vec![host.to_owned()],
                _ => vec!["any".into()],
            };
            work.push(Work {
                check: ClientCheck { id, hosts },
                args: check_args(&check, target),
            });
        }
    }
    work.sort_by(|a, b| a.check.id.cmp(&b.check.id));
    Ok((work, warnings))
}

fn check_args(check: &Check, target: Option<&String>) -> Vec<String> {
    let mut args: Vec<String> = match check.step.as_str() {
        "fmt" => vec!["fmt", "--all", "--", "--check"],
        "clippy" => vec!["clippy", "--workspace"],
        "dylint" => vec!["dylint", "--all", "--", "--workspace"],
        "test" => vec!["nextest", "run", "--workspace"],
        _ => unreachable!("validated step"),
    }
    .into_iter()
    .map(str::to_owned)
    .collect();
    if check.scope.is_some() {
        args.push("--all-targets".into());
    }
    if let Some(target) = target {
        args.extend(["--target".into(), target.clone()]);
    }
    if check.step == "clippy" {
        args.extend(["--".into(), "-D".into(), "warnings".into()]);
    }
    args
}

fn load(start: &Path) -> Result<(PathBuf, Vec<Work>), SoldrError> {
    let (root, value) = workspace(start)?;
    let (work, warnings) = parse(&value, crate::pyo3_detect::host_triple())?;
    for warning in warnings {
        eprintln!("soldr: warning: {warning}");
    }
    validate_contract(&root, &work)?;
    Ok((root, work))
}

/// If a gate contract is present, fail drift before running any checks.
fn validate_contract(root: &Path, work: &[Work]) -> Result<(), SoldrError> {
    let path = root.join("ci-attestations.yml");
    if !path.is_file() {
        return Ok(());
    }
    let contract = std::fs::read_to_string(path).map_err(error)?;
    // Gate keys are the two-space-indented mapping directly under `gates:`.
    let mut gates = BTreeSet::new();
    let mut inside = false;
    for line in contract.lines() {
        if line == "gates:" {
            inside = true;
            continue;
        }
        if inside && !line.is_empty() && !line.starts_with([' ', '#']) {
            break;
        }
        if inside && line.starts_with("  ") && !line.starts_with("   ") {
            if let Some((id, _)) = line.trim().split_once(':') {
                gates.insert(id.trim_matches(['\"', '\'']).to_owned());
            }
        }
    }
    for item in work {
        if !gates.contains(&item.check.id) {
            return Err(error(format!(
                "check {:?} is absent from ci-attestations.yml gates",
                item.check.id
            )));
        }
    }
    Ok(())
}

fn client_work(work: &[Work]) -> Result<ClientWork, SoldrError> {
    let checks: Vec<ClientCheck> = work.iter().map(|w| w.check.clone()).collect();
    // Canonical bytes: sorted by id, struct field order id/hosts, compact JSON.
    let bytes = serde_json::to_vec(&checks).map_err(error)?;
    Ok(ClientWork {
        v: 1,
        kind: crate::core::LintAttestStep::ClientWork,
        checks,
        digest: Sha256Hasher::digest(bytes).to_hex(),
    })
}

pub(crate) fn print_plan(args: &[String]) -> Result<i32, SoldrError> {
    if args != ["--format", "json"] && args != ["--format=json"] {
        eprintln!("soldr: lint plan requires --format json");
        return Ok(2);
    }
    let result = std::env::current_dir()
        .map_err(error)
        .and_then(|cwd| load(&cwd));
    match result {
        Ok((_, work)) => {
            println!(
                "{}",
                serde_json::to_string(&client_work(&work)?).map_err(error)?
            );
            Ok(0)
        }
        Err(err) => {
            eprintln!("{err}");
            Ok(2)
        }
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String, SoldrError> {
    let mut command = Command::new("git");
    command.current_dir(root).args(args);
    let output = crate::core::command_output_with_timeout_duration(
        &mut command,
        "attestation git",
        std::time::Duration::from_secs(10),
    )?;
    if !output.status.success() {
        return Err(error(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn clean_tree(root: &Path) -> Result<Option<String>, SoldrError> {
    if !git(root, &["status", "--porcelain=v1", "--untracked-files=all"])?.is_empty() {
        return Ok(None);
    }
    git(root, &["rev-parse", "HEAD^{tree}"]).map(Some)
}

// Resolve nonexistent tails through their nearest existing ancestor before any
// write, so both direct paths and symlinked paths inside a checkout are refused.
fn resolve_destination(path: &Path) -> Result<PathBuf, SoldrError> {
    if path.exists() {
        return path.canonicalize().map_err(error);
    }
    let parent = path
        .parent()
        .ok_or_else(|| error("invalid evidence path"))?;
    let name = path
        .file_name()
        .ok_or_else(|| error("invalid evidence path"))?;
    Ok(resolve_destination(parent)?.join(name))
}

fn evidence_dir(root: &Path) -> Result<PathBuf, SoldrError> {
    let home = match crate::core::EnvKey::SoldrHome.get_os() {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => SoldrPaths::new()?.root,
    };
    let home = if home.is_absolute() {
        home
    } else {
        std::env::current_dir().map_err(error)?.join(home)
    };
    let dir = resolve_destination(&home.join("attest"))?;
    let repo = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?)
        .canonicalize()
        .map_err(error)?;
    if dir.starts_with(repo) {
        return Err(error("SOLDR_HOME/attest must be outside the repository"));
    }
    // Refuse storage in any other checkout as well.
    let existing = dir
        .ancestors()
        .find(|path| path.exists())
        .ok_or_else(|| error("invalid evidence path"))?;
    if git(existing, &["rev-parse", "--absolute-git-dir"]).is_ok() {
        return Err(error("SOLDR_HOME/attest must be outside every repository"));
    }
    std::fs::create_dir_all(&dir).map_err(error)?;
    Ok(dir)
}

fn aggregate(results: &[ResultRow], normal: i32) -> i32 {
    if normal != 0 && normal != 75 {
        return 1;
    }
    if results.iter().any(|r| !r.ok && r.exit_code != Some(75)) {
        return 1;
    }
    if !results.is_empty() && results.iter().all(|r| r.exit_code == Some(75)) {
        return 75;
    }
    0
}

pub(crate) async fn run(
    args: &[String],
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    let mut options = args.iter().skip(1).map(String::as_str);
    let mut valid = args.first().map(String::as_str) == Some("rust");
    let mut cache = policy.cache;
    while let Some(option) = options.next() {
        valid &= match option {
            "--attest" | "--check" | "--format=json" => true,
            "--no-cache" => {
                cache = crate::front_door_policy::CacheMode::Disabled;
                true
            }
            "--format" => options.next() == Some("json"),
            _ => false,
        };
    }
    if !valid {
        eprintln!("soldr: --attest requires lint rust with canonical workspace scope");
        return Ok(2);
    }
    let cwd = std::env::current_dir().map_err(error)?;
    run_at(&cwd, cache, policy.inherited_env).await
}

async fn run_at(
    cwd: &Path,
    cache: crate::front_door_policy::CacheMode,
    inherited_env: crate::front_door_policy::InheritedEnvTrust,
) -> Result<i32, SoldrError> {
    let policy = crate::front_door_policy::FrontDoorPolicy::new(cache, inherited_env);
    let (root, work) = match load(cwd) {
        Ok(value) => value,
        Err(err) => {
            eprintln!("{err}");
            return Ok(2);
        }
    };
    let Some(tree) = clean_tree(&root)? else {
        eprintln!("soldr: --attest requires a clean committed tree");
        return Ok(3);
    };
    let dir = match evidence_dir(&root) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("{err}");
            return Ok(2);
        }
    };
    // soldr#4340: evidence implies the CI policy scan passed on this tree.
    let code = crate::lint_cmd::ci_policy_gate(&root, crate::lint_ci::model::OutputFormat::Human)?;
    if code != 0 {
        eprintln!("soldr: --attest refused: the CI policy scan failed");
        return Ok(code);
    }
    let normal_steps = match crate::lint_cmd::attestation_plan(&root) {
        Ok(steps) => steps,
        Err(err) => {
            eprintln!("{err}");
            return Ok(2);
        }
    };
    let soldr = crate::current_soldr_binary()?;
    execute(&root, normal_steps, work, tree, &dir, &soldr, policy)
}

fn offline_child(command: &mut Command) {
    command
        .env_key(crate::core::EnvKey::CargoNetOffline, "true")
        .env_key(crate::core::EnvKey::SoldrAttestOffline, "1")
        .env_key(crate::core::EnvKey::SoldrNoAutoComponent, "1")
        .env_key(
            crate::core::EnvKey::RustupDistServer,
            "file:///soldr-offline",
        )
        .env_key(
            crate::core::EnvKey::RustupUpdateRoot,
            "file:///soldr-offline",
        )
        .env_remove_key(crate::core::EnvKey::SoldrAttestKeyFile);
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct JobKey {
    program: OsString,
    args: Vec<OsString>,
    env: BTreeMap<OsString, Option<OsString>>,
}

impl JobKey {
    fn new(command: &Command) -> Self {
        // The workspace and inherited environment are common to this plan.
        // Preserve argv boundaries and order, including explicit target mode,
        // compiler overrides, scope selectors and arguments after `--`.
        Self {
            program: command.get_program().to_owned(),
            args: command.get_args().map(OsString::from).collect(),
            env: command
                .get_envs()
                .map(|(key, value)| (key.to_owned(), value.map(OsString::from)))
                .collect(),
        }
    }
}

#[derive(Default)]
struct AttestationJobs {
    indices: BTreeMap<JobKey, usize>,
    steps: Vec<PlannedStep>,
    children: Vec<AttestationChild>,
}

impl AttestationJobs {
    fn add(
        &mut self,
        step: PlannedStep,
        root: &Path,
        dir: &Path,
        soldr: &Path,
        policy: crate::front_door_policy::FrontDoorPolicy,
    ) -> Result<usize, SoldrError> {
        let mut command = match &step {
            PlannedStep::Cargo { args, .. } => lint_steps::cargo_step_command(soldr, args, policy),
            PlannedStep::Extra(extra) | PlannedStep::Python(extra) => {
                lint_steps::extra_command(extra)
            }
            PlannedStep::Check(check) => lint_steps::extra_command(&check.command),
        };
        command.current_dir(root);
        crate::cargo_front_door::porcelain_lint::scrub_child_env(&mut command);
        offline_child(&mut command);
        let index = self.steps.len();
        match self.indices.entry(JobKey::new(&command)) {
            std::collections::btree_map::Entry::Occupied(existing) => Ok(*existing.get()),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let key_file = kernal_api::fs::TemporaryFile::new_in(dir).map_err(error)?;
                self.steps.push(step);
                self.children.push(AttestationChild { command, key_file });
                entry.insert(index);
                Ok(index)
            }
        }
    }
}

fn run_serial_extras(
    mut normal_code: i32,
    extras: Vec<usize>,
    outcome: &lint_steps_parallel::ParallelWaveOutcome,
    children: &mut [lint_steps_parallel::AttestationChild],
) -> Result<i32, SoldrError> {
    let mut finished_extras = BTreeSet::new();
    for index in extras {
        if normal_code != 0 {
            break;
        }
        if let Some(result) = outcome.results.get(index) {
            normal_code = result.outcome.exit_code;
        } else if finished_extras.insert(index) {
            let child = &mut children[index];
            child
                .command
                .env_key(
                    crate::core::EnvKey::SoldrAttestKeyFile,
                    child.key_file.path(),
                )
                .stdout(std::process::Stdio::from(std::io::stderr()));
            normal_code = wait(&mut child.command)?;
        }
    }
    Ok(normal_code)
}

fn run_declared_checks_for_attest(
    root: &Path,
    dir: &Path,
    tree: &str,
    declared_checks: &[crate::lint_checks::DeclaredCheck],
    cache: crate::front_door_policy::CacheMode,
    normal_code: &mut i32,
) -> Result<Vec<crate::lint_checks::CheckAttestRow>, SoldrError> {
    let refs: Vec<&crate::lint_checks::DeclaredCheck> = declared_checks.iter().collect();
    let (checks, checks_code) =
        crate::lint_checks::execute_checks_for_attest(root, dir, tree, &refs, cache.is_disabled())?;
    if *normal_code == 0 && checks_code != 0 {
        *normal_code = checks_code;
    }
    Ok(checks)
}

fn collect_consumer_jobs(
    jobs: &mut AttestationJobs,
    work: Vec<Work>,
    host: &str,
    root: &Path,
    dir: &Path,
    soldr: &Path,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<Vec<(String, Option<usize>)>, SoldrError> {
    let mut consumers = Vec::with_capacity(work.len());
    for item in work {
        let id = item.check.id;
        let index = item
            .check
            .hosts
            .iter()
            .any(|v| v == "any" || v == host)
            .then(|| {
                jobs.add(
                    PlannedStep::Cargo {
                        label: id.clone(),
                        args: item.args,
                    },
                    root,
                    dir,
                    soldr,
                    policy,
                )
            })
            .transpose()?;
        consumers.push((id, index));
    }
    Ok(consumers)
}

fn write_evidence(dir: &Path, tree: &str, evidence: &Evidence) -> Result<(), SoldrError> {
    let json = serde_json::to_string(evidence).map_err(error)?;
    let mut temp = kernal_api::fs::TemporaryFile::new_in(dir).map_err(error)?;
    writeln!(temp, "{json}").map_err(error)?;
    temp.persist(dir.join(format!("{tree}.json")))
        .map_err(error)?;
    println!("{json}");
    Ok(())
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn execute(
    root: &Path,
    normal_steps: Vec<crate::lint_steps::PlannedStep>,
    work: Vec<Work>,
    tree: String,
    dir: &Path,
    soldr: &Path,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    let (mut normal, mut extras, mut python_indices, mut declared_checks) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut jobs = AttestationJobs::default();
    for step in normal_steps {
        match step {
            PlannedStep::Extra(_) => extras.push(step),
            PlannedStep::Check(check) => declared_checks.push(check),
            other => {
                let py_label =
                    matches!(other, PlannedStep::Python(_)).then(|| other.label().to_owned());
                let idx = jobs.add(other, root, dir, soldr, policy)?;
                normal.push(idx);
                if let Some(label) = py_label {
                    python_indices.push((label, idx));
                }
            }
        }
    }
    let host = crate::pyo3_detect::host_triple();
    let consumers = collect_consumer_jobs(&mut jobs, work, host, root, dir, soldr, policy)?;
    let cargo_count = jobs.steps.len();
    let extras = extras
        .into_iter()
        .map(|step| jobs.add(step, root, dir, soldr, policy))
        .collect::<Result<Vec<_>, _>>()?;

    let wave: Vec<_> = jobs.steps[..cargo_count].iter().collect();
    let plan = crate::lint_memory::resolve_lint_plan(wave.len(), root)?;
    eprintln!("{}", plan.note);
    let outcome = lint_steps_parallel::run_parallel_wave(
        &wave,
        soldr,
        root,
        policy,
        &plan,
        WaveMode::Attestation(&mut jobs.children[..cargo_count]),
    )?;
    for result in &outcome.results {
        std::io::stderr().write_all(&result.output).map_err(error)?;
    }
    let normal_code = normal
        .into_iter()
        .map(|index| outcome.results[index].outcome.exit_code)
        .filter(|&code| code != 0)
        .min_by_key(|&code| code == 75)
        .unwrap_or_default();
    // Repository extras retain their serial order after the Rust checks.
    let mut normal_code = run_serial_extras(normal_code, extras, &outcome, &mut jobs.children)?;
    let checks = run_declared_checks_for_attest(
        root,
        dir,
        &tree,
        &declared_checks,
        policy.cache,
        &mut normal_code,
    )?;
    let python: Vec<PythonResult> = python_indices
        .into_iter()
        .map(|(check, index)| PythonResult {
            check,
            exit_code: outcome.results[index].outcome.exit_code,
            secs: outcome.results[index].outcome.duration_ms as f64 / 1000.0,
        })
        .collect();
    let results: Vec<_> = consumers
        .into_iter()
        .map(|(id, index)| ResultRow::for_consumer(id, index.map(|index| &outcome.results[index])))
        .collect();
    if clean_tree(root)?.as_deref() != Some(&tree) {
        eprintln!("soldr: tree changed during attestation");
        return Ok(3);
    }
    let code = aggregate(&results, normal_code);
    let evidence = Evidence {
        v: 1,
        tree: tree.clone(),
        host: host.into(),
        soldr: env!("CARGO_PKG_VERSION"),
        results,
        python,
        checks,
        autofixed: Vec::new(),
    };
    write_evidence(dir, &tree, &evidence)?;
    Ok(code)
}

fn wait(command: &mut Command) -> Result<i32, SoldrError> {
    crate::exit_guard::mark_spoke();
    let mut child = crate::lint_steps::spawn_guarded(command).map_err(error)?;
    crate::platform::wait::wait_for(&mut child, crate::platform::wait::WHOLE_COMMAND)
        .map(|status| status.code().unwrap_or(1))
        .map_err(error)
}

#[cfg(test)]
#[path = "lint_attest_tests.rs"]
mod tests;

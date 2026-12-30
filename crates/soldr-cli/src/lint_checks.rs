//! Declarable named `soldr lint` checks, `--only`/`--skip` filtering,
//! concurrent execution, and tree-bound attestation skip caching
//! (soldr#4564, soldr#4565, soldr#4566).

use crate::cargo_metadata_soldr::{LintCheckConfig, LintCheckKind};
use crate::core::SoldrError;
use crate::lint_steps::{self, ExtraCommand, PlannedStep};
use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

const CHECK_CACHE_FILE: &str = "latest-checks.json";

/// CLI selection flags for `soldr lint` (`--only`, `--skip`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CheckFilter {
    pub(crate) only: Vec<String>,
    pub(crate) skip: Vec<String>,
}

impl CheckFilter {
    /// True when the built-in `lint_ci` filesystem policy scan should run.
    pub(crate) fn includes_ci_policy(&self) -> bool {
        if self
            .skip
            .iter()
            .any(|name| matches!(name.as_str(), "ci" | "ci-policy"))
        {
            return false;
        }
        self.only.is_empty()
            || self
                .only
                .iter()
                .any(|name| matches!(name.as_str(), "ci" | "ci-policy"))
    }

    /// True when the `ci.toml`-pinned external `ci-lint` step should run.
    pub(crate) fn includes_ci_lint(&self) -> bool {
        if self
            .skip
            .iter()
            .any(|name| matches!(name.as_str(), "ci" | "ci-lint" | "ci: ci-lint"))
        {
            return false;
        }
        self.only.is_empty()
            || self
                .only
                .iter()
                .any(|name| matches!(name.as_str(), "ci" | "ci-lint" | "ci: ci-lint"))
    }

    /// True when `--only` selects exclusively CI checks (`ci`, `ci-policy`,
    /// `ci-lint`), so no Rust target resolution or remote compile worker is needed.
    pub(crate) fn only_ci_steps(&self) -> bool {
        !self.only.is_empty()
            && self.only.iter().all(|name| {
                matches!(
                    name.as_str(),
                    "ci" | "ci-policy"
                        | "ci-lint"
                        | "ci: ci-lint"
                        | "py-policy"
                        | "lint-entrypoint"
                )
            })
    }
}

/// A resolved declared `[[workspace.metadata.soldr.lint.check]]` ready to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeclaredCheck {
    pub(crate) command: ExtraCommand,
    pub(crate) inputs: Vec<String>,
    pub(crate) script_path: Option<PathBuf>,
    pub(crate) command_line: String,
}

/// Result of executing one declared check.
pub(crate) struct CheckRunResult {
    pub(crate) name: String,
    pub(crate) command_line: String,
    pub(crate) exit_code: i32,
    pub(crate) duration_ms: u64,
    pub(crate) output: Vec<u8>,
}

/// Attestation record for one declared check (soldr#4566).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CheckAttestRow {
    pub(crate) name: String,
    pub(crate) command: String,
    pub(crate) inputs_hash: String,
    pub(crate) ok: bool,
    pub(crate) exit_code: i32,
    pub(crate) duration_ms: u64,
    pub(crate) cached: bool,
}

/// Extract repeatable `--only <name>`, `--skip <name>` flags
/// from a `soldr lint` argument list.
pub(crate) fn extract_check_flags(scope: &mut Vec<String>) -> Result<CheckFilter, SoldrError> {
    let mut filter = CheckFilter::default();
    let mut out = Vec::with_capacity(scope.len());
    let mut index = 0;
    while index < scope.len() {
        let arg = &scope[index];
        if let Some(value) = arg.strip_prefix("--only=") {
            if value.trim().is_empty() {
                return Err(SoldrError::Other(
                    "lint: --only requires a check name".into(),
                ));
            }
            filter.only.push(value.to_string());
            index += 1;
            continue;
        }
        if arg == "--only" {
            let value = scope
                .get(index + 1)
                .filter(|v| !v.trim().is_empty())
                .cloned()
                .ok_or_else(|| SoldrError::Other("lint: --only requires a check name".into()))?;
            filter.only.push(value);
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--skip=") {
            if value.trim().is_empty() {
                return Err(SoldrError::Other(
                    "lint: --skip requires a check name".into(),
                ));
            }
            filter.skip.push(value.to_string());
            index += 1;
            continue;
        }
        if arg == "--skip" {
            let value = scope
                .get(index + 1)
                .filter(|v| !v.trim().is_empty())
                .cloned()
                .ok_or_else(|| SoldrError::Other("lint: --skip requires a check name".into()))?;
            filter.skip.push(value);
            index += 2;
            continue;
        }
        out.push(arg.clone());
        index += 1;
    }
    *scope = out;
    Ok(filter)
}

/// Resolve declared `[[workspace.metadata.soldr.lint.check]]` entries upfront.
pub(crate) fn plan_checks(
    checks: &[LintCheckConfig],
    root: &Path,
    fix: bool,
) -> Result<Vec<PlannedStep>, SoldrError> {
    let mut planned = Vec::with_capacity(checks.len());
    for check in checks {
        let (program, mut args, script_path, command_line) = match &check.kind {
            LintCheckKind::Script(rel) => {
                let script = root.join(rel);
                if !script.is_file() {
                    return Err(SoldrError::Other(format!(
                        "lint: check `{}` script `{rel}` not found under {}",
                        check.name,
                        root.display()
                    )));
                }
                let uv = lint_steps::resolve_tool("uv", root).ok_or_else(|| {
                    SoldrError::Other(format!(
                        "lint: check `{}` requires `uv` on PATH to run script `{rel}`",
                        check.name
                    ))
                })?;
                let mut argv = vec!["run".to_string(), "--script".to_string(), rel.clone()];
                argv.extend(check.args.iter().cloned());
                if fix {
                    argv.extend(check.fix_args.iter().cloned());
                }
                let cmd_line = format!("uv {}", argv.join(" "));
                (uv, argv, Some(script), cmd_line)
            }
            LintCheckKind::Run(run) => {
                let (tool, rest) = run.split_first().ok_or_else(|| {
                    SoldrError::Other(format!("lint: check `{}` has empty `run`", check.name))
                })?;
                let program = lint_steps::resolve_tool(tool, root).ok_or_else(|| {
                    SoldrError::Other(format!(
                        "lint: check `{}`: tool `{tool}` not found on PATH (cwd {})",
                        check.name,
                        root.display()
                    ))
                })?;
                let mut argv: Vec<String> = rest.to_vec();
                argv.extend(check.args.iter().cloned());
                if fix {
                    argv.extend(check.fix_args.iter().cloned());
                }
                let cmd_line = if argv.is_empty() {
                    tool.clone()
                } else {
                    format!("{tool} {}", argv.join(" "))
                };
                (program, argv, None, cmd_line)
            }
        };
        planned.push(PlannedStep::Check(DeclaredCheck {
            command: ExtraCommand {
                label: check.name.clone(),
                program,
                args: std::mem::take(&mut args),
                cwd: root.to_path_buf(),
            },
            inputs: check.inputs.clone(),
            script_path,
            command_line,
        }));
    }
    Ok(planned)
}

fn step_filter_keys(step: &PlannedStep) -> Vec<&str> {
    match step {
        PlannedStep::Check(c) => vec![c.command.label.as_str()],
        PlannedStep::Extra(e) => vec![e.label.as_str()],
        PlannedStep::Ci(e) if e.label == "py-policy" => {
            vec![e.label.as_str(), "ci", "ci-lint", "python"]
        }
        PlannedStep::Ci(e) => vec![e.label.as_str(), "ci", "ci-lint"],
        PlannedStep::Python(e) => {
            let label = e.label.as_str();
            let mut keys = vec![label];
            if label == "python: pyrighter" {
                keys.extend(["pyrighter", "python"]);
            } else if label == "python: basedpyright" {
                keys.extend(["basedpyright", "python"]);
            } else if label.starts_with("python: ruff") {
                keys.extend(["ruff", "python"]);
            } else if label.starts_with("python:") {
                keys.push("python");
            } else if label == "shell: shellcheck" {
                keys.extend(["shellcheck", "shell"]);
            }
            keys
        }
        PlannedStep::Cargo { label, .. } => {
            let key = if label == lint_steps::FMT_FIX_LABEL || label == "fmt" {
                "fmt"
            } else if label.starts_with("clippy") {
                "clippy"
            } else if label.starts_with("dylint") {
                "dylint"
            } else {
                label.as_str()
            };
            vec![label.as_str(), key, "rust"]
        }
    }
}

/// Apply `--only` and `--skip` filters to a planned step list.
#[cfg(test)]
pub(crate) fn filter_steps(
    steps: Vec<PlannedStep>,
    filter: &CheckFilter,
) -> Result<Vec<PlannedStep>, SoldrError> {
    filter_steps_with_builtin_ci(steps, filter, false)
}

/// Apply `--only` and `--skip` filters, recognizing `"ci"` / `"ci-policy"` when
/// the built-in CI policy scan is active for this invocation (soldr#5885).
pub(crate) fn filter_steps_with_builtin_ci(
    steps: Vec<PlannedStep>,
    filter: &CheckFilter,
    has_builtin_ci: bool,
) -> Result<Vec<PlannedStep>, SoldrError> {
    if filter.only.is_empty() && filter.skip.is_empty() {
        return Ok(steps);
    }
    let mut known: BTreeSet<String> = steps
        .iter()
        .flat_map(|s| step_filter_keys(s).into_iter().map(str::to_owned))
        .collect();
    if has_builtin_ci {
        known.insert("ci".to_owned());
        known.insert("ci-policy".to_owned());
    }
    for name in &filter.only {
        if !known.contains(name) {
            return Err(SoldrError::Other(format!(
                "lint: --only {name:?} matched no planned step or declared check"
            )));
        }
    }
    let only: BTreeSet<&str> = filter.only.iter().map(String::as_str).collect();
    let skip: BTreeSet<&str> = filter.skip.iter().map(String::as_str).collect();
    Ok(steps
        .into_iter()
        .filter(|step| {
            let keys = step_filter_keys(step);
            let included = only.is_empty() || keys.iter().any(|key| only.contains(key));
            let skipped = keys.iter().any(|key| skip.contains(key));
            included && !skipped
        })
        .collect())
}

/// Execute declared checks concurrently without short-circuiting on first failure.
pub(crate) fn run_checks_concurrently(
    checks: &[&DeclaredCheck],
) -> Result<Vec<CheckRunResult>, SoldrError> {
    if checks.is_empty() {
        return Ok(Vec::new());
    }
    let results: Result<Vec<CheckRunResult>, SoldrError> = std::thread::scope(|scope| {
        let handles: Vec<_> = checks
            .iter()
            .map(|check| scope.spawn(move || run_one_check(check)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    Err(SoldrError::Other(
                        "lint: declared check worker thread panicked".into(),
                    ))
                })
            })
            .collect()
    });
    results
}

fn run_one_check(check: &DeclaredCheck) -> Result<CheckRunResult, SoldrError> {
    let mut command = lint_steps::extra_command(&check.command)?;
    command.stdin(Stdio::null());
    let started = Instant::now();
    crate::exit_guard::mark_spoke();
    let label = format!("lint check `{}`", check.command.label);
    let output = crate::core::command_output_with_timeout_duration(
        &mut command,
        &label,
        crate::platform::wait::WHOLE_COMMAND,
    )?;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut combined = output.stdout;
    combined.extend_from_slice(&output.stderr);
    Ok(CheckRunResult {
        name: check.command.label.clone(),
        command_line: check.command_line.clone(),
        exit_code: output.status.code().unwrap_or(1),
        duration_ms,
        output: combined,
    })
}

/// Compute a deterministic SHA-256 fingerprint for a declared check's script
/// and `inputs` globs. When `inputs` is empty, fails closed to `tree_hash`
/// (soldr#4566).
pub(crate) fn compute_inputs_hash(
    root: &Path,
    check: &DeclaredCheck,
    tree_hash: &str,
) -> Result<String, SoldrError> {
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"soldr-lint-check-v1\0");
    hasher.update(check.command_line.as_bytes());
    hasher.update(b"\0");
    if let Some(script) = &check.script_path {
        hash_file_into(&mut hasher, "script", script)?;
    }
    if check.inputs.is_empty() {
        hasher.update(b"tree:");
        hasher.update(tree_hash.as_bytes());
        return Ok(hasher.finalize().to_hex());
    }
    let mut matched = BTreeSet::new();
    for pattern in &check.inputs {
        if pattern.trim().is_empty() {
            return Err(SoldrError::Other(format!(
                "lint: check `{}` has an empty inputs glob",
                check.command.label
            )));
        }
        let normalized = pattern.replace('\\', "/");
        collect_matching_files(root, root, &normalized, &mut matched);
    }
    for rel in matched {
        hash_file_into(&mut hasher, &rel, &root.join(&rel))?;
    }
    Ok(hasher.finalize().to_hex())
}

fn collect_matching_files(root: &Path, dir: &Path, pattern: &str, out: &mut BTreeSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git" | "target" | "node_modules" | ".venv"
        ) {
            continue;
        }
        if path.is_dir() {
            collect_matching_files(root, &path, pattern, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if glob_matches(pattern, &rel_str) {
                out.insert(rel_str);
            }
        }
    }
}

/// Pure path-segment glob matcher supporting `*`, `?`, and `**` segments.
fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = path.split('/').collect();
    glob_segments(&pat_segs, &path_segs)
}

fn glob_segments(pat: &[&str], path: &[&str]) -> bool {
    match (pat.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            glob_segments(&pat[1..], path) || (!path.is_empty() && glob_segments(pat, &path[1..]))
        }
        (Some(p), Some(s)) => segment_matches(p, s) && glob_segments(&pat[1..], &path[1..]),
        _ => false,
    }
}

fn segment_matches(pat: &str, seg: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = seg.chars().collect();
    let (mut pi, mut si) = (0, 0);
    let (mut star_pi, mut star_si) = (None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_si = si;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn hash_file_into(hasher: &mut Sha256Hasher, label: &str, path: &Path) -> Result<(), SoldrError> {
    hasher.update(label.as_bytes());
    hasher.update(b"\0");
    let mut file = std::fs::File::open(path).map_err(|err| {
        SoldrError::Other(format!(
            "lint: failed to hash input {}: {err}",
            path.display()
        ))
    })?;
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            SoldrError::Other(format!(
                "lint: failed to read input {}: {err}",
                path.display()
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    hasher.update(b"\0");
    Ok(())
}

/// Load the last passing check fingerprints (`name -> (command, inputs_hash)`).
pub(crate) fn load_cached_checks(attest_dir: &Path) -> BTreeMap<String, (String, String)> {
    let path = attest_dir.join(CHECK_CACHE_FILE);
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(rows) = serde_json::from_str::<Vec<CheckAttestRow>>(&text) else {
        return BTreeMap::new();
    };
    rows.into_iter()
        .filter(|row| row.ok)
        .map(|row| (row.name, (row.command, row.inputs_hash)))
        .collect()
}

/// Persist passing check fingerprints for subsequent unchanged-input skips.
pub(crate) fn save_cached_checks(attest_dir: &Path, rows: &[CheckAttestRow]) {
    let mut merged = load_cached_checks(attest_dir);
    for row in rows {
        if row.ok {
            merged.insert(
                row.name.clone(),
                (row.command.clone(), row.inputs_hash.clone()),
            );
        } else {
            merged.remove(&row.name);
        }
    }
    let snapshot: Vec<CheckAttestRow> = merged
        .into_iter()
        .map(|(name, (command, inputs_hash))| CheckAttestRow {
            name,
            command,
            inputs_hash,
            ok: true,
            exit_code: 0,
            duration_ms: 0,
            cached: true,
        })
        .collect();
    if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
        let _ = std::fs::write(attest_dir.join(CHECK_CACHE_FILE), json);
    }
}

/// Execute declared checks during `soldr lint --attest`, skipping unchanged
/// checks whose `(command, inputs_hash)` match the last passing run unless
/// `no_cache` is true (soldr#4566).
pub(crate) fn execute_checks_for_attest(
    root: &Path,
    attest_dir: &Path,
    tree_hash: &str,
    checks: &[&DeclaredCheck],
    no_cache: bool,
) -> Result<(Vec<CheckAttestRow>, i32), SoldrError> {
    if checks.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let cached_map = if no_cache {
        BTreeMap::new()
    } else {
        load_cached_checks(attest_dir)
    };
    let mut hashes = Vec::with_capacity(checks.len());
    let mut to_run: Vec<(usize, &DeclaredCheck)> = Vec::new();
    let mut rows: Vec<Option<CheckAttestRow>> = vec![None; checks.len()];
    for (idx, check) in checks.iter().enumerate() {
        let inputs_hash = compute_inputs_hash(root, check, tree_hash)?;
        let hit = cached_map
            .get(&check.command.label)
            .is_some_and(|(cmd, h)| cmd == &check.command_line && h == &inputs_hash);
        hashes.push(inputs_hash.clone());
        if hit {
            rows[idx] = Some(CheckAttestRow {
                name: check.command.label.clone(),
                command: check.command_line.clone(),
                inputs_hash,
                ok: true,
                exit_code: 0,
                duration_ms: 0,
                cached: true,
            });
        } else {
            to_run.push((idx, *check));
        }
    }
    let run_slice: Vec<&DeclaredCheck> = to_run.iter().map(|(_, c)| *c).collect();
    let run_results = run_checks_concurrently(&run_slice)?;
    let mut worst_code = 0;
    for ((idx, _), res) in to_run.into_iter().zip(run_results) {
        if res.exit_code != 0 {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), &res.output);
            if worst_code == 0 {
                worst_code = res.exit_code;
            }
        }
        rows[idx] = Some(CheckAttestRow {
            name: res.name,
            command: res.command_line,
            inputs_hash: hashes[idx].clone(),
            ok: res.exit_code == 0,
            exit_code: res.exit_code,
            duration_ms: res.duration_ms,
            cached: false,
        });
    }
    let final_rows: Vec<CheckAttestRow> = rows.into_iter().flatten().collect();
    save_cached_checks(attest_dir, &final_rows);
    Ok((final_rows, worst_code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cargo_metadata_soldr::{LintCheckMetadata, LintMetadata};

    #[test]
    fn extract_check_flags_parses_only_skip() {
        let mut scope = vec![
            "--only".into(),
            "fmt".into(),
            "--only=check-a".into(),
            "--skip".into(),
            "dylint".into(),
            "--skip=check-b".into(),
            "-p".into(),
            "soldr-cli".into(),
        ];
        let filter = extract_check_flags(&mut scope).expect("parse check flags");
        assert_eq!(filter.only, vec!["fmt", "check-a"]);
        assert_eq!(filter.skip, vec!["dylint", "check-b"]);
        assert_eq!(scope, vec!["-p", "soldr-cli"]);
    }

    #[test]
    fn lint_metadata_validates_check_names_and_xor_commands() {
        let good = LintMetadata {
            check: vec![
                LintCheckMetadata {
                    name: "my-guard".into(),
                    script: Some("ci/guard.py".into()),
                    args: vec!["--strict".into()],
                    fix_args: vec!["--fix".into()],
                    inputs: vec!["ci/**/*.py".into()],
                    ..Default::default()
                },
                LintCheckMetadata {
                    name: "shell-check".into(),
                    run: Some(vec!["sh".into(), "-c".into(), "true".into()]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let resolved = good.resolve().expect("valid checks");
        assert_eq!(resolved.checks.len(), 2);

        let bad_both = LintMetadata {
            check: vec![LintCheckMetadata {
                name: "both".into(),
                script: Some("a.py".into()),
                run: Some(vec!["echo".into()]),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(bad_both.resolve().is_err());

        let bad_name = LintMetadata {
            check: vec![LintCheckMetadata {
                name: "Bad_Name".into(),
                script: Some("a.py".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(bad_name.resolve().is_err());

        let bad_builtin = LintMetadata {
            check: vec![LintCheckMetadata {
                name: "clippy".into(),
                script: Some("a.py".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(bad_builtin.resolve().is_err());
    }

    #[test]
    fn inputs_hash_tracks_globs_and_attest_skips_unchanged_checks() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let root = dir.path().join("repo");
        let attest_dir = dir.path().join("attest");
        std::fs::create_dir_all(root.join("ci")).unwrap();
        std::fs::create_dir_all(&attest_dir).unwrap();
        std::fs::write(root.join("ci/a.txt"), "v1").unwrap();

        let sh = lint_steps::resolve_tool("sh", &root)
            .or_else(|| lint_steps::resolve_tool("cmd", &root))
            .expect("shell available");
        let check = DeclaredCheck {
            command: ExtraCommand {
                label: "echo-guard".into(),
                program: sh,
                args: vec!["-c".into(), "true".into()],
                cwd: root.clone(),
            },
            inputs: vec!["ci/*.txt".into()],
            script_path: None,
            command_line: "sh -c true".into(),
        };

        let h1 = compute_inputs_hash(&root, &check, "tree-1").expect("hash 1");
        let h1_same = compute_inputs_hash(&root, &check, "tree-2").expect("hash 1 unchanged");
        assert_eq!(
            h1, h1_same,
            "scoped inputs ignore unrelated tree hash changes"
        );

        // Empty inputs fails closed to tree_hash.
        let unscoped = DeclaredCheck {
            inputs: Vec::new(),
            ..check.clone()
        };
        assert_ne!(
            compute_inputs_hash(&root, &unscoped, "tree-1").unwrap(),
            compute_inputs_hash(&root, &unscoped, "tree-2").unwrap()
        );

        // First attest executes; second attest hits cache; mutating input invalidates cache.
        let (rows1, code1) =
            execute_checks_for_attest(&root, &attest_dir, "tree-1", &[&check], false).unwrap();
        assert_eq!(code1, 0);
        assert_eq!(rows1.len(), 1);
        assert!(!rows1[0].cached);

        let (rows2, code2) =
            execute_checks_for_attest(&root, &attest_dir, "tree-1", &[&check], false).unwrap();
        assert_eq!(code2, 0);
        assert!(rows2[0].cached, "unchanged check must skip via cache");

        std::fs::write(root.join("ci/a.txt"), "v2").unwrap();
        let (rows3, code3) =
            execute_checks_for_attest(&root, &attest_dir, "tree-2", &[&check], false).unwrap();
        assert_eq!(code3, 0);
        assert!(!rows3[0].cached, "mutated input must re-run check");
    }

    #[test]
    fn filter_steps_matches_pyrighter_ruff_and_python_aliases() {
        let py_step = |label: &str| {
            PlannedStep::Python(ExtraCommand {
                label: label.into(),
                program: PathBuf::from("uv"),
                args: Vec::new(),
                cwd: PathBuf::from("."),
            })
        };
        let steps = vec![
            PlannedStep::Cargo {
                label: "clippy".into(),
                args: vec!["clippy".into()],
            },
            py_step("python: ruff format"),
            py_step("python: ruff check"),
            py_step("python: pyrighter"),
            py_step("shell: shellcheck"),
        ];

        let only_pyrighter = filter_steps(
            steps.clone(),
            &CheckFilter {
                only: vec!["pyrighter".into()],
                skip: Vec::new(),
            },
        )
        .expect("--only pyrighter");
        assert_eq!(only_pyrighter.len(), 1);
        assert_eq!(only_pyrighter[0].label(), "python: pyrighter");

        let skip_pyrighter = filter_steps(
            steps.clone(),
            &CheckFilter {
                only: Vec::new(),
                skip: vec!["pyrighter".into()],
            },
        )
        .expect("--skip pyrighter");
        assert_eq!(skip_pyrighter.len(), 4);
        assert!(skip_pyrighter
            .iter()
            .all(|s| s.label() != "python: pyrighter"));

        let skip_python = filter_steps(
            steps,
            &CheckFilter {
                only: Vec::new(),
                skip: vec!["python".into()],
            },
        )
        .expect("--skip python");
        let labels: Vec<&str> = skip_python.iter().map(PlannedStep::label).collect();
        assert_eq!(labels, vec!["clippy", "shell: shellcheck"]);
    }

    #[test]
    fn filter_steps_supports_ci_ci_lint_and_rust_stage_selection() {
        let ci_step = PlannedStep::Ci(ExtraCommand {
            label: "ci: ci-lint".into(),
            program: PathBuf::from("uvx"),
            args: Vec::new(),
            cwd: PathBuf::from("."),
        });
        let steps = vec![
            ci_step,
            PlannedStep::Cargo {
                label: "clippy".into(),
                args: vec!["clippy".into()],
            },
        ];

        let only_ci = CheckFilter {
            only: vec!["ci".into()],
            skip: Vec::new(),
        };
        assert!(only_ci.includes_ci_policy());
        assert!(only_ci.includes_ci_lint());
        assert!(only_ci.only_ci_steps());
        let kept = filter_steps_with_builtin_ci(steps.clone(), &only_ci, true).expect("--only ci");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].label(), "ci: ci-lint");

        // Repo without ci.toml still accepts `--only ci` via built-in CI policy scan.
        let kept_no_ci_toml = filter_steps_with_builtin_ci(vec![steps[1].clone()], &only_ci, true)
            .expect("--only ci without ci.toml");
        assert!(kept_no_ci_toml.is_empty());

        let skip_ci = CheckFilter {
            only: Vec::new(),
            skip: vec!["ci".into()],
        };
        assert!(!skip_ci.includes_ci_policy());
        assert!(!skip_ci.includes_ci_lint());
        let without_ci =
            filter_steps_with_builtin_ci(steps.clone(), &skip_ci, true).expect("--skip ci");
        assert_eq!(without_ci.len(), 1);
        assert_eq!(without_ci[0].label(), "clippy");

        let only_rust = CheckFilter {
            only: vec!["rust".into()],
            skip: Vec::new(),
        };
        assert!(!only_rust.includes_ci_policy());
        assert!(!only_rust.includes_ci_lint());
        let rust_only = filter_steps_with_builtin_ci(steps, &only_rust, true).expect("--only rust");
        assert_eq!(rust_only.len(), 1);
        assert_eq!(rust_only[0].label(), "clippy");
    }
}

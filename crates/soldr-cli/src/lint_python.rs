//! Plan the Python checks used by the regular lint and attestation runners.

use crate::cargo_metadata_soldr::{
    BasedpyrightMode, LintConfig, PythonLintSetting, RuffLintConfig,
};
use crate::core::{git::find_git_worktree_root, SoldrError};
use crate::lint_steps::{resolve_tool, ExtraCommand, PlannedStep};
use std::path::{Path, PathBuf};

pub(crate) const MAX_BASEDPYRIGHT_THREADS: usize = 8;

/// Bounded worker thread count for `basedpyright --threads` (`soldr#5559`):
/// `min(cpu_count, 8)`, clamped to at least 1.
pub(crate) fn basedpyright_threads_for_cpus(cpus: usize) -> usize {
    cpus.clamp(1, MAX_BASEDPYRIGHT_THREADS)
}

pub(crate) fn basedpyright_threads() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2);
    basedpyright_threads_for_cpus(cpus)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PythonLintFlags {
    pub black: bool,
    pub isort: bool,
    pub fix: bool,
}

pub(crate) fn root_from(start: &Path, manifest_root: Option<&Path>) -> Result<PathBuf, SoldrError> {
    let start = std::path::absolute(start)
        .map_err(|err| SoldrError::Other(format!("lint: Python workspace path: {err}")))?;
    let directory = if start.is_file() {
        start.parent().unwrap_or(&start)
    } else {
        &start
    };
    Ok(find_git_worktree_root(directory)
        .unwrap_or_else(|| manifest_root.unwrap_or(directory).to_path_buf()))
}

pub(crate) fn enabled(root: &Path, config: &LintConfig) -> bool {
    root.join("pyproject.toml").is_file() && config.python != PythonLintSetting::Enabled(false)
}

pub(crate) fn plan(
    root: &Path,
    config: &LintConfig,
    flags: PythonLintFlags,
) -> Result<Vec<PlannedStep>, SoldrError> {
    if !enabled(root, config) {
        return Ok(Vec::new());
    }
    let settings = match &config.python {
        PythonLintSetting::Enabled(false) => return Ok(Vec::new()),
        PythonLintSetting::Enabled(true) => Default::default(),
        PythonLintSetting::Overrides(settings) => settings.clone(),
    };
    let paths = if settings.paths.is_empty() {
        vec![root.to_path_buf()]
    } else {
        settings.paths.iter().map(|path| root.join(path)).collect()
    };
    for path in &paths {
        if !path.exists() {
            return Err(SoldrError::Other(format!(
                "lint: Python path does not exist: {}",
                path.display()
            )));
        }
    }
    if !paths.iter().any(|path| contains_python(path)) {
        eprintln!("lint: python: no Python files found");
        return Ok(Vec::new());
    }

    let mut commands = Vec::new();
    let ruff = &settings.ruff;
    let checks = ruff_checks(ruff, flags);
    if !checks.is_empty() && !duplicates(config, "ruff") {
        let paths = paths
            .iter()
            .map(|path| path_arg(path))
            .collect::<Result<Vec<_>, _>>()?;
        for (label, options) in checks {
            let mut args = tool_args("ruff", &ruff.version)?;
            args.extend(options.into_iter().map(String::from));
            args.extend_from_slice(&paths);
            commands.push((label, args));
        }
    }
    let pyright = &settings.basedpyright;
    if pyright.mode == BasedpyrightMode::All && !duplicates(config, "basedpyright") {
        let mut args = tool_args("basedpyright", &pyright.version)?;
        let project = pyright.project.as_ref().map_or_else(
            || {
                let json = root.join("pyrightconfig.json");
                if json.is_file() {
                    json
                } else {
                    root.join("pyproject.toml")
                }
            },
            |path| root.join(path),
        );
        args.extend([
            "--threads".into(),
            basedpyright_threads().to_string(),
            "--project".into(),
            path_arg(&project)?,
            "--baselinemode".into(),
            "discard".into(),
        ]);
        // An explicit path list replaces basedpyright's configured include scope.
        if !settings.paths.is_empty() {
            for path in &paths {
                args.push(path_arg(path)?);
            }
        }
        commands.push(("python: basedpyright", args));
    }
    if commands.is_empty() {
        return Ok(Vec::new());
    }
    let uv = resolve_tool("uv", root).ok_or_else(|| {
        SoldrError::Other("lint: python requires uv on PATH to run the pinned tools".into())
    })?;
    Ok(commands
        .into_iter()
        .map(|(label, args)| {
            PlannedStep::Python(ExtraCommand {
                label: label.into(),
                program: uv.clone(),
                args,
                cwd: root.to_path_buf(),
            })
        })
        .collect())
}

fn ruff_checks(
    ruff: &RuffLintConfig,
    flags: PythonLintFlags,
) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut checks = Vec::new();
    let isort = ruff.isort || flags.isort;
    if flags.fix && isort {
        checks.push((
            "python: ruff isort --fix",
            vec![
                "check",
                "--select",
                "I",
                "--fix",
                "--no-unsafe-fixes",
                "--force-exclude",
            ],
        ));
    }
    if ruff.black || flags.black {
        let mut args = vec!["format", "--force-exclude"];
        if !flags.fix {
            args.push("--check");
        }
        checks.push(("python: ruff format", args));
    }
    if ruff.check || isort {
        let mut args = vec!["check", "--no-fix", "--force-exclude"];
        if isort {
            args.extend([
                if ruff.check {
                    "--extend-select"
                } else {
                    "--select"
                },
                "I",
            ]);
        }
        checks.push(("python: ruff check", args));
    }
    checks
}

fn tool_args(tool: &str, version: &str) -> Result<Vec<String>, SoldrError> {
    version.parse::<semver::Version>().map_err(|_| {
        SoldrError::Other(format!(
            "lint: python: {tool} requires an exact version, got {version:?}"
        ))
    })?;
    let mut args = ["--no-config", "tool", "run", "--isolated", "--from"]
        .map(String::from)
        .to_vec();
    args.extend([format!("{tool}=={version}"), tool.into()]);
    Ok(args)
}

fn path_arg(path: &Path) -> Result<String, SoldrError> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        SoldrError::Other(format!(
            "lint: Python path is not UTF-8: {}",
            path.display()
        ))
    })
}

fn contains_python(path: &Path) -> bool {
    if path.is_file() {
        return is_python(path);
    }
    kernal_api::fs::DirectoryWalk::new(path.to_path_buf())
        .prune_directories(|dir| {
            !matches!(
                dir.file_name().and_then(|name| name.to_str()),
                Some(".git" | ".venv" | ".tox" | "node_modules" | "target")
            )
        })
        .walk()
        .filter_map(Result::ok)
        .any(|entry| entry.is_file() && is_python(entry.path()))
}

fn is_python(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("py" | "pyi" | "ipynb")
    )
}

fn duplicates(config: &LintConfig, tool: &str) -> bool {
    let duplicate = config.extra.iter().any(|command| invokes(command, tool));
    if duplicate {
        eprintln!(
            "lint: python: {tool} already runs in lint.extra; skipping the built-in {tool} checks"
        );
    }
    duplicate
}

pub(crate) fn invokes(command: &[String], tool: &str) -> bool {
    let Some((program, args)) = command.split_first() else {
        return false;
    };
    let executable = basename(program);
    executable == tool
        || match executable {
            "uv" | "uvx" => args.iter().any(|arg| {
                basename(arg) == tool
                    || arg
                        .strip_prefix(tool)
                        .is_some_and(|suffix| suffix.starts_with("==") || suffix.starts_with('@'))
            }),
            "python" | "python3" => args.windows(2).any(|pair| pair == ["-m", tool]),
            _ => false,
        }
}

fn basename(program: &str) -> &str {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    name.strip_suffix(".exe").unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basedpyright_threads_clamps_between_one_and_eight() {
        assert_eq!(basedpyright_threads_for_cpus(0), 1);
        assert_eq!(basedpyright_threads_for_cpus(1), 1);
        assert_eq!(basedpyright_threads_for_cpus(4), 4);
        assert_eq!(basedpyright_threads_for_cpus(8), 8);
        assert_eq!(basedpyright_threads_for_cpus(32), 8);
    }
}

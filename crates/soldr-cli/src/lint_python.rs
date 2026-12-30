//! Plan the Python checks used by the regular lint and attestation runners.

use crate::cargo_metadata_soldr::{
    BasedpyrightMode, LintConfig, PyrighterLintConfig, PyrighterLintSetting, PyrighterSource,
    PythonLintSetting, RuffLintConfig,
};
use crate::core::{git::find_git_worktree_root, SoldrError};
use crate::lint_steps::{resolve_tool, ExtraCommand, PlannedStep};
use soldr_cli_build::tools::uv::{
    BaselineMode, NonFlagPath, PinnedToolOp, RuffSelectMode, UvOptions, UvRequest, UvTool,
};
use soldr_cli_build::tools::{ExactPin, ToolSource, WheelUrl};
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
pub(crate) enum PythonFixMode {
    /// Read-only verification (`--check`, `CI`, `SOLDR_FORGE_WORKER_BUILD`, or `--attest`).
    #[default]
    CheckOnly,
    /// Automatic local Ruff formatting & import sorting (parity with `cargo fmt`
    /// autofix; does NOT forward `fix_args` to declared custom checks).
    AutoFormat,
    /// Explicit `--fix` CLI flag (applies Ruff formatting & import sorting AND
    /// forwards `fix_args` to declared custom checks).
    ExplicitFix,
}

impl PythonFixMode {
    pub(crate) const fn fixes_ruff(self) -> bool {
        matches!(self, Self::AutoFormat | Self::ExplicitFix)
    }

    pub(crate) const fn fixes_declared_checks(self) -> bool {
        matches!(self, Self::ExplicitFix)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PythonLintFlags {
    pub black: bool,
    pub isort: bool,
    pub fix_mode: PythonFixMode,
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

/// Directories never searched when auto-detecting Python files.
const SKIPPED_DIRS: [&str; 19] = [
    ".git",
    ".venv",
    "venv",
    ".tox",
    ".nox",
    "node_modules",
    "target",
    "vendor",
    "_vender",
    "__pycache__",
    ".mypy_cache",
    ".ruff_cache",
    ".pytest_cache",
    ".rustest_cache",
    ".eggs",
    "build",
    "dist",
    ".cache",
    ".act-cache",
    ".act-artifacts",
];

pub(crate) fn enabled(root: &Path, config: &LintConfig) -> bool {
    if config.python == PythonLintSetting::Enabled(false)
        || pyproject_python_disabled(root).unwrap_or(false)
    {
        return false;
    }
    let has_explicit_paths = matches!(
        &config.python,
        PythonLintSetting::Overrides(settings) if !settings.paths.is_empty()
    );
    root.join("pyproject.toml").is_file() || has_explicit_paths || has_python_files(root, config)
}

pub(crate) fn has_python_files(root: &Path, config: &LintConfig) -> bool {
    configured_paths(root, config)
        .iter()
        .any(|path| path.exists() && contains_python(path))
}

fn configured_paths(root: &Path, config: &LintConfig) -> Vec<PathBuf> {
    match &config.python {
        PythonLintSetting::Overrides(settings) if !settings.paths.is_empty() => {
            settings.paths.iter().map(|path| root.join(path)).collect()
        }
        PythonLintSetting::Enabled(_) | PythonLintSetting::Overrides(_) => {
            vec![root.to_path_buf()]
        }
    }
}

pub(crate) fn plan(
    root: &Path,
    config: &LintConfig,
    flags: PythonLintFlags,
) -> Result<Vec<PlannedStep>, SoldrError> {
    if config.python == PythonLintSetting::Enabled(false) || pyproject_python_disabled(root)? {
        return Ok(Vec::new());
    }
    if !enabled(root, config) {
        return Ok(Vec::new());
    }
    let settings = match &config.python {
        PythonLintSetting::Enabled(false) => return Ok(Vec::new()),
        PythonLintSetting::Enabled(true) => Default::default(),
        PythonLintSetting::Overrides(settings) => settings.as_ref().clone(),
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

    let uv_planner = UvTool::new(UvOptions::default());
    let mut commands = Vec::new();
    let ruff = &settings.ruff;
    let checks = ruff_checks(ruff, flags);
    if !checks.is_empty() && !duplicates(config, "ruff") {
        let pin = ruff_pin(root, ruff)?;
        for (label, op_kind) in checks {
            let op = match op_kind {
                RuffCheckKind::IsortFix => PinnedToolOp::RuffIsortFix {
                    force_exclude: true,
                    paths: &paths,
                },
                RuffCheckKind::Format { check } => PinnedToolOp::RuffFormat {
                    check,
                    line_length: None,
                    force_exclude: true,
                    paths: &paths,
                },
                RuffCheckKind::Check { select_mode } => PinnedToolOp::RuffCheck {
                    select_mode,
                    force_exclude: true,
                    paths: &paths,
                },
            };
            let args = render_uv_args(&uv_planner, &pin, &[], op)?;
            commands.push((label, args));
        }
    }
    let has_typecheck_extra = duplicates(config, "pyrighter") || duplicates(config, "basedpyright");
    let explicit_paths: &[PathBuf] = if settings.paths.is_empty() {
        &[]
    } else {
        &paths
    };
    if !has_typecheck_extra {
        if let Some(step) = plan_typecheck_step(&uv_planner, root, &settings, explicit_paths)? {
            commands.push(step);
        }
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

fn plan_typecheck_step(
    uv_planner: &UvTool,
    root: &Path,
    settings: &soldr_cli_build::cargo_metadata_soldr::PythonLintConfig,
    explicit_paths: &[PathBuf],
) -> Result<Option<(&'static str, Vec<String>)>, SoldrError> {
    if let Some(pyrighter_setting) = &settings.pyrighter {
        let pyrighter = match pyrighter_setting {
            PyrighterLintSetting::Enabled(false) => return Ok(None),
            PyrighterLintSetting::Enabled(true) => PyrighterLintConfig::default(),
            PyrighterLintSetting::Overrides(cfg) => cfg.as_ref().clone(),
        };
        if pyrighter.mode == BasedpyrightMode::All {
            return Ok(Some((
                "python: pyrighter",
                plan_pyrighter_args(uv_planner, root, &pyrighter, explicit_paths)?,
            )));
        }
        return Ok(None);
    }
    if let Some(pyright) = &settings.basedpyright {
        if pyright.mode == BasedpyrightMode::All {
            return Ok(Some((
                "python: basedpyright",
                plan_basedpyright_args(uv_planner, root, pyright, explicit_paths)?,
            )));
        }
        return Ok(None);
    }
    if pyproject_pyrighter_disabled(root)? {
        return Ok(None);
    }
    let pyrighter = PyrighterLintConfig::default();
    Ok(Some((
        "python: pyrighter",
        plan_pyrighter_args(uv_planner, root, &pyrighter, explicit_paths)?,
    )))
}

fn pyproject_table(root: &Path) -> Option<toml::Table> {
    let text = std::fs::read_to_string(root.join("pyproject.toml")).ok()?;
    text.parse::<toml::Table>().ok()
}

fn pyproject_lint_table(document: &toml::Table) -> Option<&toml::Table> {
    document
        .get("tool")
        .and_then(toml::Value::as_table)?
        .get("soldr")
        .and_then(toml::Value::as_table)?
        .get("lint")
        .and_then(toml::Value::as_table)
}

/// Project-specific rules may require a newer Ruff than the fleet default.
fn ruff_pin(root: &Path, config: &RuffLintConfig) -> Result<ExactPin, SoldrError> {
    let document = pyproject_table(root);
    let version = document
        .as_ref()
        .and_then(pyproject_lint_table)
        .and_then(|lint| lint.get("ruff"))
        .and_then(|ruff| ruff.get("version"));
    let version = match version {
        Some(toml::Value::String(version)) => version,
        None => &config.version,
        Some(_) => {
            return Err(SoldrError::InvalidConfiguration {
                message: "lint: [tool.soldr.lint.ruff].version must be an exact version string"
                    .into(),
            })
        }
    };
    parse_exact_pin("ruff", version)
}

fn pyproject_python_disabled(root: &Path) -> Result<bool, SoldrError> {
    let pyproject_path = root.join("pyproject.toml");
    let Some(document) = pyproject_table(root) else {
        return Ok(false);
    };
    let Some(lint) = pyproject_lint_table(&document) else {
        return Ok(false);
    };
    let Some(python) = lint.get("python") else {
        return Ok(false);
    };
    if let Some(enabled) = python.as_bool() {
        return Ok(!enabled);
    }
    if let Some(table) = python.as_table() {
        if let Some(enabled) = table.get("enabled") {
            let Some(value) = enabled.as_bool() else {
                return Err(SoldrError::InvalidConfiguration {
                    message: format!(
                        "lint: python: [tool.soldr.lint.python].enabled in {} must be a boolean",
                        pyproject_path.display()
                    ),
                });
            };
            return Ok(!value);
        }
        return Ok(false);
    }
    Err(SoldrError::InvalidConfiguration {
        message: format!(
            "lint: python: [tool.soldr.lint].python in {} must be a boolean or table",
            pyproject_path.display()
        ),
    })
}

fn parse_pyproject_mode_off(
    table: &toml::Table,
    pyproject_path: &Path,
    tool_section: &str,
) -> Result<Option<bool>, SoldrError> {
    if let Some(enabled) = table.get("enabled") {
        let Some(value) = enabled.as_bool() else {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "lint: python: [tool.soldr.lint.{tool_section}].enabled in {} must be a boolean",
                    pyproject_path.display()
                ),
            });
        };
        if !value {
            return Ok(Some(true));
        }
    }
    if let Some(mode) = table.get("mode") {
        let Some(value) = mode.as_str() else {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "lint: python: [tool.soldr.lint.{tool_section}].mode in {} must be \"all\" or \"off\"",
                    pyproject_path.display()
                ),
            });
        };
        return match value {
            "off" => Ok(Some(true)),
            "all" => Ok(Some(false)),
            other => Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "lint: python: [tool.soldr.lint.{tool_section}].mode in {} has invalid value {other:?}; expected \"all\" or \"off\"",
                    pyproject_path.display()
                ),
            }),
        };
    }
    Ok(None)
}

fn pyproject_pyrighter_disabled(root: &Path) -> Result<bool, SoldrError> {
    let pyproject_path = root.join("pyproject.toml");
    let Some(document) = pyproject_table(root) else {
        return Ok(false);
    };
    let Some(lint) = pyproject_lint_table(&document) else {
        return Ok(false);
    };
    if let Some(pyrighter) = lint.get("pyrighter") {
        if let Some(enabled) = pyrighter.as_bool() {
            return Ok(!enabled);
        }
        if let Some(table) = pyrighter.as_table() {
            return Ok(
                parse_pyproject_mode_off(table, &pyproject_path, "pyrighter")?.unwrap_or(false),
            );
        }
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "lint: python: [tool.soldr.lint].pyrighter in {} must be a boolean or table",
                pyproject_path.display()
            ),
        });
    }
    if let Some(basedpyright) = lint.get("basedpyright").and_then(toml::Value::as_table) {
        if let Some(off) = parse_pyproject_mode_off(basedpyright, &pyproject_path, "basedpyright")?
        {
            return Ok(off);
        }
    }
    Ok(false)
}

fn resolve_project_file(root: &Path, configured: Option<&PathBuf>) -> Option<PathBuf> {
    if let Some(path) = configured {
        return Some(root.join(path));
    }
    let json = root.join("pyrightconfig.json");
    if json.is_file() {
        return Some(json);
    }
    let pyproject = root.join("pyproject.toml");
    if pyproject.is_file() {
        return Some(pyproject);
    }
    None
}

pub(crate) fn pyrighter_baseline_mode(root: &Path) -> BaselineMode {
    if root.join(".pyrighter/baseline.json").is_file() {
        BaselineMode::Lock
    } else {
        BaselineMode::Discard
    }
}

fn plan_pyrighter_args(
    uv_planner: &UvTool,
    root: &Path,
    pyrighter: &PyrighterLintConfig,
    explicit_paths: &[PathBuf],
) -> Result<Vec<String>, SoldrError> {
    let source = if let Some(raw_url) = &pyrighter.url {
        let wheel = WheelUrl::parse(raw_url).map_err(|err| SoldrError::InvalidConfiguration {
            message: format!("lint: python: pyrighter invalid url: {err}"),
        })?;
        ToolSource::Wheel(wheel)
    } else {
        let pin = parse_exact_pin("pyrighter", &pyrighter.version)?;
        match pyrighter.source {
            PyrighterSource::GithubRelease => {
                ToolSource::Wheel(WheelUrl::for_pyrighter_release(pin.version()))
            }
            PyrighterSource::Pypi => ToolSource::Exact(pin),
        }
    };
    let with_deps = typechecker_with_deps(root, &pyrighter.with, "pyrighter")?;
    let project = resolve_project_file(root, pyrighter.project.as_ref());
    let baseline_mode = pyrighter_baseline_mode(root);
    uv_planner
        .plan_argv(UvRequest::PinnedToolSourceRun {
            source: &source,
            with_deps: &with_deps,
            isolated: true,
            no_config: true,
            op: PinnedToolOp::Pyrighter {
                threads: basedpyright_threads(),
                project: project.as_deref(),
                baseline_mode,
                paths: explicit_paths,
            },
        })
        .to_utf8_args()
        .map_err(|err| SoldrError::InvalidConfiguration {
            message: format!("lint: Python path is not UTF-8: {err}"),
        })
}

fn plan_basedpyright_args(
    uv_planner: &UvTool,
    root: &Path,
    pyright: &crate::cargo_metadata_soldr::BasedpyrightLintConfig,
    explicit_paths: &[PathBuf],
) -> Result<Vec<String>, SoldrError> {
    let pin = parse_exact_pin("basedpyright", &pyright.version)?;
    let with_deps = basedpyright_with_deps(root, &pyright.with)?;
    let project = resolve_project_file(root, pyright.project.as_ref());
    let validated_paths: Vec<NonFlagPath> = explicit_paths
        .iter()
        .map(|path| {
            NonFlagPath::parse(path).map_err(|err| SoldrError::InvalidConfiguration {
                message: format!(
                    "lint: python: invalid basedpyright path {}: {err}",
                    path.display()
                ),
            })
        })
        .collect::<Result<_, _>>()?;
    render_uv_args(
        uv_planner,
        &pin,
        &with_deps,
        PinnedToolOp::Basedpyright {
            threads: basedpyright_threads(),
            project: project.as_deref(),
            baseline_discard: true,
            paths: &validated_paths,
        },
    )
}

#[derive(Debug, PartialEq, Eq)]
enum RuffCheckKind {
    IsortFix,
    Format { check: bool },
    Check { select_mode: RuffSelectMode },
}

fn ruff_checks(
    ruff: &RuffLintConfig,
    flags: PythonLintFlags,
) -> Vec<(&'static str, RuffCheckKind)> {
    let mut checks = Vec::new();
    let isort = ruff.isort || flags.isort;
    let fix_ruff = flags.fix_mode.fixes_ruff();
    if fix_ruff && isort {
        checks.push(("python: ruff isort --fix", RuffCheckKind::IsortFix));
    }
    if ruff.black || flags.black {
        checks.push((
            "python: ruff format",
            RuffCheckKind::Format { check: !fix_ruff },
        ));
    }
    if ruff.check || isort {
        let select_mode = match (isort, ruff.check) {
            (false, _) => RuffSelectMode::DefaultOnly,
            (true, true) => RuffSelectMode::ExtendSelectImports,
            (true, false) => RuffSelectMode::SelectOnlyImports,
        };
        checks.push(("python: ruff check", RuffCheckKind::Check { select_mode }));
    }
    checks
}

fn parse_exact_pin(tool: &str, version: &str) -> Result<ExactPin, SoldrError> {
    ExactPin::parse_version(tool, version).map_err(|_| {
        SoldrError::Other(format!(
            "lint: python: {tool} requires an exact version, got {version:?}"
        ))
    })
}

fn render_uv_args(
    uv: &UvTool,
    pin: &ExactPin,
    with_deps: &[String],
    op: PinnedToolOp<'_>,
) -> Result<Vec<String>, SoldrError> {
    uv.plan_argv(UvRequest::PinnedToolRun {
        pin,
        with_deps,
        isolated: true,
        no_config: true,
        op,
    })
    .to_utf8_args()
    .map_err(|err| SoldrError::Other(format!("lint: Python path is not UTF-8: {err}")))
}

/// Resolve extra `--with` requirement specs for `basedpyright` (`soldr#5629`).
///
/// Precedence:
/// 1. Explicit `configured` entries from `[workspace.metadata.soldr.lint.python.basedpyright].with`
///    merged with `[tool.soldr.lint.basedpyright].with` in `pyproject.toml`.
/// 2. When neither explicit list is declared, lightweight typing/test specs
///    (`pytest`, `types-*`, `*-stubs`) from `[dependency-groups]` in
///    `pyproject.toml` so isolated `uv tool run` resolves test/stub imports
///    without building heavy native dev dependencies.
fn basedpyright_with_deps(root: &Path, configured: &[String]) -> Result<Vec<String>, SoldrError> {
    typechecker_with_deps(root, configured, "basedpyright")
}

fn typechecker_with_deps(
    root: &Path,
    configured: &[String],
    tool_section: &str,
) -> Result<Vec<String>, SoldrError> {
    let mut result = Vec::new();
    let mut explicit = !configured.is_empty();
    for dep in configured {
        push_unique_dep(&mut result, dep);
    }

    let pyproject_path = root.join("pyproject.toml");
    let Ok(text) = std::fs::read_to_string(&pyproject_path) else {
        return Ok(result);
    };
    let Ok(document) = text.parse::<toml::Table>() else {
        return Ok(result);
    };

    let primary = read_pyproject_tool_with(&document, &pyproject_path, tool_section)?;
    let secondary = if primary.is_none() && tool_section != "basedpyright" {
        read_pyproject_tool_with(&document, &pyproject_path, "basedpyright")?
    } else {
        None
    };
    if let Some(pyproject_with) = primary.or(secondary) {
        explicit = true;
        for dep in pyproject_with {
            push_unique_dep(&mut result, &dep);
        }
    }

    if !explicit {
        for dep in fallback_dependency_group_typing_deps(&document) {
            push_unique_dep(&mut result, &dep);
        }
    }

    Ok(result)
}

fn read_pyproject_tool_with(
    document: &toml::Table,
    pyproject_path: &Path,
    tool_section: &str,
) -> Result<Option<Vec<String>>, SoldrError> {
    let Some(with_value) = document
        .get("tool")
        .and_then(toml::Value::as_table)
        .and_then(|tool| tool.get("soldr"))
        .and_then(toml::Value::as_table)
        .and_then(|soldr| soldr.get("lint"))
        .and_then(toml::Value::as_table)
        .and_then(|lint| lint.get(tool_section))
        .and_then(toml::Value::as_table)
        .and_then(|bp| bp.get("with"))
    else {
        return Ok(None);
    };

    let Some(entries) = with_value.as_array() else {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "lint: python: [tool.soldr.lint.{tool_section}].with in {} must be an array of strings",
                pyproject_path.display()
            ),
        });
    };

    let mut deps = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(raw) = entry.as_str() else {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "lint: python: [tool.soldr.lint.{tool_section}].with in {} must contain only strings",
                    pyproject_path.display()
                ),
            });
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "lint: python: [tool.soldr.lint.{tool_section}].with in {} must not contain empty requirement specs",
                    pyproject_path.display()
                ),
            });
        }
        deps.push(trimmed.to_string());
    }
    Ok(Some(deps))
}

fn fallback_dependency_group_typing_deps(document: &toml::Table) -> Vec<String> {
    let Some(groups) = document
        .get("dependency-groups")
        .and_then(toml::Value::as_table)
    else {
        return Vec::new();
    };
    let mut deps = Vec::new();
    for value in groups.values() {
        let Some(entries) = value.as_array() else {
            continue;
        };
        for entry in entries {
            let Some(raw) = entry.as_str() else {
                continue;
            };
            let trimmed = raw.trim();
            if is_safe_typing_dep(trimmed) {
                push_unique_dep(&mut deps, trimmed);
            }
        }
    }
    deps
}

fn is_safe_typing_dep(spec: &str) -> bool {
    let name_part = spec
        .split(['=', '<', '>', '!', '~', ';', '[', ' ', '@'])
        .next()
        .unwrap_or("");
    if name_part.is_empty() {
        return false;
    }
    let normalized = name_part.to_ascii_lowercase().replace(['_', '.'], "-");
    normalized == "pytest" || normalized.starts_with("types-") || normalized.ends_with("-stubs")
}

fn push_unique_dep(target: &mut Vec<String>, dep: &str) {
    let trimmed = dep.trim();
    if !trimmed.is_empty() && !target.iter().any(|existing| existing == trimmed) {
        target.push(trimmed.to_string());
    }
}

fn contains_python(path: &Path) -> bool {
    if path.is_file() {
        return is_python(path);
    }
    kernal_api::fs::DirectoryWalk::new(path.to_path_buf())
        .prune_directories(|dir| {
            !dir.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| SKIPPED_DIRS.contains(&name))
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
#[path = "lint_python_tests.rs"]
mod tests;

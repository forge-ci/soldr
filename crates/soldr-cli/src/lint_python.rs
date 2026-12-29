//! Plan the Python checks used by the regular lint and attestation runners.

use crate::cargo_metadata_soldr::{
    BasedpyrightMode, LintConfig, PyrighterLintConfig, PyrighterSource, PythonLintSetting,
    RuffLintConfig,
};
use crate::core::{git::find_git_worktree_root, SoldrError};
use crate::lint_steps::{resolve_tool, ExtraCommand, PlannedStep};
use soldr_cli_build::tools::uv::{
    BaselineMode, PinnedToolOp, RuffSelectMode, UvOptions, UvRequest, UvTool,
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
        let pin = parse_exact_pin("ruff", &ruff.version)?;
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
    if let Some(pyrighter) = &settings.pyrighter {
        if pyrighter.mode == BasedpyrightMode::All {
            return Ok(Some((
                "python: pyrighter",
                plan_pyrighter_args(uv_planner, root, pyrighter, explicit_paths)?,
            )));
        }
        return Ok(None);
    }
    if pyproject_prefers_pyrighter(root) {
        let pyrighter = PyrighterLintConfig {
            mode: settings.basedpyright.mode,
            project: settings.basedpyright.project.clone(),
            with: settings.basedpyright.with.clone(),
            ..PyrighterLintConfig::default()
        };
        if pyrighter.mode == BasedpyrightMode::All {
            return Ok(Some((
                "python: pyrighter",
                plan_pyrighter_args(uv_planner, root, &pyrighter, explicit_paths)?,
            )));
        }
        return Ok(None);
    }
    let pyright = &settings.basedpyright;
    if pyright.mode == BasedpyrightMode::All {
        return Ok(Some((
            "python: basedpyright",
            plan_basedpyright_args(uv_planner, root, pyright, explicit_paths)?,
        )));
    }
    Ok(None)
}

fn pyproject_prefers_pyrighter(root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("pyproject.toml")) else {
        return false;
    };
    let Ok(document) = text.parse::<toml::Table>() else {
        return false;
    };
    let Some(tool) = document.get("tool").and_then(toml::Value::as_table) else {
        return false;
    };
    tool.contains_key("pyrighter") && !tool.contains_key("basedpyright")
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
    let project = pyrighter.project.as_ref().map_or_else(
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
    let baseline_mode = if root.join(".pyrighter/baseline.json").is_file() {
        BaselineMode::Lock
    } else {
        BaselineMode::Discard
    };
    uv_planner
        .plan_argv(UvRequest::PinnedToolSourceRun {
            source: &source,
            with_deps: &with_deps,
            isolated: true,
            no_config: true,
            op: PinnedToolOp::Pyrighter {
                threads: basedpyright_threads(),
                project: Some(&project),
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
    render_uv_args(
        uv_planner,
        &pin,
        &with_deps,
        PinnedToolOp::Basedpyright {
            threads: basedpyright_threads(),
            project: Some(&project),
            baseline_discard: true,
            paths: explicit_paths,
        },
    )
}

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
    if flags.fix && isort {
        checks.push(("python: ruff isort --fix", RuffCheckKind::IsortFix));
    }
    if ruff.black || flags.black {
        checks.push((
            "python: ruff format",
            RuffCheckKind::Format { check: !flags.fix },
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

    #[test]
    fn tool_args_with_places_with_flags_before_executable() {
        let uv = UvTool::new(UvOptions::default());
        let pin = parse_exact_pin("basedpyright", "1.40.0").expect("valid pin");
        let args = render_uv_args(
            &uv,
            &pin,
            &["pytest>=8.0".into(), "types-PyYAML".into()],
            PinnedToolOp::Basedpyright {
                threads: 4,
                project: None,
                baseline_discard: true,
                paths: &[],
            },
        )
        .expect("valid tool args");
        assert_eq!(
            args,
            vec![
                "--no-config",
                "tool",
                "run",
                "--isolated",
                "--from",
                "basedpyright==1.40.0",
                "--with",
                "pytest>=8.0",
                "--with",
                "types-PyYAML",
                "basedpyright",
                "--threads",
                "4",
                "--baselinemode",
                "discard",
            ]
        );
    }

    #[test]
    fn basedpyright_with_deps_reads_explicit_pyproject_and_rejects_invalid() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
        std::fs::write(
            root.path().join("pyproject.toml"),
            "[dependency-groups]\ndev = [\"pytest>=8.0\", \"types-PyYAML\", \"matplotlib>=3.10\"]\n\
             [tool.soldr.lint.basedpyright]\nwith = [\"types-requests\"]\n",
        )
        .expect("write pyproject");
        let deps = basedpyright_with_deps(root.path(), &[]).expect("explicit deps");
        assert_eq!(deps, vec!["types-requests"]);

        let merged = basedpyright_with_deps(
            root.path(),
            &["pytest>=8.0".into(), "types-requests".into()],
        )
        .expect("merged deps");
        assert_eq!(merged, vec!["pytest>=8.0", "types-requests"]);

        std::fs::write(
            root.path().join("pyproject.toml"),
            "[tool.soldr.lint.basedpyright]\nwith = \"pytest\"\n",
        )
        .expect("write bad pyproject");
        let err = basedpyright_with_deps(root.path(), &[]).expect_err("must reject string");
        assert!(
            matches!(err, SoldrError::InvalidConfiguration { .. }),
            "expected InvalidConfiguration, got {err:?}"
        );
    }

    #[test]
    fn basedpyright_with_deps_falls_back_to_safe_typing_deps_from_dependency_groups() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
        std::fs::write(
            root.path().join("pyproject.toml"),
            "[dependency-groups]\ndev = [\n\
             \"soldr-maturin==1.14.1.post1\",\n\
             \"pillow==11.3.0\",\n\
             \"pytest>=8.0\",\n\
             \"pytest-xdist>=3.0\",\n\
             \"PyYAML>=6.0,<7\",\n\
             \"types-PyYAML>=6.0,<7\",\n\
             \"django-stubs>=5.0\",\n\
             \"ruff>=0.12,<0.13\",\n\
             \"basedpyright==1.40.0\",\n\
             \"matplotlib>=3.10,<4\",\n\
             ]\n",
        )
        .expect("write pyproject");
        let deps = basedpyright_with_deps(root.path(), &[]).expect("fallback deps");
        assert_eq!(
            deps,
            vec!["pytest>=8.0", "types-PyYAML>=6.0,<7", "django-stubs>=5.0"]
        );
    }

    #[test]
    fn plan_selects_pyrighter_when_pyproject_declares_tool_pyrighter() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
        std::fs::write(
            root.path().join("pyproject.toml"),
            "[tool.pyrighter]\ntypeCheckingMode = \"basic\"\n\
             [tool.soldr.lint.pyrighter]\nwith = [\"types-PyYAML\"]\n",
        )
        .expect("write pyproject");
        std::fs::write(root.path().join("app.py"), "x: int = 1\n").expect("write py");
        let uv = UvTool::new(UvOptions::default());
        let pyrighter = PyrighterLintConfig::default();
        let args = plan_pyrighter_args(&uv, root.path(), &pyrighter, &[]).expect("pyrighter args");
        assert!(pyproject_prefers_pyrighter(root.path()));
        assert_eq!(
            args,
            vec![
                "--no-config",
                "tool",
                "run",
                "--isolated",
                "--from",
                "https://github.com/forge-ci/pyrighter/releases/download/v0.3.0/pyrighter-0.3.0-py3-none-any.whl",
                "--with",
                "types-PyYAML",
                "pyrighter",
                "--threads",
                &basedpyright_threads().to_string(),
                "--project",
                &root.path().join("pyproject.toml").to_string_lossy(),
                "--baselinemode",
                "discard",
            ]
        );
    }

    #[test]
    fn plan_pyrighter_supports_pypi_source_and_custom_wheel_url() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
        std::fs::write(root.path().join("pyproject.toml"), "[tool.pyrighter]\n")
            .expect("write pyproject");
        let uv = UvTool::new(UvOptions::default());

        let pypi_cfg = PyrighterLintConfig {
            version: "0.3.0".into(),
            source: PyrighterSource::Pypi,
            ..PyrighterLintConfig::default()
        };
        let pypi_args = plan_pyrighter_args(&uv, root.path(), &pypi_cfg, &[]).expect("pypi args");
        assert!(pypi_args.contains(&"pyrighter==0.3.0".to_owned()));

        let bad_url_cfg = PyrighterLintConfig {
            url: Some("http://insecure.example/pyrighter.whl".into()),
            ..PyrighterLintConfig::default()
        };
        assert!(plan_pyrighter_args(&uv, root.path(), &bad_url_cfg, &[]).is_err());
    }
}

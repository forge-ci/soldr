//! Optional `[soldr.test] python = "..."` suite execution (soldr#4811).

use crate::core::tools::passthrough::{
    ForwardedArgv, PassthroughCommand, PassthroughKind, PassthroughRequest,
};
use crate::core::{ChildEnvPolicy, SoldrError};
use crate::lint_steps;
use soldr_cli_build::tools::python::{PythonModule, PythonOptions, PythonRequest, PythonTool};
use soldr_cli_build::tools::uv::{UvOptions, UvRequest, UvTool};
use std::path::Path;
use std::process::Command;

/// Split a declared `[soldr.test] python` command line into `(program, args)`
/// supporting simple single- and double-quoted tokens.
pub(crate) fn split_command(spec: &str) -> Result<(String, Vec<String>), SoldrError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in spec.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if quote.is_some() {
        return Err(SoldrError::Other(format!(
            "soldr test: unterminated quote in [soldr.test].python = {spec:?}"
        )));
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    let Some((program, rest)) = tokens.split_first() else {
        return Err(SoldrError::Other(
            "soldr test: [soldr.test].python must not be empty".into(),
        ));
    };
    Ok((program.clone(), rest.to_vec()))
}

fn build_python_suite_command(
    resolved: &Path,
    args: &[String],
    workspace_root: &Path,
) -> Result<Command, SoldrError> {
    let stem = resolved
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if stem == "uv" {
        if let Some((first, rest)) = args.split_first() {
            if first == "run" {
                let (no_project, rest) = match rest.split_first() {
                    Some((flag, tail)) if flag == "--no-project" => (true, tail),
                    _ => (false, rest),
                };
                if let Some((runner, tail)) = rest.split_first() {
                    if let Some(runner) = PythonModule::test_runner(runner) {
                        return Ok(
                            UvTool::new(UvOptions::new(resolved).with_cwd(workspace_root))
                                .plan_command(UvRequest::RunPythonSuite {
                                    runner,
                                    python: None,
                                    no_project,
                                    forwarded_args: tail,
                                }),
                        );
                    }
                }
            }
        }
    }
    if matches!(stem, "python" | "python3") {
        if let Some((flag, rest)) = args.split_first() {
            if flag == "-m" {
                if let Some((module, tail)) = rest.split_first() {
                    if let Some(module) = PythonModule::test_runner(module) {
                        return Ok(PythonTool::new(
                            PythonOptions::new(resolved.as_os_str()).with_cwd(workspace_root),
                        )
                        .plan_command(PythonRequest::RunModule { module, args: tail }));
                    }
                }
            }
        }
    }
    Ok(
        PassthroughCommand::from_program(PassthroughKind::PythonTestRunner, resolved)?
            .render_request(PassthroughRequest {
                env_policy: ChildEnvPolicy::Probe,
                forwarded: ForwardedArgv::Strings(args),
                working_dir: Some(workspace_root),
            }),
    )
}

/// Run the declared `[soldr.test] python` command in `workspace_root`.
pub(crate) fn run(workspace_root: &Path, spec: &str) -> Result<i32, SoldrError> {
    let (program, args) = split_command(spec)?;
    let resolved = lint_steps::resolve_tool(&program, workspace_root).ok_or_else(|| {
        SoldrError::Other(format!(
            "soldr test: [soldr.test].python tool `{program}` not found on PATH"
        ))
    })?;
    let mut command = build_python_suite_command(&resolved, &args, workspace_root)?;
    crate::exit_guard::mark_spoke();
    let mut child = lint_steps::spawn_guarded(&mut command).map_err(|err| {
        SoldrError::Other(format!(
            "soldr test: failed to start [soldr.test].python `{spec}`: {err}"
        ))
    })?;
    let status = crate::platform::wait::wait_for(&mut child, crate::platform::wait::WHOLE_COMMAND)
        .map_err(|err| {
            SoldrError::Other(format!(
                "soldr test: failed while waiting for [soldr.test].python `{spec}`: {err}"
            ))
        })?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_python_test_command() {
        let (prog, args) =
            split_command(r#"uv run --no-project pytest -k "not slow""#).expect("split");
        assert_eq!(prog, "uv");
        assert_eq!(args, ["run", "--no-project", "pytest", "-k", "not slow"]);
    }

    #[test]
    fn rejects_empty_or_unterminated_command() {
        assert!(split_command("   ").is_err());
        assert!(split_command("uv run 'unterminated").is_err());
    }

    #[test]
    fn uv_pytest_and_python_m_pytest_route_through_typed_manifests() {
        for runner in ["pyzest", "pytest"] {
            let uv_args: Vec<String> = ["run", "--no-project", runner, "-q"]
                .into_iter()
                .map(str::to_owned)
                .collect();
            let uv_cmd =
                build_python_suite_command(Path::new("/usr/bin/uv"), &uv_args, Path::new("."))
                    .expect("uv pytest command");
            assert!(uv_cmd.get_args().eq(["run", "--no-project", runner, "-q"]));

            let py_args: Vec<String> = ["-m", runner, "-k", "smoke"]
                .into_iter()
                .map(str::to_owned)
                .collect();
            let py_cmd =
                build_python_suite_command(Path::new("/usr/bin/python3"), &py_args, Path::new("."))
                    .expect("python -m pytest command");
            assert!(py_cmd.get_args().eq(["-m", runner, "-k", "smoke"]));
        }

        let custom_args: Vec<String> = ["-k", "fast"].into_iter().map(str::to_owned).collect();
        let custom_cmd = build_python_suite_command(
            Path::new("/opt/bin/custom-pytest"),
            &custom_args,
            Path::new("."),
        )
        .expect("custom python test runner");
        assert_eq!(custom_cmd.get_program(), "/opt/bin/custom-pytest");
        assert!(custom_cmd.get_args().eq(["-k", "fast"]));
    }
}

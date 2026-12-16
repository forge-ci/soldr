//! Optional `[soldr.test] python = "..."` suite execution (soldr#4811).

use crate::core::SoldrError;
use crate::lint_steps;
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

/// Run the declared `[soldr.test] python` command in `workspace_root`.
pub(crate) fn run(workspace_root: &Path, spec: &str) -> Result<i32, SoldrError> {
    let (program, args) = split_command(spec)?;
    let resolved = lint_steps::resolve_tool(&program, workspace_root).ok_or_else(|| {
        SoldrError::Other(format!(
            "soldr test: [soldr.test].python tool `{program}` not found on PATH"
        ))
    })?;
    let mut command = Command::new(&resolved);
    command.args(&args).current_dir(workspace_root);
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
}

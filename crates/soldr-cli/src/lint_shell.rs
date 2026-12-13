//! Plan the shellcheck step used by the regular lint and attestation runners.
//!
//! shellcheck ships on PyPI as `shellcheck-py` (the binary is bundled), so it
//! is pinned and cached exactly like the Python tools: through
//! `uv tool run --isolated --from shellcheck-py==<version>`.

use crate::cargo_metadata_soldr::{LintConfig, ShellLintSetting};
use crate::core::SoldrError;
use crate::lint_steps::{resolve_tool, ExtraCommand, PlannedStep};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Directories never searched for shell scripts (vendored or generated).
const SKIPPED_DIRS: [&str; 7] = [
    ".git",
    ".venv",
    ".tox",
    "node_modules",
    "target",
    "vendor",
    "_vender",
];

pub(crate) fn plan(root: &Path, config: &LintConfig) -> Result<Vec<PlannedStep>, SoldrError> {
    let settings = match &config.shell {
        ShellLintSetting::Enabled(false) => return Ok(Vec::new()),
        ShellLintSetting::Enabled(true) => Default::default(),
        ShellLintSetting::Overrides(settings) => settings.clone(),
    };
    let files = shell_files(root);
    if files.is_empty() {
        return Ok(Vec::new());
    }
    if !exact_version(&settings.version) {
        return Err(SoldrError::Other(format!(
            "lint: shell: shellcheck-py requires an exact version, got {:?}",
            settings.version
        )));
    }
    let uv = resolve_tool("uv", root).ok_or_else(|| {
        SoldrError::Other("lint: shell requires uv on PATH to run the pinned shellcheck".into())
    })?;
    let mut args: Vec<String> = ["--no-config", "tool", "run", "--isolated", "--from"]
        .map(String::from)
        .to_vec();
    args.extend([
        format!("shellcheck-py=={}", settings.version),
        "shellcheck".into(),
        "-S".into(),
        settings.severity.clone(),
    ]);
    for file in files {
        args.push(file.to_str().map(str::to_owned).ok_or_else(|| {
            SoldrError::Other(format!("lint: shell path is not UTF-8: {}", file.display()))
        })?);
    }
    Ok(vec![PlannedStep::Python(ExtraCommand {
        label: "shell: shellcheck".into(),
        program: uv,
        args,
        cwd: root.to_path_buf(),
    })])
}

/// shellcheck-py versions are PEP 440 (`0.11.0.1`), so semver cannot parse them:
/// accept two to four dot-separated numeric components.
fn exact_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    (2..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Shell scripts (relative to `root`): `*.sh`/`*.bash`, plus extensionless
/// files with a sh/bash/dash/ksh shebang. Uses `git ls-files` (tracked plus
/// untracked-unignored) and falls back to a directory walk outside git.
pub(crate) fn shell_files(root: &Path) -> Vec<PathBuf> {
    let mut candidates = tracked_files(root).unwrap_or_else(|| walk_files(root));
    candidates.retain(|path| {
        !path
            .components()
            .any(|part| SKIPPED_DIRS.iter().any(|skip| part.as_os_str() == *skip))
    });
    candidates.retain(|path| is_shell(&root.join(path), path));
    candidates.sort();
    candidates
}

fn tracked_files(root: &Path) -> Option<Vec<PathBuf>> {
    let mut command = Command::new("git");
    command.arg("-C").arg(root).args([
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ]);
    let out = crate::platform::wait::output_for(&mut command, crate::platform::wait::PROBE).ok()?;
    out.status.success().then(|| {
        out.stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .filter_map(|name| std::str::from_utf8(name).ok())
            .map(PathBuf::from)
            .collect()
    })
}

fn walk_files(root: &Path) -> Vec<PathBuf> {
    kernal_api::fs::DirectoryWalk::new(root.to_path_buf())
        .prune_directories(|dir| {
            !dir.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| SKIPPED_DIRS.contains(&name))
        })
        .walk()
        .filter_map(Result::ok)
        .filter(|entry| entry.is_file())
        .filter_map(|entry| entry.path().strip_prefix(root).ok().map(Path::to_path_buf))
        .collect()
}

fn is_shell(full: &Path, relative: &Path) -> bool {
    if full.is_symlink() || !full.is_file() {
        return false;
    }
    match relative.extension().and_then(|ext| ext.to_str()) {
        Some("sh" | "bash") => true,
        Some(_) => false,
        None => has_shell_shebang(full),
    }
}

fn has_shell_shebang(path: &Path) -> bool {
    let mut head = [0u8; 128];
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(read) = file.read(&mut head) else {
        return false;
    };
    let first = head[..read]
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or(&[]);
    let Some(line) = first.strip_prefix(b"#!") else {
        return false;
    };
    let line = String::from_utf8_lossy(line);
    let mut words = line.split_whitespace();
    let program = match words.next() {
        Some(program) if program.rsplit('/').next() == Some("env") => {
            words.find(|word| !word.starts_with('-')).unwrap_or("")
        }
        Some(program) => program,
        None => "",
    };
    matches!(
        program.rsplit('/').next().unwrap_or(""),
        "sh" | "bash" | "dash" | "ksh"
    )
}

#[cfg(test)]
#[path = "lint_shell_tests.rs"]
mod tests;

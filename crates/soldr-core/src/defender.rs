//! Shared Windows Defender exclusion plumbing.
//!
//! Used by both the `soldr optimize` CLI flow and the
//! `soldr load --auto-defender-exclude` flow inside
//! `cache_lib::save::load` to invoke `Add-MpPreference` /
//! `Remove-MpPreference` through PowerShell. Houses the shared data
//! types, admin detection, PowerShell discovery, exclusion list
//! query / apply helpers, and test seams.

use std::path::{Path, PathBuf};

use crate::platform::ops::host::{parse_defender_exclusions, HostOpsClient, SafePath};
use crate::platform::ops::{CommandRunner as _, SystemRunner};
use serde::{Deserialize, Serialize};

/// Test seam: when set, the helper that would normally call
/// `Add-MpPreference` / `Remove-MpPreference` is replaced with a no-op
/// that records what it would have done into the file pointed to by
/// this env var (one TSV line per call: `op\tpath\n`).
pub const SOLDR_TEST_DEFENDER_LOG_ENV: &str = "SOLDR_TEST_DEFENDER_LOG";

/// Test seam: when set, treats the current process as if it is running
/// with administrator privileges regardless of the real token. Bypasses
/// the UAC self-relaunch path in tests.
pub const SOLDR_TEST_ASSUME_ADMIN_ENV: &str = "SOLDR_TEST_ASSUME_ADMIN";

/// Test seam: when set, returns the contents of this file as the
/// "current Defender exclusion list" (one path per line) instead of
/// running `Get-MpPreference`.
pub const SOLDR_TEST_DEFENDER_EXISTING_ENV: &str = "SOLDR_TEST_DEFENDER_EXISTING";

/// What the action layer plans to do (or did) for a single path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExclusionAction {
    Add,
    Remove,
}

/// Outcome of a single per-path action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    /// Action would run; `--dry-run` exited before invoking it.
    Planned,
    /// Action ran and reported success.
    Applied,
    /// Action ran but Defender reported the path was already excluded.
    AlreadyApplied,
    /// Action was skipped (e.g. undo on a path Defender no longer has).
    Skipped,
    /// Action ran but failed; see `detail`.
    Failed,
}

/// One row in the optimize plan / outcome.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PathAction {
    pub path: String,
    pub action: ExclusionAction,
    pub scope: String,
    pub status: ActionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Check whether the current process holds an administrator token.
///
/// The platform crate owns the probe: on Windows a registry read of
/// `HKLM\SECURITY` (only admin processes can open this key); other
/// hosts answer `false` because the callers gate the Windows-only
/// optimize path. The test seam stays here, in the caller.
pub fn is_admin() -> bool {
    if crate::core::EnvKey::SoldrTestAssumeAdmin.get_os().is_some() {
        return true;
    }
    crate::platform::host::user::is_elevated()
}

/// Resolve a usable PowerShell binary by checking `pwsh` then
/// `powershell.exe` on `PATH`. Returns `None` when neither is present.
pub fn find_powershell() -> Option<PathBuf> {
    for candidate in ["pwsh", "powershell"] {
        if let Some(path) = which_on_path(candidate) {
            return Some(path);
        }
    }
    None
}

fn which_on_path(tool: &str) -> Option<PathBuf> {
    // The platform owns PATH/PATHEXT candidate generation; this
    // resolves the same way on every host.
    let path = crate::core::EnvKey::Path.get_os()?;
    crate::platform::executable::search::find_on_path(tool, &path)
}

/// Apply the given exclusion plan via PowerShell. Returns the per-path
/// outcomes for the JSON / human-readable output. The caller is
/// responsible for deciding whether elevation is needed before this is
/// invoked.
pub fn apply_exclusions(
    powershell: &Path,
    plan: &[PathAction],
    existing_exclusions: &[String],
) -> Vec<PathAction> {
    let test_log_path = crate::core::EnvKey::SoldrTestDefenderLog
        .get_os()
        .map(PathBuf::from);
    plan.iter()
        .map(|action| {
            let mut out = action.clone();
            let already_excluded = exclusion_list_contains(existing_exclusions, &action.path);
            match action.action {
                ExclusionAction::Add => {
                    if already_excluded {
                        out.status = ActionStatus::AlreadyApplied;
                        out.detail = Some("already on Defender exclusion list".into());
                        return out;
                    }
                    match run_defender_command(
                        powershell,
                        ExclusionAction::Add,
                        &action.path,
                        test_log_path.as_deref(),
                    ) {
                        Ok(()) => {
                            out.status = ActionStatus::Applied;
                        }
                        Err(err) => {
                            out.status = ActionStatus::Failed;
                            out.detail = Some(err.to_string());
                        }
                    }
                }
                ExclusionAction::Remove => {
                    if !already_excluded {
                        out.status = ActionStatus::Skipped;
                        out.detail = Some("not present in Defender exclusion list".into());
                        return out;
                    }
                    match run_defender_command(
                        powershell,
                        ExclusionAction::Remove,
                        &action.path,
                        test_log_path.as_deref(),
                    ) {
                        Ok(()) => {
                            out.status = ActionStatus::Applied;
                        }
                        Err(err) => {
                            out.status = ActionStatus::Failed;
                            out.detail = Some(err.to_string());
                        }
                    }
                }
            }
            out
        })
        .collect()
}

/// Async variant of [`apply_exclusions`] backed by [`HostOpsClient`].
pub async fn apply_exclusions_async(
    powershell: &Path,
    plan: &[PathAction],
    existing_exclusions: &[String],
) -> Vec<PathAction> {
    let test_log_path = crate::core::EnvKey::SoldrTestDefenderLog
        .get_os()
        .map(PathBuf::from);
    let client = HostOpsClient::new();
    let mut results = Vec::with_capacity(plan.len());
    for action in plan {
        let mut out = action.clone();
        let already_excluded = exclusion_list_contains(existing_exclusions, &action.path);
        match action.action {
            ExclusionAction::Add => {
                if already_excluded {
                    out.status = ActionStatus::AlreadyApplied;
                    out.detail = Some("already on Defender exclusion list".into());
                    results.push(out);
                    continue;
                }
                match run_defender_command_async(
                    &client,
                    powershell,
                    ExclusionAction::Add,
                    &action.path,
                    test_log_path.as_deref(),
                )
                .await
                {
                    Ok(()) => out.status = ActionStatus::Applied,
                    Err(err) => {
                        out.status = ActionStatus::Failed;
                        out.detail = Some(err.to_string());
                    }
                }
            }
            ExclusionAction::Remove => {
                if !already_excluded {
                    out.status = ActionStatus::Skipped;
                    out.detail = Some("not present in Defender exclusion list".into());
                    results.push(out);
                    continue;
                }
                match run_defender_command_async(
                    &client,
                    powershell,
                    ExclusionAction::Remove,
                    &action.path,
                    test_log_path.as_deref(),
                )
                .await
                {
                    Ok(()) => out.status = ActionStatus::Applied,
                    Err(err) => {
                        out.status = ActionStatus::Failed;
                        out.detail = Some(err.to_string());
                    }
                }
            }
        }
        results.push(out);
    }
    results
}

fn exclusion_list_contains(list: &[String], path: &str) -> bool {
    let needle = normalize_path(path);
    list.iter().any(|p| normalize_path(p) == needle)
}

fn normalize_path(path: &str) -> String {
    path.replace('/', "\\").to_ascii_lowercase()
}

fn defender_cmdlet_label(action: ExclusionAction) -> &'static str {
    match action {
        ExclusionAction::Add => "Add-MpPreference",
        ExclusionAction::Remove => "Remove-MpPreference",
    }
}

#[derive(Debug, thiserror::Error)]
enum DefenderCommandError {
    #[error("failed to open test log: {0}")]
    OpenTestLog(std::io::Error),
    #[error("failed to write defender test log: {0}")]
    WriteTestLog(std::io::Error),
    #[error("invalid exclusion path: {0}")]
    InvalidPath(#[source] crate::platform::ops::CommandError),
    #[error("failed to invoke PowerShell: {0}")]
    InvokePowerShell(#[source] crate::platform::ops::CommandError),
    #[error("{cmdlet} exited with {exit_code}: {stderr}")]
    CommandExited {
        cmdlet: &'static str,
        exit_code: i32,
        stderr: String,
    },
    #[error("{cmdlet} failed: {source}")]
    CommandFailed {
        cmdlet: &'static str,
        #[source]
        source: crate::platform::ops::CommandError,
    },
}

fn write_defender_test_log(
    log: &Path,
    action: ExclusionAction,
    path: &str,
) -> Result<(), DefenderCommandError> {
    let cmdlet = defender_cmdlet_label(action);
    let line = format!("{cmdlet}\t{path}\n");
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(DefenderCommandError::OpenTestLog)?
        .write_all_str(&line)
}

fn run_defender_command(
    powershell: &Path,
    action: ExclusionAction,
    path: &str,
    test_log: Option<&Path>,
) -> Result<(), DefenderCommandError> {
    if let Some(log) = test_log {
        return write_defender_test_log(log, action, path);
    }
    let safe_path = SafePath::parse(path).map_err(DefenderCommandError::InvalidPath)?;
    let client = HostOpsClient::new();
    let plan = match action {
        ExclusionAction::Add => client.plan_add_defender_exclusion(powershell, &safe_path),
        ExclusionAction::Remove => client.plan_remove_defender_exclusion(powershell, &safe_path),
    };
    let output = SystemRunner::new()
        .execute(&plan)
        .map_err(DefenderCommandError::InvokePowerShell)?;
    if output.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(DefenderCommandError::CommandExited {
            cmdlet: defender_cmdlet_label(action),
            exit_code: output.exit_code.unwrap_or(-1),
            stderr: stderr.trim().to_string(),
        })
    }
}

async fn run_defender_command_async(
    client: &HostOpsClient,
    powershell: &Path,
    action: ExclusionAction,
    path: &str,
    test_log: Option<&Path>,
) -> Result<(), DefenderCommandError> {
    if let Some(log) = test_log {
        return write_defender_test_log(log, action, path);
    }
    let safe_path = SafePath::parse(path).map_err(DefenderCommandError::InvalidPath)?;
    let outcome = match action {
        ExclusionAction::Add => client.add_defender_exclusion(powershell, &safe_path).await,
        ExclusionAction::Remove => {
            client
                .remove_defender_exclusion(powershell, &safe_path)
                .await
        }
    };
    outcome.map_err(|source| DefenderCommandError::CommandFailed {
        cmdlet: defender_cmdlet_label(action),
        source,
    })
}

trait WriteAllStr {
    fn write_all_str(&mut self, s: &str) -> Result<(), DefenderCommandError>;
}

impl WriteAllStr for std::fs::File {
    fn write_all_str(&mut self, s: &str) -> Result<(), DefenderCommandError> {
        use std::io::Write;
        self.write_all(s.as_bytes())
            .map_err(DefenderCommandError::WriteTestLog)
    }
}

/// Read the current Defender exclusion list. Requires admin in production;
/// tests can shim the result via `SOLDR_TEST_DEFENDER_EXISTING`.
pub fn current_exclusion_list(powershell: &Path) -> Vec<String> {
    if let Some(path) = crate::core::EnvKey::SoldrTestDefenderExisting.get_os() {
        return std::fs::read_to_string(&path)
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default();
    }
    let plan = HostOpsClient::new().plan_list_defender_exclusions(powershell);
    let Ok(output) = SystemRunner::new().execute(&plan) else {
        return Vec::new();
    };
    if !output.success() {
        return Vec::new();
    }
    parse_defender_exclusions(&String::from_utf8_lossy(&output.stdout))
}

/// Async variant of [`current_exclusion_list`] backed by [`HostOpsClient`].
pub async fn current_exclusion_list_async(powershell: &Path) -> Vec<String> {
    if let Some(path) = crate::core::EnvKey::SoldrTestDefenderExisting.get_os() {
        return std::fs::read_to_string(&path)
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default();
    }
    HostOpsClient::new()
        .list_defender_exclusions(powershell)
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusion_list_contains_normalizes_separators_and_case() {
        let list = vec!["C:\\Users\\You\\.soldr\\Cache".to_string()];
        assert!(exclusion_list_contains(&list, "c:/users/you/.soldr/cache"));
    }
}

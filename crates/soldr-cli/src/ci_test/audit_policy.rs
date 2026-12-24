//! soldr#4134: the `cargo-audit` stage honours soldr#3785's blocking policy.
//!
//! A RustSec advisory is published by a third party at an arbitrary moment.
//! An unconditional audit gate turns every open PR red at that moment, even
//! PRs that touch no dependency. The report is still printed everywhere; only
//! *blocking* is scoped, exactly as `.github/scripts/audit_policy.py` scopes it
//! for the local gate. Both test suites run `ci/audit-policy-cases.json`, so
//! the two cannot drift (soldr#5201):
//!
//! - **Blocks** on any event that is not a pull request (a push to `main`, a
//!   release-candidate dispatch, a schedule).
//! - **Blocks** on a pull request (or a local run) whose diff against the
//!   merge base changes `Cargo.lock` or any `Cargo.toml`.
//! - **Reports without blocking** on any other pull request, with a loud
//!   warning naming the policy.
//!
//! Fails closed: if the merge base or the diff cannot be computed (a shallow
//! checkout, a missing base ref), a finding blocks.

use std::path::Path;

/// The ci-test stage this policy scopes.
pub(super) const AUDIT_STAGE: &str = "cargo-audit";

const DEFAULT_BASE_REF: &str = "origin/main";

pub(super) fn is_dependency_manifest(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let name = normalized.rsplit('/').next().unwrap_or(&normalized);
    name == "Cargo.lock" || name == "Cargo.toml"
}

/// Whether a failing audit fails this run (see the module docs).
pub(super) fn finding_blocks(event: Option<&str>, changed: Option<&[String]>) -> bool {
    if event.is_some_and(|event| event != "pull_request") {
        return true;
    }
    match changed {
        None => true,
        Some(paths) => paths.iter().any(|path| is_dependency_manifest(path)),
    }
}

/// The stage's effective exit code: a failing `cargo-audit` whose finding does
/// not block under soldr#3785 is reported and mapped to success. `blocks` is
/// consulted only for a failing audit stage.
pub(super) fn effective_exit_code(stage: &str, code: i32, blocks: impl FnOnce() -> bool) -> i32 {
    if stage != AUDIT_STAGE || code == 0 || blocks() {
        return code;
    }
    eprintln!(
        "::warning::cargo audit reported advisories, but this change touches no \
         Cargo.lock/Cargo.toml, so it does not block (soldr#3785, soldr#4134). It \
         blocks on main, on release candidates, and on any PR that changes dependencies."
    );
    0
}

/// Decide from the environment and the workspace's git history.
pub(super) fn finding_blocks_in(workspace_root: &Path) -> bool {
    let event = non_empty(crate::core::EnvKey::GithubEventName.var().ok());
    if event
        .as_deref()
        .is_some_and(|event| event != "pull_request")
    {
        return true;
    }
    let base_ref = non_empty(crate::core::EnvKey::GithubBaseRef.var().ok()).map_or_else(
        || DEFAULT_BASE_REF.to_string(),
        |branch| format!("origin/{branch}"),
    );
    let changed = changed_paths(workspace_root, &base_ref);
    finding_blocks(event.as_deref(), changed.as_deref())
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Paths changed since the merge base with `base_ref`, or `None` on error.
fn changed_paths(workspace_root: &Path, base_ref: &str) -> Option<Vec<String>> {
    let merge_base = git_stdout(workspace_root, &["merge-base", base_ref, "HEAD"])?;
    let merge_base = merge_base.trim();
    // `--no-renames` lists both sides of a moved manifest, and needs no blobs
    // in CI's partial clone.
    let diff = git_stdout(
        workspace_root,
        &["diff", "--no-renames", "--name-only", merge_base, "HEAD"],
    )?;
    Some(
        diff.lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn git_stdout(workspace_root: &Path, args: &[&str]) -> Option<String> {
    let mut command =
        crate::core::ManagedCommand::new("git", crate::core::ChildEnvPolicy::Probe).into_command();
    command.arg("-C").arg(workspace_root).args(args);
    let output = match crate::platform::wait::output_for(&mut command, crate::platform::wait::PROBE)
    {
        Ok(output) => output,
        Err(error) => {
            eprintln!("soldr ci-test: audit policy: cannot run git {args:?}: {error}");
            return None;
        }
    };
    if !output.status.success() {
        eprintln!(
            "soldr ci-test: audit policy: git {args:?} failed ({}): {}; a finding blocks",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(test)]
#[path = "audit_policy_tests.rs"]
mod tests;

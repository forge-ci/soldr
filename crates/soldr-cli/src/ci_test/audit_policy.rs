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
#[cfg(test)]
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

/// Async counterpart to [`effective_exit_code`] for callers inside a Tokio
/// runtime (soldr#5548).
pub(super) async fn effective_exit_code_async<Fut>(
    stage: &str,
    code: i32,
    blocks: impl FnOnce() -> Fut,
) -> i32
where
    Fut: std::future::Future<Output = bool>,
{
    if stage != AUDIT_STAGE || code == 0 || blocks().await {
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
pub(super) async fn finding_blocks_in(workspace_root: &Path) -> bool {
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
    let changed = changed_paths_async(workspace_root, &base_ref).await;
    finding_blocks(event.as_deref(), changed.as_deref())
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Paths changed since the merge base with `base_ref`, or `None` on error.
async fn changed_paths_async(workspace_root: &Path, base_ref: &str) -> Option<Vec<String>> {
    use crate::core::tools::git::{DiffTarget, Git, Revision};
    let git = Git::new(workspace_root);
    let paths = match Revision::parse(base_ref) {
        Ok(rev) => match git.merge_base_with_head(rev).await {
            Ok(base) => git.changed_paths(&base, DiffTarget::Head).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    match paths {
        Ok(paths) => Some(paths),
        Err(error) => {
            eprintln!("soldr ci-test: audit policy: cannot compare dependencies against the merge base: {error}; check Git history and base ref; a finding blocks");
            None
        }
    }
}

#[cfg(test)]
#[path = "audit_policy_tests.rs"]
mod tests;

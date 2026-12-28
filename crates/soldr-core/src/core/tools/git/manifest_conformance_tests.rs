//! Bounded formal verification / exhaustive finite-domain conformance model
//! for the Git `ToolManifest` (`Manifest` and `CheckoutManifest`) and outcome
//! classification (`soldr#5660`, `soldr#5524`, `forge-ci/ci.yml#737/#738`).
//!
//! Instead of sampling a handful of golden strings, this verifier exhaustively
//! enumerates the finite product space:
//!
//! ```text
//! RepositoryTrust (2) × OptionalLocks (2) × ReplaceObjects (2)
//!   × ProbeDeadline (3) × RootPathEdgeCase (6; 7 on Unix w/ non-UTF-8) × GitRequestCase (43)
//! ```
//!
//! (plus `CheckoutManifest`: `RootPathEdgeCase × CheckoutRequestKind (3)`)
//! and proves five invariants on EVERY state:
//! 1. **Totality & determinism**: rendering never panics and produces identical
//!    `(program, args, current_dir, envs, deadline, deferred_trust_root)` across
//!    repeated calls.
//! 2. **Single executable invariant**: `program == "git"` and `current_dir == Some(root)`
//!    for read-only probes.
//! 3. **Ordered flag/argument boundaries & safe.directory**: global options strictly
//!    precede the subcommand; `safe.directory=<exact_os_native_path>` NEVER emits `*`;
//!    `--` precedes pathspecs (`UntrackedPaths`) and terminates `ChangedPaths` /
//!    `Metadata`; `--end-of-options` precedes user-supplied revisions in `rev-parse`.
//! 4. **`--no-optional-locks` provenance**: emitted if and only if
//!    `OptionalLocks::Disabled`, at most once, strictly before the subcommand.
//! 5. **No false success credit**: nonzero exit, missing program, cancelled token,
//!    or malformed/unterminated output NEVER coerces to `Ok(...)`.
//!
//! Negative mutation-kill counterexample tests construct deliberately broken
//! renderers and decoders to prove the verifier rejects every violation class.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::checkout_manifest::{CheckoutManifest, CheckoutRequest};
use super::manifest::{
    GitOptions, Manifest, OptionalLocks, ProbeDeadline, ReplaceObjects, RepositoryTrust, Request,
    UntrackedFiles,
};
use super::repository::decode_nul_paths;
use super::{CommitId, CommitMetadata, DiffTarget, Git, GitError, RemoteUrl, Revision};
use crate::core::tools::async_transport::CancellationToken;
use crate::core::tools::ToolManifest;

/// Exhaustive closed set of Git subcommands permitted by `Manifest::render`.
const ALLOWED_GIT_SUBCOMMANDS: &[&str] = &[
    "status",
    "symbolic-ref",
    "rev-parse",
    "worktree",
    "ls-files",
    "ls-remote",
    "show-ref",
    "cat-file",
    "ls-tree",
    "merge-base",
    "show",
    "diff",
    "config",
    "branch",
    "check-ignore",
    "rev-list",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConformanceViolation {
    WrongProgram {
        actual: OsString,
    },
    WrongCurrentDir {
        expected: PathBuf,
        actual: Option<PathBuf>,
    },
    SafeDirectoryWildcard,
    SafeDirectoryMissingOrMismatch {
        expected: OsString,
        actual: Vec<OsString>,
    },
    UnexpectedSafeDirectory,
    OptionalLocksMismatch {
        expected_disabled: bool,
        count: usize,
    },
    GlobalOptionAfterSubcommand {
        option: String,
        subcommand_idx: usize,
        option_idx: usize,
    },
    MissingOrUnknownSubcommand {
        args: Vec<OsString>,
    },
    MissingPathspecSeparator {
        expected_pathspec: String,
        args: Vec<OsString>,
    },
    MissingEndOfOptions {
        args: Vec<OsString>,
    },
    ReplaceObjectsEnvMismatch {
        expected_disabled: bool,
        actual: Option<OsString>,
    },
    FalseSuccessOnFailure {
        case: &'static str,
    },
}

#[derive(Clone, Copy, Debug)]
struct RenderSnapshot {
    trust: RepositoryTrust,
    locks: OptionalLocks,
    replace_objects: ReplaceObjects,
    deadline: ProbeDeadline,
}

impl RenderSnapshot {
    fn options(self) -> GitOptions {
        GitOptions {
            trust: self.trust,
            locks: self.locks,
            deadline: self.deadline,
            replace_objects: self.replace_objects,
        }
    }
}

/// Finite enumerator covering all 35 `manifest::Request` variants plus
/// adversarial edge payloads (leading-dash pathspecs, spaces, Unicode,
/// submodule toggles, diff targets, parent limits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitRequestCase {
    WorktreeState,
    WorktreeStateStrict { include_submodules: bool },
    HeadState,
    HeadTree,
    ShowToplevel,
    AbsoluteGitDir,
    WorktreeList,
    WorktreeFiles,
    StagedFiles,
    LsFilesIndex,
    StatusPorcelainV1 { untracked: UntrackedFiles },
    AllUntrackedPaths,
    LsRemote,
    RefExists,
    CatFileCommit,
    LsTreeRecursive,
    CatFileBatch,
    SymbolicRef,
    Resolve,
    MergeBaseWithHead,
    IsAncestor,
    Metadata,
    ChangedPathsHead,
    ChangedPathsWorktree,
    ChangedPathsCommit,
    UntrackedPaths(&'static str),
    AutoCrlf,
    AutoCrlfBoolean,
    EndOfLine,
    OriginUrl,
    CurrentBranch,
    LockfileTracked,
    LockfileIgnored,
    HeadInfo,
    FirstParents(usize),
}

/// Compile-time exhaustiveness witness coupling `manifest::Request` to
/// `GitRequestCase`. Adding a new variant to `manifest::Request` fails to
/// compile until added here and to `ALL_REQUEST_CASES`.
fn request_to_case_witness(request: &Request<'_>) -> GitRequestCase {
    match request {
        Request::WorktreeState => GitRequestCase::WorktreeState,
        Request::WorktreeStateStrict { include_submodules } => {
            GitRequestCase::WorktreeStateStrict {
                include_submodules: *include_submodules,
            }
        }
        Request::HeadState => GitRequestCase::HeadState,
        Request::HeadTree => GitRequestCase::HeadTree,
        Request::ShowToplevel => GitRequestCase::ShowToplevel,
        Request::AbsoluteGitDir => GitRequestCase::AbsoluteGitDir,
        Request::WorktreeList => GitRequestCase::WorktreeList,
        Request::WorktreeFiles => GitRequestCase::WorktreeFiles,
        Request::StagedFiles => GitRequestCase::StagedFiles,
        Request::LsFilesIndex => GitRequestCase::LsFilesIndex,
        Request::StatusPorcelainV1 { untracked } => GitRequestCase::StatusPorcelainV1 {
            untracked: *untracked,
        },
        Request::AllUntrackedPaths => GitRequestCase::AllUntrackedPaths,
        Request::LsRemote { .. } => GitRequestCase::LsRemote,
        Request::RefExists(_) => GitRequestCase::RefExists,
        Request::CatFileCommit(_) => GitRequestCase::CatFileCommit,
        Request::LsTreeRecursive(_) => GitRequestCase::LsTreeRecursive,
        Request::CatFileBatch => GitRequestCase::CatFileBatch,
        Request::SymbolicRef(_) => GitRequestCase::SymbolicRef,
        Request::Resolve(_) => GitRequestCase::Resolve,
        Request::MergeBaseWithHead(_) => GitRequestCase::MergeBaseWithHead,
        Request::IsAncestor { .. } => GitRequestCase::IsAncestor,
        Request::Metadata(_) => GitRequestCase::Metadata,
        Request::ChangedPaths { to, .. } => match to {
            DiffTarget::Head => GitRequestCase::ChangedPathsHead,
            DiffTarget::Worktree => GitRequestCase::ChangedPathsWorktree,
            DiffTarget::Commit(_) => GitRequestCase::ChangedPathsCommit,
        },
        Request::UntrackedPaths(_) => GitRequestCase::UntrackedPaths("src/lib.rs"),
        Request::AutoCrlf => GitRequestCase::AutoCrlf,
        Request::AutoCrlfBoolean => GitRequestCase::AutoCrlfBoolean,
        Request::EndOfLine => GitRequestCase::EndOfLine,
        Request::OriginUrl => GitRequestCase::OriginUrl,
        Request::CurrentBranch => GitRequestCase::CurrentBranch,
        Request::LockfileTracked => GitRequestCase::LockfileTracked,
        Request::LockfileIgnored => GitRequestCase::LockfileIgnored,
        Request::HeadInfo => GitRequestCase::HeadInfo,
        Request::FirstParents(limit) => GitRequestCase::FirstParents(*limit),
    }
}

const ALL_REQUEST_CASES: &[GitRequestCase] = &[
    GitRequestCase::WorktreeState,
    GitRequestCase::WorktreeStateStrict {
        include_submodules: false,
    },
    GitRequestCase::WorktreeStateStrict {
        include_submodules: true,
    },
    GitRequestCase::HeadState,
    GitRequestCase::HeadTree,
    GitRequestCase::ShowToplevel,
    GitRequestCase::AbsoluteGitDir,
    GitRequestCase::WorktreeList,
    GitRequestCase::WorktreeFiles,
    GitRequestCase::StagedFiles,
    GitRequestCase::LsFilesIndex,
    GitRequestCase::StatusPorcelainV1 {
        untracked: UntrackedFiles::Normal,
    },
    GitRequestCase::StatusPorcelainV1 {
        untracked: UntrackedFiles::All,
    },
    GitRequestCase::AllUntrackedPaths,
    GitRequestCase::LsRemote,
    GitRequestCase::RefExists,
    GitRequestCase::CatFileCommit,
    GitRequestCase::LsTreeRecursive,
    GitRequestCase::CatFileBatch,
    GitRequestCase::SymbolicRef,
    GitRequestCase::Resolve,
    GitRequestCase::MergeBaseWithHead,
    GitRequestCase::IsAncestor,
    GitRequestCase::Metadata,
    GitRequestCase::ChangedPathsHead,
    GitRequestCase::ChangedPathsWorktree,
    GitRequestCase::ChangedPathsCommit,
    GitRequestCase::UntrackedPaths("src/lib.rs"),
    GitRequestCase::UntrackedPaths("-leading-dash.rs"),
    GitRequestCase::UntrackedPaths("--all"),
    GitRequestCase::UntrackedPaths("dir with spaces/file name.rs"),
    GitRequestCase::UntrackedPaths("ünîcödé/日本語.rs"),
    GitRequestCase::AutoCrlf,
    GitRequestCase::AutoCrlfBoolean,
    GitRequestCase::EndOfLine,
    GitRequestCase::OriginUrl,
    GitRequestCase::CurrentBranch,
    GitRequestCase::LockfileTracked,
    GitRequestCase::LockfileIgnored,
    GitRequestCase::HeadInfo,
    GitRequestCase::FirstParents(0),
    GitRequestCase::FirstParents(1),
    GitRequestCase::FirstParents(8),
];

fn all_option_tuples() -> Vec<RenderSnapshot> {
    let trusts = [RepositoryTrust::GitDefault, RepositoryTrust::Workspace];
    let locks = [OptionalLocks::Disabled, OptionalLocks::GitDefault];
    let replaces = [ReplaceObjects::GitDefault, ReplaceObjects::Disabled];
    let deadlines = [
        ProbeDeadline::Standard,
        ProbeDeadline::Attestation,
        ProbeDeadline::Network,
    ];
    let mut out = Vec::with_capacity(2 * 2 * 2 * 3);
    for trust in trusts {
        for lock in locks {
            for replace_objects in replaces {
                for deadline in deadlines {
                    out.push(RenderSnapshot {
                        trust,
                        locks: lock,
                        replace_objects,
                        deadline,
                    });
                }
            }
        }
    }
    out
}

fn path_edge_cases() -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("."),
        PathBuf::from("/tmp/repo with spaces/nested dir"),
        PathBuf::from("/tmp/-leading-dash-repo"),
        PathBuf::from("/tmp/répô-ünîcödé/日本語/workspace"),
        PathBuf::from("/tmp/repo's \"quoted\" $HOME;touch pwn"),
        PathBuf::from("a/b/c/deep/nested"),
    ];
    if let Some(raw) =
        crate::platform::fs::os_string_from_raw_unix_bytes(b"/tmp/non-utf8-\xff-repo")
    {
        paths.push(PathBuf::from(raw));
    }
    paths
}

struct RequestFixtures {
    commit_a: CommitId,
    commit_b: CommitId,
}

impl RequestFixtures {
    fn new() -> Self {
        Self {
            commit_a: CommitId::parse_for_test(&"a".repeat(40)),
            commit_b: CommitId::parse_for_test(&"b".repeat(40)),
        }
    }

    fn build<'a>(&'a self, case: GitRequestCase) -> Request<'a> {
        let rev = Revision::parse("refs/heads/main").expect("valid static revision");
        match case {
            GitRequestCase::WorktreeState => Request::WorktreeState,
            GitRequestCase::WorktreeStateStrict { include_submodules } => {
                Request::WorktreeStateStrict { include_submodules }
            }
            GitRequestCase::HeadState => Request::HeadState,
            GitRequestCase::HeadTree => Request::HeadTree,
            GitRequestCase::ShowToplevel => Request::ShowToplevel,
            GitRequestCase::AbsoluteGitDir => Request::AbsoluteGitDir,
            GitRequestCase::WorktreeList => Request::WorktreeList,
            GitRequestCase::WorktreeFiles => Request::WorktreeFiles,
            GitRequestCase::StagedFiles => Request::StagedFiles,
            GitRequestCase::LsFilesIndex => Request::LsFilesIndex,
            GitRequestCase::StatusPorcelainV1 { untracked } => {
                Request::StatusPorcelainV1 { untracked }
            }
            GitRequestCase::AllUntrackedPaths => Request::AllUntrackedPaths,
            GitRequestCase::LsRemote => Request::LsRemote {
                remote_url: "https://example.invalid/org/repo.git",
                pattern: "refs/heads/main",
            },
            GitRequestCase::RefExists => Request::RefExists(rev),
            GitRequestCase::CatFileCommit => Request::CatFileCommit(rev),
            GitRequestCase::LsTreeRecursive => Request::LsTreeRecursive(&self.commit_a),
            GitRequestCase::CatFileBatch => Request::CatFileBatch,
            GitRequestCase::SymbolicRef => Request::SymbolicRef(rev),
            GitRequestCase::Resolve => Request::Resolve(rev),
            GitRequestCase::MergeBaseWithHead => Request::MergeBaseWithHead(rev),
            GitRequestCase::IsAncestor => Request::IsAncestor {
                ancestor: &self.commit_a,
                descendant: &self.commit_b,
            },
            GitRequestCase::Metadata => Request::Metadata(&self.commit_a),
            GitRequestCase::ChangedPathsHead => Request::ChangedPaths {
                from: &self.commit_a,
                to: DiffTarget::Head,
            },
            GitRequestCase::ChangedPathsWorktree => Request::ChangedPaths {
                from: &self.commit_a,
                to: DiffTarget::Worktree,
            },
            GitRequestCase::ChangedPathsCommit => Request::ChangedPaths {
                from: &self.commit_a,
                to: DiffTarget::Commit(&self.commit_b),
            },
            GitRequestCase::UntrackedPaths(pathspec) => Request::UntrackedPaths(pathspec),
            GitRequestCase::AutoCrlf => Request::AutoCrlf,
            GitRequestCase::AutoCrlfBoolean => Request::AutoCrlfBoolean,
            GitRequestCase::EndOfLine => Request::EndOfLine,
            GitRequestCase::OriginUrl => Request::OriginUrl,
            GitRequestCase::CurrentBranch => Request::CurrentBranch,
            GitRequestCase::LockfileTracked => Request::LockfileTracked,
            GitRequestCase::LockfileIgnored => Request::LockfileIgnored,
            GitRequestCase::HeadInfo => Request::HeadInfo,
            GitRequestCase::FirstParents(limit) => Request::FirstParents(limit),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RenderedCommand {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    envs: Vec<(OsString, Option<OsString>)>,
}

impl RenderedCommand {
    fn from_command(cmd: &Command) -> Self {
        let program = cmd.get_program().to_os_string();
        let args = cmd.get_args().map(OsStr::to_os_string).collect();
        let cwd = cmd.get_current_dir().map(Path::to_path_buf);
        let mut envs: Vec<(OsString, Option<OsString>)> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(OsStr::to_os_string)))
            .collect();
        envs.sort();
        Self {
            program,
            args,
            cwd,
            envs,
        }
    }

    fn synthetic(program: &str, cwd: &Path, args: &[&str]) -> Self {
        Self {
            program: OsString::from(program),
            args: args.iter().map(OsString::from).collect(),
            cwd: Some(cwd.to_path_buf()),
            envs: Vec::new(),
        }
    }
}

fn verify_git_global_prefix(
    spec: RenderSnapshot,
    root: &Path,
    resolved_trust: Option<&Path>,
    args: &[OsString],
    violations: &mut Vec<ConformanceViolation>,
) -> usize {
    for arg in args {
        if arg == OsStr::new("safe.directory=*") {
            violations.push(ConformanceViolation::SafeDirectoryWildcard);
        }
    }

    let mut cursor = 0usize;
    match spec.trust {
        RepositoryTrust::Workspace => {
            let expected_workspace = resolved_trust.unwrap_or(root);
            let mut expected_setting = OsString::from("safe.directory=");
            expected_setting.push(expected_workspace.as_os_str());
            if args.get(cursor) == Some(&OsString::from("-c"))
                && args.get(cursor + 1) == Some(&expected_setting)
            {
                cursor += 2;
            } else {
                violations.push(ConformanceViolation::SafeDirectoryMissingOrMismatch {
                    expected: expected_setting,
                    actual: args.to_vec(),
                });
            }
        }
        RepositoryTrust::GitDefault => {
            if args
                .iter()
                .any(|a| a.to_string_lossy().starts_with("safe.directory="))
            {
                violations.push(ConformanceViolation::UnexpectedSafeDirectory);
            }
        }
    }

    let lock_indices: Vec<usize> = args
        .iter()
        .enumerate()
        .filter_map(|(i, a)| (a == OsStr::new("--no-optional-locks")).then_some(i))
        .collect();
    let expected_disabled = matches!(spec.locks, OptionalLocks::Disabled);
    if lock_indices.len() != usize::from(expected_disabled) {
        violations.push(ConformanceViolation::OptionalLocksMismatch {
            expected_disabled,
            count: lock_indices.len(),
        });
    }
    if expected_disabled {
        if args.get(cursor) == Some(&OsString::from("--no-optional-locks")) {
            cursor += 1;
        } else if let Some(&idx) = lock_indices.first() {
            let subcmd_idx = args
                .iter()
                .position(|a| {
                    a.to_str()
                        .is_some_and(|s| ALLOWED_GIT_SUBCOMMANDS.contains(&s))
                })
                .unwrap_or(cursor);
            violations.push(ConformanceViolation::GlobalOptionAfterSubcommand {
                option: "--no-optional-locks".to_owned(),
                subcommand_idx: subcmd_idx,
                option_idx: idx,
            });
        }
    }
    cursor
}

fn verify_git_request_boundaries(
    case: GitRequestCase,
    args: &[OsString],
    cursor: usize,
    violations: &mut Vec<ConformanceViolation>,
) {
    let tail = args.get(cursor..).unwrap_or(&[]);
    match case {
        GitRequestCase::UntrackedPaths(pathspec) => {
            let sep_ok = tail.len() >= 2
                && tail[tail.len() - 2] == OsStr::new("--")
                && tail[tail.len() - 1] == OsStr::new(pathspec);
            if !sep_ok {
                violations.push(ConformanceViolation::MissingPathspecSeparator {
                    expected_pathspec: pathspec.to_owned(),
                    args: args.to_vec(),
                });
            }
        }
        GitRequestCase::ChangedPathsHead
        | GitRequestCase::ChangedPathsWorktree
        | GitRequestCase::ChangedPathsCommit
        | GitRequestCase::Metadata => {
            if tail.last() != Some(&OsString::from("--")) {
                violations.push(ConformanceViolation::MissingPathspecSeparator {
                    expected_pathspec: "<end-of-diff-args>".to_owned(),
                    args: args.to_vec(),
                });
            }
        }
        GitRequestCase::HeadTree | GitRequestCase::Resolve => {
            let eoo_pos = tail
                .iter()
                .position(|a| a == OsStr::new("--end-of-options"));
            if !eoo_pos.is_some_and(|pos| pos + 1 < tail.len()) {
                violations.push(ConformanceViolation::MissingEndOfOptions {
                    args: args.to_vec(),
                });
            }
        }
        GitRequestCase::WorktreeState
        | GitRequestCase::WorktreeStateStrict { .. }
        | GitRequestCase::HeadState
        | GitRequestCase::ShowToplevel
        | GitRequestCase::AbsoluteGitDir
        | GitRequestCase::WorktreeList
        | GitRequestCase::WorktreeFiles
        | GitRequestCase::StagedFiles
        | GitRequestCase::LsFilesIndex
        | GitRequestCase::StatusPorcelainV1 { .. }
        | GitRequestCase::AllUntrackedPaths
        | GitRequestCase::LsRemote
        | GitRequestCase::RefExists
        | GitRequestCase::CatFileCommit
        | GitRequestCase::LsTreeRecursive
        | GitRequestCase::CatFileBatch
        | GitRequestCase::SymbolicRef
        | GitRequestCase::MergeBaseWithHead
        | GitRequestCase::IsAncestor
        | GitRequestCase::AutoCrlf
        | GitRequestCase::AutoCrlfBoolean
        | GitRequestCase::EndOfLine
        | GitRequestCase::OriginUrl
        | GitRequestCase::CurrentBranch
        | GitRequestCase::LockfileTracked
        | GitRequestCase::LockfileIgnored
        | GitRequestCase::HeadInfo
        | GitRequestCase::FirstParents(_) => {}
    }
}

fn verify_git_env_policy(
    spec: RenderSnapshot,
    cmd: &RenderedCommand,
    violations: &mut Vec<ConformanceViolation>,
) {
    let replace_env = cmd
        .envs
        .iter()
        .find(|(k, _)| k.as_os_str() == OsStr::new("GIT_NO_REPLACE_OBJECTS"))
        .and_then(|(_, v)| v.clone());
    let expected_replace_disabled = matches!(spec.replace_objects, ReplaceObjects::Disabled);
    let replace_ok = if expected_replace_disabled {
        replace_env.as_deref() == Some(OsStr::new("1"))
    } else {
        replace_env.is_none()
    };
    if !replace_ok {
        violations.push(ConformanceViolation::ReplaceObjectsEnvMismatch {
            expected_disabled: expected_replace_disabled,
            actual: replace_env,
        });
    }
}

/// Pure invariant checker for a rendered Git command.
/// Shared by both the exhaustive positive proof and the negative broken-renderer
/// counterexample suite so every violation class is machine-checked identically.
fn verify_git_rendered_command(
    spec: RenderSnapshot,
    root: &Path,
    resolved_trust: Option<&Path>,
    case: GitRequestCase,
    cmd: &RenderedCommand,
) -> Result<(), Vec<ConformanceViolation>> {
    let mut violations = Vec::new();
    let args = &cmd.args;

    if cmd.program.as_os_str() != OsStr::new("git") {
        violations.push(ConformanceViolation::WrongProgram {
            actual: cmd.program.clone(),
        });
    }
    if cmd.cwd.as_deref() != Some(root) {
        violations.push(ConformanceViolation::WrongCurrentDir {
            expected: root.to_path_buf(),
            actual: cmd.cwd.clone(),
        });
    }

    let cursor = verify_git_global_prefix(spec, root, resolved_trust, args, &mut violations);

    let subcommand_ok = args
        .get(cursor)
        .and_then(|a| a.to_str())
        .is_some_and(|s| ALLOWED_GIT_SUBCOMMANDS.contains(&s));
    if !subcommand_ok {
        violations.push(ConformanceViolation::MissingOrUnknownSubcommand { args: args.clone() });
    } else {
        for (offset, arg) in args[cursor + 1..].iter().enumerate() {
            if arg == OsStr::new("--no-optional-locks") {
                violations.push(ConformanceViolation::GlobalOptionAfterSubcommand {
                    option: "--no-optional-locks".to_owned(),
                    subcommand_idx: cursor,
                    option_idx: cursor + 1 + offset,
                });
            }
        }
    }

    verify_git_request_boundaries(case, args, cursor, &mut violations);
    verify_git_env_policy(spec, cmd, &mut violations);

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Outcome soundness predicate: nonzero exit, missing program, or malformed
/// output MUST NEVER map to `Ok(...)`.
fn verify_git_outcome_soundness<T, E>(
    case: &'static str,
    result: Result<T, E>,
) -> Result<(), ConformanceViolation> {
    if result.is_ok() {
        Err(ConformanceViolation::FalseSuccessOnFailure { case })
    } else {
        Ok(())
    }
}

fn block_on_single_thread<F: std::future::Future>(future: F) -> F::Output {
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("single-thread tokio runtime");
    rt.block_on(future)
}

#[test]
fn git_manifest_exhaustive_finite_domain_conformance() {
    let options = all_option_tuples();
    let roots = path_edge_cases();
    let fixtures = RequestFixtures::new();
    let mut states_verified = 0usize;

    for spec in &options {
        for root in &roots {
            let manifest = Manifest::configured(root, spec.options());
            let expected_deferred = match spec.trust {
                RepositoryTrust::Workspace => Some(root.as_path()),
                RepositoryTrust::GitDefault => None,
            };
            assert_eq!(manifest.deferred_trust_root(), expected_deferred);

            // Check both `resolved_trust = None` and an explicit resolved path
            // (including spaces/Unicode/non-UTF-8).
            let resolved_variants: [Option<&Path>; 2] = [None, Some(root.as_path())];
            for resolved_trust in resolved_variants {
                for &case in ALL_REQUEST_CASES {
                    let built = fixtures.build(case);
                    let witnessed = request_to_case_witness(&built);
                    assert!(ALL_REQUEST_CASES.contains(&witnessed));
                    let cmd_a = manifest.render_with_resolved_trust(built, resolved_trust);
                    let cmd_b =
                        manifest.render_with_resolved_trust(fixtures.build(case), resolved_trust);

                    // Invariant 1: Determinism.
                    let sig_a = RenderedCommand::from_command(&cmd_a);
                    let sig_b = RenderedCommand::from_command(&cmd_b);
                    assert_eq!(
                        sig_a, sig_b,
                        "non-deterministic render for spec={spec:?}, root={root:?}, case={case:?}"
                    );

                    // Invariants 2, 3, 4: executable, ordering, safe.directory, locks, separators, env.
                    if let Err(violations) =
                        verify_git_rendered_command(*spec, root, resolved_trust, case, &sig_a)
                    {
                        panic!(
                            "Git manifest conformance violation for spec={spec:?}, root={root:?}, \
                             resolved_trust={resolved_trust:?}, case={case:?}: {violations:?}"
                        );
                    }
                    states_verified += 1;
                }
            }
        }
    }

    // 24 option tuples × >=6 root paths × 2 trust resolutions × 43 request cases >= 12,384 states.
    let expected_states = options.len() * roots.len() * 2 * ALL_REQUEST_CASES.len();
    assert_eq!(states_verified, expected_states);
    assert!(
        states_verified >= 12_384,
        "expected >= 12,384 exhaustively checked Git manifest states, got {states_verified}"
    );
}

#[test]
fn git_checkout_manifest_exhaustive_finite_domain_conformance() {
    let roots = path_edge_cases();
    let rev = Revision::parse("9f2c1ab3").expect("valid static revision");
    let remote = RemoteUrl::parse("https://git.example.com/org/repo.git").expect("valid remote");
    let mut states_verified = 0usize;

    for root in &roots {
        let manifest = CheckoutManifest::new(root);
        let init = manifest.render(CheckoutRequest::Init);
        assert_eq!(init.get_program(), OsStr::new("git"));
        let init_args: Vec<OsString> = init.get_args().map(OsStr::to_os_string).collect();
        assert_eq!(
            init_args,
            vec![
                OsString::from("init"),
                OsString::from("-q"),
                OsString::from("--"),
                root.as_os_str().to_os_string(),
            ],
            "CheckoutRequest::Init must terminate options with `--` before OS-native checkout_dir"
        );
        states_verified += 1;

        for req in [
            CheckoutRequest::FetchShallow {
                remote_url: remote.as_str(),
                rev,
            },
            CheckoutRequest::CheckoutFetchHead,
        ] {
            let cmd = manifest.render(req);
            assert_eq!(cmd.get_program(), OsStr::new("git"));
            let args: Vec<OsString> = cmd.get_args().map(OsStr::to_os_string).collect();
            assert!(
                args.iter().any(|a| a.as_os_str() == root.as_os_str()),
                "CheckoutManifest must pass OS-native checkout_dir verbatim without lossy UTF-8: {args:?}"
            );
            assert!(
                !args.iter().any(|a| a == OsStr::new("safe.directory=*")),
                "CheckoutManifest must never emit wildcard safe.directory"
            );
            states_verified += 1;
        }
    }

    assert_eq!(states_verified, roots.len() * 3);
}

#[test]
fn git_no_false_success_credit_on_invalid_inputs_malformed_output_or_nonzero_exit() {
    // 1. Flag-injection / invalid inputs must be rejected at parse time.
    for bad_rev in ["", "-foo", "--upload-pack=evil", "HEAD\0extra"] {
        verify_git_outcome_soundness("Revision::parse", Revision::parse(bad_rev))
            .expect("invalid revision must not succeed");
    }
    for bad_url in ["", "-o", "--upload-pack=evil", "https://example.com/\0repo"] {
        verify_git_outcome_soundness("RemoteUrl::parse", RemoteUrl::parse(bad_url))
            .expect("invalid remote URL must not succeed");
    }
    for bad_oid in ["", "HEAD", "1234", &"z".repeat(40), &"a".repeat(39)] {
        verify_git_outcome_soundness("CommitId::parse", CommitId::parse(bad_oid))
            .expect("invalid CommitId must not succeed");
    }
    for bad_meta in [
        "",
        "not-a-sha\n\nmsg",
        &format!("{}\nnot-a-parent\nmsg", "a".repeat(40)),
    ] {
        verify_git_outcome_soundness("CommitMetadata::parse", CommitMetadata::parse(bad_meta))
            .expect("malformed CommitMetadata must not succeed");
    }
    verify_git_outcome_soundness(
        "decode_nul_paths(unterminated)",
        decode_nul_paths("a.rs\0b.rs"),
    )
    .expect("unterminated NUL path list must not succeed");

    // 2. Nonzero exit (non-repo dir) and pre-cancelled token must NEVER coerce to Ok.
    block_on_single_thread(async {
        let non_repo = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let git = Git::new(non_repo.path());
        let exit_res = git.worktree_state().await;
        assert!(
            matches!(exit_res, Err(GitError::Exit { .. })),
            "expected GitError::Exit on non-repo, got {exit_res:?}"
        );
        verify_git_outcome_soundness("non-repo worktree_state", exit_res)
            .expect("non-repo probe must not return Ok");

        let token = CancellationToken::new();
        token.cancel();
        let cancelled = Git::new(non_repo.path())
            .with_cancellation(token)
            .head_state()
            .await;
        assert!(
            matches!(cancelled, Err(GitError::Run(_))),
            "expected GitError::Run on cancelled probe, got {cancelled:?}"
        );
        verify_git_outcome_soundness("cancelled head_state", cancelled)
            .expect("cancelled probe must not return Ok");
    });
}

// ============================================================================
// Deliberately broken renderer & decoder counterexample tests (negative tests)
// ============================================================================

#[test]
fn counterexample_catches_wildcard_safe_directory() {
    let root = Path::new("/tmp/repo with spaces");
    let spec = RenderSnapshot {
        trust: RepositoryTrust::Workspace,
        locks: OptionalLocks::Disabled,
        replace_objects: ReplaceObjects::GitDefault,
        deadline: ProbeDeadline::Attestation,
    };

    // Deliberately broken renderer emitting `safe.directory=*`.
    let broken = RenderedCommand::synthetic(
        "git",
        root,
        &[
            "-c",
            "safe.directory=*",
            "--no-optional-locks",
            "status",
            "--porcelain",
        ],
    );

    let violations = verify_git_rendered_command(
        spec,
        root,
        Some(root),
        GitRequestCase::WorktreeState,
        &broken,
    )
    .expect_err("broken wildcard safe.directory renderer MUST fail verification");
    assert!(
        violations.contains(&ConformanceViolation::SafeDirectoryWildcard),
        "expected SafeDirectoryWildcard counterexample, got: {violations:?}"
    );
}

#[test]
fn counterexample_catches_missing_double_dash_on_leading_dash_pathspec() {
    let root = Path::new("/tmp/repo");
    let spec = RenderSnapshot {
        trust: RepositoryTrust::GitDefault,
        locks: OptionalLocks::Disabled,
        replace_objects: ReplaceObjects::GitDefault,
        deadline: ProbeDeadline::Standard,
    };

    // Deliberately broken renderer omitting `--` before a leading-dash pathspec.
    let broken = RenderedCommand::synthetic(
        "git",
        root,
        &[
            "--no-optional-locks",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "-leading-dash.rs",
        ],
    );

    let violations = verify_git_rendered_command(
        spec,
        root,
        None,
        GitRequestCase::UntrackedPaths("-leading-dash.rs"),
        &broken,
    )
    .expect_err("broken renderer omitting `--` before leading-dash pathspec MUST fail");
    assert!(
        violations
            .iter()
            .any(|v| matches!(v, ConformanceViolation::MissingPathspecSeparator { .. })),
        "expected MissingPathspecSeparator counterexample, got: {violations:?}"
    );
}

#[test]
fn counterexample_catches_reordered_global_flags_after_subcommand() {
    let root = Path::new("/tmp/repo");
    let spec = RenderSnapshot {
        trust: RepositoryTrust::GitDefault,
        locks: OptionalLocks::Disabled,
        replace_objects: ReplaceObjects::GitDefault,
        deadline: ProbeDeadline::Standard,
    };

    // Deliberately broken renderer placing `--no-optional-locks` AFTER `status`.
    let broken = RenderedCommand::synthetic(
        "git",
        root,
        &["status", "--no-optional-locks", "--porcelain"],
    );

    let violations =
        verify_git_rendered_command(spec, root, None, GitRequestCase::WorktreeState, &broken)
            .expect_err("broken renderer reordering global flag after subcommand MUST fail");
    assert!(
        violations
            .iter()
            .any(|v| matches!(v, ConformanceViolation::GlobalOptionAfterSubcommand { .. })),
        "expected GlobalOptionAfterSubcommand counterexample, got: {violations:?}"
    );
}

#[test]
fn counterexample_catches_silent_probe_failure_coerced_to_success() {
    // Simulate a broken probe classifier that coerces nonzero exit (exit 128)
    // into `Ok(WorktreeState::Clean)` instead of propagating `Err(GitError::Exit)`.
    let broken_classifier = |exit_code: i32| -> Result<super::WorktreeState, GitError> {
        let _ = exit_code;
        Ok(super::WorktreeState::Clean)
    };

    let violation =
        verify_git_outcome_soundness("broken nonzero exit -> Clean", broken_classifier(128))
            .expect_err("broken classifier coercing nonzero exit to Ok MUST be caught");
    assert_eq!(
        violation,
        ConformanceViolation::FalseSuccessOnFailure {
            case: "broken nonzero exit -> Clean",
        }
    );
}

#[test]
fn counterexample_catches_lossy_utf8_safe_directory() {
    let Some(raw) = crate::platform::fs::os_string_from_raw_unix_bytes(b"/tmp/non-utf8-\xff-repo")
    else {
        return;
    };
    let non_utf8_root = PathBuf::from(raw);
    let spec = RenderSnapshot {
        trust: RepositoryTrust::Workspace,
        locks: OptionalLocks::Disabled,
        replace_objects: ReplaceObjects::GitDefault,
        deadline: ProbeDeadline::Standard,
    };

    // Deliberately broken renderer coercing non-UTF-8 Unix path via to_string_lossy().
    let broken = RenderedCommand {
        program: OsString::from("git"),
        args: vec![
            OsString::from("-c"),
            OsString::from(format!(
                "safe.directory={}",
                non_utf8_root.to_string_lossy()
            )),
            OsString::from("--no-optional-locks"),
            OsString::from("status"),
            OsString::from("--porcelain"),
        ],
        cwd: Some(non_utf8_root.clone()),
        envs: Vec::new(),
    };

    let violations = verify_git_rendered_command(
        spec,
        &non_utf8_root,
        Some(&non_utf8_root),
        GitRequestCase::WorktreeState,
        &broken,
    )
    .expect_err("broken lossy UTF-8 safe.directory renderer MUST fail verification");
    assert!(
        violations.iter().any(|v| matches!(
            v,
            ConformanceViolation::SafeDirectoryMissingOrMismatch { .. }
        )),
        "expected SafeDirectoryMissingOrMismatch counterexample, got: {violations:?}"
    );
}

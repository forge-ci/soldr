//! Git invocation grammar. All read-only Git argv are serialized here.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::{CommitId, DiffTarget, Revision};
use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, ManagedCommand};

#[derive(Clone, Copy, Debug, Default)]
pub enum OptionalLocks {
    #[default]
    Disabled,
    GitDefault,
}

#[derive(Clone, Copy, Debug, Default)]
pub enum RepositoryTrust {
    #[default]
    GitDefault,
    /// Only this workspace, even if its mounted files have a different owner.
    Workspace,
}

#[derive(Clone, Copy, Debug)]
pub enum ProbeDeadline {
    Standard,
    Attestation,
}

#[derive(Clone, Copy, Debug)]
pub struct GitOptions {
    pub trust: RepositoryTrust,
    pub locks: OptionalLocks,
    pub deadline: ProbeDeadline,
}

impl Default for GitOptions {
    fn default() -> Self {
        Self {
            trust: RepositoryTrust::GitDefault,
            locks: OptionalLocks::Disabled,
            deadline: ProbeDeadline::Standard,
        }
    }
}

pub(super) enum Request<'a> {
    WorktreeState,
    HeadState,
    SymbolicRef(Revision<'a>),
    Resolve(Revision<'a>),
    MergeBaseWithHead(Revision<'a>),
    IsAncestor {
        ancestor: &'a CommitId,
        descendant: &'a CommitId,
    },
    Metadata(&'a CommitId),
    ChangedPaths {
        from: &'a CommitId,
        to: DiffTarget<'a>,
    },
    UntrackedPaths(&'a str),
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

pub(super) struct Manifest<'a> {
    root: &'a Path,
    trust: Option<PathBuf>,
    locks: OptionalLocks,
    deadline: ProbeDeadline,
}

impl<'a> Manifest<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        let options = GitOptions::default();
        Self {
            root,
            trust: None,
            locks: options.locks,
            deadline: options.deadline,
        }
    }

    pub(super) fn configured(root: &'a Path, options: GitOptions) -> std::io::Result<Self> {
        let trust = match options.trust {
            RepositoryTrust::GitDefault => None,
            RepositoryTrust::Workspace => Some(root.canonicalize()?),
        };
        Ok(Self {
            root,
            trust,
            locks: options.locks,
            deadline: options.deadline,
        })
    }
}

impl ToolManifest for Manifest<'_> {
    type Request<'a> = Request<'a>;

    fn deadline(&self) -> Duration {
        match self.deadline {
            ProbeDeadline::Standard => crate::platform::wait::PROBE,
            ProbeDeadline::Attestation => Duration::from_secs(10),
        }
    }
    fn context(&self) -> &'static str {
        "Git repository probe"
    }

    fn render(&self, request: Request<'_>) -> Command {
        let mut cmd = ManagedCommand::new("git", ChildEnvPolicy::Probe).into_command();
        cmd.current_dir(self.root);
        if let Some(workspace) = &self.trust {
            let mut setting = OsString::from("safe.directory=");
            setting.push(workspace);
            cmd.arg("-c").arg(setting);
        }
        match self.locks {
            OptionalLocks::Disabled => {
                cmd.arg("--no-optional-locks");
            }
            OptionalLocks::GitDefault => {}
        }
        match request {
            Request::WorktreeState => cmd.args(["status", "--porcelain"]),
            Request::HeadState => cmd.args(["symbolic-ref", "--quiet", "HEAD"]),
            Request::SymbolicRef(rev) => cmd.args(["symbolic-ref", "--quiet", rev.as_str()]),
            Request::Resolve(rev) => cmd
                .args(["rev-parse", "--verify", "--end-of-options"])
                .arg(format!("{}^{{commit}}", rev.as_str())),
            Request::MergeBaseWithHead(rev) => cmd.args(["merge-base", rev.as_str(), "HEAD"]),
            Request::IsAncestor {
                ancestor,
                descendant,
            } => cmd.args([
                "merge-base",
                "--is-ancestor",
                ancestor.as_str(),
                descendant.as_str(),
            ]),
            Request::Metadata(id) => {
                cmd.args(["show", "-s", "--format=%T%n%P%n%B", id.as_str(), "--"])
            }
            Request::ChangedPaths { from, to } => match to {
                DiffTarget::Head => cmd.args([
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    from.as_str(),
                    "HEAD",
                    "--",
                ]),
                DiffTarget::Worktree => cmd.args([
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    from.as_str(),
                    "--",
                ]),
                DiffTarget::Commit(id) => cmd.args([
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    from.as_str(),
                    id.as_str(),
                    "--",
                ]),
            },
            Request::UntrackedPaths(pathspec) => cmd.args([
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                pathspec,
            ]),
            Request::AutoCrlf => cmd.args(["config", "--get", "core.autocrlf"]),
            Request::AutoCrlfBoolean => {
                cmd.args(["config", "--type=bool", "--get", "core.autocrlf"])
            }
            Request::EndOfLine => cmd.args(["config", "--get", "core.eol"]),
            Request::OriginUrl => cmd.args(["config", "--get", "remote.origin.url"]),
            Request::CurrentBranch => cmd.args(["branch", "--show-current"]),
            Request::LockfileTracked => cmd.args(["ls-files", "--error-unmatch", "Cargo.lock"]),
            Request::LockfileIgnored => cmd.args(["check-ignore", "-q", "Cargo.lock"]),
            Request::HeadInfo => cmd.args(["show", "-s", "--format=%H%n%T%n%P", "HEAD"]),
            Request::FirstParents(limit) => cmd.args([
                "rev-list",
                "--first-parent",
                "-n",
                &limit.to_string(),
                "HEAD",
            ]),
        };
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_trust_is_one_scoped_argument_before_the_operation() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let path = temp.path().join("repo with spaces");
        std::fs::create_dir_all(&path).unwrap();
        let manifest = Manifest::configured(
            &path,
            GitOptions {
                trust: RepositoryTrust::Workspace,
                ..GitOptions::default()
            },
        )
        .unwrap();
        let cmd = manifest.render(Request::WorktreeState);
        let mut expected = OsString::from("safe.directory=");
        expected.push(path.canonicalize().unwrap());
        assert_eq!(cmd.get_program(), "git");
        assert_eq!(cmd.get_current_dir(), Some(path.as_path()));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "-c".as_ref(),
                expected.as_os_str(),
                "--no-optional-locks".as_ref(),
                "status".as_ref(),
                "--porcelain".as_ref()
            ]
        );
    }

    #[test]
    fn default_trust_does_not_emit_a_config_override() {
        let manifest = Manifest::configured(
            Path::new("."),
            GitOptions {
                locks: OptionalLocks::GitDefault,
                ..GitOptions::default()
            },
        )
        .unwrap();
        let cmd = manifest.render(Request::HeadState);
        assert!(cmd.get_args().eq(["symbolic-ref", "--quiet", "HEAD"]));
    }

    #[test]
    fn worktree_diff_and_untracked_requests_render_explicit_path_separators() {
        let manifest = Manifest::configured(
            Path::new("."),
            GitOptions {
                locks: OptionalLocks::GitDefault,
                ..GitOptions::default()
            },
        )
        .unwrap();
        let sym = manifest.render(Request::SymbolicRef(
            Revision::parse("refs/remotes/origin/HEAD").unwrap(),
        ));
        assert!(sym
            .get_args()
            .eq(["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"]));
        let untracked = manifest.render(Request::UntrackedPaths("_vender/kernal-api"));
        assert!(untracked.get_args().eq([
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            "_vender/kernal-api",
        ]));
    }
}

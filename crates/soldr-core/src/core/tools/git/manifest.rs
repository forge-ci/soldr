//! Git invocation grammar. All read-only Git argv are serialized here.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::{CommitId, DiffTarget, Revision};
use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, CommandEnvExt as _, ManagedCommand};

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReplaceObjects {
    #[default]
    GitDefault,
    /// Set `GIT_NO_REPLACE_OBJECTS=1` so `git replace` refs cannot alter
    /// object reads (used by remote-build snapshot verification).
    Disabled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UntrackedFiles {
    #[default]
    Normal,
    All,
}

#[derive(Clone, Copy, Debug)]
pub enum ProbeDeadline {
    Standard,
    Attestation,
    Network,
}

#[derive(Clone, Copy, Debug)]
pub struct GitOptions {
    pub trust: RepositoryTrust,
    pub locks: OptionalLocks,
    pub deadline: ProbeDeadline,
    pub replace_objects: ReplaceObjects,
}

impl Default for GitOptions {
    fn default() -> Self {
        Self {
            trust: RepositoryTrust::GitDefault,
            locks: OptionalLocks::Disabled,
            deadline: ProbeDeadline::Standard,
            replace_objects: ReplaceObjects::GitDefault,
        }
    }
}

pub(super) enum Request<'a> {
    WorktreeState,
    WorktreeStateStrict {
        include_submodules: bool,
    },
    HeadState,
    HeadTree,
    ShowToplevel,
    AbsoluteGitDir,
    WorktreeList,
    WorktreeFiles,
    StagedFiles,
    LsFilesIndex,
    StatusPorcelainV1 {
        untracked: UntrackedFiles,
    },
    AllUntrackedPaths,
    LsRemote {
        remote_url: &'a str,
        pattern: &'a str,
    },
    RefExists(Revision<'a>),
    CatFileCommit(Revision<'a>),
    LsTreeRecursive(&'a CommitId),
    CatFileBatch,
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
    trust: RepositoryTrust,
    locks: OptionalLocks,
    deadline: ProbeDeadline,
    replace_objects: ReplaceObjects,
}

impl<'a> Manifest<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self::configured(root, GitOptions::default())
    }

    pub(super) fn untrusted(root: &'a Path, options: GitOptions) -> Self {
        Self {
            root,
            trust: RepositoryTrust::GitDefault,
            locks: options.locks,
            deadline: options.deadline,
            replace_objects: options.replace_objects,
        }
    }

    /// Pure, side-effect-free constructor: workspace-trust canonicalization is
    /// deferred to the async execution layer (`deferred_trust_root`).
    pub(super) fn configured(root: &'a Path, options: GitOptions) -> Self {
        Self {
            root,
            trust: options.trust,
            locks: options.locks,
            deadline: options.deadline,
            replace_objects: options.replace_objects,
        }
    }

    fn base_command(&self, resolved_trust: Option<&Path>) -> Command {
        let mut cmd = ManagedCommand::new("git", ChildEnvPolicy::Probe).into_command();
        cmd.current_dir(self.root);
        if matches!(self.trust, RepositoryTrust::Workspace) {
            let workspace = resolved_trust.unwrap_or(self.root);
            let mut setting = OsString::from("safe.directory=");
            setting.push(format_git_safe_directory_path(workspace));
            cmd.arg("-c").arg(setting);
        }
        match self.replace_objects {
            ReplaceObjects::GitDefault => {}
            ReplaceObjects::Disabled => {
                cmd.env_key(crate::core::EnvKey::GitNoReplaceObjects, "1");
            }
        }
        match self.locks {
            OptionalLocks::Disabled => {
                cmd.arg("--no-optional-locks");
            }
            OptionalLocks::GitDefault => {}
        }
        cmd
    }
}

/// Format a filesystem path for Git's `-c safe.directory=<path>` config value.
///
/// Git for Windows matches `safe.directory` against forward-slash Win32 paths
/// (`C:/Users/runner/repo` or `//server/share/repo`), rejecting Rust's verbatim
/// `\\?\` / `\\?\UNC\` canonicalize prefixes and backslashes. Non-UTF-8 Unix
/// paths are returned as OS-native `OsString` bytes without lossy UTF-8 coercion.
pub fn format_git_safe_directory_path(path: &Path) -> OsString {
    let Some(raw) = path.to_str() else {
        return path.as_os_str().to_os_string();
    };
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if rest.len() >= 4
            && rest.as_bytes()[..3].eq_ignore_ascii_case(b"UNC")
            && rest.as_bytes()[3] == b'\\'
        {
            return OsString::from(format!("//{}", rest[4..].replace('\\', "/")));
        }
        return OsString::from(rest.replace('\\', "/"));
    }
    if raw.starts_with(r"\\") || is_windows_drive_path(raw) {
        return OsString::from(raw.replace('\\', "/"));
    }
    path.as_os_str().to_os_string()
}

fn is_windows_drive_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn append_changed_paths(cmd: &mut Command, from: &CommitId, to: DiffTarget<'_>) {
    cmd.args(["diff", "--name-only", "-z", "--no-renames", from.as_str()]);
    match to {
        DiffTarget::Head => {
            cmd.args(["HEAD", "--"]);
        }
        DiffTarget::Worktree => {
            cmd.arg("--");
        }
        DiffTarget::Commit(id) => {
            cmd.args([id.as_str(), "--"]);
        }
    }
}

fn append_request(cmd: &mut Command, request: Request<'_>) {
    match request {
        Request::WorktreeState => cmd.args(["status", "--porcelain"]),
        Request::WorktreeStateStrict {
            include_submodules: false,
        } => cmd.args(["status", "--porcelain=v1", "--untracked-files=all"]),
        Request::WorktreeStateStrict {
            include_submodules: true,
        } => cmd.args([
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ]),
        Request::HeadState => cmd.args(["symbolic-ref", "--quiet", "HEAD"]),
        Request::HeadTree => cmd.args(["rev-parse", "--verify", "--end-of-options", "HEAD^{tree}"]),
        Request::ShowToplevel => cmd.args(["rev-parse", "--show-toplevel"]),
        Request::AbsoluteGitDir => cmd.args(["rev-parse", "--absolute-git-dir"]),
        Request::WorktreeList => cmd.args(["worktree", "list", "--porcelain"]),
        Request::WorktreeFiles => cmd.args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ]),
        Request::StagedFiles => cmd.args(["ls-files", "-z", "--stage"]),
        Request::LsFilesIndex => cmd.args(["ls-files", "-s", "-z"]),
        Request::StatusPorcelainV1 {
            untracked: UntrackedFiles::Normal,
        } => cmd.args(["status", "--porcelain=v1", "-z", "--no-renames"]),
        Request::StatusPorcelainV1 {
            untracked: UntrackedFiles::All,
        } => cmd.args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ]),
        Request::AllUntrackedPaths => {
            cmd.args(["ls-files", "-z", "--others", "--exclude-standard"])
        }
        Request::LsRemote {
            remote_url,
            pattern,
        } => cmd.args(["ls-remote", remote_url, pattern]),
        Request::RefExists(rev) => cmd.args(["show-ref", "--verify", "--quiet", rev.as_str()]),
        Request::CatFileCommit(rev) => cmd.args(["cat-file", "commit", rev.as_str()]),
        Request::LsTreeRecursive(commit) => {
            cmd.args(["ls-tree", "-r", "-z", "--full-tree", commit.as_str()])
        }
        Request::CatFileBatch => cmd.args(["cat-file", "--batch"]),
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
        Request::Metadata(id) => cmd.args(["show", "-s", "--format=%T%n%P%n%B", id.as_str(), "--"]),
        Request::ChangedPaths { from, to } => {
            append_changed_paths(cmd, from, to);
            cmd
        }
        Request::UntrackedPaths(pathspec) => cmd.args([
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            pathspec,
        ]),
        Request::AutoCrlf => cmd.args(["config", "--get", "core.autocrlf"]),
        Request::AutoCrlfBoolean => cmd.args(["config", "--type=bool", "--get", "core.autocrlf"]),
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
}

impl ToolManifest for Manifest<'_> {
    type Request<'a> = Request<'a>;

    fn deadline(&self) -> Duration {
        match self.deadline {
            ProbeDeadline::Standard => crate::platform::wait::PROBE,
            ProbeDeadline::Attestation => Duration::from_secs(10),
            ProbeDeadline::Network => crate::platform::wait::NETWORK_PROBE,
        }
    }
    fn context(&self) -> &'static str {
        "Git repository probe"
    }

    fn deferred_trust_root(&self) -> Option<&Path> {
        match self.trust {
            RepositoryTrust::Workspace => Some(self.root),
            RepositoryTrust::GitDefault => None,
        }
    }

    fn render(&self, request: Request<'_>) -> Command {
        self.render_with_resolved_trust(request, None)
    }

    fn render_with_resolved_trust(
        &self,
        request: Request<'_>,
        resolved_trust: Option<&Path>,
    ) -> Command {
        let mut cmd = self.base_command(resolved_trust);
        append_request(&mut cmd, request);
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
        );
        assert_eq!(manifest.deferred_trust_root(), Some(path.as_path()));
        let canonical = path.canonicalize().unwrap();
        let cmd = manifest.render_with_resolved_trust(Request::WorktreeState, Some(&canonical));
        let mut expected = OsString::from("safe.directory=");
        expected.push(format_git_safe_directory_path(&canonical));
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
    fn workspace_trust_preserves_non_utf8_unix_path_bytes_verbatim() {
        let Some(raw_os) =
            crate::platform::fs::os_string_from_raw_unix_bytes(b"/tmp/non-utf8-\xff-repo")
        else {
            return;
        };
        let root = std::path::PathBuf::from(raw_os);
        let manifest = Manifest::configured(
            &root,
            GitOptions {
                trust: RepositoryTrust::Workspace,
                ..GitOptions::default()
            },
        );
        let cmd = manifest.render_with_resolved_trust(Request::WorktreeState, Some(&root));
        let mut expected = OsString::from("safe.directory=");
        expected.push(root.as_os_str());
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                std::ffi::OsStr::new("-c"),
                expected.as_os_str(),
                std::ffi::OsStr::new("--no-optional-locks"),
                std::ffi::OsStr::new("status"),
                std::ffi::OsStr::new("--porcelain"),
            ]
        );
    }

    #[test]
    fn format_git_safe_directory_path_normalizes_windows_verbatim_unc_and_preserves_posix() {
        assert_eq!(
            format_git_safe_directory_path(Path::new(r"\\?\C:\Users\runner\repo")),
            "C:/Users/runner/repo"
        );
        assert_eq!(
            format_git_safe_directory_path(Path::new(r"\\?\UNC\server\share\repo")),
            "//server/share/repo"
        );
        assert_eq!(
            format_git_safe_directory_path(Path::new(r"\\?\unc\server\share\repo")),
            "//server/share/repo"
        );
        assert_eq!(
            format_git_safe_directory_path(Path::new(r"C:\Users\runner\repo")),
            "C:/Users/runner/repo"
        );
        assert_eq!(
            format_git_safe_directory_path(Path::new(r"\\server\share\repo")),
            "//server/share/repo"
        );
        assert_eq!(
            format_git_safe_directory_path(Path::new("/home/runner/repo with spaces")),
            "/home/runner/repo with spaces"
        );
        assert_eq!(
            format_git_safe_directory_path(Path::new(r"/home/runner/dir\with\backslash")),
            r"/home/runner/dir\with\backslash"
        );
    }

    #[test]
    fn workspace_trust_strips_windows_verbatim_prefix_in_rendered_argv() {
        let manifest = Manifest::configured(
            Path::new("."),
            GitOptions {
                trust: RepositoryTrust::Workspace,
                ..GitOptions::default()
            },
        );
        let cmd = manifest.render_with_resolved_trust(
            Request::WorktreeState,
            Some(Path::new(r"\\?\C:\Users\runner\repo")),
        );
        assert!(cmd.get_args().eq([
            "-c",
            "safe.directory=C:/Users/runner/repo",
            "--no-optional-locks",
            "status",
            "--porcelain",
        ]));
    }

    #[test]
    fn default_trust_does_not_emit_a_config_override() {
        let manifest = Manifest::configured(
            Path::new("."),
            GitOptions {
                locks: OptionalLocks::GitDefault,
                ..GitOptions::default()
            },
        );
        assert_eq!(manifest.deferred_trust_root(), None);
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
        );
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

    #[test]
    fn strict_status_head_tree_worktree_and_ls_remote_render_golden_argv() {
        let manifest = Manifest::configured(
            Path::new("."),
            GitOptions {
                locks: OptionalLocks::GitDefault,
                deadline: ProbeDeadline::Network,
                ..GitOptions::default()
            },
        );
        assert_eq!(manifest.deadline(), crate::platform::wait::NETWORK_PROBE);
        assert!(manifest
            .render(Request::WorktreeStateStrict {
                include_submodules: false,
            })
            .get_args()
            .eq(["status", "--porcelain=v1", "--untracked-files=all"]));
        assert!(manifest
            .render(Request::WorktreeStateStrict {
                include_submodules: true,
            })
            .get_args()
            .eq([
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ]));
        assert!(manifest.render(Request::HeadTree).get_args().eq([
            "rev-parse",
            "--verify",
            "--end-of-options",
            "HEAD^{tree}",
        ]));
        assert!(manifest
            .render(Request::ShowToplevel)
            .get_args()
            .eq(["rev-parse", "--show-toplevel"]));
        assert!(manifest
            .render(Request::AbsoluteGitDir)
            .get_args()
            .eq(["rev-parse", "--absolute-git-dir"]));
        assert!(manifest.render(Request::WorktreeList).get_args().eq([
            "worktree",
            "list",
            "--porcelain"
        ]));
        assert!(manifest.render(Request::WorktreeFiles).get_args().eq([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ]));
        assert!(manifest
            .render(Request::LsRemote {
                remote_url: "https://example.invalid/repo.git",
                pattern: "refs/heads/main",
            })
            .get_args()
            .eq([
                "ls-remote",
                "https://example.invalid/repo.git",
                "refs/heads/main",
            ]));
    }

    #[test]
    fn snapshot_requests_disable_replace_objects_and_render_golden_argv() {
        let manifest = Manifest::untrusted(
            Path::new("."),
            GitOptions {
                locks: OptionalLocks::Disabled,
                replace_objects: ReplaceObjects::Disabled,
                ..GitOptions::default()
            },
        );
        let commit = CommitId::parse_for_test(&"a".repeat(40));
        let ls_tree = manifest.render(Request::LsTreeRecursive(&commit));
        assert!(ls_tree.get_args().eq([
            "--no-optional-locks",
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            commit.as_str(),
        ]));
        assert!(ls_tree
            .get_envs()
            .any(|(k, v)| k == "GIT_NO_REPLACE_OBJECTS" && v == Some("1".as_ref())));

        assert!(manifest.render(Request::StagedFiles).get_args().eq([
            "--no-optional-locks",
            "ls-files",
            "-z",
            "--stage"
        ]));
        assert!(manifest.render(Request::AllUntrackedPaths).get_args().eq([
            "--no-optional-locks",
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
        ]));
        assert!(manifest
            .render(Request::RefExists(
                Revision::parse("refs/heads/main").unwrap()
            ))
            .get_args()
            .eq([
                "--no-optional-locks",
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/main",
            ]));
        assert!(manifest
            .render(Request::CatFileCommit(
                Revision::parse(commit.as_str()).unwrap()
            ))
            .get_args()
            .eq(["--no-optional-locks", "cat-file", "commit", commit.as_str()]));
        let batch = manifest.render(Request::CatFileBatch);
        assert!(batch
            .get_args()
            .eq(["--no-optional-locks", "cat-file", "--batch"]));
        assert!(batch
            .get_envs()
            .any(|(k, v)| k == "GIT_NO_REPLACE_OBJECTS" && v == Some("1".as_ref())));
    }

    #[test]
    fn ls_files_index_and_status_porcelain_v1_render_golden_argv() {
        let manifest = Manifest::new(Path::new("."));
        assert!(manifest.render(Request::LsFilesIndex).get_args().eq([
            "--no-optional-locks",
            "ls-files",
            "-s",
            "-z",
        ]));
        assert!(manifest
            .render(Request::StatusPorcelainV1 {
                untracked: UntrackedFiles::Normal,
            })
            .get_args()
            .eq([
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
            ]));
        assert!(manifest
            .render(Request::StatusPorcelainV1 {
                untracked: UntrackedFiles::All,
            })
            .get_args()
            .eq([
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
            ]));
    }
}

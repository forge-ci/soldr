//! Typed awaitable Git queries and response decoding; only `manifest.rs` knows
//! Git argv (`soldr#5512`, `soldr#5548`).

use super::manifest::{
    GitOptions, Manifest, ProbeDeadline, ReplaceObjects, RepositoryTrust, Request,
};
use crate::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken, OutputLimits};
use crate::core::tools::ToolManifest;
use crate::core::SoldrError;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadState {
    Attached,
    Detached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeState {
    Clean,
    Dirty,
}

/// An object name returned by Git, never an arbitrary user revision expression.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CommitId(String);

impl CommitId {
    pub(super) fn parse(raw: &str) -> Result<Self, GitError> {
        if !valid_oid(raw) {
            return Err(GitError::InvalidOutput);
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    pub(super) fn parse_for_test(raw: &str) -> Self {
        Self::parse(raw).expect("valid test CommitId")
    }
}

fn valid_oid(raw: &str) -> bool {
    matches!(raw.len(), 40 | 64) && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Clone, Copy, Debug)]
pub struct Revision<'a>(&'a str);

impl<'a> Revision<'a> {
    pub(super) fn as_str(self) -> &'a str {
        self.0
    }
    pub fn parse(raw: &'a str) -> Result<Self, GitError> {
        if raw.is_empty() || raw.starts_with('-') || raw.contains('\0') {
            return Err(GitError::InvalidRevision);
        }
        Ok(Self(raw))
    }
}

#[derive(Debug)]
pub struct CommitMetadata {
    pub tree: String,
    pub parents: Vec<CommitId>,
    pub message: String,
}

impl CommitMetadata {
    pub(super) fn parse(raw: &str) -> Result<Self, GitError> {
        let mut fields = raw.splitn(3, '\n');
        let tree = fields
            .next()
            .filter(|s| valid_oid(s))
            .ok_or(GitError::InvalidOutput)?;
        let parents = fields
            .next()
            .ok_or(GitError::InvalidOutput)?
            .split_whitespace()
            .map(CommitId::parse)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            tree: tree.to_owned(),
            parents,
            message: fields.next().ok_or(GitError::InvalidOutput)?.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRef {
    pub oid: CommitId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedEntry {
    pub mode: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: String,
    pub kind: String,
    pub object: String,
    pub path: String,
}

/// List remote refs matching `pattern` on `remote_url` asynchronously via
/// `git ls-remote`.
///
/// Runs in `std::env::temp_dir()` because `git ls-remote` needs no repository,
/// yet Git still discovers one from cwd and dies (exit 128) on a dangling
/// `.git` gitfile (e.g. a worktree mounted into a container without its parent
/// repo).
pub async fn ls_remote(remote_url: &str, pattern: &str) -> Result<Vec<RemoteRef>, GitError> {
    if remote_url.is_empty()
        || remote_url.starts_with('-')
        || remote_url.contains('\0')
        || pattern.is_empty()
        || pattern.starts_with('-')
        || pattern.contains('\0')
    {
        return Err(GitError::InvalidRevision);
    }
    let neutral_cwd = std::env::temp_dir();
    let git = Git {
        manifest: Manifest::untrusted(
            &neutral_cwd,
            GitOptions {
                deadline: ProbeDeadline::Network,
                ..GitOptions::default()
            },
        ),
        cancellation: None,
        output_limits: OutputLimits::default(),
    };
    let stdout = git
        .text(Request::LsRemote {
            remote_url,
            pattern,
        })
        .await?;
    let mut refs = Vec::new();
    for line in stdout.lines() {
        let Some((sha, name)) = line.split_once('\t') else {
            continue;
        };
        refs.push(RemoteRef {
            oid: CommitId::parse(sha.trim())?,
            name: name.to_owned(),
        });
    }
    Ok(refs)
}

const MAX_GIT_ERROR_DETAIL_BYTES: usize = 2048;

#[derive(Debug)]
pub enum GitError {
    InvalidRevision,
    InvalidOutput,
    Run(SoldrError),
    Exit {
        status: std::process::ExitStatus,
        detail: Option<String>,
    },
}

impl GitError {
    pub(super) fn from_exit(out: &std::process::Output) -> Self {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let raw_stderr = stderr.trim();
        let detail = if !raw_stderr.is_empty() {
            Some(bound_error_detail(raw_stderr, MAX_GIT_ERROR_DETAIL_BYTES))
        } else {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let raw_stdout = stdout.trim();
            (!raw_stdout.is_empty())
                .then(|| bound_error_detail(raw_stdout, MAX_GIT_ERROR_DETAIL_BYTES))
        };
        Self::Exit {
            status: out.status,
            detail,
        }
    }
}

fn bound_error_detail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... (truncated)", &text[..end])
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRevision => f.write_str("invalid Git revision"),
            Self::InvalidOutput => f.write_str("malformed or non-UTF-8 Git output"),
            Self::Run(error) => error.fmt(f),
            Self::Exit {
                status,
                detail: Some(detail),
            } => write!(f, "Git failed ({status}): {detail}"),
            Self::Exit {
                status,
                detail: None,
            } => write!(f, "Git failed ({status})"),
        }
    }
}

impl std::error::Error for GitError {}

pub struct Git<'a> {
    manifest: Manifest<'a>,
    cancellation: Option<CancellationToken>,
    output_limits: OutputLimits,
}

impl<'a> Git<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self {
            manifest: Manifest::new(root),
            cancellation: None,
            output_limits: OutputLimits::default(),
        }
    }

    pub fn with_options(root: &'a Path, options: GitOptions) -> Self {
        Self {
            manifest: Manifest::configured(root, options),
            cancellation: None,
            output_limits: OutputLimits::default(),
        }
    }

    pub fn with_deadline(root: &'a Path, deadline: ProbeDeadline) -> Self {
        Self {
            manifest: Manifest::untrusted(
                root,
                GitOptions {
                    deadline,
                    ..GitOptions::default()
                },
            ),
            cancellation: None,
            output_limits: OutputLimits::default(),
        }
    }

    pub fn for_snapshot(root: &'a Path) -> Self {
        Self {
            manifest: Manifest::untrusted(
                root,
                GitOptions {
                    replace_objects: ReplaceObjects::Disabled,
                    ..GitOptions::default()
                },
            ),
            cancellation: None,
            output_limits: OutputLimits::default(),
        }
    }

    pub fn for_attestation(root: &'a Path) -> Self {
        Self::with_options(
            root,
            GitOptions {
                trust: RepositoryTrust::Workspace,
                deadline: ProbeDeadline::Attestation,
                ..GitOptions::default()
            },
        )
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    #[must_use]
    pub fn with_output_limits(mut self, limits: OutputLimits) -> Self {
        self.output_limits = limits;
        self
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(self.manifest.deadline())
            .with_output_limits(self.output_limits);
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    async fn run(&self, request: Request<'_>) -> Result<std::process::Output, GitError> {
        let policy = self.policy();
        crate::core::tools::execute_async(&self.manifest, request, &policy)
            .await
            .map_err(GitError::Run)
    }

    pub(super) async fn text(&self, request: Request<'_>) -> Result<String, GitError> {
        let out = self.run(request).await?;
        if !out.status.success() {
            return Err(GitError::from_exit(&out));
        }
        String::from_utf8(out.stdout).map_err(|_| GitError::InvalidOutput)
    }

    pub async fn worktree_state(&self) -> Result<WorktreeState, GitError> {
        Ok(if self.text(Request::WorktreeState).await?.is_empty() {
            WorktreeState::Clean
        } else {
            WorktreeState::Dirty
        })
    }

    pub async fn worktree_state_strict(
        &self,
        include_submodules: bool,
    ) -> Result<WorktreeState, GitError> {
        Ok(
            if self
                .text(Request::WorktreeStateStrict { include_submodules })
                .await?
                .is_empty()
            {
                WorktreeState::Clean
            } else {
                WorktreeState::Dirty
            },
        )
    }

    /// Return `HEAD^{tree}` when the worktree is clean (`status --porcelain=v1
    /// --untracked-files=all` is empty), or `Ok(None)` when dirty.
    pub async fn clean_head_tree(&self) -> Result<Option<CommitId>, GitError> {
        if self.worktree_state_strict(false).await? != WorktreeState::Clean {
            return Ok(None);
        }
        CommitId::parse(self.text(Request::HeadTree).await?.trim()).map(Some)
    }

    pub async fn toplevel(&self) -> Result<PathBuf, GitError> {
        let raw = self.text(Request::ShowToplevel).await?;
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Err(GitError::InvalidOutput);
        }
        Ok(PathBuf::from(trimmed))
    }

    pub async fn absolute_git_dir(&self) -> Result<PathBuf, GitError> {
        let raw = self.text(Request::AbsoluteGitDir).await?;
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Err(GitError::InvalidOutput);
        }
        Ok(PathBuf::from(trimmed))
    }

    /// Worktree root paths listed by `git worktree list --porcelain`.
    pub async fn worktree_roots(&self) -> Result<Vec<PathBuf>, GitError> {
        let stdout = self.text(Request::WorktreeList).await?;
        Ok(stdout
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(|rest| PathBuf::from(rest.trim()))
            .collect())
    }

    /// Tracked and non-ignored untracked file paths relative to the repository root.
    pub async fn worktree_files(&self) -> Result<Vec<PathBuf>, GitError> {
        let out = self.run(Request::WorktreeFiles).await?;
        if !out.status.success() {
            return Err(GitError::from_exit(&out));
        }
        Ok(out
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .filter_map(|name| std::str::from_utf8(name).ok())
            .map(PathBuf::from)
            .collect())
    }

    /// Staged index entries (`git ls-files -z --stage`).
    pub async fn staged_entries(&self) -> Result<Vec<StagedEntry>, GitError> {
        let raw = self.text(Request::StagedFiles).await?;
        if !raw.is_empty() && !raw.ends_with('\0') {
            return Err(GitError::InvalidOutput);
        }
        let mut entries = Vec::new();
        for record in raw.split_terminator('\0') {
            if record.is_empty() {
                continue;
            }
            let (metadata, path) = record.split_once('\t').ok_or(GitError::InvalidOutput)?;
            let mode = metadata
                .split_whitespace()
                .next()
                .ok_or(GitError::InvalidOutput)?;
            entries.push(StagedEntry {
                mode: mode.to_owned(),
                path: path.to_owned(),
            });
        }
        Ok(entries)
    }

    /// All non-ignored untracked file paths across the repository.
    pub async fn all_untracked_paths(&self) -> Result<Vec<String>, GitError> {
        decode_nul_paths(&self.text(Request::AllUntrackedPaths).await?)
    }

    /// Check whether `rev` exists via `git show-ref --verify --quiet`.
    pub async fn ref_exists(&self, rev: Revision<'_>) -> Result<bool, GitError> {
        let out = self.run(Request::RefExists(rev)).await?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(GitError::from_exit(&out)),
        }
    }

    /// Raw commit object bytes via `git cat-file commit <rev>`.
    pub async fn cat_file_commit(&self, rev: Revision<'_>) -> Result<Vec<u8>, GitError> {
        let out = self.run(Request::CatFileCommit(rev)).await?;
        if !out.status.success() {
            return Err(GitError::from_exit(&out));
        }
        Ok(out.stdout)
    }

    /// Recursive tree entries (`git ls-tree -r -z --full-tree <commit>`).
    pub async fn tree_entries(&self, commit: &CommitId) -> Result<Vec<TreeEntry>, GitError> {
        let raw = self.text(Request::LsTreeRecursive(commit)).await?;
        if !raw.is_empty() && !raw.ends_with('\0') {
            return Err(GitError::InvalidOutput);
        }
        let mut entries = Vec::new();
        for record in raw.split_terminator('\0') {
            if record.is_empty() {
                continue;
            }
            let (metadata, path) = record.split_once('\t').ok_or(GitError::InvalidOutput)?;
            let mut fields = metadata.split_whitespace();
            let mode = fields.next().ok_or(GitError::InvalidOutput)?;
            let kind = fields.next().ok_or(GitError::InvalidOutput)?;
            let object = fields.next().ok_or(GitError::InvalidOutput)?;
            entries.push(TreeEntry {
                mode: mode.to_owned(),
                kind: kind.to_owned(),
                object: object.to_owned(),
                path: path.to_owned(),
            });
        }
        Ok(entries)
    }

    /// Purely render a `git cat-file --batch` invocation plan for callers that
    /// stream blobs over bidirectional pipes (no process execution).
    pub fn cat_file_batch_command(&self) -> std::process::Command {
        self.manifest.render(Request::CatFileBatch)
    }

    pub async fn head_state(&self) -> Result<HeadState, GitError> {
        let out = self.run(Request::HeadState).await?;
        match out.status.code() {
            Some(0) => Ok(HeadState::Attached),
            Some(1) => Ok(HeadState::Detached),
            _ => Err(GitError::from_exit(&out)),
        }
    }

    /// Resolve a symbolic reference (e.g. `refs/remotes/origin/HEAD`).
    /// Returns `Ok(None)` when the ref does not exist or is not symbolic.
    pub async fn symbolic_ref(&self, rev: Revision<'_>) -> Result<Option<String>, GitError> {
        let out = self.run(Request::SymbolicRef(rev)).await?;
        match out.status.code() {
            Some(0) => {
                let raw = String::from_utf8(out.stdout).map_err(|_| GitError::InvalidOutput)?;
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(GitError::InvalidOutput);
                }
                Ok(Some(trimmed.to_owned()))
            }
            Some(1) => Ok(None),
            _ => Err(GitError::from_exit(&out)),
        }
    }

    pub async fn resolve_commit(&self, rev: Revision<'_>) -> Result<CommitId, GitError> {
        CommitId::parse(self.text(Request::Resolve(rev)).await?.trim())
    }

    pub async fn merge_base_with_head(&self, rev: Revision<'_>) -> Result<CommitId, GitError> {
        CommitId::parse(self.text(Request::MergeBaseWithHead(rev)).await?.trim())
    }

    pub async fn is_ancestor(
        &self,
        ancestor: &CommitId,
        descendant: &CommitId,
    ) -> Result<bool, GitError> {
        let out = self
            .run(Request::IsAncestor {
                ancestor,
                descendant,
            })
            .await?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(GitError::from_exit(&out)),
        }
    }

    pub async fn commit_metadata(&self, commit: &CommitId) -> Result<CommitMetadata, GitError> {
        CommitMetadata::parse(&self.text(Request::Metadata(commit)).await?)
    }

    /// Do not collapse renames: both paths matter for dependency and lint decisions.
    pub async fn changed_paths(
        &self,
        from: &CommitId,
        to: DiffTarget<'_>,
    ) -> Result<Vec<String>, GitError> {
        decode_nul_paths(&self.text(Request::ChangedPaths { from, to }).await?)
    }

    /// Non-ignored untracked files under `pathspec`.
    pub async fn untracked_paths(&self, pathspec: &str) -> Result<Vec<String>, GitError> {
        if pathspec.is_empty() || pathspec.contains('\0') {
            return Err(GitError::InvalidRevision);
        }
        decode_nul_paths(&self.text(Request::UntrackedPaths(pathspec)).await?)
    }
}

pub(super) fn decode_nul_paths(raw: &str) -> Result<Vec<String>, GitError> {
    if !raw.is_empty() && !raw.ends_with('\0') {
        return Err(GitError::InvalidOutput);
    }
    Ok(raw.split_terminator('\0').map(str::to_owned).collect())
}

pub enum DiffTarget<'a> {
    Head,
    Worktree,
    Commit(&'a CommitId),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_on_single_thread<F: std::future::Future>(future: F) -> F::Output {
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("single-thread tokio runtime");
        rt.block_on(future)
    }

    #[test]
    fn revision_arguments_and_response_ids_are_distinct() {
        assert!(Revision::parse("--help").is_err());
        assert!(Revision::parse("HEAD~1").is_ok());
        assert!(CommitId::parse("HEAD~1").is_err());
        assert!(CommitId::parse(&"x".repeat(40)).is_err());
    }

    #[test]
    fn commit_parser_preserves_parent_order_and_multiline_trailers() {
        let first = "a".repeat(40);
        let second = "b".repeat(40);
        let message = "subject\n\nCi-Attestation: example\n";
        let raw = format!("{first}\n{first} {second}\n{message}");
        let meta = CommitMetadata::parse(&raw).unwrap();
        assert_eq!(meta.parents[0].as_str(), first);
        assert_eq!(meta.parents[1].as_str(), second);
        assert_eq!(meta.message, message);
        assert!(CommitMetadata::parse(&format!("{first}\nbad\n{message}")).is_err());
    }

    #[test]
    fn ancestry_worktree_diff_and_untracked_queries_decode_live_repo() {
        block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let fixture = super::super::fixture::Fixture(dir.path());
            fixture.init();
            std::fs::write(dir.path().join("base.txt"), "base\n").unwrap();
            fixture.commit("base");
            std::fs::create_dir_all(dir.path().join("sub")).unwrap();
            std::fs::write(dir.path().join("sub/tracked.txt"), "one\n").unwrap();
            fixture.commit("second");

            let git = Git::for_attestation(dir.path());
            assert_eq!(git.worktree_state().await.unwrap(), WorktreeState::Clean);
            assert_eq!(git.head_state().await.unwrap(), HeadState::Attached);
            let first = git
                .resolve_commit(Revision::parse("HEAD~1").unwrap())
                .await
                .unwrap();
            let second = git
                .resolve_commit(Revision::parse("HEAD").unwrap())
                .await
                .unwrap();
            assert!(git.is_ancestor(&first, &second).await.unwrap());
            assert!(!git.is_ancestor(&second, &first).await.unwrap());
            assert_eq!(
                git.symbolic_ref(Revision::parse("HEAD").unwrap())
                    .await
                    .unwrap(),
                Some("refs/heads/main".to_owned())
            );
            assert_eq!(
                git.symbolic_ref(Revision::parse("refs/remotes/origin/HEAD").unwrap())
                    .await
                    .unwrap(),
                None
            );

            std::fs::write(dir.path().join("sub/tracked.txt"), "dirty\n").unwrap();
            std::fs::write(dir.path().join("sub/new.txt"), "untracked\n").unwrap();
            assert_eq!(git.worktree_state().await.unwrap(), WorktreeState::Dirty);
            assert_eq!(
                git.changed_paths(&second, DiffTarget::Worktree)
                    .await
                    .unwrap(),
                vec!["sub/tracked.txt"]
            );
            assert_eq!(
                git.untracked_paths("sub").await.unwrap(),
                vec!["sub/new.txt"]
            );
        });
    }

    #[test]
    fn clean_head_tree_toplevel_worktree_files_and_snapshot_queries_decode_live_repo() {
        block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let fixture = super::super::fixture::Fixture(dir.path());
            fixture.init();
            std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
            fixture.commit("initial");

            let git = Git::for_snapshot(dir.path());
            let expected_tree = fixture.tree();
            assert_eq!(
                git.clean_head_tree()
                    .await
                    .unwrap()
                    .map(|id| id.as_str().to_owned()),
                Some(expected_tree)
            );
            assert_eq!(
                git.toplevel().await.unwrap().canonicalize().unwrap(),
                dir.path().canonicalize().unwrap()
            );
            assert!(git.absolute_git_dir().await.unwrap().is_dir());
            assert_eq!(git.worktree_roots().await.unwrap().len(), 1);
            assert!(git
                .ref_exists(Revision::parse("refs/heads/main").unwrap())
                .await
                .unwrap());
            assert!(!git
                .ref_exists(Revision::parse("refs/heads/nonexistent").unwrap())
                .await
                .unwrap());

            let head = git
                .resolve_commit(Revision::parse("HEAD").unwrap())
                .await
                .unwrap();
            let commit_obj = git
                .cat_file_commit(Revision::parse(head.as_str()).unwrap())
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&commit_obj).contains("initial"));
            let tree = git.tree_entries(&head).await.unwrap();
            assert_eq!(tree.len(), 1);
            assert_eq!(tree[0].path, "a.txt");
            assert_eq!(tree[0].kind, "blob");
            assert_eq!(tree[0].mode, "100644");

            let staged = git.staged_entries().await.unwrap();
            assert_eq!(staged.len(), 1);
            assert_eq!(staged[0].path, "a.txt");

            std::fs::write(dir.path().join("untracked.txt"), "new\n").unwrap();
            assert_eq!(git.clean_head_tree().await.unwrap(), None);
            assert_eq!(
                git.all_untracked_paths().await.unwrap(),
                vec!["untracked.txt"]
            );
            let mut files = git.worktree_files().await.unwrap();
            files.sort();
            assert_eq!(
                files,
                vec![PathBuf::from("a.txt"), PathBuf::from("untracked.txt")]
            );
        });
    }

    #[test]
    fn ls_remote_rejects_flag_injection_and_resolves_local_file_remote() {
        block_on_single_thread(async {
            assert!(ls_remote("--upload-pack=evil", "HEAD").await.is_err());
            assert!(ls_remote("file:///tmp/x", "--refs").await.is_err());

            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let fixture = super::super::fixture::Fixture(dir.path());
            fixture.init();
            std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            fixture.commit("first");
            let head = fixture.head();

            let url = format!("file://{}", dir.path().display());
            let refs = ls_remote(&url, "HEAD").await.unwrap();
            assert_eq!(refs.len(), 1);
            assert_eq!(refs[0].oid.as_str(), head);
            assert_eq!(refs[0].name, "HEAD");
        });
    }

    #[test]
    fn git_cancellation_before_start_returns_run_error_without_spawning() {
        block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let token = CancellationToken::new();
            token.cancel();
            let git = Git::for_attestation(dir.path()).with_cancellation(token);
            let err = git.worktree_state().await.unwrap_err();
            assert!(
                matches!(err, GitError::Run(_)),
                "expected Run error, got {err:?}"
            );
            assert!(err.to_string().contains("cancelled"));
        });
    }

    #[test]
    fn git_nonzero_exit_on_non_repo_is_distinct_from_transport_failure() {
        block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let git = Git::new(dir.path());
            let err = git.worktree_state().await.unwrap_err();
            assert!(
                matches!(
                    err,
                    GitError::Exit {
                        detail: Some(_),
                        ..
                    }
                ),
                "expected GitError::Exit with stderr detail outside a git repo, got {err:?}"
            );
            assert!(
                err.to_string()
                    .to_ascii_lowercase()
                    .contains("not a git repository"),
                "expected Git stderr in error display, got: {err}"
            );
        });
    }

    #[test]
    fn git_trust_root_resolves_enclosing_worktree_from_nested_subdirectory() {
        block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let fixture = super::super::fixture::Fixture(dir.path());
            fixture.init();
            let nested = dir.path().join("crates").join("subpkg");
            std::fs::create_dir_all(&nested).unwrap();

            let deadline =
                kernal_api::rt::tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            let resolved =
                crate::core::tools::async_transport::resolve_git_trust_root_under_policy(
                    &nested, deadline, None,
                )
                .await
                .unwrap();
            assert_eq!(resolved, dir.path().canonicalize().unwrap());

            let git = Git::for_attestation(&nested);
            assert_eq!(git.worktree_state().await.unwrap(), WorktreeState::Clean);

            // Linked worktree / submodule `.git` file also resolves to its enclosing root.
            let wt = kernal_api::fs::TemporaryDirectory::new().unwrap();
            std::fs::write(wt.path().join(".git"), "gitdir: /nonexistent\n").unwrap();
            let wt_sub = wt.path().join("a").join("b");
            std::fs::create_dir_all(&wt_sub).unwrap();
            let wt_resolved =
                crate::core::tools::async_transport::resolve_git_trust_root_under_policy(
                    &wt_sub, deadline, None,
                )
                .await
                .unwrap();
            assert_eq!(wt_resolved, wt.path().canonicalize().unwrap());

            // Directory outside any git repository falls back to its own canonical path.
            let plain = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let plain_sub = plain.path().join("inner");
            std::fs::create_dir_all(&plain_sub).unwrap();
            let plain_resolved =
                crate::core::tools::async_transport::resolve_git_trust_root_under_policy(
                    &plain_sub, deadline, None,
                )
                .await
                .unwrap();
            assert_eq!(plain_resolved, plain_sub.canonicalize().unwrap());
        });
    }

    #[test]
    fn bound_error_detail_preserves_utf8_boundaries_and_truncates_oversized_stderr() {
        assert_eq!(bound_error_detail("short error", 32), "short error");
        let multi = "é".repeat(20); // 40 bytes, 2 bytes per char
        let bounded = bound_error_detail(&multi, 5);
        assert_eq!(bounded, "éé... (truncated)");
    }
}

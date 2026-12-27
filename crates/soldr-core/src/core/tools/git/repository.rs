//! Typed queries and response decoding; only the manifest knows Git argv.

use super::manifest::{
    GitOptions, Manifest, ProbeDeadline, ReplaceObjects, RepositoryTrust, Request,
};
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
    fn parse(raw: &str) -> Result<Self, GitError> {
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
    fn parse(raw: &str) -> Result<Self, GitError> {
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

/// List remote refs matching `pattern` on `remote_url` via `git ls-remote`.
///
/// Runs in `std::env::temp_dir()` because `git ls-remote` needs no repository,
/// yet Git still discovers one from cwd and dies (exit 128) on a dangling
/// `.git` gitfile (e.g. a worktree mounted into a container without its parent
/// repo).
pub fn ls_remote(remote_url: &str, pattern: &str) -> Result<Vec<RemoteRef>, GitError> {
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
    };
    let stdout = git.text(Request::LsRemote {
        remote_url,
        pattern,
    })?;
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

#[derive(Debug)]
pub enum GitError {
    InvalidRevision,
    InvalidOutput,
    Run(SoldrError),
    Exit(std::process::ExitStatus),
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRevision => f.write_str("invalid Git revision"),
            Self::InvalidOutput => f.write_str("malformed or non-UTF-8 Git output"),
            Self::Run(error) => error.fmt(f),
            Self::Exit(status) => write!(f, "Git failed ({status})"),
        }
    }
}

impl std::error::Error for GitError {}

pub struct Git<'a> {
    manifest: Manifest<'a>,
}

impl<'a> Git<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self {
            manifest: Manifest::new(root),
        }
    }

    pub fn with_options(root: &'a Path, options: GitOptions) -> std::io::Result<Self> {
        Ok(Self {
            manifest: Manifest::configured(root, options)?,
        })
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
        }
    }

    pub fn for_attestation(root: &'a Path) -> std::io::Result<Self> {
        Self::with_options(
            root,
            GitOptions {
                trust: RepositoryTrust::Workspace,
                deadline: ProbeDeadline::Attestation,
                ..GitOptions::default()
            },
        )
    }

    fn run(&self, request: Request<'_>) -> Result<std::process::Output, GitError> {
        crate::core::tools::execute(&self.manifest, request).map_err(GitError::Run)
    }

    pub(super) fn text(&self, request: Request<'_>) -> Result<String, GitError> {
        let out = self.run(request)?;
        if !out.status.success() {
            return Err(GitError::Exit(out.status));
        }
        String::from_utf8(out.stdout).map_err(|_| GitError::InvalidOutput)
    }

    pub fn worktree_state(&self) -> Result<WorktreeState, GitError> {
        Ok(if self.text(Request::WorktreeState)?.is_empty() {
            WorktreeState::Clean
        } else {
            WorktreeState::Dirty
        })
    }

    pub fn worktree_state_strict(
        &self,
        include_submodules: bool,
    ) -> Result<WorktreeState, GitError> {
        Ok(
            if self
                .text(Request::WorktreeStateStrict { include_submodules })?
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
    pub fn clean_head_tree(&self) -> Result<Option<CommitId>, GitError> {
        if self.worktree_state_strict(false)? != WorktreeState::Clean {
            return Ok(None);
        }
        CommitId::parse(self.text(Request::HeadTree)?.trim()).map(Some)
    }

    pub fn toplevel(&self) -> Result<PathBuf, GitError> {
        let raw = self.text(Request::ShowToplevel)?;
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Err(GitError::InvalidOutput);
        }
        Ok(PathBuf::from(trimmed))
    }

    pub fn absolute_git_dir(&self) -> Result<PathBuf, GitError> {
        let raw = self.text(Request::AbsoluteGitDir)?;
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Err(GitError::InvalidOutput);
        }
        Ok(PathBuf::from(trimmed))
    }

    /// Worktree root paths listed by `git worktree list --porcelain`.
    pub fn worktree_roots(&self) -> Result<Vec<PathBuf>, GitError> {
        let stdout = self.text(Request::WorktreeList)?;
        Ok(stdout
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(|rest| PathBuf::from(rest.trim()))
            .collect())
    }

    /// Tracked and non-ignored untracked file paths relative to the repository root.
    pub fn worktree_files(&self) -> Result<Vec<PathBuf>, GitError> {
        let out = self.run(Request::WorktreeFiles)?;
        if !out.status.success() {
            return Err(GitError::Exit(out.status));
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
    pub fn staged_entries(&self) -> Result<Vec<StagedEntry>, GitError> {
        let raw = self.text(Request::StagedFiles)?;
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
    pub fn all_untracked_paths(&self) -> Result<Vec<String>, GitError> {
        decode_nul_paths(&self.text(Request::AllUntrackedPaths)?)
    }

    /// Check whether `rev` exists via `git show-ref --verify --quiet`.
    pub fn ref_exists(&self, rev: Revision<'_>) -> Result<bool, GitError> {
        let out = self.run(Request::RefExists(rev))?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(GitError::Exit(out.status)),
        }
    }

    /// Raw commit object bytes via `git cat-file commit <rev>`.
    pub fn cat_file_commit(&self, rev: Revision<'_>) -> Result<Vec<u8>, GitError> {
        let out = self.run(Request::CatFileCommit(rev))?;
        if !out.status.success() {
            return Err(GitError::Exit(out.status));
        }
        Ok(out.stdout)
    }

    /// Recursive tree entries (`git ls-tree -r -z --full-tree <commit>`).
    pub fn tree_entries(&self, commit: &CommitId) -> Result<Vec<TreeEntry>, GitError> {
        let raw = self.text(Request::LsTreeRecursive(commit))?;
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

    /// Render a `git cat-file --batch` command for callers that stream blobs
    /// over bidirectional pipes.
    pub fn cat_file_batch_command(&self) -> std::process::Command {
        self.manifest.render(Request::CatFileBatch)
    }

    pub fn head_state(&self) -> Result<HeadState, GitError> {
        let out = self.run(Request::HeadState)?;
        match out.status.code() {
            Some(0) => Ok(HeadState::Attached),
            Some(1) => Ok(HeadState::Detached),
            _ => Err(GitError::Exit(out.status)),
        }
    }

    /// Resolve a symbolic reference (e.g. `refs/remotes/origin/HEAD`).
    /// Returns `Ok(None)` when the ref does not exist or is not symbolic.
    pub fn symbolic_ref(&self, rev: Revision<'_>) -> Result<Option<String>, GitError> {
        let out = self.run(Request::SymbolicRef(rev))?;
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
            _ => Err(GitError::Exit(out.status)),
        }
    }

    pub fn resolve_commit(&self, rev: Revision<'_>) -> Result<CommitId, GitError> {
        CommitId::parse(self.text(Request::Resolve(rev))?.trim())
    }

    pub fn merge_base_with_head(&self, rev: Revision<'_>) -> Result<CommitId, GitError> {
        CommitId::parse(self.text(Request::MergeBaseWithHead(rev))?.trim())
    }

    pub fn is_ancestor(
        &self,
        ancestor: &CommitId,
        descendant: &CommitId,
    ) -> Result<bool, GitError> {
        let out = self.run(Request::IsAncestor {
            ancestor,
            descendant,
        })?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(GitError::Exit(out.status)),
        }
    }

    pub fn commit_metadata(&self, commit: &CommitId) -> Result<CommitMetadata, GitError> {
        CommitMetadata::parse(&self.text(Request::Metadata(commit))?)
    }

    /// Do not collapse renames: both paths matter for dependency and lint decisions.
    pub fn changed_paths(
        &self,
        from: &CommitId,
        to: DiffTarget<'_>,
    ) -> Result<Vec<String>, GitError> {
        decode_nul_paths(&self.text(Request::ChangedPaths { from, to })?)
    }

    /// Non-ignored untracked files under `pathspec`.
    pub fn untracked_paths(&self, pathspec: &str) -> Result<Vec<String>, GitError> {
        if pathspec.is_empty() || pathspec.contains('\0') {
            return Err(GitError::InvalidRevision);
        }
        decode_nul_paths(&self.text(Request::UntrackedPaths(pathspec))?)
    }
}

fn decode_nul_paths(raw: &str) -> Result<Vec<String>, GitError> {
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
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let fixture = super::super::fixture::Fixture(dir.path());
        fixture.init();
        std::fs::write(dir.path().join("base.txt"), "base\n").unwrap();
        fixture.commit("base");
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/tracked.txt"), "one\n").unwrap();
        fixture.commit("second");

        let git = Git::for_attestation(dir.path()).unwrap();
        let first = git
            .resolve_commit(Revision::parse("HEAD~1").unwrap())
            .unwrap();
        let second = git
            .resolve_commit(Revision::parse("HEAD").unwrap())
            .unwrap();
        assert!(git.is_ancestor(&first, &second).unwrap());
        assert!(!git.is_ancestor(&second, &first).unwrap());
        assert_eq!(
            git.symbolic_ref(Revision::parse("HEAD").unwrap()).unwrap(),
            Some("refs/heads/main".to_owned())
        );
        assert_eq!(
            git.symbolic_ref(Revision::parse("refs/remotes/origin/HEAD").unwrap())
                .unwrap(),
            None
        );

        std::fs::write(dir.path().join("sub/tracked.txt"), "dirty\n").unwrap();
        std::fs::write(dir.path().join("sub/new.txt"), "untracked\n").unwrap();
        assert_eq!(
            git.changed_paths(&second, DiffTarget::Worktree).unwrap(),
            vec!["sub/tracked.txt"]
        );
        assert_eq!(git.untracked_paths("sub").unwrap(), vec!["sub/new.txt"]);
    }

    #[test]
    fn clean_head_tree_toplevel_worktree_files_and_snapshot_queries_decode_live_repo() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let fixture = super::super::fixture::Fixture(dir.path());
        fixture.init();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        fixture.commit("initial");

        let git = Git::for_snapshot(dir.path());
        let expected_tree = fixture.tree();
        assert_eq!(
            git.clean_head_tree()
                .unwrap()
                .map(|id| id.as_str().to_owned()),
            Some(expected_tree)
        );
        assert_eq!(
            git.toplevel().unwrap().canonicalize().unwrap(),
            dir.path().canonicalize().unwrap()
        );
        assert!(git.absolute_git_dir().unwrap().is_dir());
        assert_eq!(git.worktree_roots().unwrap().len(), 1);
        assert!(git
            .ref_exists(Revision::parse("refs/heads/main").unwrap())
            .unwrap());
        assert!(!git
            .ref_exists(Revision::parse("refs/heads/nonexistent").unwrap())
            .unwrap());

        let head = git
            .resolve_commit(Revision::parse("HEAD").unwrap())
            .unwrap();
        let commit_obj = git
            .cat_file_commit(Revision::parse(head.as_str()).unwrap())
            .unwrap();
        assert!(String::from_utf8_lossy(&commit_obj).contains("initial"));
        let tree = git.tree_entries(&head).unwrap();
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].path, "a.txt");
        assert_eq!(tree[0].kind, "blob");
        assert_eq!(tree[0].mode, "100644");

        let staged = git.staged_entries().unwrap();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].path, "a.txt");

        std::fs::write(dir.path().join("untracked.txt"), "new\n").unwrap();
        assert_eq!(git.clean_head_tree().unwrap(), None);
        assert_eq!(git.all_untracked_paths().unwrap(), vec!["untracked.txt"]);
        let mut files = git.worktree_files().unwrap();
        files.sort();
        assert_eq!(
            files,
            vec![PathBuf::from("a.txt"), PathBuf::from("untracked.txt")]
        );
    }

    #[test]
    fn ls_remote_rejects_flag_injection_and_resolves_local_file_remote() {
        assert!(ls_remote("--upload-pack=evil", "HEAD").is_err());
        assert!(ls_remote("file:///tmp/x", "--refs").is_err());

        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let fixture = super::super::fixture::Fixture(dir.path());
        fixture.init();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        fixture.commit("first");
        let head = fixture.head();

        let url = format!("file://{}", dir.path().display());
        let refs = ls_remote(&url, "HEAD").unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].oid.as_str(), head);
        assert_eq!(refs[0].name, "HEAD");
    }
}

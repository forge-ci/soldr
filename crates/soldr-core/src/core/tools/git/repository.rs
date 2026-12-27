//! Typed queries and response decoding; only the manifest knows Git argv.

use super::manifest::{GitOptions, Manifest, ProbeDeadline, RepositoryTrust, Request};
use crate::core::SoldrError;
use std::path::Path;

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
}

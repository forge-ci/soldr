use soldr_core::core::tools::git::{Git, GitError, Revision, WorktreeState};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use kernal_api::fs::{ContextPathKind, ScopedDirectory, ScopedOpenOptions};
use kernal_api::hash::Sha256Hasher;

use super::wire::Source;

pub struct Snapshot {
    pub commit: String,
    pub files: Vec<Source>,
    pub blobs: BTreeMap<String, Vec<u8>>,
}

fn utf8(bytes: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(bytes).map_err(io::Error::other)
}

pub async fn verify_parent(
    directory: &Path,
    commit: &str,
    expected: Option<&str>,
) -> io::Result<()> {
    // Read the object itself so a shallow boundary cannot hide its parent.
    let rev = Revision::parse(commit).map_err(io::Error::other)?;
    let object = Git::for_snapshot(directory)
        .cat_file_commit(rev)
        .await
        .map_err(io::Error::other)?;
    let parent = object
        .split(|byte| *byte == b'\n')
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix(b"parent "))
        .map(utf8)
        .transpose()?;
    if parent != expected {
        return Err(io::Error::other(
            "remote manifest parent-commit-hash does not match the first Git parent",
        ));
    }
    Ok(())
}

pub fn digest(bytes: &[u8]) -> String {
    Sha256Hasher::digest(bytes).to_hex()
}

pub fn relative_path(path: &str) -> io::Result<&Path> {
    let parsed = Path::new(path);
    if path.is_empty()
        || path.contains(['\\', ':', '\0'])
        || parsed.components().any(
            |part| !matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(".git")),
        )
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(io::Error::other(format!("invalid remote path {path:?}")));
    }
    Ok(parsed)
}

pub async fn capture(directory: &Path) -> io::Result<Snapshot> {
    let git = Git::for_snapshot(directory);
    let head = Revision::parse("HEAD").map_err(io::Error::other)?;
    let commit = git.resolve_commit(head).await.map_err(|_| {
        io::Error::other(
            "Remote build requires a commit. Create a commit and tidy up your repository before retrying.",
        )
    })?;
    let root = git.toplevel().await.map_err(io::Error::other)?;
    let git_root = Git::for_snapshot(&root);
    if git_root
        .worktree_state_strict(true)
        .await
        .map_err(io::Error::other)?
        != WorktreeState::Clean
    {
        return Err(io::Error::other(
            "Remote build requires a clean repository. Create a commit and tidy up your repository before retrying.",
        ));
    }

    let entries = git_root
        .tree_entries(&commit)
        .await
        .map_err(io::Error::other)?;
    let mut validated = Vec::with_capacity(entries.len());
    let mut object_ids = Vec::with_capacity(entries.len());
    for entry in &entries {
        relative_path(&entry.path)?;
        if entry.mode == "160000" && entry.kind == "commit" {
            continue;
        }
        if !matches!(entry.mode.as_str(), "100644" | "100755" | "120000") || entry.kind != "blob" {
            return Err(io::Error::other(format!(
                "unsupported Git file mode for {}",
                entry.path
            )));
        }
        object_ids.push(entry.object.as_str());
        validated.push(entry);
    }
    let mut raw_blobs = git_root
        .read_blobs_batch(&object_ids, super::wire::MAX_FRAME)
        .await
        .map_err(|err| match err {
            GitError::BlobTooLarge { .. } => {
                io::Error::other("committed file exceeds the remote build message limit")
            }
            other @ (GitError::InvalidRevision
            | GitError::InvalidOutput
            | GitError::Run(_)
            | GitError::Exit { .. }) => io::Error::other(other),
        })?;
    let mut files = Vec::with_capacity(validated.len());
    let mut blobs = BTreeMap::new();
    let mut oid_to_digest = BTreeMap::<&str, String>::new();
    for entry in validated {
        let hash = if let Some(hash) = oid_to_digest.get(entry.object.as_str()) {
            hash.clone()
        } else {
            let data = raw_blobs
                .remove(&entry.object)
                .ok_or_else(|| io::Error::other("missing Git blob from batch read"))?;
            let hash = digest(&data);
            oid_to_digest.insert(entry.object.as_str(), hash.clone());
            blobs.insert(hash.clone(), data);
            hash
        };
        files.push(Source {
            path: entry.path.clone(),
            digest: hash,
            executable: entry.mode == "100755",
            symlink: entry.mode == "120000",
        });
    }
    Ok(Snapshot {
        commit: commit.as_str().to_owned(),
        files,
        blobs,
    })
}

pub async fn worktree_root(directory: &Path) -> io::Result<PathBuf> {
    Git::for_snapshot(directory)
        .toplevel()
        .await
        .map_err(io::Error::other)
}

pub async fn worktree_commit(root: &Path) -> io::Result<String> {
    let git = Git::for_snapshot(root);
    let head = Revision::parse("HEAD").map_err(io::Error::other)?;
    match git.resolve_commit(head).await {
        Ok(commit) => Ok(commit.as_str().to_owned()),
        Err(error) => {
            let Some(symbolic) = git.symbolic_ref(head).await.map_err(io::Error::other)? else {
                return Err(io::Error::other(error));
            };
            let head_ref = Revision::parse(&symbolic).map_err(io::Error::other)?;
            if !git.ref_exists(head_ref).await.map_err(io::Error::other)? {
                Ok(String::new())
            } else {
                Err(io::Error::other(error))
            }
        }
    }
}

/// Snapshot the actual files Cargo sees without modifying the Git index.
pub async fn capture_worktree(directory: &Path) -> io::Result<Snapshot> {
    let root = worktree_root(directory).await?;
    let commit = worktree_commit(&root).await?;
    let git = Git::for_snapshot(&root);
    let staged = git.staged_entries().await.map_err(io::Error::other)?;
    let others = git.all_untracked_paths().await.map_err(io::Error::other)?;
    let directory = ScopedDirectory::open(&root)?;
    let mut files = Vec::new();
    let mut blobs = BTreeMap::new();
    let mut remaining = 1024 * 1024 * 1024;
    let mut gitlinks = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for entry in &staged {
        // soldr#4537: git submodule gitlinks (mode 160000) appear on disk as
        // directories; skip them rather than aborting with unsupported file.
        if entry.mode == "160000" {
            gitlinks.insert(entry.path.as_str());
            continue;
        }
        paths.insert(entry.path.as_str());
    }
    for path in &others {
        if !gitlinks.contains(path.as_str()) {
            paths.insert(path.as_str());
        }
    }
    for name in paths {
        let path = relative_path(name)?;
        let kind = match directory.path_kind(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let symlink = kind == ContextPathKind::Symlink;
        let data = if symlink {
            let target = directory.read_link(path)?;
            let target = target
                .to_str()
                .ok_or_else(|| io::Error::other("symlink target must be UTF-8"))?;
            relative_path(target)?;
            target.as_bytes().to_vec()
        } else if kind == ContextPathKind::RegularFile {
            read_worktree_file(&directory, path, remaining.min(super::wire::MAX_FRAME))?
        } else {
            return Err(io::Error::other(format!(
                "unsupported worktree file {name:?}"
            )));
        };
        remaining = remaining
            .checked_sub(data.len())
            .ok_or_else(|| io::Error::other("remote worktree exceeds its total size limit"))?;
        let hash = digest(&data);
        blobs.entry(hash.clone()).or_insert(data);
        files.push(Source {
            path: name.to_owned(),
            digest: hash,
            executable: !symlink
                && crate::platform::fs::permissions::mode(&root.join(path))
                    .is_some_and(|mode| mode & 0o111 != 0),
            symlink,
        });
    }
    Ok(Snapshot {
        commit,
        files,
        blobs,
    })
}

fn read_worktree_file(
    directory: &ScopedDirectory,
    path: &Path,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let mut options = ScopedOpenOptions::new();
    options.read(true).no_follow();
    let file = directory.open_with(path, &options)?;
    let mut data = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut data)?;
    if data.len() > limit {
        return Err(io::Error::other(
            "remote worktree file exceeds its size limit",
        ));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use soldr_core::core::tools::git::fixture::Fixture;

    fn block_on_single_thread<F: std::future::Future>(future: F) -> F::Output {
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("single-thread tokio runtime");
        rt.block_on(future)
    }

    #[test]
    fn remote_worktree_snapshot_without_base_commit_preserves_git_ignores() {
        block_on_single_thread(async {
            let workspace = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let root = workspace.path();
            Fixture(root).init().await;
            std::fs::write(root.join(".gitignore"), "/private\n").unwrap();
            std::fs::write(root.join("private"), "excluded").unwrap();
            std::fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();

            let snapshot = capture_worktree(root).await.unwrap();
            assert!(snapshot.commit.is_empty());
            let paths: Vec<_> = snapshot
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect();
            assert_eq!(paths, [".gitignore", "Cargo.toml"]);
            assert!(capture(root).await.is_err());
            assert!(Git::for_snapshot(root)
                .staged_entries()
                .await
                .unwrap()
                .is_empty());
        });
    }

    #[test]
    fn remote_worktree_snapshot_captures_edits_and_excludes_ignored_files() {
        block_on_single_thread(async {
            let workspace = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let root = workspace.path();
            let fixture = Fixture(root);
            fixture.init().await;
            std::fs::write(root.join(".gitignore"), "/ignored\n").unwrap();
            std::fs::write(root.join("edited"), "old edit").unwrap();
            std::fs::write(root.join("deleted"), "old deletion").unwrap();
            fixture.commit("initial").await;
            std::fs::write(root.join("edited"), "new edit").unwrap();
            std::fs::rename(root.join("deleted"), root.join("ignored")).unwrap();
            std::fs::write(root.join("added"), "new file").unwrap();
            std::fs::write(root.join("ignored"), "private").unwrap();
            let index_before = Git::for_snapshot(root).ls_files_index().await.unwrap();

            let snapshot = capture_worktree(root).await.unwrap();
            let sources: BTreeMap<_, _> = snapshot
                .files
                .iter()
                .map(|source| {
                    (
                        source.path.as_str(),
                        snapshot.blobs[&source.digest].as_slice(),
                    )
                })
                .collect();
            assert_eq!(sources["edited"], b"new edit");
            assert_eq!(sources["added"], b"new file");
            assert!(!sources.contains_key("deleted"));
            assert!(!sources.contains_key("ignored"));
            assert_eq!(
                Git::for_snapshot(root).ls_files_index().await.unwrap(),
                index_before
            );
            assert!(capture(root).await.is_err());
        });
    }

    #[test]
    fn remote_snapshots_skip_git_submodule_gitlinks() {
        block_on_single_thread(async {
            let sub = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let sub_fixture = Fixture(sub.path());
            sub_fixture.init().await;
            std::fs::write(sub.path().join("fixture.txt"), "sub").unwrap();
            sub_fixture.commit("initial").await;

            let workspace = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let root = workspace.path();
            let root_fixture = Fixture(root);
            root_fixture.init().await;
            std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
            root_fixture
                .submodule_add(sub.path(), "crates/reld/tests/bins")
                .await;
            root_fixture.commit("initial").await;

            let staged = Git::for_snapshot(root).staged_entries().await.unwrap();
            assert!(
                staged
                    .iter()
                    .any(|entry| entry.mode == "160000" && entry.path == "crates/reld/tests/bins"),
                "fixture must contain a mode 160000 gitlink: {staged:?}"
            );

            let worktree = capture_worktree(root)
                .await
                .expect("worktree snapshot must skip gitlink");
            let worktree_paths: Vec<_> = worktree.files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(worktree_paths, [".gitmodules", "Cargo.toml"]);

            let committed = capture(root)
                .await
                .expect("committed snapshot must skip gitlink");
            let committed_paths: Vec<_> = committed.files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(committed_paths, [".gitmodules", "Cargo.toml"]);
        });
    }
}

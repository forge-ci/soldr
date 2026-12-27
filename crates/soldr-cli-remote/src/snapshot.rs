use soldr_core::core::tools::git::{Git, Revision, TreeEntry, WorktreeState};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

use kernal_api::fs::{ContextPathKind, ScopedDirectory, ScopedOpenOptions};
use kernal_api::hash::Sha256Hasher;

use crate::platform::wait;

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
    let mut batch_cmd = git_root.cat_file_batch_command();
    let mut reader = running_process::spawn(
        &mut batch_cmd,
        running_process::SpawnStdio {
            stdin: running_process::StdioSource::Pipe,
            stdout: running_process::StdioSource::Pipe,
            stderr: running_process::StdioSource::Parent,
            drain_timeout: Some(wait::HELPER_JOIN),
            show_console: false,
        },
    )?;
    let input = reader
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing Git input"))?;
    let output = reader
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing Git output"))?;
    let snapshot = read_tree(
        commit.as_str().to_owned(),
        &entries,
        input,
        BufReader::new(output),
    );
    let status = reader.wait()?;
    let snapshot = snapshot?;
    if status != 0 {
        return Err(io::Error::other(
            "git cat-file failed while reading the commit",
        ));
    }
    Ok(snapshot)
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

fn read_tree(
    commit: String,
    entries: &[TreeEntry],
    mut input: impl Write,
    mut output: impl BufRead,
) -> io::Result<Snapshot> {
    let mut files = Vec::new();
    let mut blobs = BTreeMap::new();
    let mut objects = BTreeMap::<String, String>::new();
    for entry in entries {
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
        let hash = if let Some(hash) = objects.get(&entry.object) {
            hash.clone()
        } else {
            let data = read_blob(&entry.object, &mut input, &mut output)?;
            let hash = digest(&data);
            objects.insert(entry.object.clone(), hash.clone());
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
        commit,
        files,
        blobs,
    })
}

fn read_blob(object: &str, mut input: impl Write, mut output: impl BufRead) -> io::Result<Vec<u8>> {
    writeln!(input, "{object}")?;
    input.flush()?;
    let mut header = String::new();
    output.read_line(&mut header)?;
    let mut parts = header.split_whitespace();
    if parts.next() != Some(object) || parts.next() != Some("blob") {
        return Err(io::Error::other("unexpected Git blob header"));
    }
    let size: usize = parts
        .next()
        .ok_or_else(|| io::Error::other("missing Git blob length"))?
        .parse()
        .map_err(io::Error::other)?;
    if size > super::wire::MAX_FRAME {
        return Err(io::Error::other(
            "committed file exceeds the remote build message limit",
        ));
    }
    let mut data = vec![0; size];
    output.read_exact(&mut data)?;
    let mut terminator = [0];
    output.read_exact(&mut terminator)?;
    if terminator != *b"\n" {
        return Err(io::Error::other("missing Git blob terminator"));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use soldr_core::core::{ChildEnvPolicy, CommandEnvExt as _, ManagedCommand};

    fn git(directory: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
        let mut command = ManagedCommand::new("git", ChildEnvPolicy::Probe).into_command();
        command
            .current_dir(directory)
            .env_key(soldr_core::core::EnvKey::GitNoReplaceObjects, "1")
            .args(args);
        let result = wait::output_for(&mut command, wait::PROBE)?;
        if !result.status.success() {
            return Err(io::Error::other(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&result.stderr).trim()
            )));
        }
        Ok(result.stdout)
    }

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
            git(root, &["init"]).unwrap();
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
            assert!(git(root, &["ls-files", "--cached"]).unwrap().is_empty());
        });
    }

    #[test]
    fn remote_worktree_snapshot_captures_edits_and_excludes_ignored_files() {
        block_on_single_thread(async {
            let workspace = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let root = workspace.path();
            git(root, &["init"]).unwrap();
            std::fs::write(root.join(".gitignore"), "/ignored\n").unwrap();
            std::fs::write(root.join("edited"), "old edit").unwrap();
            std::fs::write(root.join("deleted"), "old deletion").unwrap();
            git(root, &["add", "."]).unwrap();
            git(
                root,
                &[
                    "-c",
                    "user.name=Soldr Test",
                    "-c",
                    "user.email=soldr-test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-m",
                    "initial",
                ],
            )
            .unwrap();
            std::fs::write(root.join("edited"), "new edit").unwrap();
            std::fs::rename(root.join("deleted"), root.join("ignored")).unwrap();
            std::fs::write(root.join("added"), "new file").unwrap();
            std::fs::write(root.join("ignored"), "private").unwrap();
            let index_before = git(root, &["ls-files", "--stage"]).unwrap();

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
            assert_eq!(git(root, &["ls-files", "--stage"]).unwrap(), index_before);
            assert!(capture(root).await.is_err());
        });
    }

    #[test]
    fn remote_snapshots_skip_git_submodule_gitlinks() {
        block_on_single_thread(async {
            let commit_args = [
                "-c",
                "user.name=Soldr Test",
                "-c",
                "user.email=soldr-test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "initial",
            ];

            let sub = kernal_api::fs::TemporaryDirectory::new().unwrap();
            git(sub.path(), &["init"]).unwrap();
            std::fs::write(sub.path().join("fixture.txt"), "sub").unwrap();
            git(sub.path(), &["add", "."]).unwrap();
            git(sub.path(), &commit_args).unwrap();

            let workspace = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let root = workspace.path();
            git(root, &["init"]).unwrap();
            std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
            let sub_url = sub.path().to_str().expect("utf8 submodule path");
            git(
                root,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    sub_url,
                    "crates/reld/tests/bins",
                ],
            )
            .unwrap();
            git(root, &["add", "."]).unwrap();
            git(root, &commit_args).unwrap();

            let stage = String::from_utf8(git(root, &["ls-files", "--stage"]).unwrap()).unwrap();
            assert!(
                stage.contains("160000 ") && stage.contains("crates/reld/tests/bins"),
                "fixture must contain a mode 160000 gitlink: {stage}"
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

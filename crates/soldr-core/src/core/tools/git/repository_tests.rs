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
        fixture.init().await;
        std::fs::write(dir.path().join("base.txt"), "base\n").unwrap();
        fixture.commit("base").await;
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/tracked.txt"), "one\n").unwrap();
        fixture.commit("second").await;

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
        fixture.init().await;
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        fixture.commit("initial").await;

        let git = Git::for_snapshot(dir.path());
        let expected_tree = fixture.tree().await;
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
        fixture.init().await;
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        fixture.commit("first").await;
        let head = fixture.head().await;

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
        fixture.init().await;
        let nested = dir.path().join("crates").join("subpkg");
        std::fs::create_dir_all(&nested).unwrap();

        let deadline =
            kernal_api::rt::tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let resolved = crate::core::tools::async_transport::resolve_git_trust_root_under_policy(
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
        let wt_resolved = crate::core::tools::async_transport::resolve_git_trust_root_under_policy(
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

#[test]
fn ls_files_index_and_status_porcelain_v1_decoders_handle_valid_and_malformed_inputs() {
    let oid_a = "a".repeat(40);
    let oid_b = "b".repeat(40);
    let raw_index =
        format!("100644 {oid_a} 0\tsrc/lib.rs\0100755 {oid_b} 2\tdir with spaces/run.sh\0");
    let parsed_index = decode_ls_files_index(raw_index.as_bytes()).unwrap();
    assert_eq!(
        parsed_index,
        vec![
            IndexEntry {
                mode: "100644".to_owned(),
                oid: oid_a.clone(),
                stage: 0,
                path: "src/lib.rs".to_owned(),
            },
            IndexEntry {
                mode: "100755".to_owned(),
                oid: oid_b,
                stage: 2,
                path: "dir with spaces/run.sh".to_owned(),
            },
        ]
    );
    assert!(decode_ls_files_index(b"").unwrap().is_empty());
    assert!(decode_ls_files_index(format!("100644 {oid_a} 0\tno-nul").as_bytes()).is_err());
    assert!(decode_ls_files_index(b"100644 not-an-oid 0\tsrc/lib.rs\0").is_err());

    let raw_status = b" M src/lib.rs\0?? nested/new file.rs\0 D gone.rs\0D  staged_del.rs\0";
    let parsed_status = decode_status_porcelain_v1(raw_status).unwrap();
    assert_eq!(
        parsed_status,
        vec![
            PorcelainV1Entry {
                index_status: ' ',
                worktree_status: 'M',
                kind: PorcelainV1Kind::Modified,
                path: "src/lib.rs".to_owned(),
            },
            PorcelainV1Entry {
                index_status: '?',
                worktree_status: '?',
                kind: PorcelainV1Kind::Untracked,
                path: "nested/new file.rs".to_owned(),
            },
            PorcelainV1Entry {
                index_status: ' ',
                worktree_status: 'D',
                kind: PorcelainV1Kind::Deleted,
                path: "gone.rs".to_owned(),
            },
            PorcelainV1Entry {
                index_status: 'D',
                worktree_status: ' ',
                kind: PorcelainV1Kind::Deleted,
                path: "staged_del.rs".to_owned(),
            },
        ]
    );
    assert!(decode_status_porcelain_v1(b"").unwrap().is_empty());
    assert!(decode_status_porcelain_v1(b" M no-nul").is_err());
    assert!(decode_status_porcelain_v1(b"MMxbad\0").is_err());
}

#[test]
fn ls_files_index_and_status_porcelain_v1_decode_live_repo() {
    block_on_single_thread(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let fixture = super::super::fixture::Fixture(dir.path());
        fixture.init().await;
        std::fs::write(dir.path().join("kept.txt"), "kept\n").unwrap();
        std::fs::write(dir.path().join("removed.txt"), "gone\n").unwrap();
        fixture.commit("initial").await;

        std::fs::write(dir.path().join("kept.txt"), "modified\n").unwrap();
        std::fs::remove_file(dir.path().join("removed.txt")).unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/untracked.txt"), "new\n").unwrap();

        let git = Git::new(dir.path());
        let index = git.ls_files_index().await.unwrap();
        let paths: Vec<&str> = index.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["kept.txt", "removed.txt"]);
        assert!(index.iter().all(|e| valid_oid(&e.oid) && e.stage == 0));

        let status = git.status_porcelain_v1(UntrackedFiles::All).await.unwrap();
        assert!(status
            .iter()
            .any(|e| e.path == "kept.txt" && e.kind == PorcelainV1Kind::Modified));
        assert!(status
            .iter()
            .any(|e| e.path == "removed.txt" && e.kind == PorcelainV1Kind::Deleted));
        assert!(status
            .iter()
            .any(|e| e.path == "sub/untracked.txt" && e.kind == PorcelainV1Kind::Untracked));
    });
}

#[test]
fn read_blobs_batch_reads_multiple_and_duplicate_oids_and_enforces_size_limit() {
    block_on_single_thread(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let fixture = super::super::fixture::Fixture(dir.path());
        fixture.init().await;
        std::fs::write(dir.path().join("small.txt"), b"hello\n").unwrap();
        std::fs::write(dir.path().join("binary.bin"), b"\x00\x01\xff\nworld").unwrap();
        std::fs::write(dir.path().join("copy.txt"), b"hello\n").unwrap();
        fixture.commit("seed").await;

        let git = Git::for_snapshot(dir.path());
        let head = git
            .resolve_commit(Revision::parse("HEAD").unwrap())
            .await
            .unwrap();
        let entries = git.tree_entries(&head).await.unwrap();
        let by_path: std::collections::BTreeMap<&str, &str> = entries
            .iter()
            .map(|e| (e.path.as_str(), e.object.as_str()))
            .collect();
        let small_oid = by_path["small.txt"];
        let copy_oid = by_path["copy.txt"];
        let bin_oid = by_path["binary.bin"];
        assert_eq!(small_oid, copy_oid);

        // Empty input returns empty map without error.
        assert!(git.read_blobs_batch(&[], 1024).await.unwrap().is_empty());

        // Normal multi-blob read with duplicate OIDs.
        let blobs = git
            .read_blobs_batch(&[small_oid, bin_oid, copy_oid, small_oid], 1024)
            .await
            .unwrap();
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[small_oid], b"hello\n");
        assert_eq!(blobs[bin_oid], b"\x00\x01\xff\nworld");

        // Rejects blobs exceeding max_blob_bytes before allocation.
        let too_large = git
            .read_blobs_batch(&[small_oid, bin_oid], 6)
            .await
            .unwrap_err();
        assert!(
            matches!(
                too_large,
                GitError::BlobTooLarge {
                    ref object,
                    size: 9,
                    limit: 6,
                } if object == bin_oid
            ),
            "expected BlobTooLarge for binary.bin (9 > 6), got {too_large:?}"
        );

        // Rejects invalid OIDs before spawning.
        assert!(matches!(
            git.read_blobs_batch(&["--help"], 1024).await,
            Err(GitError::InvalidRevision)
        ));

        // Missing object in a valid repo maps to InvalidOutput.
        let missing_oid = "f".repeat(40);
        assert!(matches!(
            git.read_blobs_batch(&[&missing_oid], 1024).await,
            Err(GitError::InvalidOutput)
        ));
    });
}

#[test]
fn read_blobs_batch_classifies_nonzero_exit_and_precancellation() {
    block_on_single_thread(async {
        let non_repo = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let oid = "a".repeat(40);

        // Pre-cancelled token returns Run error without spawning.
        let token = CancellationToken::new();
        token.cancel();
        let cancelled = Git::for_snapshot(non_repo.path())
            .with_cancellation(token)
            .read_blobs_batch(&[&oid], 1024)
            .await
            .unwrap_err();
        assert!(
            matches!(cancelled, GitError::Run(_)),
            "expected GitError::Run on pre-cancelled batch, got {cancelled:?}"
        );
        assert!(cancelled.to_string().contains("cancelled"));

        // Non-repo exits non-zero -> GitError::Exit with stderr detail.
        let exit_err = Git::for_snapshot(non_repo.path())
            .read_blobs_batch(&[&oid], 1024)
            .await
            .unwrap_err();
        assert!(
            matches!(
                exit_err,
                GitError::Exit {
                    detail: Some(_),
                    ..
                }
            ),
            "expected GitError::Exit on non-repo batch, got {exit_err:?}"
        );
        assert!(
            exit_err
                .to_string()
                .to_ascii_lowercase()
                .contains("not a git repository"),
            "expected Git stderr in batch Exit error, got: {exit_err}"
        );
    });
}

#[test]
fn cat_file_batch_drop_terminates_live_process_without_orphan() {
    block_on_single_thread(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let fixture = super::super::fixture::Fixture(dir.path());
        fixture.init().await;
        std::fs::write(dir.path().join("a.txt"), b"alpha\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"beta\n").unwrap();
        fixture.commit("seed").await;

        let git = Git::for_snapshot(dir.path());
        let head = git
            .resolve_commit(Revision::parse("HEAD").unwrap())
            .await
            .unwrap();
        let entries = git.tree_entries(&head).await.unwrap();
        let first_oid = entries[0].object.clone();

        let pid = {
            let mut batch = git.open_cat_file_batch().await.expect("open batch");
            let pid = batch.pid().expect("live git cat-file pid");
            let content = batch.read_blob(&first_oid, 1024).await.expect("read blob");
            assert!(!content.is_empty());
            // `git cat-file --batch` is still alive waiting for the next OID.
            assert!(
                crate::platform::process::inspect::is_alive(pid),
                "expected git cat-file pid={pid} to be alive before drop"
            );
            pid
            // Drop `batch` without calling `finish()` — OwnedChildGuard kills it.
        };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while crate::platform::process::inspect::is_alive(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "git cat-file pid={pid} leaked after CatFileBatch drop"
            );
            kernal_api::rt::tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    });
}

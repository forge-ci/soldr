//! RED -> GREEN regression tests for cross-worktree Dylint library store
//! mtime cache poisoning (soldr#5642).

use super::*;
use crate::dylint_library_store::{
    link_libraries_dir, prepare_nested_library_build, seed, share_library_build,
};

fn write_lint_crate(root: &Path, pkg_name: &str, lib_name: Option<&str>, body: &str, mtime: i64) {
    let src_dir = root.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let lib_section = match lib_name {
        Some(name) => format!("[lib]\nname = {name:?}\ncrate-type = [\"cdylib\"]\n"),
        None => "[lib]\ncrate-type = [\"cdylib\"]\n".to_string(),
    };
    let manifest = format!(
        "[package]\nname = {pkg_name:?}\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         {lib_section}\n[workspace]\n"
    );
    let manifest_path = root.join("Cargo.toml");
    let lib_rs = src_dir.join("lib.rs");
    std::fs::write(&manifest_path, manifest).unwrap();
    std::fs::write(&lib_rs, body).unwrap();
    let ts = kernal_api::fs::FileTime::from_unix_time(mtime, 0);
    kernal_api::fs::set_file_mtime(&manifest_path, ts).unwrap();
    kernal_api::fs::set_file_mtime(&lib_rs, ts).unwrap();
}

fn populate_fake_compiled_outputs(
    target_dir: &Path,
    pkg_name: &str,
    lib_name: &str,
    payload: &[u8],
    mtime: i64,
) {
    let release = target_dir.join("release");
    let build_fp = release.join(format!("build/{pkg_name}/125b420f9529384f/fingerprint"));
    let build_out = release.join(format!("build/{pkg_name}/125b420f9529384f/out"));
    let legacy_fp = release.join(format!(".fingerprint/{pkg_name}-125b420f9529384f"));
    let deps_dir = release.join("deps");
    let dep_build_fp = release.join("build/clippy_utils/abcdef0123456789/fingerprint");
    let dep_legacy_fp = release.join(".fingerprint/clippy_utils-abcdef0123456789");

    for dir in [
        &build_fp,
        &build_out,
        &legacy_fp,
        &deps_dir,
        &dep_build_fp,
        &dep_legacy_fp,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let valid_cdylib = soldr_core::test_util::synthetic_elf_cdylib(true, payload);
    let ts = kernal_api::fs::FileTime::from_unix_time(mtime, 0);
    let cdylib_files = [
        release.join(format!("lib{lib_name}.so")),
        release.join(format!(
            "lib{lib_name}@nightly-2026-11-13-x86_64-unknown-linux-gnu.so"
        )),
        build_out.join(format!("lib{lib_name}.so")),
        deps_dir.join(format!("lib{lib_name}-125b420f9529384f.so")),
    ];
    for file in &cdylib_files {
        std::fs::write(file, &valid_cdylib).unwrap();
        kernal_api::fs::set_file_mtime(file, ts).unwrap();
    }
    let meta_files = [
        release.join(format!("lib{lib_name}.d")),
        build_fp.join("invoked.timestamp"),
        build_fp.join(format!("lib-{lib_name}")),
        build_fp.join(format!("lib-{lib_name}.json")),
        build_fp.join(format!("dep-lib-{lib_name}")),
        legacy_fp.join("invoked.timestamp"),
        legacy_fp.join(format!("lib-{lib_name}")),
    ];
    for file in &meta_files {
        std::fs::write(file, payload).unwrap();
        kernal_api::fs::set_file_mtime(file, ts).unwrap();
    }

    let dep_files = [
        dep_build_fp.join("lib-clippy_utils"),
        dep_legacy_fp.join("lib-clippy_utils"),
        deps_dir.join("libclippy_utils-abcdef0123456789.rlib"),
    ];
    for file in &dep_files {
        std::fs::write(file, b"warm-dep").unwrap();
        kernal_api::fs::set_file_mtime(file, ts).unwrap();
    }
}

fn nested_build_args(lint_dir: &Path, target_dir: &Path, variant: &str) -> Vec<String> {
    vec![
        "build".to_string(),
        "--release".to_string(),
        "--manifest-path".to_string(),
        lint_dir.join("Cargo.toml").to_string_lossy().into_owned(),
        "--target-dir".to_string(),
        target_dir
            .join("dylint/libraries")
            .join(variant)
            .to_string_lossy()
            .into_owned(),
    ]
}

/// soldr#5642: Worktree A edits lint sources and compiles later (mtime 2000);
/// Worktree B has different lint sources with older checkout mtimes (mtime 1000).
/// Reconciling Worktree B must invalidate A's stale crate fingerprints and `.so`
/// outputs across both build-dir and legacy layouts while keeping dependency
/// artifacts 100% intact.
#[test]
fn divergent_worktree_with_older_mtime_invalidates_stale_so_and_fingerprints_while_preserving_deps()
{
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-f26eb8b7088c924d");

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    let wt_c = tmp.path().join("wt-c");
    let lint_a = wt_a.join("dylints/soldr_dylints");
    let lint_b = wt_b.join("dylints/soldr_dylints");
    let lint_c = wt_c.join("dylints/soldr_dylints");

    write_lint_crate(&lint_a, "soldr_dylints", None, "// worktree A\n", 2_000);
    write_lint_crate(&lint_b, "soldr_dylints", None, "// worktree B\n", 1_000);
    write_lint_crate(&lint_c, "soldr_dylints", None, "// worktree A\n", 1_500);

    let target_a = wt_a.join("target");
    let target_b = wt_b.join("target");
    let target_c = wt_c.join("target");
    if link_libraries_dir(&target_a, &store).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }
    link_libraries_dir(&target_b, &store).unwrap();
    link_libraries_dir(&target_c, &store).unwrap();
    let lock = gc::lock_key(&store).unwrap();
    seed::record_libraries(&store, &[PathBuf::from("dylints/soldr_dylints")], &lock).unwrap();
    drop(lock);

    // Worktree A builds and commits its post-build freshness stamp after outputs land.
    let args_a = nested_build_args(&lint_a, &target_a, "soldr_dylints-1111111111111111");
    let (rewritten_a, guard_a) = prepare_nested_library_build(&paths, &args_a, true)
        .expect("worktree A variant must alias to canonical dir");
    let canonical_dir = PathBuf::from(&rewritten_a[5]);
    populate_fake_compiled_outputs(
        &canonical_dir,
        "soldr_dylints",
        "soldr_dylints",
        b"wt-a",
        2_000,
    );
    assert_eq!(
        guard_a.commit_freshness_stamps(),
        1,
        "post-build stamp must succeed once cdylib is present"
    );
    drop(guard_a);

    // Worktree C has byte-identical sources to A (even with an older mtime):
    // must keep 100% cache hit without invalidating anything.
    let args_c = nested_build_args(&lint_c, &target_c, "soldr_dylints-3333333333333333");
    let (_, guard_c) = prepare_nested_library_build(&paths, &args_c, true)
        .expect("worktree C variant must alias to canonical dir");
    drop(guard_c);
    assert_eq!(
        std::fs::read(canonical_dir.join("release/libsoldr_dylints.so")).unwrap(),
        soldr_core::test_util::synthetic_elf_cdylib(true, b"wt-a"),
        "identical sibling worktree must retain warm compiled library"
    );
    assert!(
        canonical_dir
            .join("release/build/soldr_dylints/125b420f9529384f/fingerprint/invoked.timestamp")
            .is_file(),
        "identical sibling worktree must retain Cargo build-dir fingerprint"
    );

    // Worktree B has DIFFERENT sources with an OLDER mtime: must invalidate A's
    // stale fingerprints and `.so` outputs while leaving dependencies untouched.
    let args_b = nested_build_args(&lint_b, &target_b, "soldr_dylints-2222222222222222");
    let (_, guard_b) = prepare_nested_library_build(&paths, &args_b, true)
        .expect("worktree B variant must alias to canonical dir");
    drop(guard_b);

    let release = canonical_dir.join("release");
    for stale in [
        release.join("libsoldr_dylints.so"),
        release.join("libsoldr_dylints@nightly-2026-11-13-x86_64-unknown-linux-gnu.so"),
        release.join("libsoldr_dylints.d"),
        release.join("build/soldr_dylints/125b420f9529384f/fingerprint/invoked.timestamp"),
        release.join("build/soldr_dylints/125b420f9529384f/fingerprint/lib-soldr_dylints"),
        release.join("build/soldr_dylints/125b420f9529384f/out/libsoldr_dylints.so"),
        release.join(".fingerprint/soldr_dylints-125b420f9529384f/invoked.timestamp"),
        release.join("deps/libsoldr_dylints-125b420f9529384f.so"),
    ] {
        assert!(
            !stale.exists(),
            "stale artifact from worktree A must be invalidated: {}",
            stale.display()
        );
    }

    for dep in [
        release.join("build/clippy_utils/abcdef0123456789/fingerprint/lib-clippy_utils"),
        release.join(".fingerprint/clippy_utils-abcdef0123456789/lib-clippy_utils"),
        release.join("deps/libclippy_utils-abcdef0123456789.rlib"),
    ] {
        assert!(
            dep.is_file(),
            "warm dependency artifact must remain intact: {}",
            dep.display()
        );
    }
}

/// soldr#5642: `share_library_build` reconciles both canonical `<crate>/` and
/// legacy `<channel>-<triple>/` dirs (including local path dependencies) when
/// building, and never mutates outputs on `--no-build` runs.
#[test]
fn share_library_build_tracks_local_path_deps_and_respects_no_build() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));

    let setup_ws = |root: &Path, dep_body: &str, mtime: i64| {
        std::fs::create_dir_all(root.join("dylints/my-lint/src")).unwrap();
        std::fs::create_dir_all(root.join("lint-dep/src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"dylints/my-lint\", \"lint-dep\"]\nresolver = \"2\"\n\
             [workspace.metadata.dylint]\nlibraries = [{ path = \"dylints/*\" }]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("dylints/my-lint/Cargo.toml"),
            "[package]\nname = \"my-lint\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [lib]\nname = \"custom_lint\"\ncrate-type = [\"cdylib\"]\n\
             [dependencies]\nlint-dep = { path = \"../../lint-dep\" }\n",
        )
        .unwrap();
        std::fs::write(root.join("dylints/my-lint/src/lib.rs"), "// lint\n").unwrap();
        std::fs::write(
            root.join("lint-dep/Cargo.toml"),
            "[package]\nname = \"lint-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let dep_src = root.join("lint-dep/src/lib.rs");
        std::fs::write(&dep_src, dep_body).unwrap();
        kernal_api::fs::set_file_mtime(
            &dep_src,
            kernal_api::fs::FileTime::from_unix_time(mtime, 0),
        )
        .unwrap();
    };

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    setup_ws(&wt_a, "pub const V: u32 = 1;\n", 2_000);
    setup_ws(&wt_b, "pub const V: u32 = 2;\n", 1_000);

    let target_a = tmp.path().join("target-a");
    let target_b = tmp.path().join("target-b");
    let build_args = vec!["dylint".to_string(), "--all".to_string()];
    let no_build_args = vec![
        "dylint".to_string(),
        "--all".to_string(),
        "--no-build".to_string(),
    ];

    let Some(lease_a) = share_library_build(&paths, &wt_a, Some(&target_a), "nightly", &build_args)
    else {
        return; // host cannot create directory links
    };
    let store = lease_a.store().to_path_buf();
    let canonical_dir = store.join("my-lint");
    let legacy_dir = store.join(format!("nightly-{}", crate::pyo3_detect::host_triple()));
    populate_fake_compiled_outputs(&canonical_dir, "my-lint", "custom_lint", b"wt-a", 2_000);
    populate_fake_compiled_outputs(&legacy_dir, "my-lint", "custom_lint", b"wt-a", 2_000);
    drop(lease_a);

    // Re-running A records digests for the now-existing directories.
    let lease_a2 =
        share_library_build(&paths, &wt_a, Some(&target_a), "nightly", &build_args).unwrap();
    drop(lease_a2);
    // Re-populate after initial adoption of pre-digest artifacts.
    populate_fake_compiled_outputs(&canonical_dir, "my-lint", "custom_lint", b"wt-a", 2_000);
    populate_fake_compiled_outputs(&legacy_dir, "my-lint", "custom_lint", b"wt-a", 2_000);

    // `--no-build` on B must never delete outputs.
    let lease_b_nobuild =
        share_library_build(&paths, &wt_b, Some(&target_b), "nightly", &no_build_args).unwrap();
    assert!(canonical_dir.join("release/libcustom_lint.so").is_file());
    assert!(legacy_dir.join("release/libcustom_lint.so").is_file());
    drop(lease_b_nobuild);

    // Normal build on B detects `lint-dep/src/lib.rs` content change and
    // invalidates both canonical and legacy target dirs.
    let lease_b =
        share_library_build(&paths, &wt_b, Some(&target_b), "nightly", &build_args).unwrap();
    assert!(!canonical_dir.join("release/libcustom_lint.so").exists());
    assert!(!legacy_dir.join("release/libcustom_lint.so").exists());
    assert!(
        canonical_dir
            .join("release/deps/libclippy_utils-abcdef0123456789.rlib")
            .is_file(),
        "unrelated deps must stay intact"
    );
    drop(lease_b);
}

/// Security regression: invalidation must never follow symlinks inside
/// `<target_dir>/release/{build,.fingerprint,deps}` to delete external files.
#[test]
fn invalidation_never_follows_symlinks_into_external_dirs() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let external = tmp.path().join("external-keep");
    std::fs::create_dir_all(&external).unwrap();
    let sentinel = external.join("invoked.timestamp");
    std::fs::write(&sentinel, b"must-survive").unwrap();

    let lint_dir = tmp.path().join("dylints/safe_lint");
    write_lint_crate(&lint_dir, "safe_lint", None, "// v2\n", 1_000);

    let target_dir = tmp.path().join("store/safe_lint");
    let build_unit = target_dir.join("release/build/safe_lint/1111111111111111");
    let legacy_fp_root = target_dir.join("release/.fingerprint");
    std::fs::create_dir_all(&build_unit).unwrap();
    std::fs::create_dir_all(&legacy_fp_root).unwrap();
    if crate::platform::fs::links::create(
        &external.to_string_lossy(),
        &build_unit.join("fingerprint"),
        true,
    )
    .is_err()
    {
        return; // host cannot create directory links
    }
    crate::platform::fs::links::create(
        &external.to_string_lossy(),
        &legacy_fp_root.join("safe_lint-1111111111111111"),
        true,
    )
    .unwrap();

    let args = vec![
        "build".to_string(),
        "--manifest-path".to_string(),
        lint_dir.join("Cargo.toml").to_string_lossy().into_owned(),
    ];
    let lock = gc::lock_key(&target_dir).unwrap();
    let (outcome, stamp) =
        reconcile_nested_build(&target_dir, &args, StoreWriteProof::Exclusive(&lock));
    assert_eq!(outcome, ReconcileOutcome::Invalidated);
    assert!(stamp.is_some());
    assert!(
        sentinel.is_file(),
        "external file behind symlinked fingerprint dir must never be deleted"
    );
}

/// End-to-end real Cargo RED -> GREEN test (soldr#5642):
/// Worktree A compiles a real cdylib embedding `SOLDR_WT_A_SENTINEL` at `T_now`.
/// Worktree B has a different `src/lib.rs` embedding `SOLDR_WT_B_SENTINEL` with
/// an mtime 1 hour OLDER than A's build. Without source-digest reconciliation,
/// Cargo reuses A's `.so`; with reconciliation, Cargo recompiles B's `.so`.
#[test]
fn real_cargo_build_rebuilds_when_older_worktree_replaces_newer_sibling() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let Ok(cargo) = crate::binaries::resolve_toolchain_binary("cargo") else {
        return;
    };
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-aaaaaaaaaaaaaaaa");

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    let lint_a = wt_a.join("dylints/tiny_lint");
    let lint_b = wt_b.join("dylints/tiny_lint");

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let body_a = "#[no_mangle]\npub extern \"C\" fn dylint_version() -> *const u8 { b\"0.1.0\\0\".as_ptr() }\n#[no_mangle]\npub static MARKER: &[u8] = b\"SOLDR_WT_A_SENTINEL_5642\";\n";
    let body_b = "#[no_mangle]\npub extern \"C\" fn dylint_version() -> *const u8 { b\"0.1.0\\0\".as_ptr() }\n#[no_mangle]\npub static MARKER: &[u8] = b\"SOLDR_WT_B_SENTINEL_5642\";\n";
    write_lint_crate(&lint_a, "tiny_lint", None, body_a, now_secs);
    write_lint_crate(&lint_b, "tiny_lint", None, body_b, now_secs - 3_600);

    let target_a = wt_a.join("target");
    let target_b = wt_b.join("target");
    if link_libraries_dir(&target_a, &store).is_err() {
        return; // host cannot create directory links
    }
    link_libraries_dir(&target_b, &store).unwrap();
    let lock = gc::lock_key(&store).unwrap();
    seed::record_libraries(&store, &[PathBuf::from("dylints/tiny_lint")], &lock).unwrap();
    drop(lock);

    let run_cargo = |manifest: &Path, target_dir: &str| {
        let mut cmd = crate::core::ManagedCommand::new(&cargo, crate::core::ChildEnvPolicy::Probe)
            .into_command();
        cmd.args([
            "build",
            "--release",
            "--manifest-path",
            &manifest.to_string_lossy(),
            "--target-dir",
            target_dir,
        ]);
        let out = crate::core::command_output_with_timeout(&mut cmd, "tiny_lint test build")
            .expect("cargo build must run");
        assert!(
            out.status.success(),
            "cargo build failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // 1. Worktree A builds first and stamps freshness post-build.
    let args_a = nested_build_args(&lint_a, &target_a, "tiny_lint-1111111111111111");
    let (rewritten_a, guard_a) = prepare_nested_library_build(&paths, &args_a, true).unwrap();
    run_cargo(&lint_a.join("Cargo.toml"), &rewritten_a[5]);
    assert_eq!(guard_a.commit_freshness_stamps(), 1);
    drop(guard_a);

    let cdylib_path = PathBuf::from(&rewritten_a[5]).join("release").join(format!(
        "{}tiny_lint{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    let bytes_a = std::fs::read(&cdylib_path).unwrap();
    assert!(
        bytes_a
            .windows(b"SOLDR_WT_A_SENTINEL_5642".len())
            .any(|w| w == b"SOLDR_WT_A_SENTINEL_5642"),
        "worktree A build must contain A sentinel"
    );

    // 2. Worktree B (older mtime!) builds into the same aliased canonical dir.
    let args_b = nested_build_args(&lint_b, &target_b, "tiny_lint-2222222222222222");
    let (rewritten_b, guard_b) = prepare_nested_library_build(&paths, &args_b, true).unwrap();
    assert_eq!(rewritten_b[5], rewritten_a[5]);
    run_cargo(&lint_b.join("Cargo.toml"), &rewritten_b[5]);
    assert_eq!(guard_b.commit_freshness_stamps(), 1);
    drop(guard_b);

    let bytes_b = std::fs::read(&cdylib_path).unwrap();
    assert!(
        bytes_b
            .windows(b"SOLDR_WT_B_SENTINEL_5642".len())
            .any(|w| w == b"SOLDR_WT_B_SENTINEL_5642"),
        "worktree B build must contain B sentinel (must not reuse stale A cdylib)"
    );
    assert!(
        !bytes_b
            .windows(b"SOLDR_WT_A_SENTINEL_5642".len())
            .any(|w| w == b"SOLDR_WT_A_SENTINEL_5642"),
        "worktree B build must not retain worktree A sentinel"
    );
}

/// soldr#5667 (DY-01): `reconcile_target_dir` must NOT write
/// `.soldr-source-digest-<pkg>` pre-build. A failed/aborted build leaves no
/// marker, so the next run never observes a false `ReconcileOutcome::Fresh`,
/// and `commit_if_artifact_present` refuses to stamp until a compiled cdylib
/// exists on disk.
#[test]
fn failed_or_aborted_build_never_leaves_false_fresh_digest_marker() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let lint_dir = tmp.path().join("dylints/abort_lint");
    write_lint_crate(&lint_dir, "abort_lint", None, "// v1\n", 1_000);

    let target_dir = tmp.path().join("store/abort_lint");
    std::fs::create_dir_all(&target_dir).unwrap();
    let marker = target_dir.join(".soldr-source-digest-abort_lint");
    let args = vec![
        "build".to_string(),
        "--release".to_string(),
        "--manifest-path".to_string(),
        lint_dir.join("Cargo.toml").to_string_lossy().into_owned(),
    ];

    let lock = gc::lock_key(&target_dir).unwrap();
    let proof = StoreWriteProof::Exclusive(&lock);
    let witness = BuildSucceededWitness::for_test();

    // Pre-build reconcile invalidates and must NOT stamp the digest marker.
    let (outcome_1, stamp_1) = reconcile_nested_build(&target_dir, &args, proof);
    assert_eq!(outcome_1, ReconcileOutcome::Invalidated);
    let stamp_1 = stamp_1.expect("invalidated reconcile must return a pending post-build stamp");
    assert!(
        !marker.exists(),
        "digest marker must not be written before Cargo succeeds"
    );

    // Simulate an aborted/failed build: marker is still absent, and calling
    // commit without any built `.so`/`.dylib`/`.dll` must refuse to stamp.
    assert!(
        !stamp_1.commit_with_proof(&witness, proof),
        "must not stamp digest when no compiled cdylib artifact exists"
    );
    assert!(!marker.exists());

    // Subsequent reconcile after aborted build must still trigger Invalidated
    // (never a false Fresh).
    let (outcome_2, stamp_2) = reconcile_nested_build(&target_dir, &args, proof);
    assert_eq!(outcome_2, ReconcileOutcome::Invalidated);
    let stamp_2 = stamp_2.expect("subsequent reconcile after failed build must stay pending");

    // Once Cargo produces the cdylib, post-build stamp succeeds and the next
    // reconcile reports Fresh.
    populate_fake_compiled_outputs(&target_dir, "abort_lint", "abort_lint", b"v1", 2_000);
    assert!(
        stamp_2.commit_with_proof(&witness, proof),
        "post-build stamp must succeed when compiled cdylib is present"
    );
    assert!(marker.is_file());

    let (outcome_3, stamp_3) = reconcile_nested_build(&target_dir, &args, proof);
    assert_eq!(outcome_3, ReconcileOutcome::Fresh);
    assert!(stamp_3.is_none());

    // If the compiled cdylib is deleted while the marker remains, reconcile
    // must still detect the missing artifact and refuse Fresh.
    std::fs::remove_file(target_dir.join("release/libabort_lint.so")).unwrap();
    std::fs::remove_file(
        target_dir.join("release/libabort_lint@nightly-2026-11-13-x86_64-unknown-linux-gnu.so"),
    )
    .unwrap();
    let (outcome_4, stamp_4) = reconcile_nested_build(&target_dir, &args, proof);
    assert_eq!(outcome_4, ReconcileOutcome::Invalidated);
    assert!(stamp_4.is_some());
    assert!(!marker.exists());
}

/// soldr#5667 (DY-01): `prepare_nested_library_build` acquires the per-store
/// lock (`gc::lock_key(&store)`) around aliasing + `reconcile_nested_build` +
/// the Cargo build so a concurrent worktree blocks until the build guard drops
/// instead of unlinking `fingerprint/*` or `.so` outputs mid-compile.
#[test]
fn nested_library_build_holds_per_store_lock_across_reconcile_and_build() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);
    let _clear_handoff = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintLibraryHandoff);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-bbbbbbbbbbbbbbbb");

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    let lint_a = wt_a.join("dylints/lock_lint");
    let lint_b = wt_b.join("dylints/lock_lint");
    write_lint_crate(&lint_a, "lock_lint", None, "// wt A\n", 1_000);
    write_lint_crate(&lint_b, "lock_lint", None, "// wt B\n", 1_000);

    let target_a = wt_a.join("target");
    let target_b = wt_b.join("target");
    if link_libraries_dir(&target_a, &store).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }
    link_libraries_dir(&target_b, &store).unwrap();
    let lock = gc::lock_key(&store).unwrap();
    seed::record_libraries(&store, &[PathBuf::from("dylints/lock_lint")], &lock).unwrap();
    drop(lock);

    let args_a = nested_build_args(&lint_a, &target_a, "lock_lint-1111111111111111");
    let args_b = nested_build_args(&lint_b, &target_b, "lock_lint-2222222222222222");

    let (rewritten_a, guard_a) = prepare_nested_library_build(&paths, &args_a, true)
        .expect("worktree A must acquire per-store lock");
    let canonical_dir = PathBuf::from(&rewritten_a[5]);
    populate_fake_compiled_outputs(&canonical_dir, "lock_lint", "lock_lint", b"wt-a", 2_000);

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let paths_b = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let waiter = std::thread::spawn(move || {
        ready_tx.send(()).unwrap();
        let started = std::time::Instant::now();
        let (_, guard_b) = prepare_nested_library_build(&paths_b, &args_b, true)
            .expect("worktree B must proceed after worktree A drops lock");
        drop(guard_b);
        started.elapsed()
    });

    ready_rx.recv().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(250));
    assert!(
        !waiter.is_finished(),
        "concurrent nested build must wait for per-store lock while guard_a is held"
    );
    assert!(
        canonical_dir.join("release/liblock_lint.so").is_file(),
        "sibling worktree must not unlink outputs while worktree A holds build lock"
    );

    assert_eq!(guard_a.commit_freshness_stamps(), 1);
    drop(guard_a);

    let waited = waiter.join().unwrap();
    assert!(
        waited >= std::time::Duration::from_millis(150),
        "contender waited only {waited:?}"
    );
    // Once worktree B acquired the lock after A dropped it, B invalidated A's
    // divergent outputs cleanly.
    assert!(!canonical_dir.join("release/liblock_lint.so").exists());
}

/// soldr#5656 RED -> GREEN: a 16 KB symbol-less stub dylib (valid Mach-O / ELF
/// with no `dylint_version` export) or an empty `.so` must NEVER satisfy
/// `commit_if_artifact_present` or `ReconcileOutcome::Fresh`.
#[test]
fn symbol_less_stub_dylib_is_rejected_by_freshness_reconcile_and_never_stamped() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let lint_dir = tmp.path().join("dylints/stub_lint");
    write_lint_crate(&lint_dir, "stub_lint", None, "// v1\n", 1_000);

    let target_dir = tmp.path().join("store/stub_lint");
    let release_dir = target_dir.join("release");
    std::fs::create_dir_all(&release_dir).unwrap();
    let args = vec![
        "build".to_string(),
        "--release".to_string(),
        "--manifest-path".to_string(),
        lint_dir.join("Cargo.toml").to_string_lossy().into_owned(),
    ];

    let lock = gc::lock_key(&target_dir).unwrap();
    let proof = StoreWriteProof::Exclusive(&lock);
    let witness = BuildSucceededWitness::for_test();

    let (outcome_1, stamp_1) = reconcile_nested_build(&target_dir, &args, proof);
    assert_eq!(outcome_1, ReconcileOutcome::Invalidated);
    let stamp_1 = stamp_1.expect("pending stamp");

    // Drop a 16 KB symbol-less Mach-O stub dylib (the exact #5656 symptom).
    let stub = soldr_core::test_util::synthetic_macho_cdylib(false, &vec![0u8; 16 * 1024]);
    let stub_path = release_dir.join("libstub_lint@nightly-2026-11-13-aarch64-apple-darwin.dylib");
    std::fs::write(&stub_path, &stub).unwrap();
    assert!(
        !stamp_1.commit_with_proof(&witness, proof),
        "soldr#5656: symbol-less stub dylib must never be stamped fresh"
    );

    // Even if a pre-existing digest marker matches the source, reconcile must
    // invalidate the stub dylib instead of treating it as Fresh.
    let marker = target_dir.join(".soldr-source-digest-stub_lint");
    std::fs::write(&marker, &stamp_1.digest).unwrap();
    let (outcome_2, stamp_2) = reconcile_nested_build(&target_dir, &args, proof);
    assert_eq!(
        outcome_2,
        ReconcileOutcome::Invalidated,
        "soldr#5656: stub dylib with matching digest marker must still invalidate"
    );
    assert!(!stub_path.exists(), "stale stub dylib must be scrubbed");
    assert!(!marker.exists());

    // Replacing with a valid cdylib exporting `dylint_version` allows stamping
    // and produces `Fresh` on the next reconcile.
    let valid = soldr_core::test_util::synthetic_macho_cdylib(true, b"valid");
    std::fs::write(&stub_path, &valid).unwrap();
    assert!(stamp_2.unwrap().commit_with_proof(&witness, proof));
    let (outcome_3, stamp_3) = reconcile_nested_build(&target_dir, &args, proof);
    assert_eq!(outcome_3, ReconcileOutcome::Fresh);
    assert!(stamp_3.is_none());
}

/// LINT-06 (soldr#5767): non-aliased and legacy `<store>/<channel>-<host>`
/// target dirs must commit `.soldr-source-digest-<pkg>` after a successful
/// build so repeat runs observe `ReconcileOutcome::Fresh` instead of deleting
/// the compiled `.so` on every run, and `share_library_build` must retain
/// multi-repo store dirs (>= 8 active repos) instead of thrashing at `keep=4`.
#[test]
fn lint_06_legacy_and_unaliased_store_dirs_stamp_freshness_and_multi_repo_gc_keeps_active_stores() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));

    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("dylints/legacy_lint/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"dylints/legacy_lint\"]\nresolver = \"2\"\n\
         [workspace.metadata.dylint]\nlibraries = [{ path = \"dylints/*\" }]\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("dylints/legacy_lint/Cargo.toml"),
        "[package]\nname = \"legacy_lint\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [lib]\ncrate-type = [\"cdylib\"]\n",
    )
    .unwrap();
    std::fs::write(ws.join("dylints/legacy_lint/src/lib.rs"), "// v1\n").unwrap();

    // Seed 8 older unlinked sibling repo stores (multi-repo workstation).
    let store_root = paths.root.join("dylint/libraries");
    std::fs::create_dir_all(&store_root).unwrap();
    let mut sibling_stores = Vec::new();
    for i in 0..8i64 {
        let sib = store_root.join(format!(
            "nightly-2026-11-13-x86_64-unknown-linux-gnu-000000000000000{i}"
        ));
        std::fs::create_dir_all(sib.join(".soldr-links")).unwrap();
        std::fs::write(sib.join(".last-used"), []).unwrap();
        kernal_api::fs::set_file_mtime(
            &sib.join(".last-used"),
            kernal_api::fs::FileTime::from_unix_time(100 + i, 0),
        )
        .unwrap();
        sibling_stores.push(sib);
    }

    let target = tmp.path().join("target");
    let build_args = vec!["dylint".to_string(), "--all".to_string()];
    let Some(mut lease_1) = share_library_build(
        &paths,
        &ws,
        Some(&target),
        "nightly-2026-11-13",
        &build_args,
    ) else {
        return;
    };
    let store = lease_1.store().to_path_buf();
    let legacy_dir = store.join(format!(
        "nightly-2026-11-13-{}",
        crate::pyo3_detect::host_triple()
    ));
    populate_fake_compiled_outputs(&legacy_dir, "legacy_lint", "legacy_lint", b"v1-so", 2_000);
    // ADV5-05: explicit BuildSucceededWitness commits `.soldr-source-digest-legacy_lint`
    // (dropping the lease without a witness must NOT stamp).
    let witness = BuildSucceededWitness::for_test();
    assert!(lease_1.commit_freshness(&witness) >= 1);
    drop(lease_1);

    assert!(
        legacy_dir
            .join(".soldr-source-digest-legacy_lint")
            .is_file(),
        "legacy store dir must receive .soldr-source-digest-legacy_lint after build"
    );

    // Repeat run must see Fresh and keep the prebuilt `.so` untouched!
    let lease_2 = share_library_build(
        &paths,
        &ws,
        Some(&target),
        "nightly-2026-11-13",
        &build_args,
    )
    .unwrap();
    assert!(
        legacy_dir.join("release/liblegacy_lint.so").is_file(),
        "repeat run on stamped legacy store dir must stay Fresh with zero deletions"
    );
    drop(lease_2);

    // All 8 sibling repo stores must survive opportunistic GC (default keep >= 12).
    let survivors = sibling_stores.iter().filter(|p| p.is_dir()).count();
    assert_eq!(
        survivors, 8,
        "multi-repo workstation must retain 8 sibling repo stores (got {survivors})"
    );
}

/// LINT-04 + LINT-06 (soldr#5767): multiple lint libraries sharing one
/// `<store>/shared` target directory maintain independent per-crate
/// `.soldr-source-digest-<pkg>` stamps; invalidating one library leaves sibling
/// libraries' `.so` outputs, digest stamps, and shared deps untouched, and
/// non-aliased legacy nested builds also commit freshness stamps.
#[test]
fn lint_04_and_06_shared_target_dir_isolates_per_crate_freshness_and_stamps_non_aliased_builds() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);
    let _clear_handoff = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintLibraryHandoff);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-cccccccccccccccc");

    let wt = tmp.path().join("wt");
    let lint_a = wt.join("dylints/lint_alpha");
    let lint_b = wt.join("dylints/lint_beta");
    write_lint_crate(&lint_a, "lint_alpha", None, "// alpha v1\n", 1_000);
    write_lint_crate(&lint_b, "lint_beta", None, "// beta v1\n", 1_000);

    let target = wt.join("target");
    if link_libraries_dir(&target, &store).is_err() {
        return;
    }
    let lock = gc::lock_key(&store).unwrap();
    seed::record_libraries(
        &store,
        &[
            PathBuf::from("dylints/lint_alpha"),
            PathBuf::from("dylints/lint_beta"),
        ],
        &lock,
    )
    .unwrap();
    drop(lock);

    // Both libraries alias to `<store>/shared` and stamp independent digests.
    let args_a = nested_build_args(&lint_a, &target, "lint_alpha-1111111111111111");
    let (rewritten_a, guard_a) = prepare_nested_library_build(&paths, &args_a, true).unwrap();
    let shared_dir = PathBuf::from(&rewritten_a[5]);
    assert_eq!(shared_dir.file_name().unwrap(), "shared");
    populate_fake_compiled_outputs(&shared_dir, "lint_alpha", "lint_alpha", b"alpha-v1", 2_000);
    assert_eq!(guard_a.commit_freshness_stamps(), 1);
    drop(guard_a);

    let args_b = nested_build_args(&lint_b, &target, "lint_beta-2222222222222222");
    let (rewritten_b, guard_b) = prepare_nested_library_build(&paths, &args_b, true).unwrap();
    assert_eq!(PathBuf::from(&rewritten_b[5]), shared_dir);
    populate_fake_compiled_outputs(&shared_dir, "lint_beta", "lint_beta", b"beta-v1", 2_000);
    assert_eq!(guard_b.commit_freshness_stamps(), 1);
    drop(guard_b);

    // Editing lint_alpha invalidates ONLY lint_alpha, leaving lint_beta and shared deps intact.
    write_lint_crate(&lint_a, "lint_alpha", None, "// alpha v2\n", 1_500);
    let (_, guard_a2) = prepare_nested_library_build(&paths, &args_a, true).unwrap();
    assert!(!shared_dir.join("release/liblint_alpha.so").exists());
    assert!(shared_dir.join("release/liblint_beta.so").is_file());
    assert!(shared_dir.join(".soldr-source-digest-lint_beta").is_file());
    assert!(shared_dir
        .join("release/deps/libclippy_utils-abcdef0123456789.rlib")
        .is_file());
    drop(guard_a2);

    // Non-aliased legacy nested build (`<store>/nightly-2026-11-13-x86_64-unknown-linux-gnu`)
    // also yields a pending freshness stamp and commits it post-build.
    let legacy_args = vec![
        "build".into(),
        "--release".into(),
        "--manifest-path".into(),
        lint_b.join("Cargo.toml").to_string_lossy().into_owned(),
        "--target-dir".into(),
        target
            .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu")
            .to_string_lossy()
            .into_owned(),
    ];
    let (rewritten_legacy, guard_legacy) =
        prepare_nested_library_build(&paths, &legacy_args, true).unwrap();
    let legacy_dir = PathBuf::from(&rewritten_legacy[5]);
    populate_fake_compiled_outputs(&legacy_dir, "lint_beta", "lint_beta", b"beta-legacy", 2_000);
    assert_eq!(guard_legacy.commit_freshness_stamps(), 1);
    assert!(legacy_dir.join(".soldr-source-digest-lint_beta").is_file());
    drop(guard_legacy);
}

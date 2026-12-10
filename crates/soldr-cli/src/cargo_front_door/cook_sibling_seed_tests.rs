use super::*;
use std::time::UNIX_EPOCH;

fn write_with_mtime(path: &Path, bytes: &[u8], secs: u64, nanos: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
    let st = UNIX_EPOCH + Duration::new(secs, nanos);
    let ft = zccache::core::mtime::FileTime::from_system_time(st);
    zccache::core::mtime::stamp_mtime(path, ft).unwrap();
}

fn add_rejected_units(
    deps: &Path,
    fp: &Path,
    sibling_ws: &Path,
    first_party_src: &Path,
    reg_src: &Path,
) {
    // 3. First-party workspace unit (older mtime): my_app-ccc333 -> MUST SKIP
    let app_rlib = deps.join("libmy_app-ccc333.rlib");
    let app_d = deps.join("libmy_app-ccc333.d");
    write_with_mtime(&app_rlib, b"RLIB_FIRST_PARTY", 1_700_000_050, 0);
    write_with_mtime(
        &app_d,
        format!("{}: {}\n", app_rlib.display(), first_party_src.display()).as_bytes(),
        1_700_000_050,
        0,
    );
    write_with_mtime(
        &fp.join("my_app-ccc333/lib-my_app"),
        b"{}",
        1_700_000_050,
        0,
    );

    // 4. Poisoned registry unit containing sibling checkout path in bytes -> MUST SKIP
    let poison_rlib = deps.join("libpoison-ddd444.rlib");
    let poison_d = deps.join("libpoison-ddd444.d");
    write_with_mtime(
        &poison_rlib,
        format!("EMBEDDED_PATH={}", sibling_ws.display()).as_bytes(),
        1_700_000_103,
        0,
    );
    write_with_mtime(
        &poison_d,
        format!("{}: {}\n", poison_rlib.display(), reg_src.display()).as_bytes(),
        1_700_000_103,
        0,
    );
    write_with_mtime(
        &fp.join("poison-ddd444/lib-poison"),
        b"{}",
        1_700_000_103,
        0,
    );
}

fn build_synthetic_sibling(root: &Path, cargo_home: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let sibling_ws = root.join("wt-sibling");
    let sibling_target = sibling_ws.join("target");
    let dest_ws = root.join("wt-fresh");
    let dest_target = dest_ws.join("target");
    fs::create_dir_all(&sibling_ws).unwrap();
    fs::create_dir_all(&dest_ws).unwrap();

    let reg_src = cargo_home.join("registry/src/index.crates.io-abc/serde-1.0.200/src/lib.rs");
    let git_src = cargo_home.join("git/checkouts/mygit-123/abc/src/lib.rs");
    let first_party_src = sibling_ws.join("src/lib.rs");
    write_with_mtime(&reg_src, b"pub fn serde() {}", 1_700_000_010, 111_222_333);
    write_with_mtime(&git_src, b"pub fn mygit() {}", 1_700_000_011, 222_333_444);
    write_with_mtime(&first_party_src, b"pub fn app() {}", 1_700_000_001, 0);

    let profile_dir = sibling_target.join("debug");
    let deps = profile_dir.join("deps");
    let fp = profile_dir.join(".fingerprint");
    let build = profile_dir.join("build");

    // 1. Clean registry unit: serde-aaa111
    let serde_rlib = deps.join("libserde-aaa111.rlib");
    let serde_rmeta = deps.join("libserde-aaa111.rmeta");
    let serde_d = deps.join("libserde-aaa111.d");
    write_with_mtime(
        &serde_rlib,
        b"RLIB_SERDE_CLEAN_PAYLOAD",
        1_700_000_100,
        123_456_789,
    );
    write_with_mtime(
        &serde_rmeta,
        b"RMETA_SERDE_CLEAN",
        1_700_000_100,
        123_456_789,
    );
    write_with_mtime(
        &serde_d,
        format!("{}: {}\n", serde_rlib.display(), reg_src.display()).as_bytes(),
        1_700_000_100,
        123_456_789,
    );
    write_with_mtime(
        &fp.join("serde-aaa111/lib-serde"),
        b"{\"rustc\":1}",
        1_700_000_100,
        123_456_789,
    );
    write_with_mtime(
        &fp.join("serde-aaa111/invoked.timestamp"),
        b"ts",
        1_700_000_100,
        123_456_789,
    );

    // 2. Clean git unit with build/ OUT_DIR: mygit-bbb222
    let gen_rs = build.join("mygit-bbb222/out/gen.rs");
    write_with_mtime(
        &gen_rs,
        b"pub const X: u32 = 42;",
        1_700_000_101,
        555_666_777,
    );
    write_with_mtime(
        &build.join("mygit-bbb222/root-output"),
        format!("{}\n", build.join("mygit-bbb222/out").display()).as_bytes(),
        1_700_000_101,
        555_666_777,
    );
    let mygit_rlib = deps.join("libmygit-bbb222.rlib");
    let mygit_d = deps.join("libmygit-bbb222.d");
    write_with_mtime(&mygit_rlib, b"RLIB_MYGIT_CLEAN", 1_700_000_102, 777_888_999);
    write_with_mtime(
        &mygit_d,
        format!(
            "{}: {} {}\n",
            mygit_rlib.display(),
            git_src.display(),
            gen_rs.display()
        )
        .as_bytes(),
        1_700_000_102,
        777_888_999,
    );
    write_with_mtime(
        &fp.join("mygit-bbb222/lib-mygit"),
        b"{\"rustc\":1}",
        1_700_000_102,
        777_888_999,
    );

    add_rejected_units(&deps, &fp, &sibling_ws, &first_party_src, &reg_src);
    (sibling_ws, sibling_target, dest_target)
}

#[test]
fn fresh_worktree_seeds_registry_and_git_units_and_skips_first_party_and_path_leaks() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cargo_home = tmp.path().join("cargo-home");
    let (sibling_ws, sibling_target, dest_target) =
        build_synthetic_sibling(tmp.path(), &cargo_home);

    let report = seed_registry_and_git_units_from_sibling(&SiblingSeedOptions {
        sibling_workspace: sibling_ws.clone(),
        sibling_target: sibling_target.clone(),
        dest_target: dest_target.clone(),
        target_triple: None,
        profile: "debug".into(),
        dest_cargo_home: cargo_home,
        sibling_cargo_home: None,
    })
    .expect("seed from sibling");

    assert_eq!(report.units_seeded, 2);
    assert_eq!(report.units_skipped_first_party, 1);
    assert_eq!(report.units_skipped_path_leak, 1);

    let dest_serde = dest_target.join("debug/deps/libserde-aaa111.rlib");
    assert!(dest_serde.is_file());
    assert!(dest_target
        .join("debug/deps/libserde-aaa111.rmeta")
        .is_file());
    assert!(dest_target
        .join("debug/.fingerprint/serde-aaa111/lib-serde")
        .is_file());
    assert!(dest_target
        .join("debug/deps/libmygit-bbb222.rlib")
        .is_file());
    assert!(dest_target
        .join("debug/build/mygit-bbb222/out/gen.rs")
        .is_file());

    // First-party and path-leaking units MUST NOT be seeded.
    assert!(!dest_target
        .join("debug/deps/libmy_app-ccc333.rlib")
        .exists());
    assert!(!dest_target
        .join("debug/.fingerprint/my_app-ccc333")
        .exists());
    assert!(!dest_target
        .join("debug/deps/libpoison-ddd444.rlib")
        .exists());

    // Exact nanosecond mtime preserved on seeded artifact.
    let got_mtime = fs::metadata(&dest_serde).unwrap().modified().unwrap();
    let want_mtime = UNIX_EPOCH + Duration::new(1_700_000_100, 123_456_789);
    assert_eq!(got_mtime, want_mtime);

    // Recorded OUT_DIR and dep-info target paths rewritten to destination target.
    let rewritten_root =
        fs::read_to_string(dest_target.join("debug/build/mygit-bbb222/root-output")).unwrap();
    assert!(rewritten_root.contains(&dest_target.to_string_lossy().to_string()));
    assert!(!rewritten_root.contains(&sibling_target.to_string_lossy().to_string()));

    // Zero hardlinks (#4382): mutating dest artifact MUST NOT affect sibling artifact.
    fs::write(&dest_serde, b"MUTATED_IN_DEST").unwrap();
    assert_eq!(
        fs::read(sibling_target.join("debug/deps/libserde-aaa111.rlib")).unwrap(),
        b"RLIB_SERDE_CLEAN_PAYLOAD"
    );
}

#[test]
fn mismatched_cargo_home_refuses_loudly_and_seeds_nothing() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cargo_home_a = tmp.path().join("cargo-home-a");
    let cargo_home_b = tmp.path().join("cargo-home-b");
    fs::create_dir_all(&cargo_home_b).unwrap();
    let (sibling_ws, sibling_target, dest_target) =
        build_synthetic_sibling(tmp.path(), &cargo_home_a);

    let err = seed_registry_and_git_units_from_sibling(&SiblingSeedOptions {
        sibling_workspace: sibling_ws,
        sibling_target,
        dest_target: dest_target.clone(),
        target_triple: None,
        profile: "debug".into(),
        dest_cargo_home: cargo_home_b,
        sibling_cargo_home: None,
    })
    .expect_err("mismatched CARGO_HOME must refuse");
    let msg = err.to_string();
    assert!(
        msg.contains("CARGO_HOME"),
        "error must state CARGO_HOME reason: {msg}"
    );
    assert!(
        !dest_target.join("debug/deps/libserde-aaa111.rlib").exists(),
        "refused seed must materialize zero artifacts"
    );
}

#[test]
fn interrupted_mid_seed_leaves_only_complete_units_and_resumes_cleanly() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cargo_home = tmp.path().join("cargo-home");
    let (sibling_ws, sibling_target, dest_target) =
        build_synthetic_sibling(tmp.path(), &cargo_home);

    let opts = SiblingSeedOptions {
        sibling_workspace: sibling_ws,
        sibling_target,
        dest_target: dest_target.clone(),
        target_triple: None,
        profile: "debug".into(),
        dest_cargo_home: cargo_home,
        sibling_cargo_home: None,
    };

    // Simulate SIGINT/crash right before the second unit commits.
    let mut seen = 0usize;
    let err = seed_with_unit_hook(&opts, |_unit_id| {
        seen += 1;
        if seen == 2 {
            return Err(SoldrError::Other("simulated mid-seed interrupt".into()));
        }
        Ok(())
    })
    .expect_err("simulated interrupt must stop seeding");
    assert!(err.to_string().contains("simulated mid-seed interrupt"));

    assert!(dest_target
        .join("debug/deps/libmygit-bbb222.rlib")
        .is_file());
    assert!(dest_target
        .join("debug/.fingerprint/mygit-bbb222/lib-mygit")
        .is_file());
    assert!(!dest_target.join("debug/deps/libserde-aaa111.rlib").exists());
    assert!(!dest_target.join("debug/.fingerprint/serde-aaa111").exists());

    // Re-running completes cleanly and skips the already-seeded unit.
    let resumed = seed_registry_and_git_units_from_sibling(&opts).expect("resume seed");
    assert_eq!(resumed.units_seeded, 1);
    assert_eq!(resumed.units_skipped_existing, 1);
    assert!(dest_target
        .join("debug/deps/libserde-aaa111.rlib")
        .is_file());
    assert!(dest_target
        .join("debug/.fingerprint/serde-aaa111/lib-serde")
        .is_file());
}

#[test]
fn discover_sibling_worktrees_finds_added_git_worktree() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let main_wt = tmp.path().join("repo-main");
    let sibling_wt = tmp.path().join("repo-wt2");
    fs::create_dir_all(&main_wt).unwrap();
    let run_git = |cwd: &Path, args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(cwd).args(args);
        let out = crate::platform::wait::output_for(&mut cmd, Duration::from_secs(10)).unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&main_wt, &["init", "-b", "main"]);
    run_git(&main_wt, &["config", "user.email", "test@example.com"]);
    run_git(&main_wt, &["config", "user.name", "Test"]);
    fs::write(main_wt.join("README.md"), "hi\n").unwrap();
    run_git(&main_wt, &["add", "README.md"]);
    run_git(&main_wt, &["commit", "-m", "init"]);
    run_git(
        &main_wt,
        &["worktree", "add", "-b", "wt2", sibling_wt.to_str().unwrap()],
    );

    let siblings = discover_sibling_worktrees(&sibling_wt).expect("discover siblings");
    let canon_main = fs::canonicalize(&main_wt).unwrap();
    assert!(
        siblings
            .iter()
            .any(|p| fs::canonicalize(p).ok().as_ref() == Some(&canon_main)),
        "expected main worktree {canon_main:?} in {siblings:?}"
    );
}

//! Adversarial RED -> GREEN tests for forge-ci/soldr#5830:
//! - `ADV3-17`: `ProfileDirName` strong type & `soldr cook --from` dev->debug fix
//! - `ST-11` / `ST-12`: role newtypes & `SeedProfileLockGuard` witness
//! - `ADV3-01`: live-sibling partial/pipelined unit rejection & fingerprint-last staging
//! - `ADV3-02` / `Adv-2-04` / `ADV3-11` / `ADV3-15` / `ADV3-16`: classified
//!   `VolumeReflinkLatch`, streaming 256 KiB leak scanner across chunk boundaries
//! - `ADV3-07`..`ADV3-10`: legacy `build/` & `.fingerprint/` scans, raw symlinked
//!   workspace & external `CARGO_TARGET_DIR`, prefix boundary collision, `.d` `\\\n`
//!   continuations, MAT-05 symlink escape, `TargetRewrite` single-pass + JSON escape,
//!   dangling-symlink escape & `OUT_DIR` relative symlink preservation
//! - `ADV3-19`: `Cargo.lock` / toolchain / `+nightly` / `RUSTFLAGS` gating &
//!   unit-ID set-diff top-up

use super::*;
use crate::cargo_front_door::cook_sibling_seed_build_dir::{
    classify_auto_seed_lane, SiblingLanePolicy,
};
use io_ops::parse_dep_info_str;
use soldr_core::cargo_args::CargoProfile;
use std::time::{Duration, UNIX_EPOCH};
use types::{
    classify_reflink_error, LeakScanPolicy, PathAliases, PathLeakMatcher, ReflinkErrorKind,
    RewriteSyntax, TargetRewrite, VolumeReflinkLatch,
};

fn write_at(path: &Path, bytes: &[u8], secs: u64, nanos: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
    let ft =
        zccache::core::mtime::FileTime::from_system_time(UNIX_EPOCH + Duration::new(secs, nanos));
    zccache::core::mtime::stamp_mtime(path, ft).unwrap();
}

#[test]
fn adv3_17_profile_dir_name_maps_cargo_profiles_and_cook_from_seeds_debug() {
    assert_eq!(
        ProfileDirName::from_cargo_profile(&CargoProfile::Dev),
        "debug"
    );
    assert_eq!(
        ProfileDirName::from_cargo_profile(&CargoProfile::Test),
        "debug"
    );
    assert_eq!(
        ProfileDirName::from_cargo_profile(&CargoProfile::Release),
        "release"
    );
    assert_eq!(
        ProfileDirName::from_cargo_profile(&CargoProfile::Bench),
        "release"
    );
    assert_eq!(ProfileDirName::from_profile_str("dev"), "debug");
    assert_eq!(ProfileDirName::from_profile_str("test"), "debug");
    assert_eq!(ProfileDirName::from_profile_str("bench"), "release");
    assert_eq!(ProfileDirName::from_profile_str("ci-fast"), "ci-fast");

    // End-to-end check: `run_cook_from_sibling` with `from_profile_str("dev")`
    // probes `sibling/target/debug`, NOT non-existent `sibling/target/dev`!
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cargo_home = tmp.path().join("cargo-home");
    let reg_src = cargo_home.join("registry/src/index.crates.io-abc/demo_dep-1.0.0/src/lib.rs");
    write_at(&reg_src, b"pub fn hi() {}", 1_700_000_001, 0);

    let sib_ws = tmp.path().join("wt-sib");
    fs::write(
        sib_ws.join("Cargo.toml"),
        "[package]\nname=\"app\"\nversion=\"0.1.0\"\n",
    )
    .ok();
    write_at(
        &sib_ws.join("Cargo.toml"),
        b"[package]\nname=\"app\"\nversion=\"0.1.0\"\n",
        1_700_000_001,
        0,
    );
    let rmeta = sib_ws.join("target/debug/build/demo_dep/aaa1/out/libdemo_dep-aaa1.rmeta");
    let dep = sib_ws.join("target/debug/build/demo_dep/aaa1/out/demo_dep-aaa1.d");
    write_at(&rmeta, b"RMETA", 1_700_000_100, 0);
    write_at(
        &dep,
        format!("{}: {}\n", rmeta.display(), reg_src.display()).as_bytes(),
        1_700_000_100,
        0,
    );
    write_at(
        &sib_ws.join("target/debug/build/demo_dep/aaa1/fingerprint/lib-demo_dep"),
        b"{}",
        1_700_000_100,
        0,
    );

    let dst_ws = tmp.path().join("wt-dst");
    fs::create_dir_all(&dst_ws).unwrap();
    let _g_ch = crate::EnvVarGuard::set(crate::core::EnvKey::CargoHome, &cargo_home);
    let _g_td = crate::EnvVarGuard::remove(crate::core::EnvKey::CargoTargetDir);

    let report = run_cook_from_sibling(
        &dst_ws,
        &sib_ws,
        None,
        ProfileDirName::from_profile_str("dev"),
    )
    .expect("cook --from dev must map to debug and seed");
    assert_eq!(report.units_seeded, 1);
    assert!(dst_ws
        .join("target/debug/build/demo_dep/aaa1/out/libdemo_dep-aaa1.rmeta")
        .is_file());
}

#[test]
fn adv3_01_rejects_missing_or_incomplete_fingerprint_and_pipelined_missing_rlib() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cargo_home = tmp.path().join("cargo-home");
    let reg_src = cargo_home.join("registry/src/index.crates.io-abc/crate_a-1.0.0/src/lib.rs");
    write_at(&reg_src, b"pub fn a() {}", 1_700_000_001, 0);

    let sib_ws = tmp.path().join("wt-sib");
    let sib_target = sib_ws.join("target");
    let dst_target = tmp.path().join("wt-dst/target");

    // 1. Legacy unit with NO `.fingerprint/<unit>` -> MUST SKIP
    let no_fp_rlib = sib_target.join("debug/deps/libno_fp-111.rlib");
    write_at(&no_fp_rlib, b"RLIB", 1_700_000_100, 0);
    write_at(
        &sib_target.join("debug/deps/libno_fp-111.d"),
        format!("{}: {}\n", no_fp_rlib.display(), reg_src.display()).as_bytes(),
        1_700_000_100,
        0,
    );

    // 2. Legacy unit with ONLY `invoked.timestamp` (in-progress compile!) -> MUST SKIP
    let in_prog_rlib = sib_target.join("debug/deps/libin_prog-222.rlib");
    write_at(&in_prog_rlib, b"PARTIAL", 1_700_000_100, 0);
    write_at(
        &sib_target.join("debug/deps/libin_prog-222.d"),
        format!("{}: {}\n", in_prog_rlib.display(), reg_src.display()).as_bytes(),
        1_700_000_100,
        0,
    );
    write_at(
        &sib_target.join("debug/.fingerprint/in_prog-222/invoked.timestamp"),
        b"ts",
        1_700_000_100,
        0,
    );

    // 3. Pipelined new-layout unit where `.rmeta` + `.d` exist, `.d` declares `.rlib`
    //    on LHS, but `.rlib` has NOT been written yet -> MUST SKIP!
    let pipe_unit = sib_target.join("debug/build/pipelined/333");
    let pipe_rmeta = pipe_unit.join("out/libpipelined-333.rmeta");
    let pipe_rlib = pipe_unit.join("out/libpipelined-333.rlib"); // intentionally NOT created
    write_at(&pipe_rmeta, b"RMETA", 1_700_000_100, 0);
    write_at(
        &pipe_unit.join("out/pipelined-333.d"),
        format!(
            "{} {}: {}\n",
            pipe_rmeta.display(),
            pipe_rlib.display(),
            reg_src.display()
        )
        .as_bytes(),
        1_700_000_100,
        0,
    );
    write_at(
        &pipe_unit.join("fingerprint/lib-pipelined"),
        b"{}",
        1_700_000_100,
        0,
    );

    // 4. New-layout unit with ONLY `invoked.timestamp` -> MUST SKIP!
    let bd_in_prog = sib_target.join("debug/build/building/444");
    let bd_rmeta = bd_in_prog.join("out/libbuilding-444.rmeta");
    write_at(&bd_rmeta, b"RMETA", 1_700_000_100, 0);
    write_at(
        &bd_in_prog.join("out/building-444.d"),
        format!("{}: {}\n", bd_rmeta.display(), reg_src.display()).as_bytes(),
        1_700_000_100,
        0,
    );
    write_at(
        &bd_in_prog.join("fingerprint/invoked.timestamp"),
        b"ts",
        1_700_000_100,
        0,
    );

    let report = seed_registry_and_git_units_from_sibling(&SiblingSeedOptions {
        sibling_workspace: WorktreeRoot::new(&sib_ws),
        sibling_target: SiblingTargetDir::new(&sib_target),
        dest_target: DestTargetDir::new(&dst_target),
        target_triple: None,
        profile: ProfileDirName::debug(),
        dest_cargo_home: CargoHomeDir::new(&cargo_home),
        sibling_cargo_home: None,
    })
    .expect("seed completes cleanly");

    assert_eq!(report.units_seeded, 0, "{report:?}");
    assert!(!dst_target.join("debug/deps/libno_fp-111.rlib").exists());
    assert!(!dst_target.join("debug/deps/libin_prog-222.rlib").exists());
    assert!(!dst_target.join("debug/build/pipelined").exists());
    assert!(!dst_target.join("debug/build/building").exists());
}

#[test]
fn adv3_07_legacy_scans_referenced_build_script_run_dir_and_fingerprint_for_leaks() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cargo_home = tmp.path().join("cargo-home");
    let reg_src = cargo_home.join("registry/src/index.crates.io-abc/foo-1.0.0/src/lib.rs");
    write_at(&reg_src, b"pub fn foo() {}", 1_700_000_001, 0);

    let sib_ws = tmp.path().join("wt-sib");
    let sib_target = sib_ws.join("target");
    let dst_target = tmp.path().join("wt-dst/target");

    // 1. Clean legacy unit referencing `build/foo-runhash999/out/gen.rs` (DIFFERENT hash from lib_hash `libhash111`!)
    let gen_ok = sib_target.join("debug/build/foo-runhash999/out/gen.rs");
    write_at(&gen_ok, b"pub const OK: u32 = 1;", 1_700_000_100, 0);
    write_at(
        &sib_target.join("debug/build/foo-runhash999/root-output"),
        format!(
            "{}\n",
            sib_target.join("debug/build/foo-runhash999/out").display()
        )
        .as_bytes(),
        1_700_000_100,
        0,
    );
    let ok_rlib = sib_target.join("debug/deps/libfoo-libhash111.rlib");
    write_at(&ok_rlib, b"CLEAN_RLIB", 1_700_000_100, 0);
    write_at(
        &sib_target.join("debug/deps/libfoo-libhash111.d"),
        format!(
            "{}: {} {}\n",
            ok_rlib.display(),
            reg_src.display(),
            gen_ok.display()
        )
        .as_bytes(),
        1_700_000_100,
        0,
    );
    write_at(
        &sib_target.join("debug/.fingerprint/foo-libhash111/lib-foo"),
        b"{}",
        1_700_000_100,
        0,
    );

    // 2. Legacy unit whose `build/bad_b-run222/out/leaked.rs` embeds sibling workspace path -> MUST SKIP!
    let gen_leak = sib_target.join("debug/build/bad_b-run222/out/leaked.rs");
    write_at(
        &gen_leak,
        format!("const P: &str = \"{}/src/secret.rs\";", sib_ws.display()).as_bytes(),
        1_700_000_100,
        0,
    );
    let bad_b_rlib = sib_target.join("debug/deps/libbad_b-lib222.rlib");
    write_at(&bad_b_rlib, b"CLEAN_RLIB", 1_700_000_100, 0);
    write_at(
        &sib_target.join("debug/deps/libbad_b-lib222.d"),
        format!(
            "{}: {} {}\n",
            bad_b_rlib.display(),
            reg_src.display(),
            gen_leak.display()
        )
        .as_bytes(),
        1_700_000_100,
        0,
    );
    write_at(
        &sib_target.join("debug/.fingerprint/bad_b-lib222/lib-bad_b"),
        b"{}",
        1_700_000_100,
        0,
    );

    // 3. Legacy unit whose `.fingerprint/bad_fp-333/lib-bad_fp.json` embeds non-target workspace path -> MUST SKIP!
    let bad_fp_rlib = sib_target.join("debug/deps/libbad_fp-333.rlib");
    write_at(&bad_fp_rlib, b"CLEAN_RLIB", 1_700_000_100, 0);
    write_at(
        &sib_target.join("debug/deps/libbad_fp-333.d"),
        format!("{}: {}\n", bad_fp_rlib.display(), reg_src.display()).as_bytes(),
        1_700_000_100,
        0,
    );
    write_at(
        &sib_target.join("debug/.fingerprint/bad_fp-333/lib-bad_fp.json"),
        format!("{{\"src\":\"{}/src/main.rs\"}}", sib_ws.display()).as_bytes(),
        1_700_000_100,
        0,
    );

    let report = seed_registry_and_git_units_from_sibling(&SiblingSeedOptions {
        sibling_workspace: WorktreeRoot::new(&sib_ws),
        sibling_target: SiblingTargetDir::new(&sib_target),
        dest_target: DestTargetDir::new(&dst_target),
        target_triple: None,
        profile: ProfileDirName::debug(),
        dest_cargo_home: CargoHomeDir::new(&cargo_home),
        sibling_cargo_home: None,
    })
    .expect("seed");

    assert_eq!(report.units_seeded, 1, "{report:?}");
    assert_eq!(report.units_skipped_path_leak, 2, "{report:?}");
    // Actual referenced `build/foo-runhash999` WAS seeded!
    assert!(dst_target
        .join("debug/build/foo-runhash999/out/gen.rs")
        .is_file());
    assert!(!dst_target.join("debug/deps/libbad_b-lib222.rlib").exists());
    assert!(!dst_target.join("debug/deps/libbad_fp-333.rlib").exists());
}

#[test]
fn adv3_08_prefix_boundary_dot_d_continuation_external_target_and_symlink_escapes() {
    // 1. Prefix-substring boundary collision: `/ws/repo/target-custom` MUST NOT match `/ws/repo/target`!
    assert!(
        contains_non_target_workspace_bytes(
            b"SRC=/ws/repo/target-custom/src/lib.rs",
            b"/ws/repo",
            b"/ws/repo/target"
        ),
        "target-custom must be detected as a non-target workspace leak"
    );
    assert!(!contains_non_target_workspace_bytes(
        b"OUT=/ws/repo/target/debug/out/gen.rs",
        b"/ws/repo",
        b"/ws/repo/target"
    ));

    // 2. Makefile `.d` `\\\n` continuation line MUST NOT drop workspace sources!
    let dep_text = "/ws/target/debug/deps/libfoo.rlib: \\\n  /cargo/registry/src/a.rs \\\n  /ws/src/first_party.rs\n";
    let parsed = parse_dep_info_str(dep_text);
    assert_eq!(
        parsed.targets,
        vec![PathBuf::from("/ws/target/debug/deps/libfoo.rlib")]
    );
    assert_eq!(
        parsed.sources,
        vec![
            PathBuf::from("/cargo/registry/src/a.rs"),
            PathBuf::from("/ws/src/first_party.rs")
        ]
    );

    // 3. External `CARGO_TARGET_DIR` (outside `sibling_workspace`) in binary artifact MUST be caught!
    let ws_aliases = PathAliases {
        raw: PathBuf::from("/ws/repo"),
        canonical: PathBuf::from("/ws/repo"),
    };
    let ext_target = PathAliases {
        raw: PathBuf::from("/ext/target-dir"),
        canonical: PathBuf::from("/ext/target-dir"),
    };
    let matcher = PathLeakMatcher::new(&ws_aliases, &ext_target);
    assert!(matcher.contains_leak_in_bytes(
        b"EMBEDDED=/ext/target-dir/debug/build/foo/out",
        LeakScanPolicy::ForbidAll
    ));

    // 4. Symlink inside CARGO_HOME pointing into sibling_workspace MUST fail registry check!
    {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let ws = tmp.path().join("ws");
        let target = ws.join("target");
        let ch = tmp.path().join("cargo-home");
        let ws_src = ws.join("src/secret.rs");
        write_at(&ws_src, b"fn secret() {}", 1_700_000_001, 0);
        let sneaky_link = ch.join("registry/src/idx/sneaky-1.0/src/lib.rs");
        fs::create_dir_all(sneaky_link.parent().unwrap()).unwrap();
        if crate::platform::fs::links::create(&ws_src.to_string_lossy(), &sneaky_link, false)
            .is_ok()
        {
            let ch_norm = types::normalize_path(&ch);
            let tgt_norm = types::normalize_path(&target);
            let ws_norm = types::normalize_path(&ws);
            assert!(
                !all_sources_are_registry_or_git(&[sneaky_link], &ch_norm, &tgt_norm, &ws_norm),
                "symlink inside CARGO_HOME pointing to workspace must be rejected"
            );
        }
    }

    // 5. Raw symlinked sibling_workspace spelling embedded in binary MUST be caught!
    {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let real_ws = tmp.path().join("real-ws");
        let link_ws = tmp.path().join("link-ws");
        fs::create_dir_all(&real_ws).unwrap();
        if crate::platform::fs::links::create(&real_ws.to_string_lossy(), &link_ws, true).is_ok() {
            let ws_aliases = WorktreeRoot::new(&link_ws).aliases();
            let tgt_aliases = SiblingTargetDir::new(link_ws.join("target")).aliases();
            let matcher = PathLeakMatcher::new(&ws_aliases, &tgt_aliases);
            assert!(
                matcher.contains_leak_in_bytes(
                    format!("PATH={}/src/lib.rs", link_ws.display()).as_bytes(),
                    LeakScanPolicy::ForbidAll
                ),
                "raw symlinked workspace spelling must be detected as a path leak"
            );
        }
    }
}

#[test]
fn adv3_09_target_rewrite_single_pass_no_double_rewrite_and_json_escaping() {
    // Nested target: `/ws/target` -> `/ws/target/lint-targets/clippy`, with raw alias `/link/target`
    let rw = TargetRewrite::new(
        "/ws/target",
        "/ws/target/lint-targets/clippy",
        "/link/target",
    );
    let out = rw
        .rewrite_text(
            "/ws/target/debug/out/a.rs /link/target/debug/out/b.rs /ws/target-other/lib.rs",
            RewriteSyntax::PlainText,
        )
        .expect("should rewrite");
    assert_eq!(
        out,
        "/ws/target/lint-targets/clippy/debug/out/a.rs /ws/target/lint-targets/clippy/debug/out/b.rs /ws/target-other/lib.rs"
    );

    // JSON escaping when dest contains `\` or `"` even if from has no backslashes
    let json_rw = TargetRewrite::new("/ws/target", r#"C:\dest "quoted"\target"#, "/ws/target");
    let rewritten = json_rw
        .rewrite_text(
            r#"{"out":"/ws/target/debug/out/h.rs"}"#,
            RewriteSyntax::JsonString,
        )
        .expect("json rewrite");
    let parsed: serde_json::Value =
        serde_json::from_str(&rewritten).expect("rewritten JSON must stay valid");
    assert_eq!(
        parsed["out"].as_str(),
        Some(r#"C:\dest "quoted"\target/debug/out/h.rs"#)
    );
}

#[test]
fn adv3_10_dangling_symlink_cannot_escape_and_out_dir_relative_symlink_preserved() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cargo_home = tmp.path().join("cargo-home");
    let reg_src = cargo_home.join("registry/src/index.crates.io-abc/native_sys-1.0.0/src/lib.rs");
    write_at(&reg_src, b"pub fn native() {}", 1_700_000_001, 0);

    let sib_ws = tmp.path().join("wt-sib");
    let sib_target = sib_ws.join("target");
    let dst_target = tmp.path().join("wt-dst/target");

    // 1. Clean build-script-run unit with a safe relative symlink inside `out/` (`libfoo.so -> libfoo.so.1`)
    let run_unit = sib_target.join("debug/build/native_sys/run111");
    write_at(
        &run_unit.join("out/libfoo.so.1"),
        b"ELF_SHARED",
        1_700_000_100,
        0,
    );
    if crate::platform::fs::links::create("libfoo.so.1", &run_unit.join("out/libfoo.so"), false)
        .is_err()
    {
        return; // host cannot create symlinks (unprivileged Windows)
    }
    write_at(
        &run_unit.join("run/root-output"),
        format!("{}\n", run_unit.join("out").display()).as_bytes(),
        1_700_000_100,
        0,
    );
    write_at(
        &run_unit.join("fingerprint/run-build-script"),
        b"{}",
        1_700_000_100,
        0,
    );

    // Matching compile unit for native_sys
    let lib_unit = sib_target.join("debug/build/native_sys/lib222");
    let rmeta = lib_unit.join("out/libnative_sys-lib222.rmeta");
    write_at(&rmeta, b"RMETA", 1_700_000_100, 0);
    write_at(
        &lib_unit.join("out/native_sys-lib222.d"),
        format!("{}: {}\n", rmeta.display(), reg_src.display()).as_bytes(),
        1_700_000_100,
        0,
    );
    write_at(
        &lib_unit.join("fingerprint/lib-native_sys"),
        b"{}",
        1_700_000_100,
        0,
    );

    // 2. Plant a DANGLING SYMLINK in dest_target pointing OUTSIDE dest_root!
    let outside_secret = tmp.path().join("outside-target.txt");
    let dst_rmeta = dst_target.join("debug/build/native_sys/lib222/out/libnative_sys-lib222.rmeta");
    fs::create_dir_all(dst_rmeta.parent().unwrap()).unwrap();
    crate::platform::fs::links::create(&outside_secret.to_string_lossy(), &dst_rmeta, false)
        .unwrap();

    let report = seed_registry_and_git_units_from_sibling(&SiblingSeedOptions {
        sibling_workspace: WorktreeRoot::new(&sib_ws),
        sibling_target: SiblingTargetDir::new(&sib_target),
        dest_target: DestTargetDir::new(&dst_target),
        target_triple: None,
        profile: ProfileDirName::debug(),
        dest_cargo_home: CargoHomeDir::new(&cargo_home),
        sibling_cargo_home: None,
    })
    .expect("seed must succeed without following dangling symlink");

    assert_eq!(report.units_seeded, 2, "{report:?}");
    assert!(
        !outside_secret.exists(),
        "dangling symlink MUST NEVER allow write escape outside dest_root"
    );
    assert_eq!(fs::read(&dst_rmeta).unwrap(), b"RMETA");
    // Safe relative OUT_DIR symlink MUST be preserved!
    let dst_link = dst_target.join("debug/build/native_sys/run111/out/libfoo.so");
    assert!(fs::symlink_metadata(&dst_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        fs::read_link(&dst_link).unwrap(),
        PathBuf::from("libfoo.so.1")
    );
}

#[test]
fn adv2_04_and_adv3_11_streaming_scan_catches_chunk_boundary_leak_and_reflink_latch_classifies_errno(
) {
    // 1. Streaming scanner catches leak straddling the 256 KiB chunk boundary!
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let big_bin = tmp.path().join("big.rlib");
    let needle = b"/sibling/secret/worktree";
    let mut payload = vec![b'A'; 256 * 1024 + 1024];
    // Place needle right across the 256 KiB boundary!
    let offset = 256 * 1024 - 10;
    payload[offset..offset + needle.len()].copy_from_slice(needle);
    fs::write(&big_bin, &payload).unwrap();

    let matcher = PathLeakMatcher::new(
        &PathAliases {
            raw: PathBuf::from("/sibling/secret/worktree"),
            canonical: PathBuf::from("/sibling/secret/worktree"),
        },
        &PathAliases {
            raw: PathBuf::from("/sibling/secret/worktree/target"),
            canonical: PathBuf::from("/sibling/secret/worktree/target"),
        },
    );
    assert!(
        matcher
            .scan_file_streaming(&big_bin, LeakScanPolicy::ForbidAll)
            .unwrap(),
        "streaming scanner must detect path leak straddling 256 KiB chunk boundary"
    );

    // 2. Classified VolumeReflinkLatch: EINVAL (+C NOCOW) & transient errors do NOT
    //    permanently disable reflink, while EOPNOTSUPP/EXDEV DOES!
    let latch = VolumeReflinkLatch::new();
    assert!(latch.may_try_reflink());

    let einval = io::Error::new(io::ErrorKind::InvalidInput, "NOCOW file");
    assert_eq!(
        classify_reflink_error(&einval),
        ReflinkErrorKind::IneligibleFile
    );
    assert_eq!(
        latch.record_error(&einval),
        ReflinkErrorKind::IneligibleFile
    );
    assert!(
        latch.may_try_reflink(),
        "per-file EINVAL must NOT disable reflink for remaining files"
    );

    let transient = io::Error::new(io::ErrorKind::Interrupted, "EINTR");
    assert_eq!(
        classify_reflink_error(&transient),
        ReflinkErrorKind::Transient
    );
    assert_eq!(latch.record_error(&transient), ReflinkErrorKind::Transient);
    assert!(
        latch.may_try_reflink(),
        "transient error must NOT disable reflink for remaining files"
    );

    let unsupported = io::Error::new(io::ErrorKind::Unsupported, "EOPNOTSUPP");
    assert_eq!(
        classify_reflink_error(&unsupported),
        ReflinkErrorKind::UnsupportedOnVolume
    );
    assert_eq!(
        latch.record_error(&unsupported),
        ReflinkErrorKind::UnsupportedOnVolume
    );
    assert!(
        !latch.may_try_reflink(),
        "volume-level EOPNOTSUPP MUST latch reflink off"
    );
}

#[test]
fn adv3_19_lane_policy_guards_nightly_and_rustflags_and_lock_guard_writes_atomic_stamp() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(
        ws.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.94.1\"\n",
    )
    .unwrap();
    let default_target = ws.join("target");
    let custom_lane = ws.join("target/lint-targets/nightly-lane");

    // `+nightly` targeting default `target/` MUST skip auto-seed!
    assert_eq!(
        classify_auto_seed_lane(
            &["+nightly".into(), "build".into()],
            &ws,
            &default_target,
            None,
            false,
            false,
        ),
        SiblingLanePolicy::IncompatibleSkip
    );
    // `+nightly` targeting isolated lane dir MUST stay StrictRelativeOnly!
    assert_eq!(
        classify_auto_seed_lane(
            &["+nightly".into(), "build".into()],
            &ws,
            &custom_lane,
            None,
            false,
            false,
        ),
        SiblingLanePolicy::StrictRelativeOnly
    );
    // Custom RUSTFLAGS MUST stay StrictRelativeOnly!
    assert_eq!(
        classify_auto_seed_lane(&["build".into()], &ws, &custom_lane, None, true, false),
        SiblingLanePolicy::StrictRelativeOnly
    );

    // SeedProfileLockGuard atomic stamp write & read
    let dst_profile = ws.join("target/debug");
    let lock = SeedProfileLockGuard::acquire(&dst_profile).unwrap();
    assert_eq!(lock.read_seed_stamp(), None);
    lock.write_seed_stamp_atomic("stamp-v1\n").unwrap();
    assert_eq!(lock.read_seed_stamp().as_deref(), Some("stamp-v1\n"));
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn adv3_19_auto_seed_rejects_mismatched_cargo_lock_and_toolchain_and_survives_wrong_hash_bloat(
) {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (main_wt, fresh_wt) = (tmp.path().join("repo-main"), tmp.path().join("repo-fresh"));
    fs::create_dir_all(&main_wt).unwrap();
    let run_git = |cwd: &Path, args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(cwd).args(args);
        let out = crate::platform::wait::output_for(&mut cmd, Duration::from_secs(10)).unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    };
    run_git(&main_wt, &["init", "-b", "main"]);
    run_git(&main_wt, &["config", "user.email", "test@example.com"]);
    run_git(&main_wt, &["config", "user.name", "Test"]);
    fs::write(
        main_wt.join("Cargo.toml"),
        "[package]\nname=\"demo\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    fs::write(main_wt.join("Cargo.lock"), "version = 4\n# v1\n").unwrap();
    fs::write(
        main_wt.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.94.1\"\n",
    )
    .unwrap();
    run_git(&main_wt, &["add", "."]);
    run_git(&main_wt, &["commit", "-m", "init"]);
    run_git(
        &main_wt,
        &["worktree", "add", "-b", "fresh", fresh_wt.to_str().unwrap()],
    );

    let cargo_home = tmp.path().join("cargo-home");
    let reg_src = cargo_home.join("registry/src/index.crates.io-abc/dep-1.0.0/src/lib.rs");
    write_at(&reg_src, b"pub fn dep() {}", 1_700_000_001, 0);

    let add_unit = |profile_dir: &Path, pkg: &str, hash: &str| {
        let u = profile_dir.join("build").join(pkg).join(hash);
        let rmeta = u.join("out").join(format!("lib{pkg}-{hash}.rmeta"));
        write_at(&rmeta, b"RMETA", 1_700_000_200, 0);
        write_at(
            &u.join("out").join(format!("{pkg}-{hash}.d")),
            format!("{}: {}\n", rmeta.display(), reg_src.display()).as_bytes(),
            1_700_000_200,
            0,
        );
        write_at(
            &u.join("fingerprint").join(format!("lib-{pkg}")),
            b"{}",
            1_700_000_200,
            0,
        );
    };
    add_unit(&main_wt.join("target/debug"), "good_dep", "ggg111");

    let dest_target = fresh_wt.join("target");
    let inputs = AutoSeedInputs {
        workspace_root: &fresh_wt,
        dest_target: &dest_target,
        target_triple: None,
        profile: ProfileDirName::debug(),
        dest_cargo_home: &cargo_home,
        strict_relative_target: false,
    };

    // 1. Mismatched Cargo.lock -> MUST refuse seeding!
    fs::write(fresh_wt.join("Cargo.lock"), "version = 4\n# DIFFERENT\n").unwrap();
    assert!(auto_seed_for_workspace(&inputs).await.is_none());

    // 2. Restore matching Cargo.lock, mismatch rust-toolchain.toml -> MUST refuse seeding!
    fs::write(fresh_wt.join("Cargo.lock"), "version = 4\n# v1\n").unwrap();
    fs::write(
        fresh_wt.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"nightly-2026-01-01\"\n",
    )
    .unwrap();
    assert!(auto_seed_for_workspace(&inputs).await.is_none());

    // 3. Restore matching toolchain, plant 3 unrelated wrong-hash units in dest_target
    //    (more than sibling's 1 unit!) — unit-ID set-diff MUST STILL seed `good_dep/ggg111`!
    fs::write(
        fresh_wt.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.94.1\"\n",
    )
    .unwrap();
    for i in 0..3 {
        add_unit(
            &dest_target.join("debug"),
            &format!("unrelated_{i}"),
            "zzz999",
        );
    }
    let report = auto_seed_for_workspace(&inputs)
        .await
        .expect("set-diff must seed missing compatible unit despite higher raw dest count");
    assert_eq!(report.units_seeded, 1);
    assert!(dest_target
        .join("debug/build/good_dep/ggg111/out/libgood_dep-ggg111.rmeta")
        .is_file());
}

//! Tests for `strip_target.rs`. Split via `#[path = "strip_target_tests.rs"]`
//! to stay well under the 1,000-line production-source ceiling.

use super::*;
use kernal_api::fs::TemporaryDirectory;
use std::fs::File;
use std::io::Write;

fn touch_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = File::create(path).unwrap();
    f.write_all(bytes).unwrap();
}

fn hold_cargo_lock(path: &Path) -> kernal_api::platform::fs::OwnedFileLock {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .unwrap();
    kernal_api::platform::fs::try_lock_exclusive_owned(file).unwrap()
}

#[test]
fn category_strings_are_stable() {
    let expected = [
        (StripCategory::LargeStderr, "large_stderr"),
        (StripCategory::BuildScriptBinary, "build_script_binary"),
        (StripCategory::ExamplesDocTests, "examples_doc_tests"),
        (StripCategory::DebugSidecar, "debug_sidecar"),
        (StripCategory::IncrementalDir, "incremental_dir"),
        (StripCategory::StubBinary, "stub_binary"),
    ];
    for (category, name) in expected {
        assert_eq!(category.as_str(), name);
    }
}

#[test]
fn empty_target_is_a_noop() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let opts = StripTargetOptions {
        dry_run: false,
        ..StripTargetOptions::all(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.profiles_scanned, 0);
    assert_eq!(report.deleted, 0);
    assert!(report.entries.is_empty());
}

#[test]
fn large_stderr_dropped_small_kept() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let small = target.join("debug/build/ring-aaaa/stderr");
    let large = target.join("debug/build/bindgen-bbbb/stderr");
    write_bytes(&small, &[0u8; 1024]);
    // > 128 KiB so it should be stripped.
    write_bytes(&large, &vec![0u8; 200 * 1024]);

    let opts = StripTargetOptions {
        dry_run: false,
        strip_large_stderr: true,
        ..StripTargetOptions::none(target.clone())
    };
    let report = strip_target(&opts).unwrap();

    assert_eq!(report.deleted, 1);
    assert_eq!(report.entries[0].category, StripCategory::LargeStderr);
    assert!(small.exists(), "small stderr must survive");
    assert!(!large.exists(), "large stderr must be deleted");
}

#[test]
fn stderr_exactly_at_threshold_kept() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let at_threshold = target.join("debug/build/foo-aaaa/stderr");
    write_bytes(&at_threshold, &vec![0u8; STDERR_KEEP_BELOW_BYTES as usize]);
    let opts = StripTargetOptions {
        dry_run: false,
        strip_large_stderr: true,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 0, "exact-threshold must survive");
    assert!(at_threshold.exists());
}

#[test]
fn build_script_binary_dropped() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let bin_unix = target.join("debug/build/foo-aaaa/build-script-build");
    let bin_win = target.join("debug/build/foo-aaaa/build-script-build.exe");
    write_bytes(&bin_unix, b"unix binary");
    write_bytes(&bin_win, b"win binary");
    // Sibling that must NOT be touched.
    let output = target.join("debug/build/foo-aaaa/output");
    write_bytes(&output, b"sibling output");
    let opts = StripTargetOptions {
        dry_run: false,
        strip_build_script_binaries: true,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 2);
    for e in &report.entries {
        assert_eq!(e.category, StripCategory::BuildScriptBinary);
    }
    assert!(!bin_unix.exists());
    assert!(!bin_win.exists());
    assert!(output.exists(), "non-matching siblings stay");
}

#[test]
fn examples_doc_tests_dropped() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let ex = target.join("debug/examples");
    let doc = target.join("debug/doc");
    let tests = target.join("debug/tests");
    let deps = target.join("debug/deps");
    touch_dir(&ex);
    touch_dir(&doc);
    touch_dir(&tests);
    touch_dir(&deps);
    write_bytes(&ex.join("a"), b"x");
    write_bytes(&doc.join("index.html"), b"x");
    write_bytes(&tests.join("a"), b"x");
    write_bytes(&deps.join("libfoo-aaaaaaaaaaaaa.rlib"), b"x");

    let opts = StripTargetOptions {
        dry_run: false,
        strip_examples_doc_tests: true,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 3);
    for e in &report.entries {
        assert_eq!(e.category, StripCategory::ExamplesDocTests);
    }
    assert!(!ex.exists());
    assert!(!doc.exists());
    assert!(!tests.exists());
    assert!(deps.exists(), "deps/ must survive examples/doc/tests strip");
}

#[test]
fn debug_sidecars_dropped() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let deps = target.join("debug/deps");
    touch_dir(&deps);
    let rlib = deps.join("libfoo-aaaaaaaaaaaaa.rlib");
    let pdb = deps.join("libfoo-aaaaaaaaaaaaa.pdb");
    let dwo = deps.join("libfoo-aaaaaaaaaaaaa.dwo");
    let dsym = deps.join("libfoo-aaaaaaaaaaaaa.dSYM");
    write_bytes(&rlib, b"keep");
    write_bytes(&pdb, b"drop pdb");
    write_bytes(&dwo, b"drop dwo");
    touch_dir(&dsym);
    write_bytes(&dsym.join("Contents/Info.plist"), b"...");

    let opts = StripTargetOptions {
        dry_run: false,
        strip_debug_sidecars: true,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 3);
    for e in &report.entries {
        assert_eq!(e.category, StripCategory::DebugSidecar);
    }
    assert!(rlib.exists(), ".rlib must survive sidecar strip");
    assert!(!pdb.exists());
    assert!(!dwo.exists());
    assert!(!dsym.exists());
}

#[test]
fn dry_run_reports_but_does_not_delete() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let large = target.join("debug/build/foo-aaaa/stderr");
    write_bytes(&large, &vec![0u8; 200 * 1024]);
    let opts = StripTargetOptions {
        dry_run: true,
        strip_large_stderr: true,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 1);
    assert!(large.exists(), "dry-run preserves files");
}

#[test]
fn none_opts_is_no_op_even_with_garbage_target() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let large = target.join("debug/build/foo-aaaa/stderr");
    write_bytes(&large, &vec![0u8; 200 * 1024]);
    let ex = target.join("debug/examples");
    touch_dir(&ex);
    write_bytes(&ex.join("a"), b"x");

    let opts = StripTargetOptions {
        dry_run: false,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 0);
    assert!(large.exists());
    assert!(ex.exists());
}

#[test]
fn second_run_is_idempotent() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let large = target.join("debug/build/foo-aaaa/stderr");
    write_bytes(&large, &vec![0u8; 200 * 1024]);

    let opts = StripTargetOptions {
        dry_run: false,
        strip_large_stderr: true,
        ..StripTargetOptions::none(target.clone())
    };
    let first = strip_target(&opts).unwrap();
    assert_eq!(first.deleted, 1);
    let second = strip_target(&opts).unwrap();
    assert_eq!(second.deleted, 0, "second run finds nothing");
}

#[test]
fn rejects_non_directory_target() {
    let temp = TemporaryDirectory::new().unwrap();
    let file = temp.path().join("not-a-dir");
    write_bytes(&file, b"x");
    let opts = StripTargetOptions::all(file);
    let err = strip_target(&opts).expect_err("file path must error");
    assert!(format!("{err}").contains("not-a-dir"));
}

#[test]
fn build_script_build_suffix_variants() {
    assert!(is_build_script_binary("build-script-build"));
    assert!(is_build_script_binary("build-script-build.exe"));
    assert!(is_build_script_binary("build-script-build.pdb"));
    assert!(is_build_script_binary("build-script-build-suffix.exe"));
    assert!(is_build_script_binary("build_script_build"));
    assert!(is_build_script_binary("build_script_build.exe"));
    assert!(is_build_script_binary("build_script_build.pdb"));
    assert!(is_build_script_binary("build_script_build.d"));
    assert!(is_build_script_binary("build_script_build.dSYM"));
    assert!(is_build_script_binary("build_script_build-abc123"));
    assert!(is_build_script_binary("build_script_main"));
    assert!(is_build_script_binary("build_script_custom.exe"));
    assert!(!is_build_script_binary("build_script_"));
    assert!(!is_build_script_binary("build-script-other"));
    assert!(!is_build_script_binary("invoked.timestamp"));
}

#[test]
fn build_dir_new_layout_strips_build_script_binaries_and_large_stderr_preserving_out_dir() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();

    // Compiled build script unit: build/<pkg>/<hash>/out/build_script_*
    let compile_out = target.join("debug/build/ring/4667def5b40d1bbd/out");
    let bin_unix = compile_out.join("build_script_build");
    let bin_dep = compile_out.join("build_script_build.d");
    let bin_custom = compile_out.join("build_script_main.exe");
    let bin_dsym = compile_out.join("build_script_build.dSYM");
    write_bytes(&bin_unix, b"compiled build script");
    write_bytes(&bin_dep, b"depfile");
    write_bytes(&bin_custom, b"custom build script");
    write_bytes(&bin_dsym.join("Contents/Info.plist"), b"plist");

    // Build script run unit: build/<pkg>/<hash>/run/stderr + build/<pkg>/<hash>/out/<OUT_DIR files>
    let run_stderr_large = target.join("debug/build/ring/afe2615481841be9/run/stderr");
    let run_stderr_small = target.join("debug/build/zmij/1111222233334444/run/stderr");
    let run_out_generated = target.join("debug/build/ring/afe2615481841be9/out/generated.rs");
    let lib_rlib =
        target.join("debug/build/ring/3989958c7c9ddf39/out/libring-3989958c7c9ddf39.rlib");
    write_bytes(&run_stderr_large, &vec![0u8; 200 * 1024]);
    write_bytes(&run_stderr_small, &[0u8; 1024]);
    write_bytes(&run_out_generated, b"pub const X: u32 = 1;");
    write_bytes(&lib_rlib, b"rlib bytes");

    let opts = StripTargetOptions {
        dry_run: false,
        strip_build_script_binaries: true,
        strip_large_stderr: true,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();

    assert_eq!(report.deleted, 5);
    assert!(!bin_unix.exists(), "build_script_build must be stripped");
    assert!(!bin_dep.exists(), "build_script_build.d must be stripped");
    assert!(
        !bin_custom.exists(),
        "build_script_main.exe must be stripped"
    );
    assert!(
        !bin_dsym.exists(),
        "build_script_build.dSYM must be stripped"
    );
    assert!(
        !run_stderr_large.exists(),
        "large run/stderr must be stripped"
    );
    assert!(run_stderr_small.exists(), "small run/stderr must survive");
    assert!(
        run_out_generated.exists(),
        "OUT_DIR generated files must survive"
    );
    assert!(lib_rlib.exists(), "regular library rlibs must survive");
}

#[test]
fn incremental_dir_dropped() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let inc = target.join("release/incremental");
    let deps = target.join("release/deps");
    touch_dir(&inc);
    write_bytes(
        &inc.join("s-abc/work-product.bin"),
        b"\0".repeat(1024).as_slice(),
    );
    write_bytes(&inc.join("s-abc/dep-graph.bin"), &[0u8; 256]);
    touch_dir(&deps);
    let rlib = deps.join("libfoo-aaaaaaaaaaaaa.rlib");
    write_bytes(&rlib, b"keep");

    let opts = StripTargetOptions {
        dry_run: false,
        strip_incremental: true,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 1, "the incremental/ dir is one entry");
    assert_eq!(report.entries[0].category, StripCategory::IncrementalDir);
    assert!(
        report.entries[0].size_bytes > 0,
        "size should account for contents"
    );
    assert!(!inc.exists(), "incremental/ must be removed");
    assert!(rlib.exists(), "deps/ must survive incremental strip");
}

#[test]
fn incremental_strip_no_op_when_dir_missing() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let deps = target.join("release/deps");
    touch_dir(&deps);
    write_bytes(&deps.join("libfoo.rlib"), b"keep");

    let opts = StripTargetOptions {
        dry_run: false,
        strip_incremental: true,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 0);
    assert!(deps.exists());
}

#[test]
fn stub_binary_dropped_at_profile_root() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let stub_unix = target.join("release/app");
    let stub_win = target.join("release/app.exe");
    let stub_pdb = target.join("release/app.pdb");
    let stub_dsym = target.join("release/app.dSYM");
    let deps = target.join("release/deps");
    let fingerprint = target.join("release/.fingerprint");
    let cargo_lock = target.join("release/.cargo-lock");
    write_bytes(&stub_unix, b"unix stub");
    write_bytes(&stub_win, b"win stub");
    write_bytes(&stub_pdb, b"pdb");
    touch_dir(&stub_dsym);
    write_bytes(&stub_dsym.join("Contents/Info.plist"), b"...");
    touch_dir(&deps);
    write_bytes(&deps.join("libfoo.rlib"), b"keep");
    touch_dir(&fingerprint);
    write_bytes(&fingerprint.join("foo-aaaa/invoked.timestamp"), b"");
    write_bytes(&cargo_lock, b"");

    let opts = StripTargetOptions {
        dry_run: false,
        strip_stub_binaries: true,
        ..StripTargetOptions::none(target)
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 4);
    for e in &report.entries {
        assert_eq!(e.category, StripCategory::StubBinary);
    }
    assert!(!stub_unix.exists());
    assert!(!stub_win.exists());
    assert!(!stub_pdb.exists());
    assert!(!stub_dsym.exists());
    assert!(deps.exists());
    assert!(fingerprint.exists());
    assert!(cargo_lock.exists(), ".cargo-lock survives stub strip");
}

#[test]
fn stub_binary_strip_ignores_subdirs_other_than_dsym() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    touch_dir(&target.join("release/deps"));
    touch_dir(&target.join("release/build"));
    touch_dir(&target.join("release/examples"));
    let stub = target.join("release/app.exe");
    write_bytes(&stub, b"stub");

    let opts = StripTargetOptions {
        dry_run: false,
        strip_stub_binaries: true,
        ..StripTargetOptions::none(target.clone())
    };
    let report = strip_target(&opts).unwrap();
    assert_eq!(report.deleted, 1);
    assert!(!stub.exists());
    assert!(target.join("release/deps").exists());
    assert!(target.join("release/build").exists());
    assert!(target.join("release/examples").exists());
}

#[test]
fn cook_preset_preserves_build_script_binaries_for_rematerialization() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let build_script = target.join("release/build/native-sys-aaaa/build-script-build");
    let build_output = target.join("release/build/native-sys-aaaa/output");
    write_bytes(&build_script, b"build script executable");
    write_bytes(&build_output, b"cargo:rerun-if-changed=native.c\n");

    let opts = StripTargetOptions::cook(target);
    strip_target(&opts).unwrap();

    assert!(
        build_script.exists(),
        "a rematerialized target must retain Cargo's build-script executable"
    );
    assert!(
        build_output.exists(),
        "build-script output must also survive"
    );
}

#[test]
fn cook_preset_enables_incremental_and_stub_strip() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let inc = target.join("release/incremental");
    touch_dir(&inc);
    write_bytes(&inc.join("foo"), &[0u8; 64]);
    let stub = target.join("release/app.exe");
    write_bytes(&stub, b"stub");
    let deps = target.join("release/deps");
    touch_dir(&deps);
    write_bytes(&deps.join("libfoo.rlib"), b"keep");

    let opts = StripTargetOptions::cook(target.clone());
    let report = strip_target(&opts).unwrap();
    assert!(report.deleted >= 2);
    assert!(!inc.exists());
    assert!(!stub.exists());
    assert!(deps.exists(), "deps/ survives cook trim");
    assert!(
        !opts.dry_run,
        "cook preset commits — caller controls dry-run separately"
    );
}

/// soldr#4487: `strip_target` must enforce `.cargo-lock` OS flock liveness
/// directly (both top-level and nested `<triple>/<profile>/.cargo-lock`) so no
/// caller can strip files out from under a live build, while stale unlocked
/// `.cargo-lock` files still allow stripping.
#[test]
fn strip_target_refuses_when_top_level_or_nested_cargo_lock_is_held() {
    for lock_rel in [".cargo-lock", "x86_64-unknown-linux-gnu/debug/.cargo-lock"] {
        let temp = TemporaryDirectory::new().unwrap();
        let target = temp.path().to_path_buf();
        let large = target.join("debug/build/foo-aaaa/stderr");
        let inc = target.join("debug/incremental/session/dep-graph.bin");
        write_bytes(&large, &vec![0u8; 200 * 1024]);
        write_bytes(&inc, b"live-incremental");

        let lock_path = target.join(lock_rel);
        let held = hold_cargo_lock(&lock_path);

        let opts = StripTargetOptions {
            dry_run: false,
            strip_incremental: true,
            ..StripTargetOptions::all(target.clone())
        };
        let err = strip_target(&opts)
            .expect_err("strip_target must refuse while .cargo-lock is actively held");
        assert!(
            matches!(err, StripError::ActiveCargoLock { .. }),
            "expected ActiveCargoLock for {lock_rel}, got {err}"
        );
        assert!(large.exists(), "locked target stderr must remain intact");
        assert!(inc.exists(), "locked target incremental must remain intact");

        // Once the build releases the lock, the stale unlocked sentinel does
        // not block stripping.
        drop(held);
        assert!(lock_path.exists());
        let report = strip_target(&opts).expect("unlocked stale .cargo-lock allows strip");
        assert_eq!(report.deleted, 2);
        assert!(!large.exists());
        assert!(!inc.exists());
    }
}

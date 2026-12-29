use super::*;

fn args(out_dir: &Path, crate_type: &str) -> Vec<String> {
    vec![
        "--crate-name".into(),
        "ban_x".into(),
        "src/lib.rs".into(),
        "--crate-type".into(),
        crate_type.into(),
        "--out-dir".into(),
        out_dir.to_string_lossy().into_owned(),
    ]
}

fn lib(name: &str) -> String {
    format!(
        "{}{name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

#[test]
fn profile_dir_is_derived_only_from_the_build_dir_layout() {
    let profile = Path::new("t").join("release");
    let out = profile
        .join("build")
        .join("ban_x")
        .join("71a8baebcfb0f93d")
        .join("out");
    assert_eq!(profile_dir_of_build_out(&out), Some(profile.clone()));
    assert_eq!(profile_dir_of_build_out(&profile.join("deps")), None);
    let bad_hash = profile.join("build").join("ban_x").join("xyz").join("out");
    assert_eq!(profile_dir_of_build_out(&bad_hash), None);
}

#[test]
fn only_cdylib_invocations_get_a_plan() {
    let out = Path::new("r/build/ban_x/0123456789abcdef/out");
    assert!(UpliftPlan::from_rustc_args(&args(out, "lib")).is_none());
    let plan = UpliftPlan::from_rustc_args(&args(out, "cdylib")).expect("plan");
    assert_eq!(plan.profile_dir, PathBuf::from("r"));
    assert_eq!(plan.crate_name, "ban_x");
}

/// soldr#3989: the suffixed copy materialized beside the plain library in the
/// build-dir out-dir must reach the profile dir cargo-dylint reads.
#[test]
fn suffixed_copy_is_uplifted_to_the_profile_dir() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let profile = temp.path().join("release");
    let out = profile
        .join("build")
        .join("ban_x")
        .join("0123456789abcdef")
        .join("out");
    std::fs::create_dir_all(&out).expect("mkdir");
    let suffixed = lib("ban_x@nightly-2026-11-13-x86_64-unknown-linux-gnu");
    let valid_lint = soldr_core::test_util::synthetic_elf_cdylib(true, b"lint");
    std::fs::write(out.join(&suffixed), &valid_lint).expect("write");
    std::fs::write(out.join(lib("ban_x")), &valid_lint).expect("write");
    std::fs::write(out.join(lib("other@nightly")), &valid_lint).expect("write");

    uplift_suffixed_library(&args(&out, "cdylib"));

    assert_eq!(
        std::fs::read(profile.join(&suffixed)).expect("uplifted"),
        valid_lint
    );
    assert!(!profile.join(lib("other@nightly")).exists());
}

/// soldr#4400: checkouts with the same lints share one library store, so
/// another run's cargo-dylint may be loading the suffixed library while this
/// run uplifts a new build. The new bytes must replace the directory entry
/// with a rename, never be written into the existing file: a hard link to the
/// old file stands in for a reader holding it and must keep the old bytes.
#[test]
fn uplift_replaces_the_suffixed_library_without_truncating_it() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let profile = temp.path().join("release");
    let out = profile
        .join("build")
        .join("ban_x")
        .join("0123456789abcdef")
        .join("out");
    std::fs::create_dir_all(&out).expect("mkdir");
    let suffixed = lib("ban_x@nightly-2026-11-13-x86_64-unknown-linux-gnu");
    let held = temp.path().join("held");
    let old_lib = soldr_core::test_util::synthetic_elf_cdylib(true, b"old library");
    let new_lib = soldr_core::test_util::synthetic_elf_cdylib(true, b"new");
    std::fs::write(&held, &old_lib).expect("write old");
    std::fs::hard_link(&held, profile.join(&suffixed)).expect("hard link");
    std::fs::write(out.join(&suffixed), &new_lib).expect("write new");

    uplift_suffixed_library(&args(&out, "cdylib"));

    assert_eq!(
        std::fs::read(&held).expect("read held"),
        old_lib,
        "the old library was rewritten in place"
    );
    assert_eq!(
        std::fs::read(profile.join(&suffixed)).expect("read new"),
        new_lib
    );
    let leftovers: Vec<_> = std::fs::read_dir(&profile)
        .expect("read profile")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(leftovers, vec![std::ffi::OsString::from(&suffixed)]);
}

/// soldr#4488 RED -> GREEN regression:
///
/// Upstream `dylint_internal::link::copy_library` calls `std::fs::copy`
/// directly onto the shared toolchain-suffixed `.so` when the destination
/// differs, truncating an inode mapped by concurrent Dylint drivers (`SIGBUS`
/// at an offset beyond the new length).
///
/// Pre-placing the suffixed library via same-directory temporary file + atomic
/// replace preserves the old inode for any live reader while exposing the full
/// new generation to new readers, and makes upstream's equality check skip its
/// in-place copy.
#[test]
fn preplace_preserves_live_reader_bytes_and_skips_upstream_inplace_copy() {
    use std::io::{Read, Seek, SeekFrom};

    const FAULT_OFFSET: u64 = 0x4000;
    let gen1 = soldr_core::test_util::synthetic_elf_cdylib(true, &vec![0xAAu8; 64 * 1024]);
    let gen2 = soldr_core::test_util::synthetic_elf_cdylib(true, &vec![0xBBu8; 4 * 1024]); // shorter than FAULT_OFFSET

    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let toolchain = "nightly-2026-11-13-x86_64-unknown-linux-gnu";
    let target_dir = temp.path().join("store-key").join(toolchain);
    let release_dir = target_dir.join("release");
    std::fs::create_dir_all(&release_dir).expect("mkdir release");

    let plain_path = release_dir.join(lib("ban_swallowed_child_stdio"));
    let suffixed_path = release_dir.join(suffixed_library_filename(
        "ban_swallowed_child_stdio",
        toolchain,
    ));

    // Demonstrate the RED hazard on a separate file: upstream `fs::copy`
    // truncates the live reader's inode in place past FAULT_OFFSET.
    let hazard_dst = temp.path().join("hazard-inplace.so");
    let hazard_src = temp.path().join("hazard-new.so");
    std::fs::write(&hazard_dst, &gen1).expect("write gen1 hazard");
    std::fs::write(&hazard_src, &gen2).expect("write gen2 hazard");
    let mut hazard_reader = std::fs::File::open(&hazard_dst).expect("open hazard reader");
    std::fs::copy(&hazard_src, &hazard_dst).expect("in-place copy");
    let mut hazard_buf = [0u8; 16];
    hazard_reader
        .seek(SeekFrom::Start(FAULT_OFFSET))
        .expect("seek hazard");
    let hazard_read = hazard_reader.read(&mut hazard_buf).expect("read hazard");
    assert_eq!(
        hazard_read, 0,
        "baseline hazard: in-place fs::copy truncates the live reader's inode below FAULT_OFFSET"
    );

    // GREEN path: seed gen1 on the shared suffixed library path and keep a
    // live reader handle (and inode identity) open across republication.
    std::fs::write(&suffixed_path, &gen1).expect("write gen1 suffixed");
    let mut live_reader = std::fs::File::open(&suffixed_path).expect("open live reader");
    let old_identity = crate::platform::fs::identity::hardlink_identity(
        &live_reader.metadata().expect("old metadata"),
    );

    // Cargo produces gen2 at the plain library path during
    // `DYLINT_BUILDING_LIBRARIES=1 cargo build --release --target-dir <target_dir>`.
    std::fs::write(&plain_path, &gen2).expect("write gen2 plain");
    let cargo_args = vec![
        "build".to_string(),
        "--release".to_string(),
        "--target-dir".to_string(),
        target_dir.to_string_lossy().into_owned(),
    ];

    preplace_suffixed_libraries_for_library_build(&cargo_args, Some(toolchain));

    // Existing live reader still observes complete, valid gen1 bytes at
    // FAULT_OFFSET on the unchanged inode.
    assert_eq!(
        live_reader.metadata().expect("live reader meta").len(),
        gen1.len() as u64,
        "live reader inode must never be truncated"
    );
    let mut old_slice = [0u8; 32];
    live_reader
        .seek(SeekFrom::Start(FAULT_OFFSET))
        .expect("seek live reader");
    live_reader
        .read_exact(&mut old_slice)
        .expect("read gen1 bytes at FAULT_OFFSET");
    assert_eq!(old_slice, [0xAAu8; 32]);

    // New readers opening the shared suffixed path observe the complete gen2
    // generation on a distinct inode.
    let new_bytes = std::fs::read(&suffixed_path).expect("read new generation");
    assert_eq!(new_bytes, gen2);
    let new_identity = crate::platform::fs::identity::hardlink_identity(
        &std::fs::metadata(&suffixed_path).expect("new metadata"),
    );
    if old_identity.is_some() && new_identity.is_some() {
        assert_ne!(
            old_identity, new_identity,
            "atomic replace must publish a new inode rather than mutating the old one"
        );
    }

    // Upstream `dylint_internal::link::copy_library` compares `plain_path` and
    // `suffixed_path` before calling `std::fs::copy`. Because they are already
    // byte-identical, upstream skips the in-place copy completely.
    assert!(
        files_equal(&plain_path, &suffixed_path),
        "suffixed library must match plain library so upstream copy_library skips fs::copy"
    );
}

#[test]
fn preplace_plan_handles_equals_target_dir_and_profiles_and_preserves_equal_mtime() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let toolchain = "nightly-2026-11-13-x86_64-unknown-linux-gnu";
    let target_dir = temp.path().join("store").join(toolchain);
    let release_dir = target_dir.join("release");
    std::fs::create_dir_all(&release_dir).expect("mkdir");

    let plain = release_dir.join(lib("ban_raw"));
    let suffixed = release_dir.join(suffixed_library_filename("ban_raw", toolchain));
    let valid_same = soldr_core::test_util::synthetic_elf_cdylib(true, b"same-bytes");
    std::fs::write(&plain, &valid_same).expect("write plain");
    std::fs::write(&suffixed, &valid_same).expect("write suffixed");
    let old_mtime = kernal_api::fs::FileTime::from_unix_time(1_700_000_000, 0);
    kernal_api::fs::set_file_mtime(&suffixed, old_mtime).expect("backdate suffixed");

    let args = vec![
        "build".to_string(),
        "--profile=release".to_string(),
        format!("--target-dir={}", target_dir.display()),
    ];
    preplace_suffixed_libraries_for_library_build(&args, None);

    let after = kernal_api::fs::FileTime::from_last_modification_time(
        &std::fs::metadata(&suffixed).expect("meta"),
    );
    assert_eq!(
        after, old_mtime,
        "equal content must not rewrite the suffixed library or bump its mtime"
    );
}

/// soldr#5656 RED -> GREEN: neither `uplift_suffixed_library` nor
/// `preplace_suffixed_libraries_for_library_build` may publish a 16 KB
/// symbol-less stub dylib lacking `dylint_version`.
#[test]
fn stub_dylib_without_dylint_version_is_refused_by_uplift_and_preplace() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let toolchain = "nightly-2026-11-13-aarch64-apple-darwin";
    let target_dir = temp.path().join("store").join(toolchain);
    let profile = target_dir.join("release");
    let out = profile
        .join("build")
        .join("ban_x")
        .join("0123456789abcdef")
        .join("out");
    std::fs::create_dir_all(&out).expect("mkdir");

    let stub = soldr_core::test_util::synthetic_macho_cdylib(false, &vec![0u8; 16 * 1024]);
    let suffixed = suffixed_library_filename("ban_x", toolchain);
    std::fs::write(out.join(&suffixed), &stub).expect("write stub in build out");
    uplift_suffixed_library(&args(&out, "cdylib"));
    assert!(
        !profile.join(&suffixed).exists(),
        "soldr#5656: uplift must refuse a symbol-less stub dylib"
    );

    let plain = profile.join(lib("ban_x"));
    std::fs::write(&plain, &stub).expect("write plain stub");
    let cargo_args = vec![
        "build".to_string(),
        "--release".to_string(),
        "--target-dir".to_string(),
        target_dir.to_string_lossy().into_owned(),
    ];
    preplace_suffixed_libraries_for_library_build(&cargo_args, Some(toolchain));
    assert!(
        !profile.join(&suffixed).exists(),
        "soldr#5656: preplace must refuse a symbol-less stub dylib"
    );
}

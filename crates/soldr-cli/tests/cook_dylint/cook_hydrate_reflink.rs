//! Cross-worktree Plane 2 `cook_hydrate` sealed-base reflink E2E test (soldr#4707).
//!
//! Proves:
//! - Pack cook archive in `wt-a`, delete `wt-a`, hydrate into `wt-b` & `wt-c`
//! - `cook/unpacked/<sha>/` is extracted once (second hydrate sees `AlreadyExisted`)
//! - Hydrated files in `target/` are writable (`mode & 0o200 != 0`), never
//!   hardlinked (`hard_link_count == 1`), preserve exact ns mtimes and `+x`
//! - Cargo reports `Fresh` for the cooked dependency (0 `build.rs` reruns,
//!   0 rustc invocations for the dependency)
//! - `cook_gc::cook_evict_pass` deletes `cook/unpacked/<sha>/` alongside `<sha>.tar.zst`

use soldr_cli::core::CommandEnvExt as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use soldr_cli::cache_lib::cook_archive::{
    cook_cache_dir, ensure_unpacked_cook_base, hydrate_via_unpacked_reflink, pack_cook_archive,
    unpacked_dir_for_sha,
};
use soldr_cli::cache_lib::cook_db_path;
use soldr_cli::cache_lib::cook_gc::cook_evict_pass;
use soldr_cli::cache_lib::cook_index::{self, CookEntry, CookKey};
use soldr_cli::cache_lib::reflink_tree::PublishOutcome;
use soldr_cli::core::{CookConfig, SoldrPaths};

use crate::common::{self, unique_temp_dir};

const CHECKSUM: &str =
    r#"{"files":{},"package":"0000000000000000000000000000000000000000000000000000000000000000"}"#;

fn cargo_bin() -> PathBuf {
    soldr_cli::core::EnvKey::Cargo
        .get_os()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cargo"))
}

fn write_cooked_dep_fixture(repo: &Path, vendor: &Path) {
    let dep = vendor.join("cooked-dep");
    fs::create_dir_all(dep.join("src")).expect("mkdir dep src");
    fs::write(
        dep.join("Cargo.toml"),
        "[package]\nname = \"cooked-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .expect("dep Cargo.toml");
    fs::write(
        dep.join("build.rs"),
        r#"fn main() {
    if let Ok(marker) = std::env::var("COOK_HYDRATE_BUILD_RS_MARKER") {
        let mut count: u32 = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        count += 1;
        std::fs::write(&marker, count.to_string()).expect("write marker");
    }
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    std::fs::write(
        std::path::Path::new(&out).join("gen.rs"),
        "pub const COOKED_VAL: u32 = 99;\n",
    )
    .expect("write gen.rs");
    println!("cargo:rerun-if-changed=build.rs");
}
"#,
    )
    .expect("dep build.rs");
    fs::write(
        dep.join("src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\npub fn cooked() -> u32 { COOKED_VAL }\n",
    )
    .expect("dep lib.rs");
    fs::write(dep.join(".cargo-checksum.json"), CHECKSUM).expect("dep checksum");

    fs::create_dir_all(repo.join("src")).expect("mkdir app src");
    fs::create_dir_all(repo.join(".cargo")).expect("mkdir .cargo");
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"cook_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [profile.dev]\ndebug = false\nincremental = false\n\n\
         [profile.dev.build-override]\ndebug = false\nincremental = false\n\n\
         [dependencies]\ncooked-dep = \"0.1.0\"\n",
    )
    .expect("app Cargo.toml");
    fs::write(
        repo.join("src/main.rs"),
        "fn main() { println!(\"{}\", cooked_dep::cooked()); }\n",
    )
    .expect("app main.rs");
    fs::write(
        repo.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"fixture\"\n\n[source.fixture]\ndirectory = \"{}\"\n",
            common::toml_string(vendor)
        ),
    )
    .expect("cargo config");
}

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir");
    for entry in fs::read_dir(src).expect("read_dir") {
        let entry = entry.expect("entry");
        let name = entry.file_name();
        if name == "target" {
            continue;
        }
        let target = dst.join(name);
        if entry.file_type().expect("ft").is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy");
        }
    }
}

/// The compiled build script under `<debug>/build`, in either Cargo layout:
/// the legacy `build/<pkg>-<hash>/build-script-build` or the build-dir layout
/// (`build/<pkg>/<hash>/out/build_script_build`) newer nightlies emit.
fn find_build_script_binary(debug_dir: &Path) -> Option<PathBuf> {
    const NAMES: [&str; 4] = [
        "build-script-build",
        "build-script-build.exe",
        "build_script_build",
        "build_script_build.exe",
    ];
    let mut pending = vec![debug_dir.join("build")];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).ok()?.flatten() {
            let path = entry.path();
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() {
                pending.push(path);
            } else if file_type.is_file() && NAMES.iter().any(|name| entry.file_name() == *name) {
                return Some(path);
            }
        }
    }
    None
}

fn assert_hydrated_file_invariants(target_b: &Path, unpacked_dir: &Path) {
    let build_bin_b =
        find_build_script_binary(&target_b.join("debug")).expect("build-script-build in wt-b");
    let rel_build_bin = build_bin_b.strip_prefix(target_b).expect("rel");
    let build_bin_base = unpacked_dir.join(rel_build_bin);

    let file_b = fs::File::open(&build_bin_b).expect("open build-script-build");
    let nlink = soldr_platform::fs::links::hard_link_count(&file_b).expect("hard_link_count");
    assert_eq!(
        nlink, 1,
        "target files must never be hardlinked (nlink == 1)"
    );
    if let Some(mode) = soldr_platform::fs::permissions::mode(&build_bin_b) {
        assert_ne!(mode & 0o200, 0, "hydrated file must be writable");
        assert_ne!(mode & 0o111, 0, "build-script-build must retain +x");
    }
    let mtime_base = fs::metadata(&build_bin_base)
        .expect("base meta")
        .modified()
        .expect("base mtime")
        .duration_since(UNIX_EPOCH)
        .expect("epoch");
    let mtime_b = fs::metadata(&build_bin_b)
        .expect("b meta")
        .modified()
        .expect("b mtime")
        .duration_since(UNIX_EPOCH)
        .expect("epoch");
    assert_eq!(
        (mtime_b.as_secs(), mtime_b.subsec_nanos()),
        (mtime_base.as_secs(), mtime_base.subsec_nanos()),
        "exact nanosecond mtime must be preserved into target/"
    );
}

fn assert_cook_gc_evicts_unpacked_base(
    paths: &SoldrPaths,
    sha256: [u8; 32],
    size_bytes: u64,
    tarball_path: &Path,
    unpacked_dir: &Path,
) {
    let db = cook_db_path(paths);
    let key = CookKey {
        recipe_hash: [0x11; 32],
        target_triple: soldr_cli::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
        profile: soldr_core::cargo_args::CargoProfile::Dev,
        channel: Some(soldr_cli::core::ToolchainChannel::parse("stable").unwrap()),
        rustc_version: soldr_cli::core::RustcVersionLine::parse("rustc 1.0.0").unwrap(),
    };
    let entry = CookEntry {
        sha256,
        size_bytes,
        created_unix_ms: 1,
        last_used_unix_ms: 1,
        origin_url_normalized: Some("https://github.com/forge-ci/soldr-cook-test".into()),
        branch_name: Some("main".into()),
        cook_cmd_summary: "cook".into(),
        compile_duration_ms: 5000,
        save_elapsed_ms: 100,
    };
    cook_index::upsert(&db, &key, &entry).expect("upsert cook entry");

    let cfg = CookConfig {
        auto_hydrate: true,
        max_age_days: 1,
        max_total_gb: 10,
        keep_per_origin: 0,
        ..CookConfig::default()
    };
    let gc_report = cook_evict_pass(paths, &cfg);
    assert_eq!(gc_report.time_evicted, 1);
    assert!(!tarball_path.exists(), "evicted tarball must be removed");
    assert!(
        !unpacked_dir.exists(),
        "cook_gc must remove cook/unpacked/<sha>/ alongside its tarball"
    );
}

#[test]
fn cross_worktree_plane2_cook_hydrate_reflink_e2e_and_gc() {
    let root = unique_temp_dir("plane2-cook-reflink");
    let vendor = root.join("vendor");
    let cargo_home = root.join("cargo-home");
    fs::create_dir_all(&cargo_home).expect("mkdir cargo_home");

    let wt_a = root.join("wt-a");
    let wt_b = root.join("wt-b");
    let wt_c = root.join("wt-c");
    write_cooked_dep_fixture(&wt_a, &vendor);

    // 1. Build dependency in wt-a so Cargo generates Cargo.lock + target/debug.
    let marker_a = root.join("build-rs-a.count");
    let out_a = Command::new(cargo_bin())
        .args(["check", "--offline", "-p", "cooked-dep"])
        .current_dir(&wt_a)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &cargo_home)
        .env_key(soldr_cli::core::EnvKey::CookHydrateBuildRsMarker, &marker_a)
        .env_remove_key(soldr_cli::core::EnvKey::CargoTargetDir)
        .env_remove_key(soldr_cli::core::EnvKey::RustcWrapper)
        .env_remove_key(soldr_cli::core::EnvKey::InSoldrPid)
        .output()
        .expect("cargo check wt-a");
    assert!(
        out_a.status.success(),
        "wt-a build failed:\n{}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert_eq!(
        fs::read_to_string(&marker_a).expect("marker a").trim(),
        "1",
        "build.rs must run once during wt-a cook"
    );

    copy_dir_all(&wt_a, &wt_b);
    copy_dir_all(&wt_a, &wt_c);

    let soldr_root = root.join("soldr-root");
    let paths = SoldrPaths::with_root(soldr_root);
    paths.ensure_dirs().expect("ensure dirs");
    let cook_dir = cook_cache_dir(&paths);
    let packed = pack_cook_archive(&wt_a.join("target/debug"), &cook_dir).expect("pack cook");

    fs::remove_dir_all(&wt_a).expect("delete wt-a completely");
    assert!(!wt_a.exists());

    // 2. Hydrate into wt-b -> extracts cook/unpacked/<sha>/ once and reflinks into wt-b/target.
    let target_b = wt_b.join("target");
    let (base_b, report_b) =
        hydrate_via_unpacked_reflink(&packed.path, &cook_dir, &packed.sha256, &target_b)
            .expect("hydrate wt-b");
    let unpacked_dir = unpacked_dir_for_sha(&cook_dir, &packed.sha256);
    assert_eq!(base_b, unpacked_dir);
    assert!(unpacked_dir.is_dir());
    assert!(report_b.files_written > 0);

    // 3. Hydrate into wt-c -> sealed base already exists (NOT re-extracted).
    let (_, outcome_c) =
        ensure_unpacked_cook_base(&packed.path, &cook_dir, &packed.sha256).expect("ensure c");
    assert_eq!(outcome_c, PublishOutcome::AlreadyExisted);
    let target_c = wt_c.join("target");
    let (_, report_c) =
        hydrate_via_unpacked_reflink(&packed.path, &cook_dir, &packed.sha256, &target_c)
            .expect("hydrate wt-c");
    assert_eq!(report_c.files_written, report_b.files_written);

    // 4. Verify writable, nlink == 1, exact ns mtime, and +x on build-script-build.
    assert_hydrated_file_invariants(&target_b, &unpacked_dir);

    // 5. Cargo in wt-b must report `Fresh cooked-dep` with ZERO build.rs reruns!
    let marker_b = root.join("build-rs-b.count");
    let out_b = Command::new(cargo_bin())
        .args([
            "check",
            "--color=never",
            "--offline",
            "-v",
            "-p",
            "cooked-dep",
        ])
        .current_dir(&wt_b)
        .env_key(soldr_cli::core::EnvKey::CargoHome, &cargo_home)
        .env_key(soldr_cli::core::EnvKey::CargoTermColor, "never")
        .env_key(soldr_cli::core::EnvKey::CookHydrateBuildRsMarker, &marker_b)
        .env_remove_key(soldr_cli::core::EnvKey::ClicolorForce)
        .env_remove_key(soldr_cli::core::EnvKey::ForceColor)
        .env_remove_key(soldr_cli::core::EnvKey::CargoTargetDir)
        .env_remove_key(soldr_cli::core::EnvKey::RustcWrapper)
        .env_remove_key(soldr_cli::core::EnvKey::InSoldrPid)
        .output()
        .expect("cargo check wt-b");
    let stderr_b = String::from_utf8_lossy(&out_b.stderr);
    assert!(out_b.status.success(), "wt-b check failed:\n{stderr_b}");
    assert!(stderr_b.contains("Fresh cooked-dep"), "{stderr_b}");
    assert!(!stderr_b.contains("Compiling cooked-dep"), "{stderr_b}");
    assert!(
        !marker_b.exists(),
        "build.rs must not rerun after hydration"
    );

    // 6. Verify `cook_gc::cook_evict_pass` cleans `cook/unpacked/<sha>/` alongside `<sha>.tar.zst`.
    assert_cook_gc_evicts_unpacked_base(
        &paths,
        packed.sha256,
        packed.size_bytes,
        &packed.path,
        &unpacked_dir,
    );
}

//! Explicit-only performance proof for Track 4A (`forge-ci/soldr#4636`):
//! seeding pre-built registry units from a sibling worktree target dir via
//! `seed_registry_and_git_units_from_sibling` beats compiling those registry
//! crates fresh via `rustc` in a newly created worktree.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use soldr_cli::cargo_front_door::cook_sibling_seed::{
    seed_registry_and_git_units_from_sibling, CargoHomeDir, DestTargetDir, ProfileDirName,
    SiblingSeedOptions, SiblingTargetDir, WorktreeRoot,
};

fn build_registry_crate(rustc: &str, src: &Path, deps_dir: &Path, fp_dir: &Path, name: &str) {
    let rlib = deps_dir.join(format!("lib{name}-0123456789abcdef.rlib"));
    let dep_info = deps_dir.join(format!("lib{name}-0123456789abcdef.d"));
    let status = Command::new(rustc)
        .args([
            "--crate-type=lib",
            "--edition=2021",
            "--emit=link,dep-info",
            "--crate-name",
            name,
            "-o",
        ])
        .arg(&rlib)
        .arg(src)
        .status()
        .expect("spawn rustc");
    assert!(status.success(), "rustc failed for {name}");
    assert!(dep_info.is_file(), "dep-info missing for {name}");
    let unit_fp = fp_dir.join(format!("{name}-0123456789abcdef"));
    fs::create_dir_all(&unit_fp).unwrap();
    fs::write(unit_fp.join(format!("lib-{name}")), b"{\"rustc\":1}").unwrap();
}

#[test]
#[ignore = "perf: explicit execution only"]
fn perf_sibling_seed_beats_fresh_worktree_registry_compiles() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let cargo_home = tmp.path().join("cargo-home");
    let sibling_ws = tmp.path().join("wt-sibling");
    let sibling_target = sibling_ws.join("target");
    let sib_deps = sibling_target.join("debug/deps");
    let sib_fp = sibling_target.join("debug/.fingerprint");
    fs::create_dir_all(&sib_deps).unwrap();
    fs::create_dir_all(&sib_fp).unwrap();

    let rustc = soldr_cli::core::EnvKey::Rustc
        .var()
        .unwrap_or_else(|_| "rustc".to_owned());
    let unit_count = 16usize;
    let mut crate_srcs = Vec::with_capacity(unit_count);
    for idx in 0..unit_count {
        let name = format!("regcrate_{idx:02}");
        let src = cargo_home.join(format!(
            "registry/src/index.crates.io-perf/{name}-1.0.0/src/lib.rs"
        ));
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        let body = format!(
            "pub fn compute_{idx}(x: u64) -> u64 {{ x.wrapping_mul({}).wrapping_add({idx}) }}\n",
            idx + 17
        );
        fs::write(&src, body).unwrap();
        build_registry_crate(&rustc, &src, &sib_deps, &sib_fp, &name);
        crate_srcs.push((name, src));
    }

    // Baseline: fresh worktree compiles all 16 registry units via rustc.
    let cold_target = tmp.path().join("wt-cold/target");
    let cold_deps = cold_target.join("debug/deps");
    let cold_fp = cold_target.join("debug/.fingerprint");
    fs::create_dir_all(&cold_deps).unwrap();
    fs::create_dir_all(&cold_fp).unwrap();
    let t_cold = Instant::now();
    for (name, src) in &crate_srcs {
        build_registry_crate(&rustc, src, &cold_deps, &cold_fp, name);
    }
    let cold_ns = t_cold.elapsed().as_nanos() as u64;

    // Seeded: fresh worktree harvests all 16 registry units from sibling target dir.
    let seeded_target = tmp.path().join("wt-seeded/target");
    let t_seed = Instant::now();
    let report = seed_registry_and_git_units_from_sibling(&SiblingSeedOptions {
        sibling_workspace: WorktreeRoot::new(sibling_ws),
        sibling_target: SiblingTargetDir::new(sibling_target),
        dest_target: DestTargetDir::new(seeded_target.clone()),
        target_triple: None,
        profile: ProfileDirName::debug(),
        dest_cargo_home: CargoHomeDir::new(cargo_home),
        sibling_cargo_home: None,
    })
    .expect("seed from sibling");
    let seed_ns = t_seed.elapsed().as_nanos() as u64;

    assert_eq!(report.units_seeded, unit_count as u64);
    let speedup = (cold_ns as f64) / (seed_ns.max(1) as f64);
    eprintln!(
        "[perf 4A sibling_seed] {unit_count} registry crates cold_rustc_ns={cold_ns} sibling_seed_ns={seed_ns} speedup={speedup:.2}x (reflinked={} copied={})",
        report.files_reflinked, report.files_copied
    );
    assert!(
        seed_ns < cold_ns,
        "sibling seed ({seed_ns}ns) must beat fresh rustc compiles ({cold_ns}ns)"
    );
}

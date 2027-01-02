//! A first-party build script that compiles C inside its `OUT_DIR` must hit
//! from a fresh target dir (soldr#3860).
//!
//! openssl-src copies its sources into `OUT_DIR`, runs the compiler there,
//! and passes `-DENGINESDIR="<OUT_DIR>/..."` to every compile. Through the
//! front door every such compile missed from a fresh `CARGO_TARGET_DIR`: Soldr
//! sets `ZCCACHE_WORKTREE_ROOT`, which kept the key rooted at the worktree,
//! so each compile was keyed by its target dir, and the `-D` value re-keyed
//! it again. The fixture is that shape in miniature: three C units staged in
//! `OUT_DIR`, each given a define naming `OUT_DIR` and `-MMD` (as openssl's
//! Makefile does), of which one embeds the define.

use crate::agent_worktree_share::{archived_session_stats, read_json, u64_field, FixtureGuard};
use crate::common;
use crate::common::unique_temp_dir;
use crate::out_dir_cross_worktree::soldr_cargo_check;
use std::fs;
use std::path::Path;

/// `build.rs`: stage `u0.c`..`u2.c` in `OUT_DIR` and compile each there with
/// the injected `CC` (`<zccache-soldr shim> <compiler>`). Only `u2.c` uses
/// the `OUT_DIR`-bearing define.
const BUILD_RS: &str = r#"use std::path::Path;
fn main() {
    let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let mut words = cc.split_whitespace();
    let program = words.next().expect("CC names a program");
    let launcher: Vec<&str> = words.collect();
    let mut children = Vec::with_capacity(3);
    for index in 0..3 {
        let body = if index == 2 {
            "const char *dir(void) { return DIR; }\n".to_string()
        } else {
            format!("int unit_{index}(void) {{ return {index}; }}\n")
        };
        std::fs::write(Path::new(&out).join(format!("u{index}.c")), body).unwrap();
        let child = std::process::Command::new(program)
            .args(&launcher)
            .current_dir(&out)
            .arg("-O0")
            .arg("-g")
            .arg(format!("-DDIR=\"{out}/engines\""))
            .args(["-MMD", "-MF", &format!("u{index}.d")])
            .args(["-c", &format!("u{index}.c"), "-o", &format!("u{index}.o")])
            .spawn()
            .expect("spawn CC");
        children.push((index, child));
    }
    for (index, mut child) in children {
        let status = child.wait().expect("wait CC");
        assert!(status.success(), "compile u{index}.c failed");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
"#;

fn write_crate(dir: &Path) {
    fs::create_dir_all(dir.join("src")).expect("create crate src");
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"c_out_dir\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         build = \"build.rs\"\n\n\
         [profile.dev]\ndebug = false\nincremental = false\n\n\
         [profile.dev.build-override]\ndebug = false\nincremental = false\n",
    )
    .expect("write manifest");
    fs::write(dir.join("build.rs"), BUILD_RS).expect("write build.rs");
    fs::write(dir.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").expect("write lib.rs");
}

#[test]
fn build_script_c_in_out_dir_hits_from_a_fresh_target_dir() {
    if soldr_platform::host::facts::os() != soldr_platform::host::facts::HostOs::Linux {
        return;
    }
    let workdir = unique_temp_dir("c-out-dir-cross-target");
    let cache_dir = workdir.join("shared-cache");
    let home = workdir.join("home");
    fs::create_dir_all(&home).expect("create isolated home");
    let _broker = common::BrokerHomeGuard::new(&cache_dir, &home);
    let guard = FixtureGuard::new(workdir.clone(), cache_dir.clone()).with_home(home.clone());
    let repo = workdir.join("repo");
    write_crate(&repo);

    // One archived session per build; pick the one this build added.
    let check = |target: &str| {
        let history = cache_dir.join("cache/zccache/history");
        let before = if history.is_dir() {
            archived_session_stats(&cache_dir)
        } else {
            Vec::new()
        };
        let output = soldr_cargo_check(&repo, &cache_dir, &home, Some(&workdir.join(target)));
        let added = archived_session_stats(&cache_dir)
            .into_iter()
            .find(|path| !before.contains(path))
            .unwrap_or_else(|| panic!("no session stats archived by {target}: {output}"));
        (output, read_json(&added))
    };
    let (cold_output, cold) = check("target-first");
    assert!(
        u64_field(&cold, "misses") >= 3,
        "the cold build must compile the three C units: {cold:#?}\n{cold_output}"
    );
    let (warm_output, warm) = check("target-second");
    assert_eq!(
        u64_field(&warm, "misses"),
        1,
        "only u2.c, which embeds its OUT_DIR, may miss from a fresh target dir: \
         {warm:#?}\n{warm_output}"
    );
    assert!(u64_field(&warm, "hits") >= 2, "{warm:#?}\n{warm_output}");
    let object = find_file(&workdir.join("target-second"), "u2.o")
        .unwrap_or_else(|| panic!("u2.o in the second target dir: {warm_output}"));
    let embedding = fs::read(object).expect("read u2.o");
    let first = workdir.join("target-first");
    let needle = first.to_string_lossy();
    assert!(
        !embedding
            .windows(needle.len())
            .any(|window| window == needle.as_bytes()),
        "u2.o must not name the first target dir"
    );
    guard.stop_and_assert_exited();
}

/// The first file named `name` under `dir` (either Cargo build-dir layout).
pub(crate) fn find_file(dir: &Path, name: &str) -> Option<std::path::PathBuf> {
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if path.file_name().is_some_and(|file| file == name) {
            return Some(path);
        }
    }
    None
}

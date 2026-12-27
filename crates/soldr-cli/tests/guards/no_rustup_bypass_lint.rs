//! soldr#4847: toolchain installs go through one funnel.
//!
//! soldr#4832 traced corrupted toolchains to rustup mutations that ran
//! outside the per-home lock. The funnel (`toolchain_funnel`, soldr#4836)
//! closed the known ones; this static lint keeps new ones from appearing.
//! In production code under `crates/` it flags three shapes, each with its
//! own reviewed allowlist:
//!
//! - a rustup argv that installs or removes something
//!   (`"toolchain", "install"`, `"target", "add"`, ...);
//! - a spawn of the bare PATH name, `Command::new("rustup")`, which skips
//!   `rustup_binary()` and so the managed or test rustup;
//! - the literal Rust dist host, which is how a download bypasses rustup.
//!
//! It is a source scan, not a proof: an argv assembled from variables is not
//! seen. Test code is exempt.

use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

/// One banned shape and the files reviewed as allowed to contain it.
struct Ban {
    what: &'static str,
    /// Matched against the file's production text with comments and all
    /// whitespace removed, so an argv split across lines still matches.
    needles: &'static [&'static str],
    allowed: &'static [(&'static str, &'static str)],
}

const MUTATING_ARGV: Ban = Ban {
    what: "rustup install/remove argv",
    needles: &[
        r#""toolchain","install""#,
        r#""toolchain","uninstall""#,
        r#""component","add""#,
        r#""component","remove""#,
        r#""target","add""#,
        r#""target","remove""#,
    ],
    allowed: &[
        (
            "crates/soldr-cli/src/blessed_build.rs",
            "llvm-tools-preview component add for Darwin dsymutil, run under the home lock (soldr#4836)",
        ),
        (
            "crates/soldr-cli/src/cargo_front_door/component_install.rs",
            "component add, run under the home lock",
        ),
        (
            "crates/soldr-cli/src/gc/rustup_toolchain.rs",
            "GC uninstall, under the non-waiting home lock",
        ),
        (
            "crates/soldr-cli/src/toolchain.rs",
            "pinned toolchain install, run under the home lock",
        ),
        (
            "crates/soldr-cli/src/toolchain_lower.rs",
            "lower-backed target and component adds, run under the home lock",
        ),
        (
            "crates/soldr-cli/src/toolchain_lower_cache.rs",
            "lower-cache image install, run under the home lock (soldr#4836)",
        ),
        (
            "crates/soldr-cli/src/toolchain_provision.rs",
            "managed rust-std reinstall escalation, run inside the held home lock (soldr#4841)",
        ),
        (
            "crates/soldr-cli/src/toolchain_readiness.rs",
            "pinned install, repair uninstall and reinstall, all inside the home lock",
        ),
        (
            "crates/soldr-cli/src/toolchain_std_libs.rs",
            "target add and std repair, run under the home lock",
        ),
    ],
};

const BARE_SPAWN: Ban = Ban {
    what: r#"Command::new("rustup")"#,
    needles: &[r#"Command::new("rustup")"#],
    allowed: &[
        (
            "crates/soldr-cli/src/gc/auto_reclaim.rs",
            "read-only `toolchain list` probe; the bare name avoids bootstrapping rustup from GC",
        ),
        (
            "crates/soldr-cli/src/gc/cargo_native.rs",
            "read-only `toolchain list` probe and `rustup run`; never installs",
        ),
        (
            "crates/soldr-cli/src/toolchain.rs",
            "placeholder command used only to read the homes applied to it; never spawned (soldr#3567)",
        ),
        (
            "crates/soldr-core/src/core/toolchain_resolve.rs",
            "read-only `rustup which`; soldr-core cannot call the CLI's rustup_binary()",
        ),
    ],
};

const DIST_HOST: Ban = Ban {
    what: "the Rust dist host literal",
    needles: &["static.rust-lang.org"],
    allowed: &[
        ("crates/soldr-cli/src/cli_args.rs", "help text"),
        (
            "crates/soldr-cli/src/toolchain_lower_cache.rs",
            "default dist server for the lower-cache image",
        ),
        (
            "crates/soldr-fetch/src/fetch/rustup_plan.rs",
            "the public dist server, to plan from its manifest; fetches no archive (soldr#4852)",
        ),
        (
            "crates/soldr-fetch/src/fetch/rustup_init.rs",
            "rustup-init bootstrap download, under the home lock (soldr#4837)",
        ),
        (
            "crates/soldr-fetch/src/fetch/stream_download/download_mirror.rs",
            "mirror host table",
        ),
        (
            "crates/soldr-fetch/src/fetch/stream_download/proxy/ecosystems.rs",
            "download proxy route table",
        ),
        (
            "crates/soldr-fetch/src/fetch/stream_download/proxy/routes.rs",
            "download proxy route table",
        ),
    ],
};

const BANS: &[&Ban] = &[&MUTATING_ARGV, &BARE_SPAWN, &DIST_HOST];

fn walk_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if !matches!(name.as_str(), "tests" | "target" | "benches" | "fixtures") {
                walk_rs_files(&path, out);
            }
        } else if name.ends_with(".rs") && !name.contains("test") {
            out.push(path);
        }
    }
}

/// Production text (with `#[cfg(test)]` items stripped via `cfg_test_strip`)
/// with comment lines and whitespace removed.
fn squeezed_production(text: &str) -> String {
    crate::cfg_test_strip::strip_cfg_test_items(text)
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::chars)
        .filter(|ch| !ch.is_whitespace())
        .collect()
}

fn violates(ban: &Ban, text: &str) -> bool {
    let squeezed = squeezed_production(text);
    ban.needles.iter().any(|needle| squeezed.contains(needle))
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

#[test]
fn toolchain_installs_stay_inside_the_funnel() {
    let root = common::workspace_root();
    let mut files = Vec::new();
    walk_rs_files(&root.join("crates"), &mut files);
    let mut offenders = Vec::new();
    for path in files {
        let rel = relative(&root, &path);
        let text = fs::read_to_string(&path).unwrap_or_default();
        for ban in BANS {
            if violates(ban, &text) && !ban.allowed.iter().any(|(allowed, _)| *allowed == rel) {
                offenders.push(format!("{rel}: {}", ban.what));
            }
        }
    }
    offenders.sort();
    assert!(
        offenders.is_empty(),
        "soldr#4847: unreviewed toolchain-install bypass. Route a rustup \
         mutation through `toolchain_funnel::run_mutation` and a spawn \
         through `rustup_binary()`, or add the file to the matching \
         allowlist with a reason: {offenders:#?}"
    );
}

#[test]
fn the_allowlists_have_no_stale_entries() {
    let root = common::workspace_root();
    for ban in BANS {
        for (rel, why) in ban.allowed {
            let text = fs::read_to_string(root.join(rel)).unwrap_or_default();
            assert!(
                violates(ban, &text),
                "{rel} ({why}) no longer contains {}; drop it from the allowlist",
                ban.what
            );
        }
    }
}

/// RED -> GREEN for the scan itself: each shape is caught, including an argv
/// split across lines, and comments and test modules are not.
#[test]
fn the_scan_catches_each_shape_and_ignores_comments_and_tests() {
    let split_argv = "fn f(c: &mut Command) {\n    c.args([\n        \"toolchain\",\n        \"install\",\n    ]);\n}\n";
    assert!(violates(&MUTATING_ARGV, split_argv));
    assert!(violates(
        &BARE_SPAWN,
        "let c = std::process::Command::new(\"rustup\");"
    ));
    assert!(violates(
        &DIST_HOST,
        "const U: &str = \"https://static.rust-lang.org/dist\";"
    ));

    assert!(!violates(
        &MUTATING_ARGV,
        "// c.args([\"target\", \"add\"]);\n"
    ));
    assert!(!violates(
        &BARE_SPAWN,
        "fn f() {}\n#[cfg(test)]\nmod tests { fn g() { Command::new(\"rustup\"); } }\n"
    ));
    assert!(!violates(
        &BARE_SPAWN,
        "#[cfg(test)]\nfn helper() { Command::new(\"rustup\"); }\nfn prod() {}\n"
    ));
    assert!(violates(
        &BARE_SPAWN,
        "#[cfg(test)]\nuse std::path::PathBuf;\nfn prod() { Command::new(\"rustup\"); }\n"
    ));
    assert!(violates(
        &MUTATING_ARGV,
        "#[cfg(test)]\nfn helper() {}\nfn prod(c: &mut Command) { c.args([\"target\", \"add\"]); }\n"
    ));
    assert!(!violates(
        &MUTATING_ARGV,
        "c.args([\"toolchain\", \"list\"]);"
    ));
}

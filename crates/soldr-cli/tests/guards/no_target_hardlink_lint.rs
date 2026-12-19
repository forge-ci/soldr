//! soldr#4382: nothing soldr materializes into a cargo `target/` may share an
//! inode with a store blob. Delivery into a target dir is a reflink where the
//! store and the target share a CoW volume, otherwise a plain copy -- never a
//! hardlink (`gc target_dedupe`, the zccache mode injection, cook hydrate).
//!
//! This is a static source lint: every `hard_link(` call in production code
//! must be on the reviewed allowlist below, each entry writing somewhere that
//! is *not* a cargo target dir. A new call site fails here until it is
//! reviewed against the invariant. Test code is exempt (tests build
//! hardlinked fixtures on purpose).

use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

/// Reviewed `hard_link(` call sites, none of which writes into a target dir.
const ALLOWED: &[(&str, &str)] = &[
    (
        "crates/soldr-fetch/src/fetch/extract_cache.rs",
        "materializes catalogue tools and SDKs from the extracted-tree cache into toolchain stores",
    ),
    (
        "crates/soldr-fetch/src/fetch/xwin_cache.rs",
        "xwin SDK alias inside the soldr cache",
    ),
    (
        "crates/soldr-core/src/self_relocate.rs",
        "content-addressed daemon runtime image under the soldr root",
    ),
    (
        "crates/soldr-platform/src/platform/fs/delivery_probe.rs",
        "capability probe on scratch files it removes",
    ),
    (
        "crates/soldr-cache/src/toolchain_store.rs",
        "toolchain CAS under the soldr root",
    ),
    (
        "crates/soldr-cli/src/cc_clang_cross.rs",
        "sibling clang tool names under the soldr root",
    ),
    (
        "crates/soldr-daemon/src/daemon/route_claim_prune.rs",
        "restores a route-claim file in the daemon state dir",
    ),
    (
        "crates/soldr-cli/src/shim_materialize.rs",
        "multicall shim names next to the soldr binary",
    ),
];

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

/// Lines before the trailing `#[cfg(test)] mod` that call `hard_link(`.
/// The in-file test module convention is a trailing `#[cfg(test)]` module,
/// so everything after it is test code. A `#[cfg(test)]` on any other item
/// (a helper fn, a thread_local) does not end the production code.
fn production_hard_link_lines(text: &str) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    let test_module_start = lines
        .iter()
        .enumerate()
        .find(|(index, line)| {
            line.trim() == "#[cfg(test)]"
                && lines[index + 1..]
                    .iter()
                    .map(|next| next.trim())
                    .find(|next| !next.is_empty() && !next.starts_with("#["))
                    .is_some_and(|item| {
                        item.starts_with("mod ")
                            || item.starts_with("pub mod ")
                            || item.starts_with("pub(crate) mod ")
                    })
        })
        .map_or(lines.len(), |(index, _)| index);
    lines[..test_module_start]
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            let line = line.trim_start();
            !line.starts_with("//")
                && (line.contains("::hard_link(") || line.starts_with("hard_link("))
        })
        .map(|(index, _)| index + 1)
        .collect()
}

/// A `#[cfg(test)]` on a single item (a test-only helper or thread_local)
/// is not the trailing test module: production code after it must still be
/// scanned. #5196 added such items to toolchain_store.rs, which hid its
/// hard links and made the allowlist entry look stale.
#[test]
fn a_cfg_test_item_does_not_hide_later_production_hard_links() {
    let text = "#[cfg(test)]\nfn helper() {}\n\nfn store() {\n    std::fs::hard_link(a, b)?;\n}\n\n#[cfg(test)]\n#[path = \"x_tests.rs\"]\nmod tests;\nfn after() { std::fs::hard_link(c, d); }\n";
    assert_eq!(production_hard_link_lines(text), vec![5]);
}

#[test]
fn hard_link_call_sites_are_reviewed_against_the_target_invariant() {
    let root = common::workspace_root();
    let mut files = Vec::new();
    walk_rs_files(&root.join("crates"), &mut files);
    let mut offenders = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(&path).unwrap_or_default();
        let lines = production_hard_link_lines(&text);
        if !lines.is_empty() && !ALLOWED.iter().any(|(allowed, _)| *allowed == rel) {
            offenders.push(format!("{rel}:{lines:?}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "soldr#4382: unreviewed hard_link call sites (a target/ write must \
         reflink or copy, never hardlink): {offenders:#?}"
    );
}

#[test]
fn the_allowlist_has_no_stale_entries() {
    let root = common::workspace_root();
    for (rel, why) in ALLOWED {
        let text = fs::read_to_string(root.join(rel)).unwrap_or_default();
        assert!(
            !production_hard_link_lines(&text).is_empty(),
            "{rel} ({why}) no longer hardlinks; drop it from the allowlist"
        );
    }
}

#[test]
fn target_dedupe_never_hardlinks() {
    let root = common::workspace_root();
    let text = fs::read_to_string(root.join("crates/soldr-cli/src/gc/target_dedupe.rs")).unwrap();
    assert!(
        production_hard_link_lines(&text).is_empty(),
        "gc target_dedupe must reflink or skip, never hardlink (soldr#4372/#4382)"
    );
}

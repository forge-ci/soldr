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
        "crates/soldr-daemon/src/zccache_embedded_adopt.rs",
        "copies an idle sibling zccache store into a staging dir under daemon-state during EXDEV adoption",
    ),
    (
        "crates/soldr-cli/src/shim_materialize.rs",
        "multicall shim names next to the soldr binary",
    ),
    (
        "crates/soldr-cli/src/broker_spawn_staging.rs",
        "stages the stable broker image into the user's broker directory, never into a cargo target dir",
    ),
    (
        "_vender/zccache/crates/zccache-daemon-core/src/daemon/server/persist/artifact_io.rs",
        "zccache store direction for explicit non-Cargo native LINK/REFLINK_OR_LINK_OR_COPY only (Cargo target/ paths demoted)",
    ),
    (
        "_vender/zccache/crates/zccache-daemon-core/src/daemon/server/persist/fs_caps.rs",
        "zccache capability probe on scratch files it creates and removes",
    ),
    (
        "_vender/zccache/crates/zccache-daemon-core/src/daemon/server/persist/write_cached.rs",
        "zccache standalone non-Cargo C/C++ delivery under explicit ZCCACHE_MODE=LINK only (Cargo target/ paths demoted)",
    ),
];

/// Exact test-file filter (`Adv-2-09`): avoids `!name.contains("test")`, which
/// silently skipped production files like `attest_snapshot.rs`,
/// `test_harness_admission.rs`, and `test_capacity_runner.rs`.
fn is_test_source_filename(name: &str) -> bool {
    name == "tests.rs"
        || name == "test_support.rs"
        || name == "test_util.rs"
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.rs")
}

fn walk_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if !matches!(
                name.as_str(),
                "tests"
                    | "target"
                    | "benches"
                    | "fixtures"
                    | "examples"
                    | "test_support"
                    | "zccache-test-support"
            ) && !name.starts_with('.')
            {
                walk_rs_files(&path, out);
            }
        } else if name.ends_with(".rs") && !is_test_source_filename(&name) {
            out.push(path);
        }
    }
}

/// True if `line` contains a call to `hard_link(` at a word boundary (catching
/// `std::fs::hard_link(`, `fs::hard_link(`, bare `hard_link(`, and
/// `ops.hard_link(` while ignoring `is_hard_link(` and `fn hard_link(`
/// declarations).
fn line_calls_hard_link(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let needle = "hard_link";
    let mut offset = 0;
    while let Some(pos) = trimmed[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        let preceded_by_ident =
            start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let rest = trimmed[end..].trim_start();
        let followed_by_paren = rest.starts_with('(');
        let is_fn_decl = trimmed[..start].trim_end().ends_with("fn")
            && trimmed[..start]
                .trim_end()
                .strip_suffix("fn")
                .is_none_or(|before| {
                    before
                        .as_bytes()
                        .last()
                        .is_none_or(|&b| !(b.is_ascii_alphanumeric() || b == b'_'))
                });
        if !preceded_by_ident && followed_by_paren && !is_fn_decl {
            return true;
        }
        offset = end;
    }
    false
}

/// Non-test lines that call `hard_link(`, preserving 1-based line numbers.
fn production_hard_link_lines(text: &str) -> Vec<usize> {
    let production = crate::cfg_test_strip::strip_cfg_test_items(text);
    production
        .lines()
        .enumerate()
        .filter(|(_, line)| line_calls_hard_link(line))
        .map(|(index, _)| index + 1)
        .collect()
}

/// A `#[cfg(test)]` on a single item (a test-only helper, thread_local, or
/// external `mod tests;`) strips only that item: production code after it must
/// still be scanned, while calls inside `#[cfg(test)]` items/modules are skipped.
#[test]
fn a_cfg_test_item_does_not_hide_later_production_hard_links() {
    let text = "\
#[cfg(test)]
fn helper() { fs::hard_link(x, y); }

fn store() {
    fs::hard_link(a, b)?;
}

#[cfg(test)]
#[path = \"x_tests.rs\"]
mod tests;
fn after() { fs::hard_link(c, d); }

#[cfg(test)]
mod inline_tests {
    fn t() { fs::hard_link(e, f); }
}
";
    assert_eq!(production_hard_link_lines(text), vec![5, 11]);
}

#[test]
fn filename_filter_scans_production_files_containing_test_substring() {
    assert!(!is_test_source_filename("attest_snapshot.rs"));
    assert!(!is_test_source_filename("latest_state.rs"));
    assert!(!is_test_source_filename("test_harness_admission.rs"));
    assert!(!is_test_source_filename("test_capacity_runner.rs"));
    assert!(is_test_source_filename("tests.rs"));
    assert!(is_test_source_filename("test_support.rs"));
    assert!(is_test_source_filename("test_util.rs"));
    assert!(is_test_source_filename("foo_tests.rs"));
    assert!(is_test_source_filename("foo_test.rs"));
}

#[test]
fn line_matcher_catches_unqualified_and_method_hard_link_calls_without_false_positives() {
    assert!(line_calls_hard_link("    std::fs::hard_link(a, b)?;"));
    assert!(line_calls_hard_link("    if hard_link(a, b).is_ok() {"));
    assert!(line_calls_hard_link("    ops.hard_link(src, dst)?;"));
    assert!(!line_calls_hard_link("    // fs::hard_link(a, b)"));
    assert!(!line_calls_hard_link("    if entry.is_hard_link() {"));
    assert!(!line_calls_hard_link(
        "    fn hard_link(&self, a: &Path, b: &Path) -> io::Result<()> {"
    ));
}

#[test]
fn hard_link_call_sites_are_reviewed_against_the_target_invariant() {
    let root = common::workspace_root();
    let mut files = Vec::new();
    walk_rs_files(&root.join("crates"), &mut files);
    walk_rs_files(&root.join("_vender/zccache/crates"), &mut files);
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

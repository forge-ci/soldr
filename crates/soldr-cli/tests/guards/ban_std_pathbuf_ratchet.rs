//! Bidirectional zero-slack guard for `ban_std_pathbuf` legacy allowlists
//! (soldr#5839, parent soldr#5818).
//!
//! Pairs with `dylints/soldr_dylints/src/ban_std_pathbuf.rs` so standard
//! workspace nextest (`--test guards`) rejects any stale, missing, duplicate,
//! unsorted, out-of-scope, or permanently-exempt entry in:
//! - `dylints/soldr_dylints/src/ban_std_pathbuf_allowlist.txt`
//! - `dylints/soldr_dylints/src/ban_std_pathbuf_zccache_allowlist.txt`
//!
//! Uses [`crate::cfg_test_strip::strip_cfg_test_items`] so test-only `PathBuf`
//! usages (`#[cfg(test)]` helpers/modules) and `//` comments cannot mask a
//! migrated production file and leave slack in the ratchet.

use crate::common;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

const SOLDR_ALLOWLIST_REL: &str = "dylints/soldr_dylints/src/ban_std_pathbuf_allowlist.txt";
const ZCCACHE_ALLOWLIST_REL: &str =
    "dylints/soldr_dylints/src/ban_std_pathbuf_zccache_allowlist.txt";

const PERMANENT_EXEMPTIONS: &[&str] = &[
    "crates/soldr-core/src/core/normalized_path.rs",
    "_vender/zccache/crates/zccache-core/src/path.rs",
    "crates/zccache-core/src/path.rs",
];

const PATHBUF_SIGNALS: &[&str] = &[
    "PathBuf",
    ".to_path_buf(",
    ".into_path_buf(",
    ".join(",
    ".with_extension(",
    ".with_file_name(",
    "canonicalize(",
    "current_dir(",
    "current_exe(",
    "temp_dir(",
    "read_link(",
    ".path()",
    ".to_owned()",
    ".into()",
    "Into::into",
    "ToOwned",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct AllowlistEntry {
    rel_path: String,
    inferred_symbol: Option<String>,
}

fn parse_allowlist(raw: &str) -> Vec<AllowlistEntry> {
    let mut entries = Vec::new();
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((path, comment)) = trimmed.split_once('#') {
            let rel_path = path.trim().to_owned();
            let inferred_symbol = comment
                .trim()
                .strip_prefix("inferred:")
                .map(|sym| sym.trim().to_owned());
            entries.push(AllowlistEntry {
                rel_path,
                inferred_symbol,
            });
        } else {
            entries.push(AllowlistEntry {
                rel_path: trimmed.to_owned(),
                inferred_symbol: None,
            });
        }
    }
    entries
}

fn filename_is_in_production_scope(normalized: &str) -> bool {
    let in_crates_src = (normalized.contains("/crates/") || normalized.starts_with("crates/"))
        && normalized.contains("/src/");
    if !in_crates_src {
        return false;
    }
    let is_test_file = normalized.ends_with("_tests.rs")
        || normalized.ends_with("_test.rs")
        || normalized.ends_with("/tests.rs")
        || normalized.contains("/tests/");
    !is_test_file
}

fn production_code_without_comments(source: &str) -> String {
    let stripped = crate::cfg_test_strip::strip_cfg_test_items(source);
    let mut out = String::with_capacity(stripped.len());
    for line in stripped.lines() {
        let code = line.split("//").next().unwrap_or("");
        out.push_str(code);
        out.push('\n');
    }
    out
}

fn production_has_pathbuf_signal(prod_code: &str) -> bool {
    PATHBUF_SIGNALS
        .iter()
        .any(|needle| prod_code.contains(needle))
}

fn evaluate_allowlist(
    raw: &str,
    list_name: &str,
    required_prefix: &str,
    repo_root: &Path,
) -> Vec<String> {
    let entries = parse_allowlist(raw);
    let mut violations = Vec::new();
    let mut seen = BTreeSet::new();
    let mut prev: Option<String> = None;

    for entry in entries {
        let rel_path = entry.rel_path.as_str();
        if !rel_path.starts_with(required_prefix) {
            violations.push(format!(
                "  {list_name}: `{rel_path}` must start with `{required_prefix}`"
            ));
        }
        if PERMANENT_EXEMPTIONS.contains(&rel_path) {
            violations.push(format!(
                "  {list_name}: permanently exempt `{rel_path}` must not appear in legacy allowlist"
            ));
        }
        if !filename_is_in_production_scope(rel_path) {
            violations.push(format!(
                "  {list_name}: out-of-scope or test file `{rel_path}` must not appear in legacy allowlist"
            ));
        }
        if !seen.insert(entry.rel_path.clone()) {
            violations.push(format!("  {list_name}: duplicate entry `{rel_path}`"));
        }
        if let Some(prev_entry) = &prev {
            if prev_entry.as_str() > rel_path {
                violations.push(format!(
                    "  {list_name}: unsorted order (`{prev_entry}` > `{rel_path}`)"
                ));
            }
        }
        prev = Some(entry.rel_path.clone());

        let full_path = repo_root.join(rel_path);
        let Ok(source) = fs::read_to_string(&full_path) else {
            violations.push(format!(
                "  {list_name}: `{rel_path}` does not exist on disk — remove the stale entry"
            ));
            continue;
        };

        let prod = production_code_without_comments(&source);
        if let Some(sym) = &entry.inferred_symbol {
            if sym.is_empty() || !prod.contains(sym.as_str()) {
                violations.push(format!(
                    "  {list_name}: stale inferred entry `{rel_path}` (`# inferred: {sym}`) — symbol no longer appears in production code; shrink the allowlist"
                ));
            }
        } else if !production_has_pathbuf_signal(&prod) {
            violations.push(format!(
                "  {list_name}: stale entry `{rel_path}` — no production `PathBuf` or inferred `PathBuf` producer remains outside `#[cfg(test)]`; shrink the allowlist"
            ));
        }
    }

    violations
}

#[test]
fn ban_std_pathbuf_allowlists_have_zero_stale_missing_or_duplicate_entries() {
    let root = common::workspace_root();
    let soldr_list_path = root.join(SOLDR_ALLOWLIST_REL);
    if !soldr_list_path.is_file() || !root.join("crates").is_dir() {
        // Pre-built archived test run without full workspace checkout.
        return;
    }

    let soldr_raw = fs::read_to_string(&soldr_list_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", soldr_list_path.display()));
    let mut violations = evaluate_allowlist(&soldr_raw, SOLDR_ALLOWLIST_REL, "crates/", &root);

    let zccache_list_path = root.join(ZCCACHE_ALLOWLIST_REL);
    let zccache_raw = fs::read_to_string(&zccache_list_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", zccache_list_path.display()));
    if root.join("_vender/zccache/Cargo.toml").is_file() {
        violations.extend(evaluate_allowlist(
            &zccache_raw,
            ZCCACHE_ALLOWLIST_REL,
            "_vender/zccache/crates/",
            &root,
        ));
    } else if !parse_allowlist(&zccache_raw).is_empty() {
        violations.push(format!(
            "  {ZCCACHE_ALLOWLIST_REL}: `_vender/zccache` is unvendored; empty the zccache allowlist"
        ));
    }

    assert!(
        violations.is_empty(),
        "`ban_std_pathbuf` bidirectional allowlist ratchet violated (soldr#5839):\n{}\n\n\
         Remove migrated or deleted files from `{SOLDR_ALLOWLIST_REL}` / `{ZCCACHE_ALLOWLIST_REL}` \
         so slack cannot accumulate.",
        violations.join("\n")
    );
}

#[test]
fn ratchet_rejects_stale_cfg_test_only_missing_duplicate_and_unsorted_entries() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let root = tmp.path();
    let src_dir = root.join("crates/demo/src");
    fs::create_dir_all(&src_dir).expect("create crates/demo/src");

    // Live production PathBuf passes.
    fs::write(
        src_dir.join("active.rs"),
        "use std::path::PathBuf;\npub fn f() -> PathBuf { PathBuf::new() }\n",
    )
    .expect("write active.rs");

    // Migrated file where PathBuf survives only in `#[cfg(test)]` and comments MUST fail stale!
    fs::write(
        src_dir.join("migrated.rs"),
        "// Formerly returned PathBuf\n\
         pub fn f(p: &std::path::Path) -> usize { p.as_os_str().len() }\n\
         #[cfg(test)]\n\
         mod tests {\n\
             use std::path::PathBuf;\n\
             #[test]\n\
             fn t() { let _ = PathBuf::from(\"x\"); }\n\
         }\n",
    )
    .expect("write migrated.rs");

    // Stale inferred producer symbol MUST fail stale!
    fs::write(
        src_dir.join("inferred_stale.rs"),
        "pub fn clean() -> u32 { 42 }\n",
    )
    .expect("write inferred_stale.rs");

    // Clean single active entry -> GREEN.
    let green = evaluate_allowlist("crates/demo/src/active.rs\n", "allowlist", "crates/", root);
    assert!(green.is_empty(), "expected clean allowlist, got: {green:?}");

    // Stale, missing, duplicate, unsorted, test-file, and permanent-exemption entries -> RED.
    let red_list = "\
crates/soldr-core/src/core/normalized_path.rs
crates/demo/src/migrated.rs
crates/demo/src/active.rs
crates/demo/src/active.rs
crates/demo/src/inferred_stale.rs # inferred: old_pathbuf_helper
crates/demo/src/missing.rs
crates/demo/src/foo_tests.rs
";
    let red = evaluate_allowlist(red_list, "allowlist", "crates/", root);
    assert!(
        red.iter()
            .any(|v| v.contains("permanently exempt") && v.contains("normalized_path.rs")),
        "missing permanent-exemption error: {red:?}"
    );
    assert!(
        red.iter()
            .any(|v| v.contains("stale entry `crates/demo/src/migrated.rs`")),
        "missing cfg(test)-only stale error: {red:?}"
    );
    assert!(
        red.iter()
            .any(|v| v.contains("unsorted order") && v.contains("active.rs")),
        "missing unsorted error: {red:?}"
    );
    assert!(
        red.iter()
            .any(|v| v.contains("duplicate entry `crates/demo/src/active.rs`")),
        "missing duplicate error: {red:?}"
    );
    assert!(
        red.iter()
            .any(|v| v.contains("stale inferred entry `crates/demo/src/inferred_stale.rs`")),
        "missing stale-inferred error: {red:?}"
    );
    assert!(
        red.iter()
            .any(|v| v.contains("`crates/demo/src/missing.rs` does not exist")),
        "missing nonexistent-file error: {red:?}"
    );
    assert!(
        red.iter()
            .any(|v| v.contains("out-of-scope or test file `crates/demo/src/foo_tests.rs`")),
        "missing test-file scope error: {red:?}"
    );
}

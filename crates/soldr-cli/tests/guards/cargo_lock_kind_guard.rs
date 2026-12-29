//! Guard banning raw Cargo lock sentinel string literals (`".cargo-lock"`,
//! `".cargo-build-lock"`, `".cargo-artifact-lock"`) in production Rust code
//! outside `crates/soldr-cache/src/cache_lib/cargo_lock.rs` (soldr#5356, #5753).
//!
//! Cargo uses three advisory flock sentinels (`.cargo-lock`, `.cargo-build-lock`,
//! `.cargo-artifact-lock`). Checking only `".cargo-lock"` by hand misses split
//! `CARGO_BUILD_BUILD_DIR` builds and Cargo 1.99+ build/artifact locks. Every
//! production caller must route through `soldr_cache::cache_lib::cargo_lock::CargoLockKind`
//! and its probe/classification helpers.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

/// Single canonical home for Cargo lock sentinel string literals.
const CANONICAL_OWNER: &str = "crates/soldr-cache/src/cache_lib/cargo_lock.rs";

/// Bidirectional ratchet allowlist: files owned by parallel Wave-1 slices that
/// have not yet migrated. Once migrated, this test fails until the stale entry
/// is removed (zero slack).
const TEMPORARY_ALLOWLIST: &[&str] = &["crates/soldr-cli/src/ci_test/dylint_target_guard.rs"];

/// Raw quoted Cargo lock sentinel literals forbidden outside [`CANONICAL_OWNER`].
const FORBIDDEN_LITERALS: &[&str] = &[
    "\".cargo-lock\"",
    "\".cargo-build-lock\"",
    "\".cargo-artifact-lock\"",
];

#[test]
fn raw_cargo_lock_literals_are_confined_to_cargo_lock_module() {
    let root = common::workspace_root();
    let allowlist: BTreeSet<&str> = TEMPORARY_ALLOWLIST.iter().copied().collect();
    let mut violations: Vec<String> = Vec::new();
    let mut observed_allowlisted: BTreeSet<String> = BTreeSet::new();

    for path in walk_prod_rs_files(&root.join("crates")) {
        let rel = path
            .strip_prefix(&root)
            .expect("under root")
            .to_string_lossy()
            .replace('\\', "/");
        if rel == CANONICAL_OWNER {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap_or_default();
        let prod = strip_cfg_test_items(&source);
        let mut file_hit = false;
        for (line_idx, line) in prod.lines().enumerate() {
            let code = strip_line_comment(line);
            for literal in FORBIDDEN_LITERALS {
                if code.contains(literal) {
                    file_hit = true;
                    if !allowlist.contains(rel.as_str()) {
                        violations.push(format!("{rel}:{}: raw {literal}", line_idx + 1));
                    }
                }
            }
        }
        if file_hit && allowlist.contains(rel.as_str()) {
            observed_allowlisted.insert(rel);
        }
    }

    assert!(
        violations.is_empty(),
        "Raw Cargo lock sentinel literals found outside {CANONICAL_OWNER} (soldr#5356).\n\
         Use `soldr_cache::cache_lib::cargo_lock::CargoLockKind` or `is_cargo_lock_file_name` instead:\n{}",
        violations.join("\n")
    );

    let stale: Vec<&&str> = TEMPORARY_ALLOWLIST
        .iter()
        .filter(|entry| !observed_allowlisted.contains(**entry))
        .collect();
    assert!(
        stale.is_empty(),
        "Remove migrated files from TEMPORARY_ALLOWLIST in cargo_lock_kind_guard.rs: {stale:?}"
    );
}

fn walk_prod_rs_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, "tests" | "target" | "benches" | "examples") {
                continue;
            }
            out.extend(walk_prod_rs_files(&path));
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with("_tests.rs") || name == "tests.rs" {
                continue;
            }
            out.push(path);
        }
    }
    out.sort();
    out
}

fn strip_line_comment(line: &str) -> &str {
    // Preserve string literals while stripping `//` comments outside quotes.
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else if b == b'"' {
            in_string = true;
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn strip_cfg_test_items(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut lines = source.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed == "#[cfg(test)]" {
            // Skip any following attributes and the entire `#[cfg(test)]` block/item.
            out.push('\n');
            let mut depth: i32 = 0;
            let mut saw_brace = false;
            for next in lines.by_ref() {
                out.push('\n');
                let t = next.trim();
                if !saw_brace && t.ends_with(';') && !t.starts_with('#') {
                    break;
                }
                for ch in next.chars() {
                    match ch {
                        '{' => {
                            saw_brace = true;
                            depth += 1;
                        }
                        '}' => depth -= 1,
                        _ => {}
                    }
                }
                if saw_brace && depth <= 0 {
                    break;
                }
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

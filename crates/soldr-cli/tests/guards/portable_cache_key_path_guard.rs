//! Guard enforcing typed `WorkspaceRelPath` / `NormalizedPath` at portable
//! cache-key boundaries (soldr#5600).
//!
//! Ensures portable cache-key builders do not bypass `WorkspaceRelPath` or
//! `NormalizedPath` with lossy `to_string_lossy().replace('\\', "/")` fallbacks
//! into hashers, which silently collide non-UTF-8 names or Unix literal
//! backslashes (`a\b` vs `a/b`).

use std::fs;

use crate::common;

const GUARDED_CACHE_KEY_FILES: &[&str] = &[
    "crates/soldr-cli/src/dylint_library_store.rs",
    "crates/soldr-cli/src/dylint_library_store_freshness.rs",
    "crates/soldr-cli/src/dylint_library_store_gc.rs",
    "crates/soldr-cli/src/ci_test/dylint_library_marker.rs",
    "crates/soldr-cache/src/cache_lib/artifact_lease.rs",
    "crates/soldr-daemon/src/ci_test_report.rs",
];

const FORBIDDEN_LOSSY_KEY_PATTERNS: &[&str] = &[
    "to_string_lossy().replace('\\\\', \"/\")",
    "Sha256Hasher::digest(target.to_string_lossy().as_bytes())",
    "hasher.update(name.to_string_lossy()",
    "fn normalize_path(path: &Path) -> String",
];

#[test]
fn portable_cache_key_boundaries_enforce_typed_normalized_paths() {
    let root = common::workspace_root();
    if !root.join("crates/soldr-cli/src").is_dir() {
        eprintln!(
            "portable_cache_key_path_guard: skipping — {} absent",
            root.display()
        );
        return;
    }

    let mut violations = Vec::new();
    for rel in GUARDED_CACHE_KEY_FILES {
        let path = root.join(rel);
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
        if !text.contains("WorkspaceRelPath") && !text.contains("NormalizedPath") {
            violations.push(format!(
                "  {rel}: missing `WorkspaceRelPath` or `NormalizedPath` boundary"
            ));
        }
        for (line_no, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            for pattern in FORBIDDEN_LOSSY_KEY_PATTERNS {
                if line.contains(pattern) {
                    violations.push(format!(
                        "  {rel}:{}: forbidden lossy cache-key pattern `{pattern}`",
                        line_no + 1
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "soldr#5600: portable cache-key boundaries must enforce `WorkspaceRelPath` / `NormalizedPath` without lossy raw-path fallbacks:\n{}",
        violations.join("\n")
    );
}

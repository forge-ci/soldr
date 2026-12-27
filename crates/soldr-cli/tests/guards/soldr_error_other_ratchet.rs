//! Shrink-only ratchet for `SoldrError::Other(...)` across workspace crates
//! (soldr#5136).
//!
//! `soldr-core` has migrated all 29 of its legacy `SoldrError::Other` sites to
//! structured `SoldrError` variants and is pinned at `0`. Other crates carry
//! exact per-crate ceilings that may only shrink as additional sites are
//! migrated to structured variants.

use crate::common;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Per-crate ceilings for non-test `SoldrError::Other(` (and `Self::Other(` in
/// `soldr-core`). Lower these numbers whenever sites are migrated; never raise
/// them.
///
/// soldr#5500: replacing naive `body.find("#[cfg(test)]")` truncation with
/// item-aware `strip_cfg_test_items` unmasked pre-existing production sites in
/// files carrying early `#[cfg(test)]` items (`soldr-cli`: 678 -> 803,
/// `soldr-fetch`: 131 -> 146). No new `SoldrError::Other` calls were added;
/// these ceilings reflect the true zero-slack baseline and remain strictly
/// shrink-only.
const MAX_OTHER_PER_CRATE: &[(&str, usize)] = &[
    ("soldr-agent", 0),
    ("soldr-cache", 0),
    ("soldr-cli", 803),
    ("soldr-cli-build", 10),
    ("soldr-cli-diagnostics", 0),
    ("soldr-cli-remote", 0),
    ("soldr-core", 0),
    ("soldr-daemon", 0),
    ("soldr-fetch", 146),
    ("soldr-nextest-wrapper", 0),
    ("soldr-platform", 0),
    ("soldr-ui", 0),
];

fn collect_production_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .is_some_and(|name| name == "target" || name == "tests")
            {
                continue;
            }
            collect_production_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if file_name == "tests.rs" || file_name.ends_with("_tests.rs") {
                continue;
            }
            out.push(path);
        }
    }
}

fn count_other_occurrences(body: &str, count_self_other: bool) -> usize {
    let prod = crate::cfg_test_strip::strip_cfg_test_items(body);
    let mut total = 0usize;
    for line in prod.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        total += line.matches("SoldrError::Other(").count();
        if count_self_other {
            total += line.matches("Self::Other(").count();
        }
    }
    total
}

#[test]
fn soldr_error_other_count_never_grows_and_soldr_core_stays_zero() {
    let crates_dir = common::workspace_root().join("crates");
    let Ok(entries) = std::fs::read_dir(&crates_dir) else {
        // Pre-built archived test run without a checkout: skip like other source guards.
        return;
    };
    let ceilings: BTreeMap<&str, usize> = MAX_OTHER_PER_CRATE.iter().copied().collect();
    let mut seen_crates = 0usize;
    let mut violations = Vec::new();

    for entry in entries.flatten() {
        let crate_dir = entry.path();
        if !crate_dir.is_dir() {
            continue;
        }
        let src_dir = crate_dir.join("src");
        if !src_dir.is_dir() {
            continue;
        }
        let Some(crate_name) = crate_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        seen_crates += 1;
        let mut files = Vec::new();
        collect_production_sources(&src_dir, &mut files);
        let actual: usize = files
            .iter()
            .filter_map(|p| {
                let count_self =
                    crate_name == "soldr-core" && p.ends_with(Path::new("core").join("mod.rs"));
                std::fs::read_to_string(p)
                    .ok()
                    .map(|body| count_other_occurrences(&body, count_self))
            })
            .sum();
        let max_allowed = ceilings.get(crate_name).copied().unwrap_or(0);
        if actual > max_allowed {
            violations.push(format!(
                "  {crate_name}: found {actual} `SoldrError::Other(...)` sites (ceiling: {max_allowed})"
            ));
        }
    }

    assert!(
        seen_crates >= 10,
        "walker found only {seen_crates} crates; it is not reaching the workspace"
    );
    assert!(
        violations.is_empty(),
        "`SoldrError::Other` shrink-only ratchet exceeded (soldr#5136):\n{}\n\n\
         Introduce or reuse a structured `SoldrError` variant instead of adding `SoldrError::Other`.",
        violations.join("\n")
    );
}

#[test]
fn counter_ignores_comments_and_cfg_test_sections() {
    let snippet = r#"
        #[cfg(test)]
        use crate::test_helpers::{a, b};

        #[cfg(test)]
        fn helper() -> SoldrError {
            SoldrError::Other("ignored helper".into())
        }

        // SoldrError::Other("ignored comment")
        fn prod() -> SoldrError {
            SoldrError::Other("counted".into())
        }
        #[cfg(test)]
        mod tests {
            fn t() { let _ = SoldrError::Other("ignored test".into()); }
        }
    "#;
    assert_eq!(count_other_occurrences(snippet, true), 1);
}

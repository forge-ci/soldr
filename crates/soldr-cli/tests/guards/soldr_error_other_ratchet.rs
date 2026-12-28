//! Bidirectional shrink-only ratchet for `SoldrError::Other(...)` across
//! workspace crates (soldr#5136, soldr#5549, soldr#5753).
//!
//! Eleven of the twelve workspace crates (`soldr-agent`, `soldr-cache`,
//! `soldr-cli-build`, `soldr-cli-diagnostics`, `soldr-cli-remote`,
//! `soldr-core`, `soldr-daemon`, `soldr-fetch`, `soldr-nextest-wrapper`,
//! `soldr-platform`, `soldr-ui`) are pinned at `0`. Remaining crates carry
//! exact per-crate ceilings: the guard fails both when a crate exceeds its
//! ceiling AND when a crate drops below its ceiling without lowering
//! `MAX_OTHER_PER_CRATE`.

use crate::common;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Exact per-crate ceilings for non-test `SoldrError::Other(` (and
/// `Self::Other(` in `soldr-core`). Lower these numbers whenever sites are
/// migrated; never raise them. Stale ceilings (`actual < max_allowed`) fail
/// the guard so slack cannot accumulate (soldr#5549).
///
/// soldr#5500: replacing naive `body.find("#[cfg(test)]")` truncation with
/// item-aware `strip_cfg_test_items` unmasked pre-existing production sites in
/// files carrying early `#[cfg(test)]` items (`soldr-cli`: 678 -> 803,
/// `soldr-fetch`: 131 -> 146). soldr#5753 burned `soldr-fetch` from `146 -> 0`
/// and aligned `soldr-cli` to exact zero-slack (`790 -> 784`, including
/// `dylint_toolchain_readiness.rs`).
const MAX_OTHER_PER_CRATE: &[(&str, usize)] = &[
    ("soldr-agent", 0),
    ("soldr-cache", 0),
    ("soldr-cli", 784),
    ("soldr-cli-build", 0),
    ("soldr-cli-diagnostics", 0),
    ("soldr-cli-remote", 0),
    ("soldr-core", 0),
    ("soldr-daemon", 0),
    ("soldr-fetch", 0),
    ("soldr-nextest-wrapper", 0),
    ("soldr-platform", 0),
    ("soldr-ui", 0),
];

#[derive(Debug, Default, PartialEq, Eq)]
struct RatchetOutcome {
    exceeded: Vec<String>,
    stale: Vec<String>,
}

fn evaluate_ratchet(
    actual_per_crate: &BTreeMap<String, usize>,
    ceilings: &BTreeMap<&str, usize>,
) -> RatchetOutcome {
    let mut outcome = RatchetOutcome::default();
    for (crate_name, &actual) in actual_per_crate {
        let max_allowed = ceilings.get(crate_name.as_str()).copied().unwrap_or(0);
        if actual > max_allowed {
            outcome.exceeded.push(format!(
                "  {crate_name}: found {actual} `SoldrError::Other(...)` sites (ceiling: {max_allowed})"
            ));
        } else if actual < max_allowed {
            outcome.stale.push(format!(
                "  {crate_name}: found {actual} `SoldrError::Other(...)` sites, below ceiling {max_allowed} — lower `(\"{crate_name}\", {max_allowed})` to `(\"{crate_name}\", {actual})` in MAX_OTHER_PER_CRATE"
            ));
        }
    }
    for (&crate_name, &max_allowed) in ceilings {
        if !actual_per_crate.contains_key(crate_name) {
            outcome.stale.push(format!(
                "  {crate_name}: listed in MAX_OTHER_PER_CRATE (ceiling: {max_allowed}) but crate was not found under crates/ — remove the stale entry"
            ));
        }
    }
    outcome
}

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
    let mut actual_per_crate = BTreeMap::new();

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
        actual_per_crate.insert(crate_name.to_owned(), actual);
    }

    assert!(
        actual_per_crate.len() >= 10,
        "walker found only {} crates; it is not reaching the workspace",
        actual_per_crate.len()
    );
    let outcome = evaluate_ratchet(&actual_per_crate, &ceilings);
    assert!(
        outcome.exceeded.is_empty(),
        "`SoldrError::Other` shrink-only ratchet exceeded (soldr#5136):\n{}\n\n\
         Introduce or reuse a structured `SoldrError` variant instead of adding `SoldrError::Other`.",
        outcome.exceeded.join("\n")
    );
    assert!(
        outcome.stale.is_empty(),
        "`SoldrError::Other` bidirectional ratchet has stale ceilings (soldr#5549):\n{}\n\n\
         Lower `MAX_OTHER_PER_CRATE` in `crates/soldr-cli/tests/guards/soldr_error_other_ratchet.rs` \
         to the actual count so slack cannot accumulate.",
        outcome.stale.join("\n")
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

#[test]
fn evaluate_ratchet_enforces_both_exceeded_and_stale_ceilings() {
    let ceilings: BTreeMap<&str, usize> = [
        ("soldr-core", 0),
        ("soldr-cli-build", 10),
        ("soldr-fetch", 146),
    ]
    .into_iter()
    .collect();

    // Exact match passes both directions.
    let exact: BTreeMap<String, usize> = [
        ("soldr-core".into(), 0),
        ("soldr-cli-build".into(), 10),
        ("soldr-fetch".into(), 146),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        evaluate_ratchet(&exact, &ceilings),
        RatchetOutcome::default()
    );

    // Exceeded ceiling (including unlisted crate with non-zero count) fails `exceeded`.
    let grown: BTreeMap<String, usize> = [
        ("soldr-core".into(), 1),
        ("soldr-cli-build".into(), 10),
        ("soldr-fetch".into(), 146),
        ("soldr-new".into(), 2),
    ]
    .into_iter()
    .collect();
    let grown_outcome = evaluate_ratchet(&grown, &ceilings);
    assert_eq!(grown_outcome.exceeded.len(), 2);
    assert!(grown_outcome.stale.is_empty());
    assert!(grown_outcome
        .exceeded
        .iter()
        .any(|line| line.contains("soldr-core: found 1") && line.contains("ceiling: 0")));
    assert!(grown_outcome
        .exceeded
        .iter()
        .any(|line| line.contains("soldr-new: found 2") && line.contains("ceiling: 0")));

    // Stale ceiling (`actual < max_allowed`) and missing crate fail `stale` with actionable hint.
    let shrunk: BTreeMap<String, usize> = [("soldr-core".into(), 0), ("soldr-cli-build".into(), 0)]
        .into_iter()
        .collect();
    let shrunk_outcome = evaluate_ratchet(&shrunk, &ceilings);
    assert!(shrunk_outcome.exceeded.is_empty());
    assert_eq!(shrunk_outcome.stale.len(), 2);
    assert!(shrunk_outcome.stale.iter().any(|line| {
        line.contains("soldr-cli-build")
            && line.contains("lower `(\"soldr-cli-build\", 10)` to `(\"soldr-cli-build\", 0)`")
    }));
    assert!(shrunk_outcome
        .stale
        .iter()
        .any(|line| { line.contains("soldr-fetch") && line.contains("remove the stale entry") }));
}

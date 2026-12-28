//! soldr#5753 (Item #5b) — Rust <-> JSON <-> Python canonical `TargetTriple`
//! lockstep guard.
//!
//! Asserts that:
//! 1. `ci/canonical-targets.json` matches `soldr_cli::core::CANONICAL_TARGET_TRIPLES`
//!    byte-for-byte and in exact order.
//! 2. Every triple in `ci/canonical-targets.json` round-trips through
//!    `TargetTriple::from_triple` and its `is_windows()` / `exe_suffix()` agrees
//!    with `release.build.binary`.
//! 3. `ci/_tools/targets.py`'s `TargetTriple` enum declares the exact same
//!    ordered set of triples so Rust, JSON, and Python can never drift.

use crate::common;

use soldr_cli::core::{TargetTriple, CANONICAL_TARGETS, CANONICAL_TARGET_TRIPLES};

fn parse_canonical_json_entries(json_text: &str) -> Vec<(String, Option<String>)> {
    let parsed: serde_json::Value =
        serde_json::from_str(json_text).expect("parse ci/canonical-targets.json");
    let targets = parsed
        .get("targets")
        .and_then(|v| v.as_array())
        .expect("ci/canonical-targets.json must have a `targets` array");
    targets
        .iter()
        .map(|entry| {
            let triple = entry
                .get("triple")
                .and_then(|v| v.as_str())
                .expect("each canonical-targets.json entry must have string `triple`")
                .to_owned();
            let release_binary = entry
                .get("release")
                .and_then(|r| r.get("build"))
                .and_then(|b| b.get("binary"))
                .and_then(|b| b.as_str())
                .map(str::to_owned);
            (triple, release_binary)
        })
        .collect()
}

fn parse_python_target_triple_enum(py_source: &str) -> Vec<String> {
    let mut in_class = false;
    let mut triples = Vec::new();
    for line in py_source.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("class TargetTriple(") {
            in_class = true;
            continue;
        }
        if in_class {
            if !line.is_empty() && !line.starts_with(' ') && !line.starts_with('\t') {
                break;
            }
            if trimmed.starts_with("def ") || trimmed.starts_with('@') {
                break;
            }
            if let Some((lhs, rhs)) = trimmed.split_once(" = ") {
                let lhs = lhs.trim();
                let rhs = rhs.trim();
                if !lhs.is_empty()
                    && lhs
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                    && rhs.starts_with('"')
                    && rhs.ends_with('"')
                    && rhs.len() >= 2
                {
                    triples.push(rhs[1..rhs.len() - 1].to_owned());
                }
            }
        }
    }
    triples
}

#[test]
fn canonical_targets_json_matches_rust_target_triple_and_python_enum() {
    let root = common::workspace_root();
    let json_path = root.join("ci").join("canonical-targets.json");
    assert!(
        json_path.is_file(),
        "expected canonical targets contract at {json_path:?}"
    );
    let json_text = std::fs::read_to_string(&json_path).expect("read ci/canonical-targets.json");
    let json_entries = parse_canonical_json_entries(&json_text);

    assert_eq!(
        json_entries.len(),
        CANONICAL_TARGET_TRIPLES.len(),
        "ci/canonical-targets.json count ({}) != Rust CANONICAL_TARGET_TRIPLES count ({})",
        json_entries.len(),
        CANONICAL_TARGET_TRIPLES.len(),
    );
    assert_eq!(
        CANONICAL_TARGETS.len(),
        CANONICAL_TARGET_TRIPLES.len(),
        "CANONICAL_TARGETS and CANONICAL_TARGET_TRIPLES length mismatch",
    );

    for (idx, ((json_triple, release_binary), &rust_triple)) in json_entries
        .iter()
        .zip(CANONICAL_TARGET_TRIPLES.iter())
        .enumerate()
    {
        assert_eq!(
            json_triple.as_str(),
            rust_triple.as_str(),
            "drift at index {idx}: ci/canonical-targets.json={json_triple}, Rust={rust_triple}",
        );
        assert_eq!(
            CANONICAL_TARGETS[idx],
            rust_triple.as_str(),
            "drift at index {idx}: CANONICAL_TARGETS={} vs CANONICAL_TARGET_TRIPLES={rust_triple}",
            CANONICAL_TARGETS[idx],
        );

        let roundtripped = TargetTriple::from_triple(json_triple)
            .expect("every canonical-targets.json triple must parse via TargetTriple::from_triple");
        assert_eq!(roundtripped, rust_triple);

        if let Some(binary_name) = release_binary {
            let expected_binary = format!("soldr{}", rust_triple.exe_suffix());
            assert_eq!(
                binary_name, &expected_binary,
                "release.build.binary mismatch for {json_triple}: json={binary_name}, rust exe_suffix={}",
                rust_triple.exe_suffix(),
            );
        }
    }

    let py_path = root.join("ci").join("_tools").join("targets.py");
    assert!(
        py_path.is_file(),
        "expected canonical Python TargetTriple module at {py_path:?}"
    );
    let py_source = std::fs::read_to_string(&py_path).expect("read ci/_tools/targets.py");
    let py_triples = parse_python_target_triple_enum(&py_source);
    let rust_triples: Vec<String> = CANONICAL_TARGET_TRIPLES
        .iter()
        .map(|t| t.as_str().to_owned())
        .collect();
    assert_eq!(
        py_triples, rust_triples,
        "ci/_tools/targets.py TargetTriple enum drifted from Rust CANONICAL_TARGET_TRIPLES",
    );
}

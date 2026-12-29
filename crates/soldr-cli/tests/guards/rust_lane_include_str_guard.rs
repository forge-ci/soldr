//! Guard: every file embedded via `include_str!` / `include_bytes!` anywhere in
//! `crates/` or `dylints/` MUST be included in `[gate.lanes.rust]` of
//! `local-gate.toml` (never excluded without a matching `keep` entry) —
//! soldr#5464.

use crate::common;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn extract_include_literals(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for needle in ["include_str!", "include_bytes!"] {
        let mut cursor = source;
        while let Some(pos) = cursor.find(needle) {
            cursor = &cursor[pos + needle.len()..];
            let trimmed = cursor.trim_start();
            let Some(after_paren) = trimmed.strip_prefix('(') else {
                continue;
            };
            let after_ws = after_paren.trim_start();
            let Some(after_quote) = after_ws.strip_prefix('"') else {
                continue;
            };
            let Some(end_quote) = after_quote.find('"') else {
                continue;
            };
            out.push(after_quote[..end_quote].to_owned());
        }
    }
    out
}

fn normalize_relative(path: &Path) -> PathBuf {
    let mut stack = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop();
            }
            other @ (Component::Prefix(_) | Component::RootDir | Component::Normal(_)) => {
                stack.push(other);
            }
        }
    }
    stack.into_iter().collect()
}

fn wildcard_match(text: &str, pattern: &str) -> bool {
    let t = text.as_bytes();
    let p = pattern.as_bytes();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn matches_glob(path: &str, pattern: &str) -> bool {
    let normalized = path.strip_prefix("./").unwrap_or(path);
    if let Some(prefix) = pattern.strip_suffix("/**") {
        return normalized == prefix
            || normalized
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'));
    }
    if let Some((_, suffix)) = pattern.split_once("**/") {
        let basename = Path::new(normalized)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(normalized);
        if wildcard_match(normalized, suffix) || wildcard_match(basename, suffix) {
            return true;
        }
    }
    if !pattern.contains('/') {
        return !normalized.contains('/') && wildcard_match(normalized, pattern);
    }
    wildcard_match(normalized, pattern)
}

fn is_included_in_rust_lane(rel: &str, exclude: &[String], keep: &[String]) -> bool {
    if keep.iter().any(|pat| matches_glob(rel, pat)) {
        return true;
    }
    !exclude.iter().any(|pat| matches_glob(rel, pat))
}

fn parse_rust_lane_globs(toml_text: &str) -> (Vec<String>, Vec<String>) {
    let doc: toml::Table = toml::from_str(toml_text).expect("valid local-gate.toml");
    let rust = doc["gate"]["lanes"]["rust"]
        .as_table()
        .expect("[gate.lanes.rust] table");
    let strings = |key: &str| -> Vec<String> {
        rust.get(key)
            .and_then(toml::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    (strings("exclude"), strings("keep"))
}

#[test]
fn every_rust_include_str_path_is_tracked_in_local_gate_rust_lane() {
    let root = common::workspace_root();
    let local_gate = root.join("local-gate.toml");
    if !local_gate.is_file() || !root.join("crates").is_dir() {
        return;
    }
    let (exclude, keep) =
        parse_rust_lane_globs(&fs::read_to_string(&local_gate).expect("read local-gate.toml"));

    let mut rs_files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut rs_files);
    collect_rs_files(&root.join("dylints"), &mut rs_files);
    assert!(
        rs_files.len() >= 20,
        "expected workspace .rs files under crates/"
    );

    let mut embedded: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for rs_file in &rs_files {
        let Ok(source) = fs::read_to_string(rs_file) else {
            continue;
        };
        let Some(parent) = rs_file.parent() else {
            continue;
        };
        let rs_rel = rs_file
            .strip_prefix(&root)
            .unwrap_or(rs_file)
            .to_string_lossy()
            .replace('\\', "/");
        for literal in extract_include_literals(&source) {
            let resolved = normalize_relative(&parent.join(&literal));
            let Ok(rel_path) = resolved.strip_prefix(&root) else {
                continue;
            };
            let rel = rel_path.to_string_lossy().replace('\\', "/");
            embedded.entry(rel).or_default().push(rs_rel.clone());
        }
    }

    // All 6 Python files embedded by wheel_bundle.rs must be discovered and tracked.
    for required in [
        "src/soldr/_bundle_bins.py",
        "src/soldr/_async_process.py",
        "src/soldr/_soldr_manifest.py",
        "src/soldr/_soldr_client.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
    ] {
        assert!(
            embedded.contains_key(required),
            "expected wheel_bundle.rs include_str! discovery for {required}"
        );
    }

    let mut excluded_violations = Vec::new();
    for (rel, users) in &embedded {
        if !is_included_in_rust_lane(rel, &exclude, &keep) {
            excluded_violations.push(format!("  {rel} (embedded by {})", users.join(", ")));
        }
    }
    assert!(
        excluded_violations.is_empty(),
        "local-gate.toml [gate.lanes.rust] excludes file(s) embedded via include_str!/include_bytes!:\n{}\n\n\
         Add each path to [gate.lanes.rust].keep so editing it always invalidates the rust lane.",
        excluded_violations.join("\n")
    );
}

#[test]
fn removing_embedded_python_from_keep_fails_rust_lane_coverage_check() {
    let exclude = vec!["src/**".to_owned()];
    let incomplete_keep = vec!["src/soldr/_bundle_bins.py".to_owned()];
    assert!(is_included_in_rust_lane(
        "src/soldr/_bundle_bins.py",
        &exclude,
        &incomplete_keep
    ));
    for missing in [
        "src/soldr/_async_process.py",
        "src/soldr/_soldr_manifest.py",
        "src/soldr/_soldr_client.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
    ] {
        assert!(
            !is_included_in_rust_lane(missing, &exclude, &incomplete_keep),
            "RED check: omitting {missing} from keep must be detected as excluded"
        );
    }
}

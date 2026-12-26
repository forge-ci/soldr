//! Reflink-first block materialization and bidirectional Cargo SQLite /
//! `.fingerprint` state auditor (soldr#5035).
//!
//! 1. **Materialization**: copies or reflinks a sealed cache tree into a
//!    destination `target/` directory using `reflink_tree` (reflink-first with
//!    copy fallback, never hardlinks per `#4382`, writable permissions
//!    restored) and commits `.fingerprint/` directories **atomically last** so
//!    Cargo never sees a fresh fingerprint before its artifacts exist.
//! 2. **Forward audit**: opens `$CARGO_HOME/.global-cache` strictly read-only
//!    (`cargo_global_cache`), detects classic vs `build-dir-new-layout`, and
//!    verifies `.fingerprint/` units have no foreign target path leaks or
//!    `invoked.timestamp` mtime skew.
//! 3. **Reverse audit (`CargoStateAudit`)**: cross-checks Cargo's
//!    `fingerprint dirty for <crate>` verdicts against Soldr/zccache's cache
//!    `HIT` outcomes to surface algorithmic cache-key noise automatically.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::cargo_global_cache;
use super::reflink_tree;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetLayoutKind {
    Absent,
    Empty,
    Classic,
    NewLayout,
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializeReport {
    pub files_copied_or_reflinked: usize,
    pub reflinked_files: usize,
    pub copied_files: usize,
    pub fingerprint_dirs_committed_last: usize,
}

/// Materialize `src_tree` into `dst_target` with reflink-first CoW + copy
/// fallback (never hardlinks) and commit `.fingerprint/` directories **last**
/// after all artifacts and build-script outputs are in place (soldr#5035).
pub fn materialize_block_tree(src_tree: &Path, dst_target: &Path) -> io::Result<MaterializeReport> {
    fs::create_dir_all(dst_target)?;
    let mut deferred_fingerprints: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut total_files = 0usize;
    let mut reflinked = 0usize;
    let mut copied = 0usize;

    materialize_excluding_fingerprints(
        src_tree,
        dst_target,
        &mut deferred_fingerprints,
        &mut total_files,
        &mut reflinked,
        &mut copied,
    )?;

    // Commit `.fingerprint/` directories last so Cargo never observes fresh
    // fingerprints with missing `.rlib`/`.rmeta` artifacts.
    let mut fp_committed = 0usize;
    for (fp_src, fp_dst) in deferred_fingerprints {
        let stats = reflink_tree::materialize_tree_reflink_or_copy(
            &fp_src,
            &fp_dst,
            reflink_tree::MaterializeOptions::default(),
        )?;
        let fp_ref = stats.files_reflinked as usize;
        let fp_cpy = stats.files_copied as usize;
        total_files += fp_ref + fp_cpy;
        reflinked += fp_ref;
        copied += fp_cpy;
        fp_committed += 1;
    }

    Ok(MaterializeReport {
        files_copied_or_reflinked: total_files,
        reflinked_files: reflinked,
        copied_files: copied,
        fingerprint_dirs_committed_last: fp_committed,
    })
}

fn materialize_excluding_fingerprints(
    src_dir: &Path,
    dst_dir: &Path,
    deferred_fps: &mut Vec<(PathBuf, PathBuf)>,
    total_files: &mut usize,
    reflinked: &mut usize,
    copied: &mut usize,
) -> io::Result<()> {
    fs::create_dir_all(dst_dir)?;
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let src_path = entry.path();
        let dst_path = dst_dir.join(&name);
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if name == ".fingerprint" {
                deferred_fps.push((src_path, dst_path));
            } else {
                materialize_excluding_fingerprints(
                    &src_path,
                    &dst_path,
                    deferred_fps,
                    total_files,
                    reflinked,
                    copied,
                )?;
            }
        } else if file_type.is_file() {
            let used_reflink = copy_or_reflink_writable(&src_path, &dst_path)?;
            *total_files += 1;
            if used_reflink {
                *reflinked += 1;
            } else {
                *copied += 1;
            }
        }
    }
    Ok(())
}

fn copy_or_reflink_writable(src: &Path, dst: &Path) -> io::Result<bool> {
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    let used_reflink = match crate::platform::fs::reflink::reflink_file(src, dst) {
        Ok(()) => true,
        Err(_) => {
            fs::copy(src, dst)?;
            false
        }
    };
    let mode = crate::platform::fs::permissions::mode(src);
    let writable_mode = mode.map(|m| m | 0o200);
    let _ = crate::platform::fs::permissions::restore_mode(dst, writable_mode);
    Ok(used_reflink)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardFinding {
    pub kind: String,
    pub unit: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardAuditReport {
    pub layout: TargetLayoutKind,
    pub fingerprint_units: usize,
    pub global_cache_registry_entries: usize,
    pub global_cache_git_entries: usize,
    pub findings: Vec<ForwardFinding>,
}

/// Detect whether `target_dir` uses classic, `build-dir-new-layout`, or mixed layout.
pub fn detect_target_layout(target_dir: &Path) -> TargetLayoutKind {
    if !target_dir.is_dir() {
        return TargetLayoutKind::Absent;
    }
    let mut has_classic = false;
    let mut has_new_layout = false;
    let Ok(profiles) = fs::read_dir(target_dir) else {
        return TargetLayoutKind::Empty;
    };
    for entry in profiles.flatten() {
        let profile = entry.path();
        if !profile.is_dir() {
            continue;
        }
        if profile.join("deps").is_dir() {
            has_classic = true;
        }
        let build_dir = profile.join("build");
        if let Ok(children) = fs::read_dir(&build_dir) {
            for child in children.flatten() {
                let p = child.path();
                if !p.is_dir() {
                    continue;
                }
                if p.join("out").is_dir() {
                    has_classic = true;
                } else if let Ok(subs) = fs::read_dir(&p) {
                    if subs
                        .flatten()
                        .any(|s| s.path().is_dir() && s.path().join("out").is_dir())
                    {
                        has_new_layout = true;
                    }
                }
            }
        }
    }
    match (has_classic, has_new_layout) {
        (true, true) => TargetLayoutKind::Mixed,
        (false, true) => TargetLayoutKind::NewLayout,
        (true, false) => TargetLayoutKind::Classic,
        (false, false) => TargetLayoutKind::Empty,
    }
}

/// Forward preflight validation of a materialized `target_dir` + read-only
/// `$CARGO_HOME/.global-cache` SQLite state (soldr#5035).
pub fn audit_forward(
    target_dir: &Path,
    cargo_home: &Path,
    expected_root: Option<&Path>,
) -> ForwardAuditReport {
    let layout = detect_target_layout(target_dir);
    let global_cache_registry_entries =
        cargo_global_cache::read_registry_src_last_used(cargo_home).map_or(0, |m| m.len());
    let global_cache_git_entries =
        cargo_global_cache::read_git_checkout_last_used(cargo_home).map_or(0, |m| m.len());

    let mut findings = Vec::new();
    let mut fingerprint_units = 0usize;
    let target_str = target_dir
        .canonicalize()
        .unwrap_or_else(|_| target_dir.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/");
    let expected_str = expected_root.map(|r| {
        r.canonicalize()
            .unwrap_or_else(|_| r.to_path_buf())
            .to_string_lossy()
            .replace('\\', "/")
    });

    let mut fp_roots = Vec::new();
    collect_fingerprint_roots(target_dir, &mut fp_roots);
    for fp_root in fp_roots {
        let Ok(units) = fs::read_dir(&fp_root) else {
            continue;
        };
        for unit in units.flatten() {
            let unit_dir = unit.path();
            if !unit_dir.is_dir() {
                continue;
            }
            fingerprint_units += 1;
            let unit_name = unit.file_name().to_string_lossy().into_owned();
            let invoked_mtime = fs::metadata(unit_dir.join("invoked.timestamp"))
                .and_then(|m| m.modified())
                .ok();
            let Ok(files) = fs::read_dir(&unit_dir) else {
                continue;
            };
            for f in files.flatten() {
                let p = f.path();
                if p.extension().and_then(|e| e.to_str()) != Some("d") {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&p) else {
                    continue;
                };
                for raw in text.replace("\\\n", " ").split_whitespace() {
                    let tok = raw.trim_end_matches(':').replace('\\', "/");
                    if !tok.starts_with('/') {
                        continue;
                    }
                    if tok.contains("/target/")
                        && !tok.starts_with(&target_str)
                        && expected_str
                            .as_deref()
                            .is_none_or(|exp| !tok.starts_with(exp))
                    {
                        findings.push(ForwardFinding {
                            kind: "path_leak".to_owned(),
                            unit: unit_name.clone(),
                            detail: format!("foreign target path in dep-info: {tok}"),
                        });
                    }
                    if let Some(inv_t) = invoked_mtime {
                        if let Ok(dep_t) = fs::metadata(&tok).and_then(|m| m.modified()) {
                            if dep_t > inv_t {
                                findings.push(ForwardFinding {
                                    kind: "mtime_skew".to_owned(),
                                    unit: unit_name.clone(),
                                    detail: format!(
                                        "dependency newer than invoked.timestamp: {tok}"
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    ForwardAuditReport {
        layout,
        fingerprint_units,
        global_cache_registry_entries,
        global_cache_git_entries,
        findings,
    }
}

fn collect_fingerprint_roots(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if entry.file_name() == ".fingerprint" {
            out.push(path);
        } else {
            collect_fingerprint_roots(&path, out);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReverseAnomaly {
    pub crate_name: String,
    pub cargo_dirty_reason: String,
    pub soldr_outcome: soldr_core::core::CacheOutcome,
    pub classification: soldr_core::core::ReverseAnomalyClassification,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReverseAuditReport {
    pub cargo_dirty_count: usize,
    pub soldr_hit_count: usize,
    pub anomalies: Vec<ReverseAnomaly>,
}

/// Reverse `CargoStateAudit` (soldr#5035): cross-check Cargo's dirty reasons
/// (`crate_name -> dirty_reason`) against Soldr/zccache outcomes
/// (`crate_name -> "hit" | "miss"`). Whenever Cargo marked a unit dirty while
/// zccache served a `hit`, flag a reverse anomaly indicating fingerprint noise
/// (e.g., mtime skew, unnormalized env/path, or redundant rebuild trigger).
pub fn audit_reverse(
    cargo_dirty: &BTreeMap<String, String>,
    soldr_outcomes: &BTreeMap<String, String>,
) -> ReverseAuditReport {
    use soldr_core::core::{CacheOutcome, ReverseAnomalyClassification};

    let mut anomalies = Vec::new();
    let mut soldr_hits = BTreeSet::new();
    for (crate_name, outcome) in soldr_outcomes {
        if CacheOutcome::parse(outcome) == Some(CacheOutcome::Hit) {
            soldr_hits.insert(crate_name.clone());
        }
    }
    for (crate_name, reason) in cargo_dirty {
        if soldr_hits.contains(crate_name) {
            let lower = reason.to_ascii_lowercase();
            let classification = if lower.contains("mtime") || lower.contains("newer") {
                ReverseAnomalyClassification::MtimeSkewFalseDirty
            } else if lower.contains("env") {
                ReverseAnomalyClassification::EnvNoiseFalseDirty
            } else if lower.contains("path") || lower.contains("target") {
                ReverseAnomalyClassification::PathLeakFalseDirty
            } else {
                ReverseAnomalyClassification::CargoDirtyDespiteZccacheHit
            };
            anomalies.push(ReverseAnomaly {
                crate_name: crate_name.clone(),
                cargo_dirty_reason: reason.clone(),
                soldr_outcome: CacheOutcome::Hit,
                classification,
            });
        }
    }
    ReverseAuditReport {
        cargo_dirty_count: cargo_dirty.len(),
        soldr_hit_count: soldr_hits.len(),
        anomalies,
    }
}

#[cfg(test)]
#[path = "cargo_state_audit_tests.rs"]
mod tests;

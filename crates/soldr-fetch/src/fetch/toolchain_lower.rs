//! Read-only `SOLDR_TOOLCHAIN_LOWER` and host-shared tools root bundle lookup
//! (soldr#4308, soldr#4319, soldr#4744).
//!
//! Every catalogue- or release-backed bundle resolver consults this helper
//! before touching locks, the writable root, or the network. A stamped hit in
//! the lower or in the host-shared `paths.shared_tools_root` is returned in
//! place and never mutated.
//!
//! Two lower layouts are accepted for paths under `paths.bin`:
//! * `<lower>/<rel_from_bin>` (flat layout: `<lower>/llvm-21.1.8-r1`,
//!   `<lower>/syslib/cmake/...`, `<lower>/zig-0.14.0`, `<lower>/reld-...`)
//! * `<lower>/bin/<rel_from_bin>` (mirrored `SoldrPaths` root layout)
//!
//! For paths under `paths.root` outside `bin/` (such as `sdk/...`),
//! `<lower>/<rel_from_root>` is checked.
//!
//! When `paths.shared_tools_root != paths.root` (unscoped runs with a distinct
//! `SOLDR_CACHE_DIR`, not `SoldrPaths::with_root` and not `SoldrPaths::scoped`),
//! the mirrored `<shared_tools_root>/bin/<rel_from_bin>` and
//! `<shared_tools_root>/<rel_from_root>` paths are also checked after any
//! explicit `SOLDR_TOOLCHAIN_LOWER`.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::core::SoldrPaths;

/// Emit a single-write append-only JSONL record to `FORGE_NODE_CACHE_RESTORE_LOG`
/// when `SOLDR_TOOLCHAIN_LOWER` is configured and a bundle lookup misses before
/// falling back to a writable install (soldr#4826).
///
/// Deduplicated per process by `(asset, version, rel_path)` and strictly
/// best-effort: silent no-op when either env var is unset or the log path is
/// unwritable. Never records URLs or credentials.
pub(crate) fn record_lower_miss(
    paths: &SoldrPaths,
    asset: &str,
    version: &str,
    install_path: &Path,
) {
    if crate::core::toolchain_lower().is_none() {
        return;
    }
    let Some(log_path) = crate::core::EnvKey::ForgeNodeCacheRestoreLog
        .get_os()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        return;
    };
    let rel_path = install_path
        .strip_prefix(&paths.bin)
        .or_else(|_| install_path.strip_prefix(&paths.root))
        .unwrap_or(install_path)
        .to_string_lossy()
        .replace('\\', "/");
    record_lower_miss_to_path(&log_path, asset, version, &rel_path);
}

pub(crate) fn record_lower_miss_to_path(
    log_path: &Path,
    asset: &str,
    version: &str,
    rel_path: &str,
) {
    static SEEN: OnceLock<soldr_platform::sync::Mutex<HashSet<(String, String, String)>>> =
        OnceLock::new();
    let key = (asset.to_string(), version.to_string(), rel_path.to_string());
    let inserted = SEEN.get_or_init(Default::default).lock().insert(key);
    if !inserted {
        return;
    }
    let record = serde_json::json!({
        "event": "toolchain_lower_miss",
        "asset": asset,
        "version": version,
        "rel_path": rel_path,
    });
    let mut line = match serde_json::to_string(&record) {
        Ok(s) => s,
        Err(_) => return,
    };
    line.push('\n');
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Candidate read-only paths in `SOLDR_TOOLCHAIN_LOWER` and
/// `paths.shared_tools_root` corresponding to `install_path` under `paths.bin`.
pub(crate) fn bin_candidates(paths: &SoldrPaths, install_path: &Path) -> Vec<PathBuf> {
    bin_candidates_with_lower(
        paths,
        install_path,
        crate::core::toolchain_lower().as_deref(),
    )
}

pub(crate) fn bin_candidates_with_lower(
    paths: &SoldrPaths,
    install_path: &Path,
    lower: Option<&Path>,
) -> Vec<PathBuf> {
    let Ok(rel) = install_path.strip_prefix(&paths.bin) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    if let Some(lower) = lower {
        candidates.push(lower.join(rel));
        candidates.push(lower.join("bin").join(rel));
    }
    if paths.shared_tools_root != paths.root {
        let shared = paths.shared_tools_root.join("bin").join(rel);
        if !candidates.contains(&shared) {
            candidates.push(shared);
        }
    }
    candidates
}

/// Candidate read-only paths in `SOLDR_TOOLCHAIN_LOWER` and
/// `paths.shared_tools_root` corresponding to `install_path` under
/// `paths.root`.
pub(crate) fn root_candidates(paths: &SoldrPaths, install_path: &Path) -> Vec<PathBuf> {
    let Ok(rel) = install_path.strip_prefix(&paths.root) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    if let Some(lower) = crate::core::toolchain_lower() {
        candidates.push(lower.join(rel));
    }
    if paths.shared_tools_root != paths.root {
        let shared = paths.shared_tools_root.join(rel);
        if !candidates.contains(&shared) {
            candidates.push(shared);
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ScopeId;

    #[test]
    fn bin_candidates_yield_flat_and_mirrored_paths() {
        let lower = PathBuf::from("/ro/lower");
        let paths = SoldrPaths::with_root(PathBuf::from("/rw/soldr"));
        let install = paths.bin.join("syslib/cmake/4.3.4/linux-x64-gnu");
        let rel = install.strip_prefix(&paths.bin).unwrap();
        let expected = vec![lower.join(rel), lower.join("bin").join(rel)];
        assert_eq!(
            expected,
            vec![
                PathBuf::from("/ro/lower/syslib/cmake/4.3.4/linux-x64-gnu"),
                PathBuf::from("/ro/lower/bin/syslib/cmake/4.3.4/linux-x64-gnu"),
            ]
        );
    }

    #[test]
    fn candidates_include_shared_tools_root_when_distinct_from_root() {
        let shared = PathBuf::from("/host-home/.soldr");
        let mut paths = SoldrPaths::with_root(PathBuf::from("/private/cache-a"));
        paths.shared_tools_root = shared.clone();

        let llvm = paths.bin.join("llvm-21.1.8-r1");
        let bin_cands = bin_candidates(&paths, &llvm);
        assert!(
            bin_cands.contains(&shared.join("bin/llvm-21.1.8-r1")),
            "expected shared bin candidate, got {bin_cands:?}"
        );

        let xwin = paths.root.join("sdk/x86_64-pc-windows-msvc/xwin/0.7.0");
        let root_cands = root_candidates(&paths, &xwin);
        assert!(
            root_cands.contains(&shared.join("sdk/x86_64-pc-windows-msvc/xwin/0.7.0")),
            "expected shared sdk candidate, got {root_cands:?}"
        );
    }

    #[test]
    fn with_root_and_scoped_paths_do_not_add_shared_tools_candidates() {
        let shared = PathBuf::from("/host-home/.soldr");
        let synthetic = SoldrPaths::with_root(PathBuf::from("/tmp/unit-test-root"));
        let synthetic_llvm = synthetic.bin.join("llvm-21.1.8-r1");
        assert!(
            !bin_candidates(&synthetic, &synthetic_llvm)
                .iter()
                .any(|p| p.starts_with(&shared)),
            "SoldrPaths::with_root must never consult host shared_tools_root"
        );

        let mut base = SoldrPaths::with_root(PathBuf::from("/srv/soldr"));
        base.shared_tools_root = shared.clone();
        let scoped = base.scoped(&ScopeId::sanitize("job-7").unwrap());
        let scoped_llvm = scoped.bin.join("llvm-21.1.8-r1");
        let scoped_sdk = scoped.root.join("sdk/x86_64-pc-windows-msvc/xwin/0.7.0");
        assert!(
            !bin_candidates(&scoped, &scoped_llvm)
                .iter()
                .any(|p| p.starts_with(&shared)),
            "SoldrPaths::scoped must never consult host shared_tools_root for bin/"
        );
        assert!(
            !root_candidates(&scoped, &scoped_sdk)
                .iter()
                .any(|p| p.starts_with(&shared)),
            "SoldrPaths::scoped must never consult host shared_tools_root for sdk/"
        );
    }

    #[test]
    fn record_lower_miss_writes_deduped_jsonl_without_urls() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let log_path = dir.path().join("restore-misses.jsonl");
        let unique_ver = format!("v4826-{}", std::process::id());
        record_lower_miss_to_path(&log_path, "zig", &unique_ver, "zig-0.14.0");
        record_lower_miss_to_path(&log_path, "zig", &unique_ver, "zig-0.14.0");
        record_lower_miss_to_path(&log_path, "reld", &unique_ver, "reld-0.1.0");

        let body = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "duplicate miss must be deduped: {body}");
        assert!(lines[0].contains("\"event\":\"toolchain_lower_miss\""));
        assert!(lines[0].contains("\"asset\":\"zig\""));
        assert!(lines[0].contains("\"rel_path\":\"zig-0.14.0\""));
        assert!(!body.contains("http://") && !body.contains("https://"));
    }
}

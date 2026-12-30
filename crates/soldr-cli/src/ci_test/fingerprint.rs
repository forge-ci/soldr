//! In-process `TwoLayerCache` fingerprint gate for `soldr test` (soldr#4811).
//!
//! When `[soldr.test] skip_unchanged = true` is set in `rust-toolchain.toml`,
//! `soldr test` checks workspace inputs (excluding `.git/` and `target/`) using
//! zccache's `TwoLayerCache` (mtime + size fast path, blake3 on changed files)
//! without a daemon round trip. `SOLDR_TEST_FORCE=1` bypasses the skip.

use crate::core::{EnvKey, SoldrError, SoldrPaths, SoldrTestManifest};
use kernal_api::hash::Sha256Hasher;
use std::path::{Path, PathBuf};
use zccache::fingerprint::{walk_files, CacheDecision, TwoLayerCache};

const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    "target",
    ".venv",
    "node_modules",
    ".rustest_cache",
    ".pytest_cache",
    "__pycache__",
];

/// Build-affecting environment variables folded into the fingerprint key.
const KEY_ENV_VARS: &[EnvKey] = &[
    EnvKey::Rustflags,
    EnvKey::CargoEncodedRustflags,
    EnvKey::CargoBuildJobs,
    EnvKey::SoldrJobs,
    EnvKey::SoldrCodegenBackend,
    EnvKey::NextestTestThreads,
    EnvKey::SoldrCiTestLogicalCpus,
    EnvKey::SoldrCiTestMemoryAvailableMib,
    EnvKey::SoldrCiTestPerTestMemoryMib,
    EnvKey::SoldrCiTestTestMemoryCeilingMib,
];

pub(crate) struct TestFingerprintGuard {
    cache: TwoLayerCache,
}

pub(crate) enum FingerprintCheck {
    Disabled,
    Skip,
    Run(TestFingerprintGuard),
}

/// Compute a deterministic cache file path keyed on `(workspace_root, argv,
/// toolchain_channel, build-affecting env vars)`.
pub(crate) fn cache_path_for(
    soldr_root: &Path,
    workspace_root: &Path,
    argv: &[String],
    toolchain_channel: &str,
    python_suite: Option<&str>,
) -> PathBuf {
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"soldr-test-fingerprint-v1\0");
    let canonical = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    hasher.update(canonical.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(toolchain_channel.as_bytes());
    hasher.update(b"\0");
    if let Some(py) = python_suite {
        hasher.update(b"py:");
        hasher.update(py.as_bytes());
        hasher.update(b"\0");
    }
    for arg in argv {
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    for &key in KEY_ENV_VARS {
        hasher.update(key.name().as_bytes());
        hasher.update(b"=");
        if let Ok(val) = key.var() {
            hasher.update(val.as_bytes());
        }
        hasher.update(b"\0");
    }
    let hex = hasher.finalize().to_hex();
    soldr_root
        .join("cache")
        .join("test-fingerprints")
        .join(format!("{hex}.json"))
}

/// Evaluate whether `soldr test` can skip execution via `TwoLayerCache`.
pub(crate) fn check(
    workspace_root: &Path,
    argv: &[String],
    toolchain_channel: &str,
    config: Option<&SoldrTestManifest>,
) -> Result<FingerprintCheck, SoldrError> {
    let Some(cfg) = config else {
        return Ok(FingerprintCheck::Disabled);
    };
    if !cfg.skip_unchanged {
        return Ok(FingerprintCheck::Disabled);
    }
    let force = EnvKey::SoldrTestForce.flag();
    let paths = SoldrPaths::new()?;
    let cache_file = cache_path_for(
        &paths.root,
        workspace_root,
        argv,
        toolchain_channel,
        cfg.python.as_deref(),
    );
    check_with_cache_file(workspace_root, &cache_file, force)
}

pub(crate) fn check_with_cache_file(
    workspace_root: &Path,
    cache_file: &Path,
    force: bool,
) -> Result<FingerprintCheck, SoldrError> {
    if let Some(parent) = cache_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let files = walk_files(workspace_root, &[], EXCLUDED_DIRS).map_err(|err| {
        SoldrError::Other(format!(
            "soldr test: failed to scan workspace inputs under {}: {err}",
            workspace_root.display()
        ))
    })?;
    let cache = TwoLayerCache::new(cache_file.to_path_buf());
    let decision = cache.check(&files).map_err(|err| {
        SoldrError::Other(format!(
            "soldr test: failed to check fingerprint cache {}: {err}",
            cache_file.display()
        ))
    })?;
    if !force && matches!(decision, CacheDecision::Skip) {
        return Ok(FingerprintCheck::Skip);
    }
    Ok(FingerprintCheck::Run(TestFingerprintGuard { cache }))
}

impl TestFingerprintGuard {
    pub(crate) fn finish(self, exit_code: i32) {
        let result = if exit_code == 0 {
            self.cache.mark_success()
        } else {
            self.cache.mark_failure()
        };
        if let Err(err) = result {
            eprintln!("soldr test: warning: failed to update fingerprint cache: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::fs::TemporaryDirectory;

    #[test]
    #[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
    fn skips_when_unchanged_and_reruns_on_change_failure_or_force() {
        let tmp = TemporaryDirectory::new().unwrap();
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::create_dir_all(workspace.join("target")).unwrap();
        std::fs::write(workspace.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        let cache_file = tmp.path().join("fp.json");

        // First run: no cache -> Run.
        let guard = match check_with_cache_file(&workspace, &cache_file, false).unwrap() {
            FingerprintCheck::Run(g) => g,
            _ => panic!("expected first run to execute"),
        };
        guard.finish(0);

        // Unchanged inputs -> Skip.
        assert!(matches!(
            check_with_cache_file(&workspace, &cache_file, false).unwrap(),
            FingerprintCheck::Skip
        ));

        // Writes inside target/ are excluded -> still Skip.
        std::fs::write(workspace.join("target/scratch.o"), "ignored").unwrap();
        for dir in [".rustest_cache", ".pytest_cache", "__pycache__"] {
            std::fs::create_dir_all(workspace.join(dir)).unwrap();
            std::fs::write(workspace.join(dir).join("generated"), "ignored").unwrap();
        }
        assert!(matches!(
            check_with_cache_file(&workspace, &cache_file, false).unwrap(),
            FingerprintCheck::Skip
        ));

        // SOLDR_TEST_FORCE=1 forces Run even when unchanged.
        let forced = match check_with_cache_file(&workspace, &cache_file, true).unwrap() {
            FingerprintCheck::Run(g) => g,
            _ => panic!("expected force=true to execute"),
        };
        forced.finish(1);

        // After a failed run, unchanged inputs MUST Run (not Skip).
        let after_fail = match check_with_cache_file(&workspace, &cache_file, false).unwrap() {
            FingerprintCheck::Run(g) => g,
            _ => panic!("expected previous failure to re-run"),
        };
        after_fail.finish(0);

        // Modifying a workspace file invalidates the cache -> Run.
        std::fs::write(workspace.join("src/lib.rs"), "pub fn b() {}\n").unwrap();
        assert!(matches!(
            check_with_cache_file(&workspace, &cache_file, false).unwrap(),
            FingerprintCheck::Run(_)
        ));
    }

    #[test]
    fn cache_key_varies_by_argv_and_toolchain() {
        let root = Path::new("/tmp/ws");
        let soldr_root = Path::new("/tmp/soldr");
        let k1 = cache_path_for(soldr_root, root, &[], "1.100.1", None);
        let k2 = cache_path_for(
            soldr_root,
            root,
            &["-p".into(), "soldr-cli".into()],
            "1.100.1",
            None,
        );
        let k3 = cache_path_for(soldr_root, root, &[], "1.101.0", None);
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
    }
}

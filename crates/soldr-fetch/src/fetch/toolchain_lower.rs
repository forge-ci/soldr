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

use std::path::{Path, PathBuf};

use crate::core::SoldrPaths;

/// Candidate read-only paths in `SOLDR_TOOLCHAIN_LOWER` and
/// `paths.shared_tools_root` corresponding to `install_path` under `paths.bin`.
pub(crate) fn bin_candidates(paths: &SoldrPaths, install_path: &Path) -> Vec<PathBuf> {
    let Ok(rel) = install_path.strip_prefix(&paths.bin) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    if let Some(lower) = crate::core::toolchain_lower() {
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
}

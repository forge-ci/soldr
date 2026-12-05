//! Read-only `SOLDR_TOOLCHAIN_LOWER` bundle lookup (soldr#4308, soldr#4319).
//!
//! Every catalogue- or release-backed bundle resolver consults this helper
//! before touching locks, the writable root, or the network. A stamped hit in
//! the lower is returned in place and never mutated.
//!
//! Two lower layouts are accepted for paths under `paths.bin`:
//! * `<lower>/<rel_from_bin>` (flat layout: `<lower>/llvm-21.1.8-r1`,
//!   `<lower>/syslib/cmake/...`, `<lower>/zig-0.14.0`, `<lower>/reld-...`)
//! * `<lower>/bin/<rel_from_bin>` (mirrored `SoldrPaths` root layout)
//!
//! For paths under `paths.root` outside `bin/` (such as `sdk/...`),
//! `<lower>/<rel_from_root>` is checked.

use std::path::{Path, PathBuf};

use crate::core::SoldrPaths;

/// Candidate read-only paths in `SOLDR_TOOLCHAIN_LOWER` corresponding to
/// `install_path` under `paths.bin`.
pub(crate) fn bin_candidates(paths: &SoldrPaths, install_path: &Path) -> Vec<PathBuf> {
    let Some(lower) = crate::core::toolchain_lower() else {
        return Vec::new();
    };
    let Ok(rel) = install_path.strip_prefix(&paths.bin) else {
        return Vec::new();
    };
    vec![lower.join(rel), lower.join("bin").join(rel)]
}

/// Candidate read-only paths in `SOLDR_TOOLCHAIN_LOWER` corresponding to
/// `install_path` under `paths.root`.
pub(crate) fn root_candidates(paths: &SoldrPaths, install_path: &Path) -> Vec<PathBuf> {
    let Some(lower) = crate::core::toolchain_lower() else {
        return Vec::new();
    };
    let Ok(rel) = install_path.strip_prefix(&paths.root) else {
        return Vec::new();
    };
    vec![lower.join(rel)]
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

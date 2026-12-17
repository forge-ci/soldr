//! Single source of truth for soldr's on-disk storage directories, driving
//! both path construction and GC accounting (soldr#5003 / soldr#5136).

use super::SoldrPaths;
use std::path::PathBuf;

/// Closed set of soldr-owned storage directories under [`SoldrPaths`].
///
/// Using this enum in both path builders and GC accounting guarantees that any
/// new storage directory is accounted for consistently instead of being missed
/// by ad-hoc `paths.root.join(...)` / `paths.cache.join(...)` calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SoldrStorageKind {
    Zccache,
    ZccacheDaemonState,
    ZccacheHistory,
    SoldrDaemon,
    Cook,
    Verdicts,
    Dylint,
    DylintLibraries,
    DylintDrivers,
    DylintShims,
    CargoTarget,
    Pep517Targets,
    Pep517Wheels,
    Logs,
    CacheLogs,
    Sdk,
    SharedToolsSdk,
    CatalogueV2,
    ImageHash,
    ExtractCache,
    Toolchains,
    RustupHome,
    Bin,
}

/// Metadata pairing a [`SoldrStorageKind`] with its GC location name and
/// human-readable description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageAccountingEntry {
    pub kind: SoldrStorageKind,
    pub name: &'static str,
    pub description: &'static str,
}

impl SoldrPaths {
    /// Resolve a typed [`SoldrStorageKind`] directory under these paths.
    #[must_use]
    pub fn storage_dir(&self, kind: SoldrStorageKind) -> PathBuf {
        kind.path_under(self)
    }
}

impl SoldrStorageKind {
    /// Resolve this storage directory under `paths`.
    #[must_use]
    pub fn path_under(self, paths: &SoldrPaths) -> PathBuf {
        match self {
            Self::Zccache => paths.cache.join("zccache"),
            Self::ZccacheDaemonState => paths.cache.join("zccache").join("daemon-state"),
            Self::ZccacheHistory => paths.cache.join("zccache").join("history"),
            Self::SoldrDaemon => paths.cache.join("soldr-daemon"),
            Self::Cook => paths.cache.join("cook"),
            Self::Verdicts => paths.root.join("verdicts"),
            Self::Dylint => paths.root.join("dylint"),
            Self::DylintLibraries => paths.root.join("dylint").join("libraries"),
            Self::DylintDrivers => paths.root.join("dylint").join("drivers"),
            Self::DylintShims => paths.root.join("dylint").join("shims").join("v1"),
            Self::CargoTarget => paths.root.join("cargo-target"),
            Self::Pep517Targets => paths.root.join("cargo-target").join("pep517"),
            Self::Pep517Wheels => paths.root.join("pep517").join("wheels"),
            Self::Logs => paths.root.join("logs"),
            Self::CacheLogs => paths.cache.join("logs"),
            Self::Sdk => paths.root.join("sdk"),
            Self::SharedToolsSdk => paths.shared_tools_root.join("sdk"),
            Self::CatalogueV2 => paths.cache.join("catalogue-v2"),
            Self::ImageHash => paths.cache.join("image-hash"),
            Self::ExtractCache => paths.default_extract_cache_dir(),
            Self::Toolchains => paths.toolchain_store.clone(),
            Self::RustupHome => paths.managed_rustup_home(),
            Self::Bin => paths.bin.clone(),
        }
    }

    /// Canonical storage roots enumerated by `soldr gc` disk accounting.
    pub const GC_ACCOUNTING_ENTRIES: &'static [StorageAccountingEntry] = &[
        StorageAccountingEntry {
            kind: Self::ZccacheDaemonState,
            name: "zccache-daemon-state",
            description: "zccache embedded compile-cache store",
        },
        StorageAccountingEntry {
            kind: Self::SoldrDaemon,
            name: "soldr-daemon",
            description: "soldr-daemon runtime state, logs, and event journals",
        },
        StorageAccountingEntry {
            kind: Self::Cook,
            name: "cook",
            description: "soldr cook cached dependency archives",
        },
        StorageAccountingEntry {
            kind: Self::Verdicts,
            name: "verdicts",
            description: "lint verdict cache entries",
        },
        StorageAccountingEntry {
            kind: Self::SharedToolsSdk,
            name: "sdk",
            description: "cross-compilation SDKs and sysroots",
        },
        StorageAccountingEntry {
            kind: Self::Dylint,
            name: "dylint",
            description: "cached dylint libraries, drivers, and shims",
        },
        StorageAccountingEntry {
            kind: Self::CargoTarget,
            name: "cargo-target",
            description: "soldr-managed cargo target directories (including PEP 517)",
        },
        StorageAccountingEntry {
            kind: Self::Pep517Wheels,
            name: "pep517-wheels",
            description: "cached PEP 517 wheel builds",
        },
        StorageAccountingEntry {
            kind: Self::CatalogueV2,
            name: "catalogue-v2",
            description: "downloaded tool catalogue assets",
        },
        StorageAccountingEntry {
            kind: Self::ExtractCache,
            name: "extract-cache",
            description: "content-addressed extracted archives",
        },
        StorageAccountingEntry {
            kind: Self::Logs,
            name: "logs",
            description: "soldr root logs",
        },
        StorageAccountingEntry {
            kind: Self::Toolchains,
            name: "toolchains",
            description: "managed Rust toolchains",
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_kind_paths_match_expected_layout() {
        let paths = SoldrPaths::with_root(PathBuf::from("/tmp/soldr-test-root"));
        assert_eq!(
            SoldrStorageKind::ZccacheDaemonState.path_under(&paths),
            paths.cache.join("zccache").join("daemon-state")
        );
        assert_eq!(
            SoldrStorageKind::SoldrDaemon.path_under(&paths),
            paths.cache.join("soldr-daemon")
        );
        assert_eq!(
            SoldrStorageKind::Pep517Targets.path_under(&paths),
            paths.root.join("cargo-target").join("pep517")
        );
        assert_eq!(
            SoldrStorageKind::DylintShims.path_under(&paths),
            paths.root.join("dylint").join("shims").join("v1")
        );
        assert!(!SoldrStorageKind::GC_ACCOUNTING_ENTRIES.is_empty());
    }
}

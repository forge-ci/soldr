//! Typed cache-format and zccache protocol schema identity for the embedded
//! compiler store (soldr#5474).
//!
//! Keying `daemon-state/` by schema instead of per-binary broker route hash
//! lets any two `soldr` binaries sharing the same embedded store format and
//! zccache schema share one warm dep-graph and artifact store (eliminating
//! `context_not_found` across PR driver rebuilds), while incompatible schema
//! changes naturally isolate into a fresh directory.
//!
//! Daemon socket / PID / route-claim isolation remains keyed by the per-binary
//! broker route (`SOLDR_BROKER_SERVICE` / `generation_state_dir`), and
//! concurrent access to the store is serialized by `RootOwnershipGuard` and
//! zccache's `CacheRootWriterLock` (`.writer.lock`).

use std::path::{Path, PathBuf};
use zccache::embedded::HostIdentity;

/// Prefix shared by schema-keyed embedded store directories under
/// `daemon-state/`. Used by store adoption to ensure an older schema directory
/// is never renamed into a newer incompatible schema directory.
pub(crate) const EMBEDDED_SCHEMA_DIR_PREFIX: &str = "embedded-v1-schema-";

/// Cache-format / zccache protocol schema identity governing on-disk layout
/// compatibility of `<cache>/zccache/daemon-state/<schema>/v<VERSION>/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EmbeddedCacheSchema {
    /// Soldr's own embedded store layout generation (`embedded-v<N>`).
    pub store_format_version: u32,
    /// Embedded zccache wire/daemon protocol version (`zccache::protocol::PROTOCOL_VERSION`).
    pub zccache_protocol_version: u32,
    /// Embedded zccache Rust artifact cache schema version
    /// (`zccache::artifact::RUST_ARTIFACT_CACHE_SCHEMA_VERSION`).
    pub artifact_cache_schema_version: u32,
    /// Graph checkpoints evolve independently of the artifact and wire formats.
    pub depgraph_version: u32,
}

impl EmbeddedCacheSchema {
    /// Active schema compiled into this `soldr` binary.
    pub const CURRENT: Self = Self {
        store_format_version: 1,
        zccache_protocol_version: zccache::protocol::PROTOCOL_VERSION,
        artifact_cache_schema_version: zccache::artifact::RUST_ARTIFACT_CACHE_SCHEMA_VERSION,
        depgraph_version: zccache::depgraph::DEPGRAPH_VERSION,
    };

    /// Stable directory name beneath `daemon-state/` for this schema.
    #[must_use]
    pub fn dir_name(self) -> String {
        format!(
            "embedded-v{}-schema-p{}-c{}-g{}",
            self.store_format_version,
            self.zccache_protocol_version,
            self.artifact_cache_schema_version,
            self.depgraph_version,
        )
    }

    /// Stable zccache [`HostIdentity`] derived solely from this cache schema.
    #[must_use]
    pub fn host_identity(self) -> HostIdentity {
        let id = self.dir_name();
        HostIdentity {
            product: "soldr".to_string(),
            instance_id: id.clone(),
            workspace_id: id,
        }
    }

    /// On-disk dep-graph snapshot path inside a resolved `daemon-state/<schema>`
    /// cache root.
    #[must_use]
    pub fn depgraph_path_in(cache_root: &Path) -> PathBuf {
        cache_root
            .join(zccache::core::config::versioned_subdir())
            .join("depgraph")
            .join("depgraph.bin")
    }
}

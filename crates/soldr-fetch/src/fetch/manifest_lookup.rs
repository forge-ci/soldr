//! Public compatibility facade for the toolchain catalogue lookup API.
//!
//! The implementation is split by concern: model/binding validation,
//! multipart transport and cache materialization, network lookup, and the
//! toolchain origin list (redirect manifest + failover).

#[path = "catalogue_json.rs"]
mod catalogue_json;
#[path = "catalogue_lookup.rs"]
mod catalogue_lookup;
#[path = "catalogue_model.rs"]
mod catalogue_model;
#[path = "catalogue_transport.rs"]
mod catalogue_transport;
#[path = "toolchain_origin.rs"]
mod toolchain_origin;

// Historical test paths remain crate-private while implementation concerns
// live in their own sibling modules.
pub(crate) use super::{retry, segmented_download, stream_download, trust};

pub use catalogue_lookup::*;
pub use catalogue_model::*;
pub(crate) use catalogue_transport::{copy_and_hash, materialize_catalogue_entry, sha256_file};
pub use toolchain_origin::*;

/// Return the URL Soldr will actually request for this catalogue entry.
///
/// Callers may use a legacy source URL only as an identity key when resolving
/// an entry. Progress output must use this label so a multipart download never
/// misleadingly reports that it is fetching the old Git LFS object.
pub fn resolved_download_label(entry: &ManifestEntry) -> String {
    super::stream_download::safe_asset_url(entry.display_url())
}

#[cfg(test)]
#[path = "manifest_lookup_tests.rs"]
mod tests;

/// forge-ci/soldr#4315 — `SOLDR_DOWNLOAD_MIRROR` coverage.
#[cfg(test)]
#[path = "download_mirror_tests.rs"]
mod download_mirror_tests;

/// forge-ci/soldr#4316 — `soldr proxy` read-through coverage.
#[cfg(test)]
#[path = "proxy_tests.rs"]
mod proxy_tests;

/// forge-ci/soldr#4316 — proxy routes, index, verifiers and revalidation.
#[cfg(test)]
#[path = "proxy_ops_tests.rs"]
mod proxy_ops_tests;

/// forge-ci/soldr#4316 — named endpoints, ecosystem verifiers, negative
/// caching, stale indexes and per-route stats.
#[cfg(test)]
#[path = "proxy_eco_tests.rs"]
mod proxy_eco_tests;

/// forge-ci/soldr#4316 acceptance 1 — rustup through the proxy with loopback
/// fixtures and an optional network smoke test.
#[cfg(test)]
#[path = "proxy_rustup_tests.rs"]
mod proxy_rustup_tests;

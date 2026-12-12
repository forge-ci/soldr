//! Remote build protocol, snapshots and attestation evidence.

use soldr_cache::cache_lib;
use soldr_core::core;
use soldr_platform as platform;

pub mod attest_snapshot;
pub mod attestation_stats;
pub mod attestation_v2;
pub mod http_server;
pub mod manifest;
mod oauth;
pub mod peer;
pub mod retention;
pub mod snapshot;
pub mod wire;

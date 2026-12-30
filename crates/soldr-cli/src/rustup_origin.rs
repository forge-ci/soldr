//! rustup downloads through the soldr-toolchain catalogue (soldr#5176).
//!
//! Every rustup command Soldr runs that may download (a toolchain install,
//! `target add`, `component add`, a passthrough verb that downloads) calls
//! [`route`] first. It points `RUSTUP_DIST_SERVER` at this process's
//! loopback catalogue mirror (`fetch::rustup_mirror`), which serves the
//! mirrored channel manifests and archives and redirects every other
//! request to the dist server the caller chose (`RUSTUP_DIST_SERVER`, or
//! the public one). rustup still installs and verifies; only the origin of
//! the bytes changes. `SOLDR_MANIFEST_DISABLE` turns the catalogue off, and
//! with it this routing.

use crate::core::toolchain_homes::ToolchainEnv;
use crate::core::EnvKey;
use crate::fetch::rustup_mirror::{shared_mirror, Catalogue};
use crate::fetch::rustup_plan::PUBLIC_DIST_SERVER;

/// The dist server the mirror redirects misses to.
pub(crate) fn upstream_dist_server(env: &ToolchainEnv) -> String {
    env.explicit_dist_server()
        .unwrap_or_else(|| PUBLIC_DIST_SERVER.to_string())
}

/// Populate `env` with the catalogue mirror `RUSTUP_DIST_SERVER` for typed
/// async `Rustup` invocations (`soldr#5729`).
pub(crate) fn route_env(env: &mut crate::core::tools::ToolEnvOverlay) {
    if let Some(url) = mirror_dist_server_url() {
        env.set_key(EnvKey::RustupDistServer, url);
    }
}

fn mirror_dist_server_url() -> Option<String> {
    let catalogue = Catalogue::from_env()?;
    let upstream = upstream_dist_server(&ToolchainEnv::from_process());
    match shared_mirror(&catalogue, &upstream) {
        Ok(url) => Some(url),
        Err(error) => {
            eprintln!(
                "soldr: the rustup catalogue mirror did not start ({error}); rustup downloads from {upstream}"
            );
            None
        }
    }
}

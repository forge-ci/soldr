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

use std::process::Command;

use crate::core::toolchain_homes::ToolchainEnv;
use crate::core::{CommandEnvExt as _, EnvKey};
use crate::fetch::rustup_mirror::{shared_mirror, Catalogue};
use crate::fetch::rustup_plan::PUBLIC_DIST_SERVER;

/// The dist server the mirror redirects misses to.
pub(crate) fn upstream_dist_server(env: &ToolchainEnv) -> String {
    env.explicit_dist_server()
        .unwrap_or_else(|| PUBLIC_DIST_SERVER.to_string())
}

/// Send `command`'s rustup downloads through the catalogue mirror. Best
/// effort: if the mirror cannot start, rustup downloads as before.
pub(crate) fn route(command: &mut Command) {
    let Some(catalogue) = Catalogue::from_env() else {
        return;
    };
    let upstream = upstream_dist_server(&ToolchainEnv::from_process());
    match shared_mirror(&catalogue, &upstream) {
        Ok(url) => {
            command.env_key(EnvKey::RustupDistServer, url);
        }
        Err(error) => eprintln!(
            "soldr: the rustup catalogue mirror did not start ({error}); rustup downloads from {upstream}"
        ),
    }
}

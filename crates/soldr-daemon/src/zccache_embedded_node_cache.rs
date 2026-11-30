//! Keep the embedded store private to its daemon route, including on a
//! Forge runner's persistent slot mount.

use super::{
    prepare_embedded_cache_root, private_zccache_cache_root, DaemonProcess, EmbeddedServiceError,
    HostIdentity,
};
use crate::cache_lib::{
    forge_node_zccache_dir, path_safety::validate_owned_directory, validate_forge_node_zccache_dir,
};
use crate::core::SoldrPaths;
use crate::daemon::lifecycle::SOLDR_FORGE_NODE_CACHE_DIR_ENV;
use std::io;
use std::path::{Path, PathBuf};

fn node_cache_mount() -> Option<PathBuf> {
    match std::env::var_os(SOLDR_FORGE_NODE_CACHE_DIR_ENV) {
        Some(mount) => validate_forge_node_zccache_dir(Path::new(&mount)),
        None => forge_node_zccache_dir(),
    }
}

pub(super) fn resolve_root(paths: &SoldrPaths, identity: &HostIdentity) -> PathBuf {
    match node_cache_mount() {
        Some(mount) => store_root(&mount, identity),
        None => private_zccache_cache_root(paths, identity),
    }
}

pub(super) fn prepare_root(
    paths: &SoldrPaths,
    daemon: &DaemonProcess,
    identity: &HostIdentity,
) -> Result<PathBuf, EmbeddedServiceError> {
    let Some(mount) = node_cache_mount() else {
        let root = private_zccache_cache_root(paths, identity);
        prepare_embedded_cache_root(paths, daemon, &root)?;
        return Ok(root);
    };

    // Legacy discovery and sibling-store adoption operate within Soldr's
    // product root. Validate each component of the mounted store before
    // creating the next, keeping symlinks out of the write path.
    let root = store_root(&mount, identity);
    for dir in [
        mount.join("daemon-state"),
        root.clone(),
        root.join(zccache::core::config::versioned_subdir()),
    ] {
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        validate_owned_directory(&mount, &dir)?;
    }
    Ok(root)
}

fn store_root(mount: &Path, identity: &HostIdentity) -> PathBuf {
    mount.join("daemon-state").join(&identity.instance_id)
}

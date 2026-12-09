//! Keep the embedded store private to its daemon route, including on a
//! Forge runner's persistent slot mount.

use super::{
    adopt, prepare_embedded_cache_root, private_zccache_cache_root, DaemonProcess,
    EmbeddedServiceError, HostIdentity,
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

pub(super) fn logs_dir_with_boundary(
    paths: &SoldrPaths,
    identity: &HostIdentity,
) -> (PathBuf, PathBuf) {
    logs_dir_with_boundary_for(paths, identity, node_cache_mount())
}

pub(super) fn logs_dir_with_boundary_for(
    paths: &SoldrPaths,
    identity: &HostIdentity,
    mount: Option<PathBuf>,
) -> (PathBuf, PathBuf) {
    let (root, boundary) = match mount {
        Some(mount) => (store_root(&mount, identity), mount),
        None => (
            private_zccache_cache_root(paths, identity),
            paths.root.clone(),
        ),
    };
    (
        root.join(zccache::core::config::versioned_subdir())
            .join("logs"),
        boundary,
    )
}

pub(super) fn validate_existing_logs(boundary: &Path, logs: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(logs) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
        Ok(_) => {
            validate_owned_directory(boundary, logs)?;
            Ok(true)
        }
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

    let lineage = std::env::var(adopt::SOLDR_DAEMON_IMAGE_SOURCE_ENV_VAR).ok();
    prepare_root_in_mount(&mount, identity, lineage.as_deref())
}

fn prepare_root_in_mount(
    mount: &Path,
    identity: &HostIdentity,
    lineage: Option<&str>,
) -> Result<PathBuf, EmbeddedServiceError> {
    // Validate each component of the mounted store against the mount boundary
    // before creating the next, keeping symlinks out of the write path, while
    // adopting an idle same-lineage sibling store across daemon generations
    // (soldr#4619).
    let daemon_state = mount.join("daemon-state");
    ensure_owned_dir(mount, &daemon_state)?;

    let root = store_root(mount, identity);
    adopt::adopt_sibling_store_within(mount, &root, lineage)?;
    ensure_owned_dir(mount, &root)?;
    adopt::record_lineage(&root, lineage);
    ensure_owned_dir(mount, &root.join(zccache::core::config::versioned_subdir()))?;
    Ok(root)
}

fn ensure_owned_dir(boundary: &Path, dir: &Path) -> io::Result<()> {
    #[expect(
        clippy::create_dir,
        reason = "anti-symlink single-component mkdir; parent boundary is validated before each step and AlreadyExists is handled explicitly"
    )]
    match std::fs::create_dir(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    validate_owned_directory(boundary, dir)
}

fn store_root(mount: &Path, identity: &HostIdentity) -> PathBuf {
    mount.join("daemon-state").join(&identity.instance_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_identity(route: &str) -> HostIdentity {
        HostIdentity {
            product: "soldr".to_string(),
            instance_id: format!("embedded-v1-{route}"),
            workspace_id: format!("embedded-v1-{route}"),
        }
    }

    #[test]
    fn mounted_node_cache_adopts_idle_sibling_store_across_slots() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let mount = temp.path().join("forge-zccache");
        std::fs::create_dir_all(&mount).unwrap();

        let s9_anchors = vec![(
            "RUNNER_TEMP",
            PathBuf::from("/var/lib/obs-runner/dyn/forge-ci/s9/_work/_temp"),
        )];
        let s26_anchors = vec![(
            "RUNNER_TEMP",
            PathBuf::from("/var/lib/obs-runner/dyn/forge-ci/s26/_work/_temp"),
        )];
        let s9_lineage = adopt::image_lineage(
            Path::new("/var/lib/obs-runner/dyn/forge-ci/s9/_work/_temp/setup-soldr/bin/soldr"),
            &s9_anchors,
        );
        let s26_lineage = adopt::image_lineage(
            Path::new("/var/lib/obs-runner/dyn/forge-ci/s26/_work/_temp/setup-soldr/bin/soldr"),
            &s26_anchors,
        );
        assert_eq!(s9_lineage, s26_lineage);

        let gen1 = prepare_root_in_mount(&mount, &test_identity("gen1"), Some(&s9_lineage))
            .expect("gen1 root");
        let version = zccache::core::config::versioned_subdir();
        let index_bytes = vec![0xABu8; 512];
        std::fs::write(gen1.join(&version).join("index.bin"), &index_bytes).unwrap();

        let gen2 = prepare_root_in_mount(&mount, &test_identity("gen2"), Some(&s26_lineage))
            .expect("gen2 adopts gen1");
        assert!(
            !gen1.exists(),
            "gen1 store should have been renamed to gen2"
        );
        assert_eq!(
            std::fs::metadata(gen2.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            512
        );
    }

    #[test]
    fn mounted_node_cache_does_not_adopt_other_lineage() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let mount = temp.path().join("forge-zccache");
        std::fs::create_dir_all(&mount).unwrap();

        let gen1 = prepare_root_in_mount(
            &mount,
            &test_identity("bootstrap"),
            Some("${RUNNER_TEMP}/setup-soldr/bin/soldr"),
        )
        .expect("bootstrap root");
        let version = zccache::core::config::versioned_subdir();
        std::fs::write(gen1.join(&version).join("index.bin"), vec![1u8; 512]).unwrap();

        let gen2 = prepare_root_in_mount(
            &mount,
            &test_identity("source-driver"),
            Some("${RUNNER_TEMP}/soldr-source-driver/debug/soldr"),
        )
        .expect("source-driver root");
        assert!(gen1.exists(), "bootstrap store must remain untouched");
        assert!(!gen2.join(&version).join("index.bin").exists());
    }
}

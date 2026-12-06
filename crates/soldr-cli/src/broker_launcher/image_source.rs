//! Image-source resolution, fingerprinting, and memoized BLAKE3 hashing for
//! broker-launched `soldr-daemon` routes.

use running_process::broker::server::{BackendLaunchError, BackendLaunchRequest};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct FileFingerprint {
    pub(super) len: u64,
    pub(super) modified_nanos: u128,
}

/// Where a launch takes its daemon image from.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ImageSource {
    /// The path the route's service definition registered.
    Registered(PathBuf),
    /// A copy the broker placed in the route's runtime tree earlier.
    Placed(PathBuf),
}

/// The directory every broker route's staged daemon image lives under.
pub(crate) fn routes_root() -> PathBuf {
    crate::daemon::service_definition::broker_owned_paths()
        .root
        .join("routes")
}

/// The route's daemon image digest (`soldr-image-blake3` label): the identity a
/// placed image is verified against and a route claim is adopted by.
pub(super) fn route_image_hash<'a>(
    request: &'a BackendLaunchRequest<'_>,
) -> Result<&'a str, BackendLaunchError> {
    request
        .service_definition
        .labels
        .get(crate::daemon::backend_handle_adoption::SOLDR_DAEMON_IMAGE_HASH_LABEL)
        .map(String::as_str)
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| {
            BackendLaunchError::Launcher(
                "soldr daemon service definition is missing a valid BLAKE3 image hash".to_string(),
            )
        })
}

pub(super) fn route_image_paths(request: &BackendLaunchRequest<'_>) -> crate::core::SoldrPaths {
    crate::core::SoldrPaths::with_root(routes_root().join(&request.key.service_name))
}

pub(super) fn file_fingerprint(path: &Path) -> std::io::Result<FileFingerprint> {
    use std::time::UNIX_EPOCH;

    let metadata = std::fs::metadata(path)?;
    let modified_nanos = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_err(std::io::Error::other)?
        .as_nanos();
    Ok(FileFingerprint {
        len: metadata.len(),
        modified_nanos,
    })
}

pub(super) fn canonical_backend_binary(
    request: &BackendLaunchRequest<'_>,
) -> Result<PathBuf, BackendLaunchError> {
    let definition = request.service_definition;
    if definition.binary_path.is_empty() {
        return Err(BackendLaunchError::EmptyBinaryPath);
    }
    if definition.per_version_binary_dir.is_empty() {
        return Err(BackendLaunchError::EmptyPerVersionBinaryDir);
    }
    let path = PathBuf::from(&definition.binary_path);
    let binary = std::fs::canonicalize(&path)
        .map_err(|source| BackendLaunchError::CanonicalizeBinary { path, source })?;
    let path = PathBuf::from(&definition.per_version_binary_dir);
    let root = std::fs::canonicalize(&path)
        .map_err(|source| BackendLaunchError::CanonicalizeBinaryRoot { path, source })?;
    if !binary.starts_with(&root) {
        return Err(BackendLaunchError::BinaryOutsideAllowRoot { binary, root });
    }
    Ok(binary)
}

/// Resolve the registered daemon image, falling back to the broker's own
/// placed copy when the registered path no longer exists (soldr#4170).
///
/// Routes are keyed by root and image hash, not by who registered them, so
/// every session running the same soldr rewrites one service definition and
/// the last writer's path wins. A front door running from a per-session shim
/// dir (`<tmp>/soldr-shims-XXXX/`) registers a path that disappears when that
/// session ends. The broker verified and copied that image into the route's
/// runtime tree the first time it launched the route, and that copy is what
/// the daemon actually runs from; refusing every later launch of the shared
/// route because the registrar's directory is gone broke every other
/// session's build. The copy is accepted only when its digest equals the
/// route's image hash label, the same check a registered image must pass.
pub(super) fn resolve_image_source(
    request: &BackendLaunchRequest<'_>,
    runtime_root: &Path,
    digest: &dyn Fn(&Path) -> std::io::Result<String>,
) -> Result<ImageSource, BackendLaunchError> {
    let image_hash = route_image_hash(request)?;
    match canonical_backend_binary(request) {
        Ok(path) => {
            // soldr#4345: an in-place upgrade (e.g. `uv tool install`)
            // overwrites the registered binary path while an older generation's
            // build is still running. Prefer the broker-owned copy placed
            // earlier for this route whenever the installed path no longer
            // hashes to this route's image digest.
            if digest(&path).is_ok_and(|hash| hash.eq_ignore_ascii_case(image_hash)) {
                Ok(ImageSource::Registered(path))
            } else if let Some(placed) = placed_route_image(runtime_root, image_hash, digest) {
                Ok(ImageSource::Placed(placed))
            } else {
                Ok(ImageSource::Registered(path))
            }
        }
        Err(error @ BackendLaunchError::CanonicalizeBinary { .. }) => {
            placed_route_image(runtime_root, image_hash, digest)
                .map(ImageSource::Placed)
                .ok_or(error)
        }
        Err(error) => Err(error),
    }
}

/// A daemon image under `runtime_root` whose digest is `image_hash`.
///
/// Placement writes `<runtime_root>/<generation>/soldr-daemon`, or
/// `<generation>/<pkg>.scripts/soldr-daemon` for a repaired wheel layout
/// (see `ensure_daemon_relocated_for_route_with_digest`).
pub(super) fn placed_route_image(
    runtime_root: &Path,
    image_hash: &str,
    digest: &dyn Fn(&Path) -> std::io::Result<String>,
) -> Option<PathBuf> {
    let file = crate::platform::executable::name::native("soldr-daemon");
    let mut candidates = Vec::new();
    for generation in std::fs::read_dir(runtime_root).ok()?.flatten() {
        let generation = generation.path();
        candidates.push(generation.join(&file));
        let Ok(entries) = std::fs::read_dir(&generation) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "scripts") {
                candidates.push(path.join(&file));
            }
        }
    }
    candidates.sort();
    candidates.into_iter().find(|candidate| {
        candidate.is_file()
            && digest(candidate).is_ok_and(|hash| hash.eq_ignore_ascii_case(image_hash))
    })
}

/// soldr#2521 B1: machine-scoped image-hash memo so isolated roots share hits.
pub(super) fn image_hash_memo_dir() -> PathBuf {
    crate::daemon::image_hash::machine_scoped_cache_dir(
        &crate::daemon::service_definition::broker_owned_paths()
            .cache
            .join("image-hash"),
    )
}

/// Placement identity from the same memo that verified the source image, so
/// placing it does not re-read the whole file (soldr#3831). A hard-linked
/// placed copy shares the source's inode and therefore its memo entry.
pub(super) fn memoized_image_digest(
    path: &Path,
    stage: &'static str,
    progress: &mut dyn FnMut(&'static str, u64, u64),
) -> Result<String, crate::core::SoldrError> {
    crate::daemon::image_hash::cached_blake3_hex_with_progress(
        &image_hash_memo_dir(),
        path,
        |completed, total| progress(stage, completed, total),
    )
    .map_err(crate::core::SoldrError::Io)
}

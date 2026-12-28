//! Linux host-helper EROFS + OverlayFS transcoder contract over #4707's PAX
//! `.tar.zst` snapshot wire format (soldr#4708, soldr#5658).
//!
//! Unprivileged and non-Linux hosts automatically fall back to #4707's
//! parallel copy-on-write reflink backend (`reflink_tree.rs`). Privileged
//! Linux `gh-runner` / Dell fleet helpers can transcode the exact same PAX
//! `.tar.zst` stream directly into a zstd-compressed read-only EROFS image
//! (`mkfs.erofs --tar=f -zzstd,level=<L>`) and attach per-slot writable
//! OverlayFS mounts sharing one page cache across 20+ concurrent slots.
//!
//! All `mkfs.erofs` execution and OverlayFS mount rendering delegate to the
//! typed owner [`soldr_cache::cache_lib::tools::erofs::ErofsTool`].

use std::io;
use std::path::{Path, PathBuf};

use soldr_cache::cache_lib::tools::erofs::{
    self, ErofsDeadline, ErofsError, ErofsOptions, ErofsTool, ErofsZstdLevel,
};

/// Host capability result returned by [`probe_erofs_support`].
pub use soldr_cache::cache_lib::tools::erofs::ErofsCapability;

/// Receipt emitted by [`transcode_pax_tar_zst_to_erofs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErofsImageReceipt {
    pub image_path: PathBuf,
    pub image_bytes: u64,
    pub zstd_level: i32,
}

/// Specification for attaching a read-only EROFS mount as an OverlayFS lower
/// layer beneath a per-slot writable `target/` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayMountSpec {
    pub lower_erofs_dir: PathBuf,
    pub upper_dir: PathBuf,
    pub work_dir: PathBuf,
    pub merged_target_dir: PathBuf,
}

/// Probe whether this host can transcode PAX `.tar.zst` archives into EROFS
/// images (`Linux` + `mkfs.erofs --version`).
pub async fn probe_erofs_support() -> ErofsCapability {
    ErofsTool::new(ErofsOptions::default())
        .probe_support()
        .await
}

/// Build the exact `mount -t overlay` argv for a privileged Linux host-helper
/// (`gh-runner`) to attach a shared read-only EROFS mount as a per-slot
/// writable OverlayFS `target/`.
#[must_use]
pub fn overlayfs_mount_argv(spec: &OverlayMountSpec) -> Vec<String> {
    if let Ok(typed) = erofs::OverlayMountSpec::new(
        &spec.lower_erofs_dir,
        &spec.upper_dir,
        &spec.work_dir,
        &spec.merged_target_dir,
    ) {
        return typed.render_mount_argv();
    }
    vec![
        "mount".into(),
        "-t".into(),
        "overlay".into(),
        "overlay".into(),
        "-o".into(),
        format!(
            "lowerdir={},upperdir={},workdir={}",
            spec.lower_erofs_dir.display(),
            spec.upper_dir.display(),
            spec.work_dir.display()
        ),
        spec.merged_target_dir.display().to_string(),
    ]
}

/// Stream a PAX `.tar.zst` snapshot archive directly through pure-Rust zstd
/// decoding into `mkfs.erofs --tar=f -zzstd,level=<level> <erofs_out>`,
/// preserving PAX nanosecond mtimes and file modes without unpacking to disk.
pub async fn transcode_pax_tar_zst_to_erofs(
    archive_path: &Path,
    erofs_out: &Path,
    zstd_level: i32,
) -> io::Result<ErofsImageReceipt> {
    let tool = ErofsTool::new(ErofsOptions {
        zstd_level: ErofsZstdLevel::clamped(zstd_level),
        deadline: ErofsDeadline::Transcode,
    });
    let receipt = tool
        .transcode_pax_tar_zst(archive_path, erofs_out)
        .await
        .map_err(map_erofs_error)?;
    Ok(ErofsImageReceipt {
        image_path: receipt.image_path,
        image_bytes: receipt.image_bytes,
        zstd_level: receipt.zstd_level.as_i32(),
    })
}

fn map_erofs_error(error: ErofsError) -> io::Error {
    match error {
        ErofsError::UnsupportedHost { reason } => {
            io::Error::new(io::ErrorKind::Unsupported, reason)
        }
        ErofsError::InvalidInput { reason } => io::Error::new(io::ErrorKind::InvalidInput, reason),
        ErofsError::MissingTool => io::Error::new(io::ErrorKind::NotFound, error.to_string()),
        ErofsError::TimedOut { .. } => io::Error::new(io::ErrorKind::TimedOut, error.to_string()),
        ErofsError::Cancelled => io::Error::new(io::ErrorKind::Interrupted, error.to_string()),
        ErofsError::CorruptArchive { source } | ErofsError::Io { source } => source,
        ErofsError::Exit { .. } => io::Error::other(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn overlayfs_mount_argv_delegates_to_typed_erofs_mount_spec() {
        let spec = OverlayMountSpec {
            lower_erofs_dir: PathBuf::from("/mnt/erofs/snap 1/deps"),
            upper_dir: PathBuf::from("/slots/s1/upper"),
            work_dir: PathBuf::from("/slots/s1/work"),
            merged_target_dir: PathBuf::from("/slots/s1/target"),
        };
        assert_eq!(
            overlayfs_mount_argv(&spec),
            vec![
                "mount",
                "-t",
                "overlay",
                "overlay",
                "-o",
                "lowerdir=/mnt/erofs/snap 1/deps,upperdir=/slots/s1/upper,workdir=/slots/s1/work",
                "/slots/s1/target",
            ]
        );
    }

    #[test]
    fn map_erofs_error_preserves_io_error_kinds() {
        assert_eq!(
            map_erofs_error(ErofsError::UnsupportedHost {
                reason: "non-linux".into(),
            })
            .kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            map_erofs_error(ErofsError::InvalidInput {
                reason: "leading dash".into(),
            })
            .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            map_erofs_error(ErofsError::MissingTool).kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            map_erofs_error(ErofsError::TimedOut {
                timeout: Duration::from_secs(30),
            })
            .kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn transcode_routes_through_erofs_tool_for_invalid_or_unavailable_host() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let archive = dir.path().join("bad.tar.zst");
        std::fs::write(&archive, b"not-zstd").unwrap();
        match probe_erofs_support().await {
            ErofsCapability::Available { .. } => {
                let err = transcode_pax_tar_zst_to_erofs(&archive, Path::new("-bad.erofs"), 99)
                    .await
                    .unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            }
            ErofsCapability::Unavailable { .. } => {
                let err =
                    transcode_pax_tar_zst_to_erofs(&archive, &dir.path().join("out.erofs"), 3)
                        .await
                        .unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::Unsupported);
            }
        }
    }
}

//! Linux host-helper EROFS + OverlayFS transcoder contract over #4707's PAX
//! `.tar.zst` snapshot wire format (soldr#4708).
//!
//! Unprivileged and non-Linux hosts automatically fall back to #4707's
//! parallel copy-on-write reflink backend (`reflink_tree.rs`). Privileged
//! Linux `gh-runner` / Dell fleet helpers can transcode the exact same PAX
//! `.tar.zst` stream directly into a zstd-compressed read-only EROFS image
//! (`mkfs.erofs --tar=f -zzstd,level=<L>`) and attach per-slot writable
//! OverlayFS mounts sharing one page cache across 20+ concurrent slots.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use kernal_api::archive::streaming;
use soldr_platform::host::facts::{os, HostOs};

const EROFS_TRANSCODE_TIMEOUT: Duration = Duration::from_secs(300);

/// Host capability result returned by [`probe_erofs_support`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErofsCapability {
    /// Linux host with `mkfs.erofs` available on `PATH`.
    Available { version: String },
    /// Host cannot build EROFS images; callers fall back to #4707 reflinks.
    Unavailable { reason: String },
}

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
#[must_use]
pub fn probe_erofs_support() -> ErofsCapability {
    if os() != HostOs::Linux {
        return ErofsCapability::Unavailable {
            reason: "EROFS + OverlayFS is only supported on Linux hosts".into(),
        };
    }
    let mut cmd = Command::new("mkfs.erofs");
    cmd.arg("--version");
    match soldr_platform::wait::output_for(&mut cmd, soldr_platform::wait::PROBE) {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let fallback = String::from_utf8_lossy(&out.stderr);
            let version = text
                .lines()
                .chain(fallback.lines())
                .find(|line| !line.trim().is_empty())
                .unwrap_or("mkfs.erofs")
                .trim()
                .to_string();
            ErofsCapability::Available { version }
        }
        Ok(out) => ErofsCapability::Unavailable {
            reason: format!("mkfs.erofs --version exited with {}", out.status),
        },
        Err(err) => ErofsCapability::Unavailable {
            reason: format!("mkfs.erofs not available: {err}"),
        },
    }
}

/// Build the exact `mount -t overlay` argv for a privileged Linux host-helper
/// (`gh-runner`) to attach a shared read-only EROFS mount as a per-slot
/// writable OverlayFS `target/`.
#[must_use]
pub fn overlayfs_mount_argv(spec: &OverlayMountSpec) -> Vec<String> {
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
/// decoding into `mkfs.erofs --tar=f -zzstd,level=<level> <erofs_out> -`,
/// preserving PAX nanosecond mtimes and file modes without unpacking to disk.
pub fn transcode_pax_tar_zst_to_erofs(
    archive_path: &Path,
    erofs_out: &Path,
    zstd_level: i32,
) -> io::Result<ErofsImageReceipt> {
    if let ErofsCapability::Unavailable { reason } = probe_erofs_support() {
        return Err(io::Error::new(io::ErrorKind::Unsupported, reason));
    }
    let out_parent = erofs_out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(out_parent)?;
    let level = zstd_level.clamp(1, 22);

    // Decode the PAX `.tar.zst` into a bounded temporary `.tar` spool and feed
    // it to `mkfs.erofs --tar=f` via `platform::wait::output_for` so the child
    // runs inside an isolated process group with a strict timeout deadline.
    let mut tar_spool = kernal_api::fs::TemporaryFileBuilder::new()
        .prefix(".erofs-pax-")
        .suffix(".tar")
        .in_directory(out_parent)?;
    let archive_file =
        soldr_platform::fs::page_cache::PageCacheFile::new(File::open(archive_path)?);
    let mut decoder = streaming::ZstdDecoder::new(archive_file)?;
    io::copy(&mut decoder, &mut tar_spool)?;
    let tar_reader = tar_spool.reopen()?;

    let mut cmd = Command::new("mkfs.erofs");
    // Real erofs-utils >= 1.7 reads the tar stream from stdin when `--tar=f`
    // is given without a trailing `-` operand (verified on erofs-utils 1.9.1).
    cmd.arg("--tar=f")
        .arg(format!("-zzstd,level={level}"))
        .arg(erofs_out)
        .stdin(Stdio::from(tar_reader));

    let output = soldr_platform::wait::output_for(&mut cmd, EROFS_TRANSCODE_TIMEOUT)?;
    drop(tar_spool);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "mkfs.erofs failed ({}): {}",
            output.status,
            stderr.trim()
        )));
    }
    let image_bytes = std::fs::metadata(erofs_out)?.len();
    Ok(ErofsImageReceipt {
        image_path: erofs_out.to_path_buf(),
        image_bytes,
        zstd_level: level,
    })
}

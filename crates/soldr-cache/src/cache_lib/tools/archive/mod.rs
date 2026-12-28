//! Typed external archive & compression clients (`tar`, `zstd`, `7z`).
//!
//! Prefer the pure-Rust in-process streaming codecs (`kernal_api::archive`)
//! wherever possible; use these typed adapters only when an external archive
//! executable is required (soldr#5519, soldr#5524).

mod manifest;

use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

pub use manifest::{
    ArchiveDeadline, SevenZipOptions, TarCompression, TarOptions, ZstdLevel, ZstdOptions,
    ZstdThreads,
};
use manifest::{
    SevenZipManifest, SevenZipRequest, TarManifest, TarRequest, ZstdManifest, ZstdRequest,
};

use crate::cache_lib::tools::{
    execute_async, stderr_excerpt, SafePath, SafePathError, ToolRunError,
};

/// Typed reason an external archive tool classified an input as corrupt or truncated
/// (soldr#5753).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveCorruptionReason {
    UnexpectedEof,
    Truncated,
    CorruptStream,
    NotATarArchive,
    UnknownFrameDescriptor,
    DataError,
    CannotOpenAsArchive,
}

impl ArchiveCorruptionReason {
    /// Table mapping external tool (`tar`, `zstd`, `7z`) stderr markers to typed
    /// corruption reasons.
    const DIAGNOSTIC_MARKERS: &'static [(&'static str, Self)] = &[
        ("unexpected eof", Self::UnexpectedEof),
        ("truncated", Self::Truncated),
        ("corrupt", Self::CorruptStream),
        ("not a tar archive", Self::NotATarArchive),
        ("unknown frame descriptor", Self::UnknownFrameDescriptor),
        ("data error", Self::DataError),
        ("cannot open the file as archive", Self::CannotOpenAsArchive),
    ];

    /// Classify a tool stderr excerpt into a typed corruption reason, if matched.
    #[must_use]
    pub fn classify_stderr(excerpt: &str) -> Option<Self> {
        let lower = excerpt.to_ascii_lowercase();
        Self::DIAGNOSTIC_MARKERS
            .iter()
            .find_map(|&(marker, reason)| lower.contains(marker).then_some(reason))
    }
}

/// Structured failure from an external archive or compression tool.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveToolError {
    #[error("invalid archive input: {reason}")]
    InvalidInput { reason: String },
    #[error("required archive tool not found on PATH ({context})")]
    MissingTool { context: &'static str },
    #[error("{context} timed out after {timeout:?}")]
    TimedOut {
        context: &'static str,
        timeout: Duration,
    },
    #[error("{context} was cancelled")]
    Cancelled { context: &'static str },
    #[error("corrupt or truncated archive ({context}, {reason:?}): {detail}")]
    CorruptArchive {
        context: &'static str,
        reason: ArchiveCorruptionReason,
        detail: String,
    },
    #[error("partial archive output ({context}): expected output at {path}")]
    PartialOutput { context: &'static str, path: String },
    #[error("{context} failed ({status}): {stderr}")]
    Exit {
        context: &'static str,
        status: ExitStatus,
        stderr: String,
    },
    #[error("{context} produced non-UTF-8 output")]
    InvalidOutput { context: &'static str },
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },
}

impl From<SafePathError> for ArchiveToolError {
    fn from(error: SafePathError) -> Self {
        Self::InvalidInput {
            reason: error.to_string(),
        }
    }
}

impl From<ToolRunError> for ArchiveToolError {
    fn from(error: ToolRunError) -> Self {
        match error {
            ToolRunError::MissingTool { context } => Self::MissingTool { context },
            ToolRunError::TimedOut { context, timeout } => Self::TimedOut { context, timeout },
            ToolRunError::Cancelled { context } => Self::Cancelled { context },
            ToolRunError::Io { context, source } => Self::Io { context, source },
        }
    }
}

/// Decoded listing returned by `tar -tf` or `7z l -slt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveListing {
    pub entries: Vec<String>,
}

/// Typed `tar` client backed by [`TarManifest`].
pub struct TarTool {
    manifest: TarManifest,
}

impl TarTool {
    #[must_use]
    pub fn new(options: TarOptions) -> Self {
        Self {
            manifest: TarManifest::new(options),
        }
    }

    pub async fn version(&self) -> Result<String, ArchiveToolError> {
        let out = execute_async(&self.manifest, TarRequest::Version).await?;
        if !out.status.success() {
            return Err(ArchiveToolError::Exit {
                context: "tar --version",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        decode_first_line(&out.stdout, "tar --version")
    }

    pub async fn create(
        &self,
        archive: &Path,
        source_dir: &Path,
        entries: &[&Path],
    ) -> Result<(), ArchiveToolError> {
        if entries.is_empty() {
            return Err(ArchiveToolError::InvalidInput {
                reason: "tar create requires at least one entry".into(),
            });
        }
        let archive = SafePath::parse_non_flag(archive)?;
        let source_dir = SafePath::parse_non_flag(source_dir)?;
        let safe_entries: Vec<SafePath> = entries
            .iter()
            .map(SafePath::parse)
            .collect::<Result<_, _>>()?;
        let out = execute_async(
            &self.manifest,
            TarRequest::Create {
                archive: &archive,
                source_dir: &source_dir,
                entries: &safe_entries,
            },
        )
        .await?;
        if !out.status.success() {
            return Err(classify_archive_failure(
                "tar create",
                out.status,
                &out.stderr,
            ));
        }
        if !archive.as_path().is_file() {
            return Err(ArchiveToolError::PartialOutput {
                context: "tar create",
                path: archive.as_path().display().to_string(),
            });
        }
        Ok(())
    }

    pub async fn list(&self, archive: &Path) -> Result<ArchiveListing, ArchiveToolError> {
        let archive = SafePath::parse_non_flag(archive)?;
        let out = execute_async(&self.manifest, TarRequest::List { archive: &archive }).await?;
        if !out.status.success() {
            return Err(classify_archive_failure(
                "tar list",
                out.status,
                &out.stderr,
            ));
        }
        let text = String::from_utf8(out.stdout).map_err(|_| ArchiveToolError::InvalidOutput {
            context: "tar list",
        })?;
        let entries = text
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(ArchiveListing { entries })
    }

    pub async fn extract(&self, archive: &Path, dest_dir: &Path) -> Result<(), ArchiveToolError> {
        let archive = SafePath::parse_non_flag(archive)?;
        let dest_dir = SafePath::parse_non_flag(dest_dir)?;
        let out = execute_async(
            &self.manifest,
            TarRequest::Extract {
                archive: &archive,
                dest_dir: &dest_dir,
            },
        )
        .await?;
        if !out.status.success() {
            return Err(classify_archive_failure(
                "tar extract",
                out.status,
                &out.stderr,
            ));
        }
        Ok(())
    }
}

/// Typed `zstd` CLI client backed by [`ZstdManifest`].
pub struct ZstdTool {
    manifest: ZstdManifest,
}

impl ZstdTool {
    #[must_use]
    pub fn new(options: ZstdOptions) -> Self {
        Self {
            manifest: ZstdManifest::new(options),
        }
    }

    pub async fn version(&self) -> Result<String, ArchiveToolError> {
        let out = execute_async(&self.manifest, ZstdRequest::Version).await?;
        if !out.status.success() {
            return Err(ArchiveToolError::Exit {
                context: "zstd --version",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        decode_first_line(&out.stdout, "zstd --version")
    }

    pub async fn compress(&self, input: &Path, output: &Path) -> Result<(), ArchiveToolError> {
        let input = SafePath::parse(input)?;
        let output = SafePath::parse_non_flag(output)?;
        let out = execute_async(
            &self.manifest,
            ZstdRequest::Compress {
                input: &input,
                output: &output,
            },
        )
        .await?;
        if !out.status.success() {
            return Err(classify_archive_failure(
                "zstd compress",
                out.status,
                &out.stderr,
            ));
        }
        if !output.as_path().is_file() {
            return Err(ArchiveToolError::PartialOutput {
                context: "zstd compress",
                path: output.as_path().display().to_string(),
            });
        }
        Ok(())
    }

    pub async fn decompress(&self, input: &Path, output: &Path) -> Result<(), ArchiveToolError> {
        let input = SafePath::parse(input)?;
        let output = SafePath::parse_non_flag(output)?;
        let out = execute_async(
            &self.manifest,
            ZstdRequest::Decompress {
                input: &input,
                output: &output,
            },
        )
        .await?;
        if !out.status.success() {
            return Err(classify_archive_failure(
                "zstd decompress",
                out.status,
                &out.stderr,
            ));
        }
        if !output.as_path().is_file() {
            return Err(ArchiveToolError::PartialOutput {
                context: "zstd decompress",
                path: output.as_path().display().to_string(),
            });
        }
        Ok(())
    }

    pub async fn test_integrity(&self, archive: &Path) -> Result<(), ArchiveToolError> {
        let archive = SafePath::parse(archive)?;
        let out = execute_async(
            &self.manifest,
            ZstdRequest::TestIntegrity { archive: &archive },
        )
        .await?;
        if !out.status.success() {
            return Err(classify_archive_failure(
                "zstd test",
                out.status,
                &out.stderr,
            ));
        }
        Ok(())
    }
}

/// Typed `7z` client backed by [`SevenZipManifest`].
pub struct SevenZipTool {
    manifest: SevenZipManifest,
}

impl SevenZipTool {
    #[must_use]
    pub fn new(options: SevenZipOptions) -> Self {
        Self {
            manifest: SevenZipManifest::new(options),
        }
    }

    pub async fn version(&self) -> Result<String, ArchiveToolError> {
        let out = execute_async(&self.manifest, SevenZipRequest::Version).await?;
        if !out.status.success() {
            return Err(ArchiveToolError::Exit {
                context: "7z i",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        decode_first_line(&out.stdout, "7z i")
    }

    pub async fn list(&self, archive: &Path) -> Result<ArchiveListing, ArchiveToolError> {
        let archive = SafePath::parse(archive)?;
        let out =
            execute_async(&self.manifest, SevenZipRequest::List { archive: &archive }).await?;
        if !out.status.success() {
            return Err(classify_archive_failure("7z list", out.status, &out.stderr));
        }
        let text = String::from_utf8(out.stdout)
            .map_err(|_| ArchiveToolError::InvalidOutput { context: "7z list" })?;
        Ok(parse_seven_zip_slt_listing(&text))
    }

    pub async fn extract(&self, archive: &Path, dest_dir: &Path) -> Result<(), ArchiveToolError> {
        let archive = SafePath::parse(archive)?;
        let dest_dir = SafePath::parse(dest_dir)?;
        let out = execute_async(
            &self.manifest,
            SevenZipRequest::Extract {
                archive: &archive,
                dest_dir: &dest_dir,
            },
        )
        .await?;
        if !out.status.success() {
            return Err(classify_archive_failure(
                "7z extract",
                out.status,
                &out.stderr,
            ));
        }
        Ok(())
    }

    pub async fn test_integrity(&self, archive: &Path) -> Result<(), ArchiveToolError> {
        let archive = SafePath::parse(archive)?;
        let out = execute_async(
            &self.manifest,
            SevenZipRequest::TestIntegrity { archive: &archive },
        )
        .await?;
        if !out.status.success() {
            return Err(classify_archive_failure("7z test", out.status, &out.stderr));
        }
        Ok(())
    }
}

fn decode_first_line(stdout: &[u8], context: &'static str) -> Result<String, ArchiveToolError> {
    let text = String::from_utf8(stdout.to_vec())
        .map_err(|_| ArchiveToolError::InvalidOutput { context })?;
    text.lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_owned())
        .ok_or(ArchiveToolError::InvalidOutput { context })
}

fn parse_seven_zip_slt_listing(stdout: &str) -> ArchiveListing {
    let mut in_entries = false;
    let mut entries = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed == "----------" {
            in_entries = true;
            continue;
        }
        if in_entries {
            if let Some(path) = trimmed.strip_prefix("Path = ") {
                if !path.is_empty() {
                    entries.push(path.to_owned());
                }
            }
        }
    }
    ArchiveListing { entries }
}

fn classify_archive_failure(
    context: &'static str,
    status: ExitStatus,
    stderr: &[u8],
) -> ArchiveToolError {
    let excerpt = stderr_excerpt(stderr);
    if let Some(reason) = ArchiveCorruptionReason::classify_stderr(&excerpt) {
        return ArchiveToolError::CorruptArchive {
            context,
            reason,
            detail: excerpt,
        };
    }
    ArchiveToolError::Exit {
        context,
        status,
        stderr: excerpt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_corruption_classifier_maps_known_stderr_markers_and_ignores_generic_exit() {
        assert_eq!(
            ArchiveCorruptionReason::classify_stderr("tar: Unexpected EOF in archive"),
            Some(ArchiveCorruptionReason::UnexpectedEof)
        );
        assert_eq!(
            ArchiveCorruptionReason::classify_stderr(
                "zstd: /*stdin*\\ : Decoding error : Unknown frame descriptor"
            ),
            Some(ArchiveCorruptionReason::UnknownFrameDescriptor)
        );
        assert_eq!(
            ArchiveCorruptionReason::classify_stderr(
                "7z: ERROR: Can not open the file as archive\ncannot open the file as archive"
            ),
            Some(ArchiveCorruptionReason::CannotOpenAsArchive)
        );
        assert_eq!(
            ArchiveCorruptionReason::classify_stderr(
                "tar: /nope: Cannot open: No such file or directory"
            ),
            None
        );
    }

    #[test]
    fn seven_zip_slt_parser_extracts_entry_paths_only_after_header_separator() {
        let raw = "\
Path = /tmp/outer.7z
Type = 7z
----------
Path = bin/tool
Size = 12
Path = share/file with spaces.txt
Size = 4
";
        let listing = parse_seven_zip_slt_listing(raw);
        assert_eq!(
            listing.entries,
            vec!["bin/tool", "share/file with spaces.txt"]
        );
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn tar_create_rejects_empty_entries_and_leading_dash_archive_path() {
        let tar = TarTool::new(TarOptions::default());
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        assert!(matches!(
            tar.create(&dir.path().join("a.tar"), dir.path(), &[]).await,
            Err(ArchiveToolError::InvalidInput { .. })
        ));
        assert!(matches!(
            tar.create(Path::new("-evil.tar"), dir.path(), &[Path::new("file.txt")])
                .await,
            Err(ArchiveToolError::InvalidInput { .. })
        ));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn tar_round_trips_spaced_and_leading_dash_entry_and_flags_corrupt_archive() {
        let tar = TarTool::new(TarOptions {
            compression: TarCompression::None,
            preserve_permissions: false,
            deadline: ArchiveDeadline::Standard,
        });
        if matches!(
            tar.version().await,
            Err(ArchiveToolError::MissingTool { .. })
        ) {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let src = dir.path().join("source dir");
        let dst = dir.path().join("extract dir");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("-dash file.txt"), b"hello dash").unwrap();
        let archive = dir.path().join("bundle with spaces.tar");

        tar.create(&archive, &src, &[Path::new("-dash file.txt")])
            .await
            .unwrap();
        let listing = tar.list(&archive).await.unwrap();
        assert!(listing
            .entries
            .iter()
            .any(|e| e.ends_with("-dash file.txt")));

        tar.extract(&archive, &dst).await.unwrap();
        assert_eq!(
            std::fs::read(dst.join("-dash file.txt")).unwrap(),
            b"hello dash"
        );

        let corrupt = dir.path().join("corrupt.tar");
        std::fs::write(&corrupt, b"not-a-valid-tar-header-at-all").unwrap();
        assert!(matches!(
            tar.list(&corrupt).await,
            Err(ArchiveToolError::CorruptArchive { .. } | ArchiveToolError::Exit { .. })
        ));
    }
}

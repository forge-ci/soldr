//! Invocation manifests for external archive and compression tools (`tar`,
//! `zstd`, `7z`). Only this module spells archive executable names and flags
//! (soldr#5519, soldr#5524).

use std::ffi::OsString;
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, ManagedCommand};

use crate::cache_lib::tools::{prefix_os_arg, SafePath, ToolManifest};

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

/// Compression wrapper applied by [`TarManifest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TarCompression {
    #[default]
    None,
    Gzip,
    Zstd,
    Xz,
    Bzip2,
}

/// Bounded execution profile for external archive commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveDeadline {
    #[default]
    Standard,
    LargeArchive,
    Custom(Duration),
}

impl ArchiveDeadline {
    pub(super) fn as_duration(self) -> Duration {
        match self {
            Self::Standard => Duration::from_secs(120),
            Self::LargeArchive => Duration::from_secs(600),
            Self::Custom(d) => d,
        }
    }
}

/// Immutable options for [`TarManifest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TarOptions {
    pub compression: TarCompression,
    pub preserve_permissions: bool,
    pub deadline: ArchiveDeadline,
}

pub(super) enum TarRequest<'a> {
    Version,
    Create {
        archive: &'a SafePath,
        source_dir: &'a SafePath,
        entries: &'a [SafePath],
    },
    List {
        archive: &'a SafePath,
    },
    Extract {
        archive: &'a SafePath,
        dest_dir: &'a SafePath,
    },
}

pub(super) struct TarManifest {
    options: TarOptions,
}

impl TarManifest {
    pub(super) fn new(options: TarOptions) -> Self {
        Self { options }
    }

    fn compression_flag(self_compression: TarCompression) -> Option<&'static str> {
        match self_compression {
            TarCompression::None => None,
            TarCompression::Gzip => Some("-z"),
            TarCompression::Zstd => Some("--zstd"),
            TarCompression::Xz => Some("-J"),
            TarCompression::Bzip2 => Some("-j"),
        }
    }
}

impl ToolManifest for TarManifest {
    type Request<'a> = TarRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline.as_duration()
    }

    fn context(&self) -> &'static str {
        "tar archive command"
    }

    fn render(&self, request: TarRequest<'_>) -> Command {
        let mut cmd = ManagedCommand::new("tar", ChildEnvPolicy::Probe).into_command();
        match request {
            TarRequest::Version => {
                cmd.arg("--version");
            }
            TarRequest::Create {
                archive,
                source_dir,
                entries,
            } => {
                cmd.arg("-c");
                if let Some(flag) = Self::compression_flag(self.options.compression) {
                    cmd.arg(flag);
                }
                cmd.arg("-f")
                    .arg(archive.as_os_str())
                    .arg("-C")
                    .arg(source_dir.as_os_str())
                    .arg("--");
                for entry in entries {
                    cmd.arg(entry.as_os_str());
                }
            }
            TarRequest::List { archive } => {
                cmd.arg("-t");
                if let Some(flag) = Self::compression_flag(self.options.compression) {
                    cmd.arg(flag);
                }
                cmd.arg("-f").arg(archive.as_os_str());
            }
            TarRequest::Extract { archive, dest_dir } => {
                cmd.arg("-x");
                if let Some(flag) = Self::compression_flag(self.options.compression) {
                    cmd.arg(flag);
                }
                if self.options.preserve_permissions {
                    cmd.arg("-p");
                }
                cmd.arg("-f")
                    .arg(archive.as_os_str())
                    .arg("-C")
                    .arg(dest_dir.as_os_str());
            }
        }
        cmd
    }
}

/// Validated libzstd compression level reusing `cache_lib::zstd_level`'s range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZstdLevel(i32);

impl ZstdLevel {
    /// Validate an explicit integer level against libzstd's supported range.
    /// Rejects `0` (ambiguous default vs fast) and out-of-range values.
    pub fn new(level: i32) -> Result<Self, String> {
        if level == 0 {
            return Err("zstd level 0 is ambiguous; use explicit level 1..=22 or negative".into());
        }
        let range = kernal_api::archive::streaming::zstd_compression_level_range();
        if !range.contains(&level) {
            return Err(format!(
                "zstd level {level} is outside {}..={}",
                range.start(),
                range.end()
            ));
        }
        Ok(Self(level))
    }

    /// Parse from CLI/env text using [`crate::cache_lib::zstd_level::parse_zstd_level`].
    pub fn parse(raw: &str) -> Result<Self, String> {
        crate::cache_lib::zstd_level::parse_zstd_level(raw).map(Self)
    }

    #[must_use]
    pub fn as_i32(self) -> i32 {
        self.0
    }
}

impl Default for ZstdLevel {
    fn default() -> Self {
        Self(3)
    }
}

/// Validated zstd worker thread count (`>= 1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZstdThreads(u32);

impl ZstdThreads {
    pub fn new(threads: u32) -> Result<Self, &'static str> {
        if threads == 0 {
            return Err("zstd thread count must be >= 1");
        }
        Ok(Self(threads))
    }

    #[must_use]
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

/// Immutable options for [`ZstdManifest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZstdOptions {
    pub level: ZstdLevel,
    pub threads: Option<ZstdThreads>,
    pub force_overwrite: bool,
    pub deadline: ArchiveDeadline,
}

pub(super) enum ZstdRequest<'a> {
    Version,
    Compress {
        input: &'a SafePath,
        output: &'a SafePath,
    },
    Decompress {
        input: &'a SafePath,
        output: &'a SafePath,
    },
    TestIntegrity {
        archive: &'a SafePath,
    },
}

pub(super) struct ZstdManifest {
    options: ZstdOptions,
}

impl ZstdManifest {
    pub(super) fn new(options: ZstdOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for ZstdManifest {
    type Request<'a> = ZstdRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline.as_duration()
    }

    fn context(&self) -> &'static str {
        "zstd compression command"
    }

    fn render(&self, request: ZstdRequest<'_>) -> Command {
        let mut cmd = ManagedCommand::new("zstd", ChildEnvPolicy::Probe).into_command();
        match request {
            ZstdRequest::Version => {
                cmd.arg("--version");
            }
            ZstdRequest::Compress { input, output } => {
                let level = self.options.level.as_i32();
                if level < 0 {
                    cmd.arg(format!("--fast={}", level.saturating_abs()));
                } else {
                    if level > 19 {
                        cmd.arg("--ultra");
                    }
                    cmd.arg(format!("-{level}"));
                }
                if let Some(threads) = self.options.threads {
                    cmd.arg(format!("-T{}", threads.as_u32()));
                }
                if self.options.force_overwrite {
                    cmd.arg("-f");
                }
                cmd.arg("-o")
                    .arg(output.as_os_str())
                    .arg("--")
                    .arg(input.as_os_str());
            }
            ZstdRequest::Decompress { input, output } => {
                cmd.arg("-d");
                if self.options.force_overwrite {
                    cmd.arg("-f");
                }
                cmd.arg("-o")
                    .arg(output.as_os_str())
                    .arg("--")
                    .arg(input.as_os_str());
            }
            ZstdRequest::TestIntegrity { archive } => {
                cmd.arg("-t").arg("--").arg(archive.as_os_str());
            }
        }
        cmd
    }
}

/// Immutable options for [`SevenZipManifest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SevenZipOptions {
    pub deadline: ArchiveDeadline,
}

pub(super) enum SevenZipRequest<'a> {
    Version,
    List {
        archive: &'a SafePath,
    },
    Extract {
        archive: &'a SafePath,
        dest_dir: &'a SafePath,
    },
    TestIntegrity {
        archive: &'a SafePath,
    },
}

pub(super) struct SevenZipManifest {
    options: SevenZipOptions,
}

impl SevenZipManifest {
    pub(super) fn new(options: SevenZipOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for SevenZipManifest {
    type Request<'a> = SevenZipRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline.as_duration()
    }

    fn context(&self) -> &'static str {
        "7z archive command"
    }

    fn render(&self, request: SevenZipRequest<'_>) -> Command {
        let mut cmd = ManagedCommand::new("7z", ChildEnvPolicy::Probe).into_command();
        match request {
            SevenZipRequest::Version => {
                cmd.arg("i");
            }
            SevenZipRequest::List { archive } => {
                cmd.args(["l", "-slt", "--"]).arg(archive.as_os_str());
            }
            SevenZipRequest::Extract { archive, dest_dir } => {
                let output_flag: OsString = prefix_os_arg("-o", dest_dir);
                cmd.args(["x", "-y"])
                    .arg(output_flag)
                    .arg("--")
                    .arg(archive.as_os_str());
            }
            SevenZipRequest::TestIntegrity { archive } => {
                cmd.args(["t", "--"]).arg(archive.as_os_str());
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_manifest_separates_leading_dash_entries_and_preserves_spaces() {
        let manifest = TarManifest::new(TarOptions {
            compression: TarCompression::Zstd,
            preserve_permissions: true,
            deadline: ArchiveDeadline::Standard,
        });
        let archive = SafePath::parse("/tmp/cache dir/out file.tar.zst").unwrap();
        let src = SafePath::parse("/tmp/src dir with spaces").unwrap();
        let entries = [
            SafePath::parse("-leading-dash.txt").unwrap(),
            SafePath::parse("nested/file with spaces.bin").unwrap(),
        ];

        let cmd = manifest.render(TarRequest::Create {
            archive: &archive,
            source_dir: &src,
            entries: &entries,
        });
        assert_eq!(cmd.get_program(), "tar");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "-c",
                "--zstd",
                "-f",
                "/tmp/cache dir/out file.tar.zst",
                "-C",
                "/tmp/src dir with spaces",
                "--",
                "-leading-dash.txt",
                "nested/file with spaces.bin",
            ]
        );
    }

    #[test]
    fn tar_extract_respects_preserve_permissions_and_compression() {
        let manifest = TarManifest::new(TarOptions {
            compression: TarCompression::Gzip,
            preserve_permissions: true,
            deadline: ArchiveDeadline::Standard,
        });
        let archive = SafePath::parse("/tmp/a b.tar.gz").unwrap();
        let dest = SafePath::parse("/tmp/dest dir").unwrap();
        let cmd = manifest.render(TarRequest::Extract {
            archive: &archive,
            dest_dir: &dest,
        });
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "-x",
                "-z",
                "-p",
                "-f",
                "/tmp/a b.tar.gz",
                "-C",
                "/tmp/dest dir"
            ]
        );
    }

    #[test]
    fn zstd_manifest_validates_levels_threads_and_terminates_options_before_input() {
        assert!(ZstdLevel::new(0).is_err());
        assert!(ZstdLevel::new(999).is_err());
        assert!(ZstdThreads::new(0).is_err());

        let ultra = ZstdManifest::new(ZstdOptions {
            level: ZstdLevel::new(20).unwrap(),
            threads: Some(ZstdThreads::new(4).unwrap()),
            force_overwrite: true,
            deadline: ArchiveDeadline::Standard,
        });
        let input = SafePath::parse("-weird input.tar").unwrap();
        let output = SafePath::parse("/tmp/out dir/archive.tar.zst").unwrap();
        let cmd = ultra.render(ZstdRequest::Compress {
            input: &input,
            output: &output,
        });
        assert_eq!(cmd.get_program(), "zstd");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "--ultra",
                "-20",
                "-T4",
                "-f",
                "-o",
                "/tmp/out dir/archive.tar.zst",
                "--",
                "-weird input.tar",
            ]
        );

        let fast = ZstdManifest::new(ZstdOptions {
            level: ZstdLevel::new(-3).unwrap(),
            threads: None,
            force_overwrite: false,
            deadline: ArchiveDeadline::Standard,
        });
        let cmd_fast = fast.render(ZstdRequest::Compress {
            input: &input,
            output: &output,
        });
        assert_eq!(
            cmd_fast.get_args().collect::<Vec<_>>(),
            vec![
                "--fast=3",
                "-o",
                "/tmp/out dir/archive.tar.zst",
                "--",
                "-weird input.tar",
            ]
        );
    }

    #[test]
    fn seven_zip_manifest_keeps_dest_dir_attached_to_o_flag_and_terminates_options() {
        let manifest = SevenZipManifest::new(SevenZipOptions::default());
        let archive = SafePath::parse("-dashed archive.7z").unwrap();
        let dest = SafePath::parse("/tmp/out with spaces").unwrap();
        let cmd = manifest.render(SevenZipRequest::Extract {
            archive: &archive,
            dest_dir: &dest,
        });
        assert_eq!(cmd.get_program(), "7z");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "x",
                "-y",
                "-o/tmp/out with spaces",
                "--",
                "-dashed archive.7z"
            ]
        );
    }
}

//! Invocation manifest for `mkfs.erofs` and OverlayFS mount planning
//! (soldr#4708, soldr#5519, soldr#5524).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, ManagedCommand};

use crate::cache_lib::tools::{SafePath, ToolManifest};

/// Validated `mkfs.erofs` zstd compression level (`1..=22`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErofsZstdLevel(i32);

impl ErofsZstdLevel {
    pub const MIN: i32 = 1;
    pub const MAX: i32 = 22;

    /// Construct a validated EROFS zstd level, rejecting out-of-range values.
    pub fn new(level: i32) -> Result<Self, String> {
        if !(Self::MIN..=Self::MAX).contains(&level) {
            return Err(format!(
                "mkfs.erofs zstd level {level} is outside {}..={}",
                Self::MIN,
                Self::MAX
            ));
        }
        Ok(Self(level))
    }

    /// Clamp an arbitrary integer into `1..=22` (compatibility for callers
    /// forwarding `SOLDR_ZSTD_LEVEL`).
    #[must_use]
    pub fn clamped(level: i32) -> Self {
        Self(level.clamp(Self::MIN, Self::MAX))
    }

    #[must_use]
    pub fn as_i32(self) -> i32 {
        self.0
    }
}

impl Default for ErofsZstdLevel {
    fn default() -> Self {
        Self(3)
    }
}

/// Bounded deadline policy for `mkfs.erofs` invocations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ErofsDeadline {
    Probe,
    #[default]
    Transcode,
    Custom(Duration),
}

impl ErofsDeadline {
    pub(super) fn as_duration(self) -> Duration {
        match self {
            Self::Probe => crate::platform::wait::PROBE,
            Self::Transcode => Duration::from_secs(300),
            Self::Custom(d) => d,
        }
    }
}

/// Immutable options for [`ErofsManifest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ErofsOptions {
    pub zstd_level: ErofsZstdLevel,
    pub deadline: ErofsDeadline,
}

pub(super) enum ErofsRequest<'a> {
    Version,
    TranscodeTarStdin { output_image: &'a SafePath },
}

pub(super) struct ErofsManifest {
    options: ErofsOptions,
    #[cfg(test)]
    program_override: Option<PathBuf>,
}

impl ErofsManifest {
    pub(super) fn new(options: ErofsOptions) -> Self {
        Self {
            options,
            #[cfg(test)]
            program_override: None,
        }
    }

    #[cfg(test)]
    pub(super) fn with_program(mut self, program: Option<PathBuf>) -> Self {
        self.program_override = program;
        self
    }
}

impl ToolManifest for ErofsManifest {
    type Request<'a> = ErofsRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline.as_duration()
    }

    fn context(&self) -> &'static str {
        "mkfs.erofs command"
    }

    fn render(&self, request: ErofsRequest<'_>) -> Command {
        #[cfg(test)]
        let mut cmd = match &self.program_override {
            Some(program) => ManagedCommand::new(program, ChildEnvPolicy::Probe).into_command(),
            None => ManagedCommand::new("mkfs.erofs", ChildEnvPolicy::Probe).into_command(),
        };
        #[cfg(not(test))]
        let mut cmd = ManagedCommand::new("mkfs.erofs", ChildEnvPolicy::Probe).into_command();
        match request {
            ErofsRequest::Version => {
                cmd.arg("--version");
            }
            ErofsRequest::TranscodeTarStdin { output_image } => {
                // erofs-utils >= 1.7 reads the tar stream from stdin when
                // `--tar=f` is given without a trailing `-` operand; stdin is
                // attached by `execute_with_stdin_async`.
                cmd.arg("--tar=f")
                    .arg(format!("-zzstd,level={}", self.options.zstd_level.as_i32()))
                    .arg(output_image.as_os_str());
            }
        }
        cmd
    }
}

/// Validated specification for attaching a read-only EROFS mount as an
/// OverlayFS lower layer beneath a per-slot writable `target/` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayMountSpec {
    lower_erofs_dir: PathBuf,
    upper_dir: PathBuf,
    work_dir: PathBuf,
    merged_target_dir: PathBuf,
}

/// Validation failure when constructing an [`OverlayMountSpec`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OverlaySpecError {
    #[error("overlayfs {field} path must not be empty")]
    Empty { field: &'static str },
    #[error("overlayfs {field} path contains disallowed mount-option character {ch:?}")]
    ForbiddenMountOptionChar { field: &'static str, ch: char },
}

impl OverlayMountSpec {
    pub fn new(
        lower_erofs_dir: impl AsRef<Path>,
        upper_dir: impl AsRef<Path>,
        work_dir: impl AsRef<Path>,
        merged_target_dir: impl AsRef<Path>,
    ) -> Result<Self, OverlaySpecError> {
        let lower_erofs_dir = validate_overlay_option_path("lower_erofs_dir", lower_erofs_dir)?;
        let upper_dir = validate_overlay_option_path("upper_dir", upper_dir)?;
        let work_dir = validate_overlay_option_path("work_dir", work_dir)?;
        let merged_target_dir = validate_mount_target_path("merged_target_dir", merged_target_dir)?;
        Ok(Self {
            lower_erofs_dir,
            upper_dir,
            work_dir,
            merged_target_dir,
        })
    }

    #[must_use]
    pub fn lower_erofs_dir(&self) -> &Path {
        &self.lower_erofs_dir
    }

    #[must_use]
    pub fn upper_dir(&self) -> &Path {
        &self.upper_dir
    }

    #[must_use]
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    #[must_use]
    pub fn merged_target_dir(&self) -> &Path {
        &self.merged_target_dir
    }

    /// Render the exact OS-native `mount -t overlay` argv for a privileged
    /// Linux host helper without shell interpolation.
    #[must_use]
    pub fn render_mount_argv_os(&self) -> Vec<OsString> {
        let mut opts = OsString::from("lowerdir=");
        opts.push(self.lower_erofs_dir.as_os_str());
        opts.push(",upperdir=");
        opts.push(self.upper_dir.as_os_str());
        opts.push(",workdir=");
        opts.push(self.work_dir.as_os_str());
        vec![
            OsString::from("mount"),
            OsString::from("-t"),
            OsString::from("overlay"),
            OsString::from("overlay"),
            OsString::from("-o"),
            opts,
            self.merged_target_dir.as_os_str().to_os_string(),
        ]
    }

    /// Lossy string rendering matching existing host-helper diagnostics.
    #[must_use]
    pub fn render_mount_argv(&self) -> Vec<String> {
        self.render_mount_argv_os()
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }
}

fn validate_overlay_option_path(
    field: &'static str,
    path: impl AsRef<Path>,
) -> Result<PathBuf, OverlaySpecError> {
    let p = path.as_ref();
    validate_non_empty(field, p.as_os_str())?;
    let lossy = p.to_string_lossy();
    // OverlayFS `-o lowerdir=...,upperdir=...,workdir=...` splits on `,`, `:`,
    // NUL, and newlines. Reject them explicitly so no option smuggling occurs.
    for forbidden in [',', ':', '\0', '\n', '\r'] {
        if lossy.contains(forbidden) {
            return Err(OverlaySpecError::ForbiddenMountOptionChar {
                field,
                ch: forbidden,
            });
        }
    }
    Ok(p.to_path_buf())
}

fn validate_mount_target_path(
    field: &'static str,
    path: impl AsRef<Path>,
) -> Result<PathBuf, OverlaySpecError> {
    let p = path.as_ref();
    validate_non_empty(field, p.as_os_str())?;
    let lossy = p.to_string_lossy();
    for forbidden in ['\0', '\n', '\r'] {
        if lossy.contains(forbidden) {
            return Err(OverlaySpecError::ForbiddenMountOptionChar {
                field,
                ch: forbidden,
            });
        }
    }
    Ok(p.to_path_buf())
}

fn validate_non_empty(field: &'static str, value: &OsStr) -> Result<(), OverlaySpecError> {
    if value.is_empty() {
        return Err(OverlaySpecError::Empty { field });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erofs_level_rejects_out_of_range_and_clamped_bounds_values() {
        assert!(ErofsZstdLevel::new(0).is_err());
        assert!(ErofsZstdLevel::new(-1).is_err());
        assert!(ErofsZstdLevel::new(23).is_err());
        assert_eq!(ErofsZstdLevel::new(1).unwrap().as_i32(), 1);
        assert_eq!(ErofsZstdLevel::new(22).unwrap().as_i32(), 22);
        assert_eq!(ErofsZstdLevel::clamped(0).as_i32(), 1);
        assert_eq!(ErofsZstdLevel::clamped(99).as_i32(), 22);
    }

    #[test]
    fn erofs_manifest_renders_version_and_transcode_argv() {
        let probe = ErofsManifest::new(ErofsOptions {
            zstd_level: ErofsZstdLevel::default(),
            deadline: ErofsDeadline::Probe,
        });
        let ver_cmd = probe.render(ErofsRequest::Version);
        assert_eq!(ver_cmd.get_program(), "mkfs.erofs");
        assert_eq!(ver_cmd.get_args().collect::<Vec<_>>(), vec!["--version"]);

        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let out_img = SafePath::parse_non_flag(temp.path().join("my snap.erofs")).unwrap();
        let transcode = ErofsManifest::new(ErofsOptions {
            zstd_level: ErofsZstdLevel::new(7).unwrap(),
            deadline: ErofsDeadline::Transcode,
        });
        let cmd = transcode.render(ErofsRequest::TranscodeTarStdin {
            output_image: &out_img,
        });
        assert_eq!(cmd.get_program(), "mkfs.erofs");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "--tar=f",
                "-zzstd,level=7",
                out_img.as_path().to_str().unwrap()
            ]
        );
    }

    #[test]
    fn overlay_mount_spec_rejects_option_injection_and_preserves_spaces() {
        assert!(matches!(
            OverlayMountSpec::new("/mnt/lower,rw", "/mnt/upper", "/mnt/work", "/mnt/merged"),
            Err(OverlaySpecError::ForbiddenMountOptionChar {
                field: "lower_erofs_dir",
                ch: ',',
            })
        ));
        assert!(matches!(
            OverlayMountSpec::new("/mnt/lower", "/mnt/up:per", "/mnt/work", "/mnt/merged"),
            Err(OverlaySpecError::ForbiddenMountOptionChar {
                field: "upper_dir",
                ch: ':',
            })
        ));
        assert!(matches!(
            OverlayMountSpec::new("", "/mnt/upper", "/mnt/work", "/mnt/merged"),
            Err(OverlaySpecError::Empty {
                field: "lower_erofs_dir",
            })
        ));

        let spec = OverlayMountSpec::new(
            "/mnt/erofs/snap 1/deps",
            "/mnt/slot 1/upper",
            "/mnt/slot 1/work",
            "/mnt/slot 1/target",
        )
        .unwrap();
        assert_eq!(
            spec.render_mount_argv(),
            vec![
                "mount",
                "-t",
                "overlay",
                "overlay",
                "-o",
                "lowerdir=/mnt/erofs/snap 1/deps,upperdir=/mnt/slot 1/upper,workdir=/mnt/slot 1/work",
                "/mnt/slot 1/target",
            ]
        );
    }
}

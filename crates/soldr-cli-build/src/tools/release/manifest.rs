//! Sole invocation renderer for host discovery (`vswhere`), Mach-O DWARF
//! embedding (`llvm-objcopy`), and release packaging/publication tools
//! (`uv build`, `maturin build`, `uv publish`) (soldr#5518, soldr#5524).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, ManagedCommand};

use crate::tools::{OfflinePolicy, SecretToken, TimeoutProfile, ToolManifest};

// ---- vswhere.exe (MSVC host discovery) ------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VswhereOptions {
    pub binary: PathBuf,
    pub timeout: TimeoutProfile,
}

impl VswhereOptions {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            timeout: TimeoutProfile::Probe,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VswhereRequest {
    LatestVcToolsInstallPath,
}

pub(super) struct VswhereManifest {
    options: VswhereOptions,
}

impl VswhereManifest {
    pub(super) fn new(options: VswhereOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for VswhereManifest {
    type Request<'a> = VswhereRequest;

    fn deadline(&self) -> Duration {
        self.options.timeout.duration()
    }

    fn context(&self) -> &'static str {
        "vswhere"
    }

    fn render(&self, request: VswhereRequest) -> Command {
        let mut managed = ManagedCommand::new(&self.options.binary, ChildEnvPolicy::Probe);
        match request {
            VswhereRequest::LatestVcToolsInstallPath => {
                managed.args([
                    "-latest",
                    "-products",
                    "*",
                    "-requires",
                    "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                    "-property",
                    "installationPath",
                    "-format",
                    "value",
                    "-utf8",
                ]);
            }
        }
        managed.into_command()
    }
}

// ---- llvm-objcopy (Darwin packed DWARF embedding) -------------------------

/// Closed set of Mach-O `__DWARF` sections copied during packed dSYM embedding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DwarfSection {
    DebugAbbrev,
    DebugAddr,
    DebugAranges,
    DebugFrame,
    DebugInfo,
    DebugLine,
    DebugLineStr,
    DebugLoc,
    DebugLoclists,
    DebugNames,
    DebugRnglists,
    DebugStr,
    DebugStrOffsets,
    DebugSup,
}

impl DwarfSection {
    pub const ALL: &'static [Self] = &[
        Self::DebugAbbrev,
        Self::DebugAddr,
        Self::DebugAranges,
        Self::DebugFrame,
        Self::DebugInfo,
        Self::DebugLine,
        Self::DebugLineStr,
        Self::DebugLoc,
        Self::DebugLoclists,
        Self::DebugNames,
        Self::DebugRnglists,
        Self::DebugStr,
        Self::DebugStrOffsets,
        Self::DebugSup,
    ];

    pub const fn macho_name(self) -> &'static str {
        match self {
            Self::DebugAbbrev => "__debug_abbrev",
            Self::DebugAddr => "__debug_addr",
            Self::DebugAranges => "__debug_aranges",
            Self::DebugFrame => "__debug_frame",
            Self::DebugInfo => "__debug_info",
            Self::DebugLine => "__debug_line",
            Self::DebugLineStr => "__debug_line_str",
            Self::DebugLoc => "__debug_loc",
            Self::DebugLoclists => "__debug_loclists",
            Self::DebugNames => "__debug_names",
            Self::DebugRnglists => "__debug_rnglists",
            Self::DebugStr => "__debug_str",
            Self::DebugStrOffsets => "__debug_str_offsets",
            Self::DebugSup => "__debug_sup",
        }
    }

    pub fn temp_filename(self) -> &'static str {
        self.macho_name().trim_start_matches('_')
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjcopyOptions {
    pub binary: PathBuf,
    /// Optional hard wall-clock bound. `None` (default) uses Soldr's
    /// configurable inactivity timeout (`SOLDR_COMMAND_OUTPUT_TIMEOUT_SECS`,
    /// default 60s) via `tool_output::capture_small_tool` (soldr#3389).
    pub timeout: Option<Duration>,
}

impl Default for ObjcopyOptions {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("llvm-objcopy"),
            timeout: None,
        }
    }
}

impl ObjcopyOptions {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            timeout: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ObjcopyRequest<'a> {
    DumpDwarfSection {
        input: &'a Path,
        section: DwarfSection,
        output: &'a Path,
    },
    AddDwarfSection {
        target: &'a Path,
        section: DwarfSection,
        payload: &'a Path,
    },
}

pub(super) struct ObjcopyManifest {
    options: ObjcopyOptions,
}

impl ObjcopyManifest {
    pub(super) fn new(options: ObjcopyOptions) -> Self {
        Self { options }
    }

    pub(super) fn timeout_override(&self) -> Option<Duration> {
        self.options.timeout
    }
}

impl ToolManifest for ObjcopyManifest {
    type Request<'a> = ObjcopyRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options
            .timeout
            .unwrap_or_else(soldr_core::core::command_output_timeout)
    }

    fn context(&self) -> &'static str {
        "llvm-objcopy"
    }

    fn render(&self, request: ObjcopyRequest<'_>) -> Command {
        let mut managed = ManagedCommand::new(&self.options.binary, ChildEnvPolicy::Probe);
        match request {
            ObjcopyRequest::DumpDwarfSection {
                input,
                section,
                output,
            } => {
                let mut spec = OsString::from("__DWARF,");
                spec.push(section.macho_name());
                spec.push("=");
                spec.push(output.as_os_str());
                managed.arg("--dump-section").arg(spec).arg(input);
            }
            ObjcopyRequest::AddDwarfSection {
                target,
                section,
                payload,
            } => {
                let mut spec = OsString::from("__DWARF,");
                spec.push(section.macho_name());
                spec.push("=");
                spec.push(payload.as_os_str());
                managed.arg("--add-section").arg(spec).arg(target);
            }
        }
        managed.into_command()
    }
}

// ---- Release packaging & publication (wheel / sdist / publish) ------------

/// Explicit authorization boundary separating dry-run checks from live release
/// publication (soldr#5518).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseMode {
    /// Non-mutating validation/dry-run: never publishes artifacts.
    DryRun,
    /// Explicit live publication with either OIDC trusted publishing or a
    /// redacted secret token (never printed in logs/summaries).
    Publish(PublishAuth),
}

/// Authentication mechanism for live release publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishAuth {
    TrustedPublishingOidc,
    Token(SecretToken),
}

/// Wheel manylinux/musllinux compatibility tag policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WheelCompatibility {
    Pypi,
    Manylinux217,
    Musllinux12,
}

impl WheelCompatibility {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pypi => "pypi",
            Self::Manylinux217 => "manylinux_2_17",
            Self::Musllinux12 => "musllinux_1_2",
        }
    }
}

impl std::fmt::Display for WheelCompatibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseToolOptions {
    pub uv_binary: PathBuf,
    pub maturin_binary: PathBuf,
    pub cwd: PathBuf,
    pub offline: OfflinePolicy,
    pub timeout: TimeoutProfile,
}

impl ReleaseToolOptions {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            uv_binary: PathBuf::from("uv"),
            maturin_binary: PathBuf::from("maturin"),
            cwd: cwd.into(),
            offline: OfflinePolicy::Online,
            timeout: TimeoutProfile::LongChild,
        }
    }

    pub fn with_uv_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.uv_binary = binary.into();
        self
    }

    pub fn with_maturin_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.maturin_binary = binary.into();
        self
    }

    pub fn with_offline(mut self, offline: OfflinePolicy) -> Self {
        self.offline = offline;
        self
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ReleaseRequest<'a> {
    BuildSdist {
        out_dir: &'a Path,
    },
    BuildWheel {
        manifest_path: &'a Path,
        out_dir: &'a Path,
        target: &'a str,
        compatibility: WheelCompatibility,
        release: bool,
    },
    PublishArtifacts {
        artifacts: &'a [PathBuf],
        mode: &'a ReleaseMode,
        publish_url: Option<&'a str>,
        check_url: Option<&'a str>,
    },
}

pub(super) struct ReleaseManifest {
    options: ReleaseToolOptions,
}

impl ReleaseManifest {
    pub(super) fn new(options: ReleaseToolOptions) -> Self {
        Self { options }
    }

    /// Render a log-safe, redacted argv description guaranteed never to expose
    /// [`SecretToken`] values.
    pub(super) fn render_redacted_summary(&self, request: ReleaseRequest<'_>) -> Vec<String> {
        let cmd = self.render(request);
        let mut out = vec![cmd.get_program().to_string_lossy().into_owned()];
        let mut redact_next = false;
        for arg in cmd.get_args() {
            if redact_next {
                out.push("<redacted>".to_owned());
                redact_next = false;
                continue;
            }
            let text = arg.to_string_lossy();
            if text == "--token" {
                out.push("--token".to_owned());
                redact_next = true;
            } else if text.starts_with("--token=") {
                out.push("--token=<redacted>".to_owned());
            } else {
                out.push(text.into_owned());
            }
        }
        out
    }
}

impl ToolManifest for ReleaseManifest {
    type Request<'a> = ReleaseRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.timeout.duration()
    }

    fn context(&self) -> &'static str {
        "release packaging tool"
    }

    fn render(&self, request: ReleaseRequest<'_>) -> Command {
        match request {
            ReleaseRequest::BuildSdist { out_dir } => {
                let mut managed =
                    ManagedCommand::new(&self.options.uv_binary, ChildEnvPolicy::Probe);
                managed.current_dir(&self.options.cwd).arg("build");
                if self.options.offline == OfflinePolicy::Offline {
                    managed.arg("--offline");
                }
                managed.arg("--sdist").arg("--out-dir").arg(out_dir);
                managed.into_command()
            }
            ReleaseRequest::BuildWheel {
                manifest_path,
                out_dir,
                target,
                compatibility,
                release,
            } => {
                let mut managed =
                    ManagedCommand::new(&self.options.maturin_binary, ChildEnvPolicy::Probe);
                managed
                    .current_dir(&self.options.cwd)
                    .arg("build")
                    .arg("--manifest-path")
                    .arg(manifest_path)
                    .arg("--out")
                    .arg(out_dir)
                    .arg("--target")
                    .arg(target)
                    .arg("--compatibility")
                    .arg(compatibility.as_str());
                if release {
                    managed.arg("--release");
                }
                if self.options.offline == OfflinePolicy::Offline {
                    managed.arg("--offline");
                }
                managed.into_command()
            }
            ReleaseRequest::PublishArtifacts {
                artifacts,
                mode,
                publish_url,
                check_url,
            } => {
                let mut managed =
                    ManagedCommand::new(&self.options.uv_binary, ChildEnvPolicy::Probe);
                managed.current_dir(&self.options.cwd).arg("publish");
                if let Some(url) = publish_url {
                    managed.arg("--publish-url").arg(url);
                }
                if let Some(url) = check_url {
                    managed.arg("--check-url").arg(url);
                }
                match mode {
                    ReleaseMode::DryRun => {
                        managed.arg("--dry-run");
                    }
                    ReleaseMode::Publish(PublishAuth::TrustedPublishingOidc) => {
                        managed.args(["--trusted-publishing", "always"]);
                    }
                    ReleaseMode::Publish(PublishAuth::Token(token)) => {
                        managed.arg("--token").arg(token.expose_for_transport());
                    }
                }
                if !artifacts.is_empty() {
                    managed.arg("--");
                    for artifact in artifacts {
                        managed.arg(artifact);
                    }
                }
                managed.into_command()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vswhere_renders_exact_vc_tools_query() {
        let manifest = VswhereManifest::new(VswhereOptions::new(r"C:\vswhere.exe"));
        let cmd = manifest.render(VswhereRequest::LatestVcToolsInstallPath);
        assert_eq!(cmd.get_program(), r"C:\vswhere.exe");
        assert!(cmd.get_args().eq([
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
            "-format",
            "value",
            "-utf8",
        ]));
    }

    #[test]
    fn objcopy_preserves_os_native_paths_with_spaces() {
        let manifest = ObjcopyManifest::new(ObjcopyOptions::default());
        assert_eq!(manifest.timeout_override(), None);
        assert_eq!(
            manifest.deadline(),
            soldr_core::core::command_output_timeout(),
            "default ObjcopyOptions must honor SOLDR_COMMAND_OUTPUT_TIMEOUT_SECS rather than hardcoded 30s Probe"
        );
        let cmd = manifest.render(ObjcopyRequest::DumpDwarfSection {
            input: Path::new("/tmp/my build/app"),
            section: DwarfSection::DebugInfo,
            output: Path::new("/tmp/out dir/debug_info"),
        });
        assert_eq!(cmd.get_program(), "llvm-objcopy");
        assert!(cmd.get_args().eq([
            "--dump-section",
            "__DWARF,__debug_info=/tmp/out dir/debug_info",
            "/tmp/my build/app",
        ]));

        let custom =
            ObjcopyManifest::new(ObjcopyOptions::default().with_timeout(Duration::from_secs(90)));
        assert_eq!(custom.timeout_override(), Some(Duration::from_secs(90)));
        assert_eq!(custom.deadline(), Duration::from_secs(90));
    }

    #[test]
    fn release_publish_dry_run_vs_live_and_redacted_summary() {
        let manifest = ReleaseManifest::new(ReleaseToolOptions::new("/repo"));
        let artifacts = vec![
            PathBuf::from("dist/soldr-0.9.70.whl"),
            PathBuf::from("-leading-dash.whl"),
        ];

        let dry = manifest.render(ReleaseRequest::PublishArtifacts {
            artifacts: &artifacts,
            mode: &ReleaseMode::DryRun,
            publish_url: None,
            check_url: Some("https://pypi.org/simple/"),
        });
        assert!(dry.get_args().eq([
            "publish",
            "--check-url",
            "https://pypi.org/simple/",
            "--dry-run",
            "--",
            "dist/soldr-0.9.70.whl",
            "-leading-dash.whl",
        ]));

        let token = SecretToken::new("pypi-super-secret-value").expect("token");
        let mode = ReleaseMode::Publish(PublishAuth::Token(token));
        let summary = manifest.render_redacted_summary(ReleaseRequest::PublishArtifacts {
            artifacts: &artifacts,
            mode: &mode,
            publish_url: None,
            check_url: None,
        });
        assert_eq!(
            summary,
            [
                "uv",
                "publish",
                "--token",
                "<redacted>",
                "--",
                "dist/soldr-0.9.70.whl",
                "-leading-dash.whl",
            ]
        );
        assert!(!summary.join(" ").contains("pypi-super-secret-value"));
    }
}

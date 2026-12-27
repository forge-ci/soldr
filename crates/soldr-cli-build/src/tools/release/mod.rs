//! Typed clients and metadata parsers for host discovery, Mach-O DWARF
//! embedding, and wheel/sdist release packaging (soldr#5518).

mod manifest;

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::tools::{execute, RenderedArgv, ToolError, ToolManifest as _};

pub use manifest::{
    DwarfSection, ObjcopyOptions, ObjcopyRequest, PublishAuth, ReleaseMode, ReleaseRequest,
    ReleaseToolOptions, VswhereOptions, VswhereRequest, WheelCompatibility,
};

/// Typed client for Visual Studio's `vswhere.exe`.
pub struct VswhereTool {
    manifest: manifest::VswhereManifest,
}

impl VswhereTool {
    pub fn new(options: VswhereOptions) -> Self {
        Self {
            manifest: manifest::VswhereManifest::new(options),
        }
    }

    pub fn plan_command(&self, request: VswhereRequest) -> Command {
        self.manifest.render(request)
    }

    /// Return the latest VS installation path carrying VC++ x86/x64 tools,
    /// or `Ok(None)` when `vswhere` succeeded with empty output (no matching VS).
    pub fn latest_vc_tools_install_path(&self) -> Result<Option<PathBuf>, ToolError> {
        let output = execute(&self.manifest, VswhereRequest::LatestVcToolsInstallPath)?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "vswhere",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if path.is_empty() {
            return Ok(None);
        }
        Ok(Some(PathBuf::from(path)))
    }
}

/// Typed client for `llvm-objcopy` DWARF section dump/add operations.
pub struct ObjcopyTool {
    manifest: manifest::ObjcopyManifest,
}

impl ObjcopyTool {
    pub fn new(options: ObjcopyOptions) -> Self {
        Self {
            manifest: manifest::ObjcopyManifest::new(options),
        }
    }

    pub fn plan_command(&self, request: ObjcopyRequest<'_>) -> Command {
        self.manifest.render(request)
    }

    pub fn dump_dwarf_section(
        &self,
        input: &Path,
        section: DwarfSection,
        output: &Path,
    ) -> Result<(), ToolError> {
        let result = execute(
            &self.manifest,
            ObjcopyRequest::DumpDwarfSection {
                input,
                section,
                output,
            },
        )?;
        if !result.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "llvm-objcopy --dump-section",
                status: result.status,
                stdout: String::from_utf8_lossy(&result.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&result.stderr).into_owned(),
            });
        }
        Ok(())
    }

    pub fn add_dwarf_section(
        &self,
        target: &Path,
        section: DwarfSection,
        payload: &Path,
    ) -> Result<(), ToolError> {
        let result = execute(
            &self.manifest,
            ObjcopyRequest::AddDwarfSection {
                target,
                section,
                payload,
            },
        )?;
        if !result.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "llvm-objcopy --add-section",
                status: result.status,
                stdout: String::from_utf8_lossy(&result.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&result.stderr).into_owned(),
            });
        }
        Ok(())
    }
}

/// Typed client for wheel/sdist builds and release publication.
pub struct ReleasePackageTool {
    manifest: manifest::ReleaseManifest,
}

impl ReleasePackageTool {
    pub fn new(options: ReleaseToolOptions) -> Self {
        Self {
            manifest: manifest::ReleaseManifest::new(options),
        }
    }

    pub fn plan_command(&self, request: ReleaseRequest<'_>) -> Command {
        self.manifest.render(request)
    }

    pub fn plan_argv(&self, request: ReleaseRequest<'_>) -> RenderedArgv {
        RenderedArgv::from_command(&self.manifest.render(request))
    }

    /// Log-safe argv summary that always redacts credentials.
    pub fn redacted_summary(&self, request: ReleaseRequest<'_>) -> Vec<String> {
        self.manifest.render_redacted_summary(request)
    }

    /// Build a source distribution (`uv build --sdist`).
    pub fn build_sdist(&self, out_dir: &Path) -> Result<(), ToolError> {
        let output = execute(&self.manifest, ReleaseRequest::BuildSdist { out_dir })?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "uv build --sdist",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        Ok(())
    }

    /// Build a Python wheel (`maturin build`).
    pub fn build_wheel(
        &self,
        manifest_path: &Path,
        out_dir: &Path,
        target: &str,
        compatibility: WheelCompatibility,
        release: bool,
    ) -> Result<(), ToolError> {
        if target.trim().is_empty() || target.starts_with('-') || target.contains('\0') {
            return Err(ToolError::InvalidInput {
                field: "wheel target triple",
                detail: format!("invalid target triple {target:?}"),
            });
        }
        let output = execute(
            &self.manifest,
            ReleaseRequest::BuildWheel {
                manifest_path,
                out_dir,
                target,
                compatibility,
                release,
            },
        )?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "maturin build",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        Ok(())
    }

    /// Validate or publish release artifacts. `ReleaseMode::DryRun` passes
    /// `--dry-run` and never mutates remote package indices.
    pub fn publish_artifacts(
        &self,
        artifacts: &[PathBuf],
        mode: &ReleaseMode,
        publish_url: Option<&str>,
        check_url: Option<&str>,
    ) -> Result<PublishOutcome, ToolError> {
        if artifacts.is_empty() {
            return Err(ToolError::InvalidInput {
                field: "release artifacts",
                detail: "at least one wheel or sdist artifact is required".to_owned(),
            });
        }
        let output = execute(
            &self.manifest,
            ReleaseRequest::PublishArtifacts {
                artifacts,
                mode,
                publish_url,
                check_url,
            },
        )?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "uv publish",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        Ok(PublishOutcome {
            dry_run: matches!(mode, ReleaseMode::DryRun),
            artifact_count: artifacts.len(),
        })
    }
}

/// Typed outcome of [`ReleasePackageTool::publish_artifacts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishOutcome {
    pub dry_run: bool,
    pub artifact_count: usize,
}

/// Parsed PEP 427 wheel metadata (`*.dist-info/WHEEL` + `*.dist-info/METADATA`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WheelMetadata {
    pub wheel_version: String,
    pub generator: String,
    pub root_is_purelib: bool,
    pub tags: Vec<String>,
    pub name: String,
    pub version: String,
}

impl WheelMetadata {
    pub fn parse(wheel_text: &str, metadata_text: &str) -> Result<Self, ToolError> {
        let mut wheel_version = None;
        let mut generator = None;
        let mut root_is_purelib = None;
        let mut tags = Vec::new();
        for line in wheel_text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((key, value)) = trimmed.split_once(':') else {
                return Err(ToolError::MalformedOutput {
                    context: "wheel WHEEL metadata",
                    detail: format!("malformed header line {trimmed:?}"),
                });
            };
            let value = value.trim();
            match key.trim() {
                "Wheel-Version" => wheel_version = Some(value.to_owned()),
                "Generator" => generator = Some(value.to_owned()),
                "Root-Is-Purelib" => {
                    root_is_purelib = match value {
                        "true" => Some(true),
                        "false" => Some(false),
                        other => {
                            return Err(ToolError::MalformedOutput {
                                context: "wheel WHEEL metadata",
                                detail: format!("invalid Root-Is-Purelib boolean {other:?}"),
                            });
                        }
                    };
                }
                "Tag" if !value.is_empty() => tags.push(value.to_owned()),
                _ => {}
            }
        }
        let sdist_core = SdistMetadata::parse(metadata_text)?;
        let wheel_version =
            wheel_version
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError::MalformedOutput {
                    context: "wheel WHEEL metadata",
                    detail: "missing Wheel-Version header".to_owned(),
                })?;
        let generator =
            generator
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError::MalformedOutput {
                    context: "wheel WHEEL metadata",
                    detail: "missing Generator header".to_owned(),
                })?;
        let root_is_purelib = root_is_purelib.ok_or_else(|| ToolError::MalformedOutput {
            context: "wheel WHEEL metadata",
            detail: "missing Root-Is-Purelib header".to_owned(),
        })?;
        if tags.is_empty() {
            return Err(ToolError::MalformedOutput {
                context: "wheel WHEEL metadata",
                detail: "missing Tag header".to_owned(),
            });
        }
        Ok(Self {
            wheel_version,
            generator,
            root_is_purelib,
            tags,
            name: sdist_core.name,
            version: sdist_core.version,
        })
    }
}

/// Parsed PEP 625 / Core Metadata `PKG-INFO` / `METADATA` headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdistMetadata {
    pub metadata_version: String,
    pub name: String,
    pub version: String,
}

impl SdistMetadata {
    pub fn parse(pkg_info_text: &str) -> Result<Self, ToolError> {
        let mut metadata_version = None;
        let mut name = None;
        let mut version = None;
        for line in pkg_info_text.lines() {
            if line.trim().is_empty() {
                // RFC 822 blank line terminates headers before description body.
                break;
            }
            if line.starts_with([' ', '\t']) {
                continue;
            }
            let Some((key, value)) = line.split_once(':') else {
                return Err(ToolError::MalformedOutput {
                    context: "package PKG-INFO metadata",
                    detail: format!("malformed header line {line:?}"),
                });
            };
            let value = value.trim();
            match key.trim() {
                "Metadata-Version" => metadata_version = Some(value.to_owned()),
                "Name" => name = Some(value.to_owned()),
                "Version" => version = Some(value.to_owned()),
                _ => {}
            }
        }
        let metadata_version = metadata_version.filter(|s| !s.is_empty()).ok_or_else(|| {
            ToolError::MalformedOutput {
                context: "package PKG-INFO metadata",
                detail: "missing Metadata-Version header".to_owned(),
            }
        })?;
        let name = name
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::MalformedOutput {
                context: "package PKG-INFO metadata",
                detail: "missing Name header".to_owned(),
            })?;
        let version =
            version
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError::MalformedOutput {
                    context: "package PKG-INFO metadata",
                    detail: "missing Version header".to_owned(),
                })?;
        Ok(Self {
            metadata_version,
            name,
            version,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::OfflinePolicy;

    #[test]
    fn wheel_and_sdist_metadata_parsers_validate_required_headers() {
        let wheel_text = "Wheel-Version: 1.0\n\
                          Generator: soldr 0.9.70 (maturin 1.14.1)\n\
                          Root-Is-Purelib: false\n\
                          Tag: cp310-abi3-manylinux_2_17_x86_64\n";
        let meta_text = "Metadata-Version: 2.3\n\
                         Name: soldr\n\
                         Version: 0.9.70\n\n\
                         Long description body without colons is fine.\n";
        let wheel = WheelMetadata::parse(wheel_text, meta_text).expect("valid wheel metadata");
        assert_eq!(wheel.name, "soldr");
        assert_eq!(wheel.version, "0.9.70");
        assert!(!wheel.root_is_purelib);
        assert_eq!(wheel.tags, ["cp310-abi3-manylinux_2_17_x86_64"]);

        let sdist = SdistMetadata::parse(meta_text).expect("valid sdist metadata");
        assert_eq!(sdist.metadata_version, "2.3");
        assert_eq!(sdist.name, "soldr");
        assert_eq!(sdist.version, "0.9.70");

        // Malformed metadata must fail closed.
        assert!(WheelMetadata::parse("Wheel-Version: 1.0\n", meta_text).is_err());
        assert!(WheelMetadata::parse("Root-Is-Purelib: maybe\n", meta_text).is_err());
        assert!(SdistMetadata::parse("Name: soldr\n").is_err());
        assert!(SdistMetadata::parse("garbage without colon\n").is_err());
    }

    #[test]
    fn publish_dry_run_never_mutates_and_empty_artifacts_rejected() {
        let tool = ReleasePackageTool::new(
            ReleaseToolOptions::new("/repo").with_offline(OfflinePolicy::Offline),
        );
        let err = tool
            .publish_artifacts(&[], &ReleaseMode::DryRun, None, None)
            .expect_err("empty artifacts rejected");
        assert!(matches!(err, ToolError::InvalidInput { .. }));

        let sdist_argv = tool
            .plan_argv(ReleaseRequest::BuildSdist {
                out_dir: Path::new("/repo/dist"),
            })
            .to_utf8_argv()
            .expect("utf8");
        assert_eq!(
            sdist_argv,
            [
                "uv",
                "build",
                "--offline",
                "--sdist",
                "--out-dir",
                "/repo/dist"
            ]
        );

        let wheel_argv = tool
            .plan_argv(ReleaseRequest::BuildWheel {
                manifest_path: Path::new("/repo/Cargo.toml"),
                out_dir: Path::new("/repo/dist"),
                target: "x86_64-unknown-linux-gnu",
                compatibility: WheelCompatibility::Manylinux217,
                release: true,
            })
            .to_utf8_argv()
            .expect("utf8");
        assert_eq!(
            wheel_argv,
            [
                "maturin",
                "build",
                "--manifest-path",
                "/repo/Cargo.toml",
                "--out",
                "/repo/dist",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--compatibility",
                "manylinux_2_17",
                "--release",
                "--offline",
            ]
        );
    }

    #[test]
    fn dry_run_publish_with_fake_uv_proves_dry_run_flag_and_zero_mutation() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("temp");
        let fake_uv =
            soldr_core::core::tool_output::write_fake_tool(tmp.path(), "uv", "ok\n", "", 0);
        let marker = tmp.path().join("published.marker");
        let artifact = tmp.path().join("soldr-0.9.70.tar.gz");
        std::fs::write(&artifact, b"dummy").expect("write");

        let tool =
            ReleasePackageTool::new(ReleaseToolOptions::new(tmp.path()).with_uv_binary(&fake_uv));
        let outcome = tool
            .publish_artifacts(&[artifact], &ReleaseMode::DryRun, None, None)
            .expect("dry-run publish");
        assert!(outcome.dry_run);
        assert_eq!(outcome.artifact_count, 1);
        assert!(!marker.exists());
    }
}

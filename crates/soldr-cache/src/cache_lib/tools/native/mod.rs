//! Typed clients for native binary/metadata tools (`llvm-objcopy`, `ldd`,
//! `chmod`). Prefer `soldr_platform::fs::permissions` over shelling out to
//! `chmod` whenever possible; these adapters provide a sealed manifest boundary
//! when an external binary is explicitly required (soldr#5519, soldr#5524).

mod manifest;

use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

use manifest::{
    ChmodManifest, ChmodRequest, LddManifest, LddRequest, ObjcopyManifest, ObjcopyRequest,
};
pub use manifest::{ChmodMode, ChmodOptions, LddOptions, ObjcopyOptions, ObjcopySection};

use crate::cache_lib::tools::{
    execute_async, stderr_excerpt, SafePath, SafePathError, ToolRunError,
};

/// One shared-library dependency line decoded from `ldd -- <binary>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LddDependency {
    pub soname: String,
    pub resolved_path: Option<PathBuf>,
    pub missing: bool,
}

/// Structured failure from a native tool adapter.
#[derive(Debug, thiserror::Error)]
pub enum NativeToolError {
    #[error("{context} is unsupported on this host")]
    UnsupportedHost { context: &'static str },
    #[error("invalid argument for {context}: {reason}")]
    InvalidInput {
        context: &'static str,
        reason: String,
    },
    #[error("{context}: executable not found on PATH")]
    MissingTool { context: &'static str },
    #[error("{context}: timed out after {timeout:?}")]
    TimedOut {
        context: &'static str,
        timeout: Duration,
    },
    #[error("{context}: cancelled")]
    Cancelled { context: &'static str },
    #[error("{context} failed ({status}): {stderr}")]
    Exit {
        context: &'static str,
        status: ExitStatus,
        stderr: String,
    },
    #[error("{context}: non-UTF-8 or malformed output")]
    InvalidOutput { context: &'static str },
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },
}

impl From<ToolRunError> for NativeToolError {
    fn from(error: ToolRunError) -> Self {
        match error {
            ToolRunError::MissingTool { context } => Self::MissingTool { context },
            ToolRunError::TimedOut { context, timeout } => Self::TimedOut { context, timeout },
            ToolRunError::Cancelled { context } => Self::Cancelled { context },
            ToolRunError::Io { context, source } => Self::Io { context, source },
        }
    }
}

fn map_path_err(context: &'static str, err: SafePathError) -> NativeToolError {
    NativeToolError::InvalidInput {
        context,
        reason: err.to_string(),
    }
}

/// Typed `llvm-objcopy` client backed by [`ObjcopyManifest`].
pub struct LlvmObjcopyTool {
    manifest: ObjcopyManifest,
}

impl LlvmObjcopyTool {
    #[must_use]
    pub fn new(options: ObjcopyOptions) -> Self {
        Self {
            manifest: ObjcopyManifest::new(options),
        }
    }

    pub async fn version(&self) -> Result<String, NativeToolError> {
        let out = execute_async(&self.manifest, ObjcopyRequest::Version).await?;
        if !out.status.success() {
            return Err(NativeToolError::Exit {
                context: "llvm-objcopy --version",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        decode_first_line(&out.stdout, "llvm-objcopy --version")
    }

    pub async fn add_section(
        &self,
        section: &ObjcopySection,
        payload: &Path,
        input: &Path,
        output: &Path,
    ) -> Result<(), NativeToolError> {
        let payload = SafePath::parse(payload).map_err(|e| map_path_err("llvm-objcopy", e))?;
        let input = SafePath::parse_non_flag(input).map_err(|e| map_path_err("llvm-objcopy", e))?;
        let output =
            SafePath::parse_non_flag(output).map_err(|e| map_path_err("llvm-objcopy", e))?;
        let out = execute_async(
            &self.manifest,
            ObjcopyRequest::AddSection {
                section,
                payload: &payload,
                input: &input,
                output: &output,
            },
        )
        .await?;
        if !out.status.success() {
            return Err(NativeToolError::Exit {
                context: "llvm-objcopy --add-section",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(())
    }

    pub async fn dump_section(
        &self,
        section: &ObjcopySection,
        input: &Path,
        output: &Path,
    ) -> Result<(), NativeToolError> {
        let input = SafePath::parse_non_flag(input).map_err(|e| map_path_err("llvm-objcopy", e))?;
        let output = SafePath::parse(output).map_err(|e| map_path_err("llvm-objcopy", e))?;
        let out = execute_async(
            &self.manifest,
            ObjcopyRequest::DumpSection {
                section,
                input: &input,
                output: &output,
            },
        )
        .await?;
        if !out.status.success() {
            return Err(NativeToolError::Exit {
                context: "llvm-objcopy --dump-section",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(())
    }

    pub async fn strip_debug(&self, input: &Path, output: &Path) -> Result<(), NativeToolError> {
        let input = SafePath::parse_non_flag(input).map_err(|e| map_path_err("llvm-objcopy", e))?;
        let output =
            SafePath::parse_non_flag(output).map_err(|e| map_path_err("llvm-objcopy", e))?;
        let out = execute_async(
            &self.manifest,
            ObjcopyRequest::StripDebug {
                input: &input,
                output: &output,
            },
        )
        .await?;
        if !out.status.success() {
            return Err(NativeToolError::Exit {
                context: "llvm-objcopy --strip-debug",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(())
    }
}

/// Typed `ldd` binary-inspection client backed by [`LddManifest`].
pub struct LddTool {
    manifest: LddManifest,
}

impl LddTool {
    #[must_use]
    pub fn new(options: LddOptions) -> Self {
        Self {
            manifest: LddManifest::new(options),
        }
    }

    pub async fn version(&self) -> Result<String, NativeToolError> {
        ensure_linux("ldd")?;
        let out = execute_async(&self.manifest, LddRequest::Version).await?;
        if !out.status.success() {
            return Err(NativeToolError::Exit {
                context: "ldd --version",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        decode_first_line(&out.stdout, "ldd --version")
    }

    pub async fn inspect_binary(
        &self,
        binary: &Path,
    ) -> Result<Vec<LddDependency>, NativeToolError> {
        ensure_linux("ldd")?;
        let binary = SafePath::parse(binary).map_err(|e| map_path_err("ldd", e))?;
        let out = execute_async(
            &self.manifest,
            LddRequest::InspectBinary { binary: &binary },
        )
        .await?;
        if !out.status.success() {
            return Err(NativeToolError::Exit {
                context: "ldd",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        let text = String::from_utf8(out.stdout)
            .map_err(|_| NativeToolError::InvalidOutput { context: "ldd" })?;
        Ok(parse_ldd_output(&text))
    }
}

/// Typed `chmod` client backed by [`ChmodManifest`]. Prefer native
/// `soldr_platform::fs::permissions` unless an external `chmod` call is
/// explicitly required.
pub struct ChmodTool {
    manifest: ChmodManifest,
}

impl ChmodTool {
    #[must_use]
    pub fn new(options: ChmodOptions) -> Self {
        Self {
            manifest: ChmodManifest::new(options),
        }
    }

    pub async fn set_mode(&self, mode: ChmodMode, path: &Path) -> Result<(), NativeToolError> {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return Err(NativeToolError::UnsupportedHost { context: "chmod" });
        }
        let path = SafePath::parse(path).map_err(|e| map_path_err("chmod", e))?;
        let out =
            execute_async(&self.manifest, ChmodRequest::SetMode { mode, path: &path }).await?;
        if !out.status.success() {
            return Err(NativeToolError::Exit {
                context: "chmod",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(())
    }
}

fn ensure_linux(context: &'static str) -> Result<(), NativeToolError> {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return Err(NativeToolError::UnsupportedHost { context });
    }
    Ok(())
}

fn decode_first_line(stdout: &[u8], context: &'static str) -> Result<String, NativeToolError> {
    let text = String::from_utf8(stdout.to_vec())
        .map_err(|_| NativeToolError::InvalidOutput { context })?;
    text.lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_owned())
        .ok_or(NativeToolError::InvalidOutput { context })
}

fn parse_ldd_output(stdout: &str) -> Vec<LddDependency> {
    let mut deps = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "statically linked" {
            continue;
        }
        if let Some((soname, rest)) = trimmed.split_once("=>") {
            let soname = soname.trim().to_owned();
            let rest = rest.trim();
            if rest == "not found" {
                deps.push(LddDependency {
                    soname,
                    resolved_path: None,
                    missing: true,
                });
            } else {
                let resolved = strip_trailing_address(rest);
                deps.push(LddDependency {
                    soname,
                    resolved_path: (!resolved.is_empty()).then(|| PathBuf::from(resolved)),
                    missing: false,
                });
            }
        } else {
            let token = strip_trailing_address(trimmed);
            if !token.is_empty() {
                let resolved_path = token.starts_with('/').then(|| PathBuf::from(token));
                deps.push(LddDependency {
                    soname: token.to_owned(),
                    resolved_path,
                    missing: false,
                });
            }
        }
    }
    deps
}

fn strip_trailing_address(raw: &str) -> &str {
    match raw.rfind(" (0x") {
        Some(idx) => raw[..idx].trim(),
        None => raw.trim(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ldd_parser_decodes_resolved_missing_and_vdso_entries() {
        let sample = "\
\tlinux-vdso.so.1 (0x00007fff12340000)
\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f0000000000)
\tlibmissing.so.1 => not found
\t/lib64/ld-linux-x86-64.so.2 (0x00007f0000200000)
";
        assert_eq!(
            parse_ldd_output(sample),
            vec![
                LddDependency {
                    soname: "linux-vdso.so.1".into(),
                    resolved_path: None,
                    missing: false,
                },
                LddDependency {
                    soname: "libc.so.6".into(),
                    resolved_path: Some(PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6")),
                    missing: false,
                },
                LddDependency {
                    soname: "libmissing.so.1".into(),
                    resolved_path: None,
                    missing: true,
                },
                LddDependency {
                    soname: "/lib64/ld-linux-x86-64.so.2".into(),
                    resolved_path: Some(PathBuf::from("/lib64/ld-linux-x86-64.so.2")),
                    missing: false,
                },
            ]
        );
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn chmod_sets_mode_on_leading_dash_filename_on_unix() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let file = dir.path().join("-dash file.sh");
        std::fs::write(&file, b"#!/bin/sh\n").unwrap();
        let chmod = ChmodTool::new(ChmodOptions::default());
        chmod
            .set_mode(ChmodMode::EXECUTABLE_FILE, &file)
            .await
            .unwrap();
        let mode = crate::platform::fs::permissions::mode(&file).unwrap();
        assert_eq!(mode & 0o777, 0o755);
    }
}

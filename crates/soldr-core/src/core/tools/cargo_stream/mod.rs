//! Pilot #2 (non-Git streaming family): typed awaitable Cargo streaming client
//! (`soldr#5548`, `forge-ci/ci.yml#737`).
//!
//! Exposes only awaitable operations (`pub async fn`) and an on-demand
//! backpressured line stream with an awaitable final outcome. Zero argv
//! construction lives outside `manifest.rs`.

mod manifest;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

pub use manifest::{CargoColor, CargoProgram, CargoResolutionMode, CargoStreamOptions};
use manifest::{Manifest, Request};

use crate::core::tools::async_transport::{
    AsyncCommandPolicy, AsyncCommandStream, CancellationToken, OutputLimits, OutputStream,
    PartialOutputStatus, TerminationReason,
};
use crate::core::tools::ToolManifest;
use crate::core::SoldrError;

/// Decoded `cargo --version` identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoVersion {
    pub raw: String,
    pub release: String,
}

impl CargoVersion {
    pub(crate) fn parse(raw: &str) -> Result<Self, CargoStreamError> {
        let trimmed = raw.trim();
        let mut parts = trimmed.split_whitespace();
        let Some(tool) = parts.next() else {
            return Err(CargoStreamError::InvalidOutput(
                "empty cargo --version output".to_owned(),
            ));
        };
        let Some(release) = parts.next() else {
            return Err(CargoStreamError::InvalidOutput(format!(
                "missing version token in `{trimmed}`"
            )));
        };
        if tool != "cargo" || !release.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return Err(CargoStreamError::InvalidOutput(format!(
                "unexpected cargo --version banner `{trimmed}`"
            )));
        }
        Ok(Self {
            raw: trimmed.to_owned(),
            release: release.to_owned(),
        })
    }
}

/// Compact typed summary decoded from streamed `cargo metadata --format-version 1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoMetadataSummary {
    pub workspace_root: PathBuf,
    pub package_count: usize,
    pub workspace_members: Vec<String>,
}

impl CargoMetadataSummary {
    pub(crate) fn parse_json(bytes: &[u8]) -> Result<Self, CargoStreamError> {
        let value: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|err| CargoStreamError::InvalidOutput(format!("invalid JSON: {err}")))?;
        let workspace_root = value
            .get("workspace_root")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                CargoStreamError::InvalidOutput("missing workspace_root string".to_owned())
            })?;
        let packages = value
            .get("packages")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| CargoStreamError::InvalidOutput("missing packages array".to_owned()))?;
        let members = value
            .get("workspace_members")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                CargoStreamError::InvalidOutput("missing workspace_members array".to_owned())
            })?
            .iter()
            .map(|entry| {
                entry.as_str().map(str::to_owned).ok_or_else(|| {
                    CargoStreamError::InvalidOutput("non-string workspace member id".to_owned())
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            workspace_root,
            package_count: packages.len(),
            workspace_members: members,
        })
    }
}

/// Final summary returned when a [`CargoLineStream`] completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoStreamSummary {
    pub status: ExitStatus,
    pub lines_emitted: usize,
    pub stderr_bytes: usize,
    pub partial: PartialOutputStatus,
}

/// Structured failure variants for Cargo streaming operations.
#[derive(Debug)]
pub enum CargoStreamError {
    MissingProgram(String),
    Cancelled(PartialOutputStatus),
    TimedOut(PartialOutputStatus),
    OutputLimitExceeded {
        stream: OutputStream,
        partial: PartialOutputStatus,
    },
    InvalidOutput(String),
    Exit {
        status: ExitStatus,
        stderr_excerpt: String,
    },
    Run(SoldrError),
}

impl std::fmt::Display for CargoStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingProgram(program) => write!(f, "Cargo executable not found: {program}"),
            Self::Cancelled(partial) => write!(f, "Cargo operation cancelled ({partial:?})"),
            Self::TimedOut(partial) => write!(f, "Cargo operation timed out ({partial:?})"),
            Self::OutputLimitExceeded { stream, partial } => {
                write!(f, "Cargo {stream} exceeded output limit ({partial:?})")
            }
            Self::InvalidOutput(detail) => write!(f, "malformed Cargo output: {detail}"),
            Self::Exit {
                status,
                stderr_excerpt,
            } => write!(f, "Cargo failed ({status}): {stderr_excerpt}"),
            Self::Run(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for CargoStreamError {}

/// Demand-driven async line stream for Cargo stdout with bounded stderr capture
/// and an awaitable [`CargoLineStream::finish`] outcome.
pub struct CargoLineStream {
    inner: AsyncCommandStream,
    pending_buf: Vec<u8>,
    ready_lines: VecDeque<String>,
    stderr_tail: Vec<u8>,
    lines_emitted: usize,
    stderr_bytes: usize,
    eof_flushed: bool,
}

impl CargoLineStream {
    fn new(inner: AsyncCommandStream) -> Self {
        Self {
            inner,
            pending_buf: Vec::new(),
            ready_lines: VecDeque::new(),
            stderr_tail: Vec::new(),
            lines_emitted: 0,
            stderr_bytes: 0,
            eof_flushed: false,
        }
    }

    /// Yield the next decoded UTF-8 stdout line, exerting backpressure directly
    /// onto the OS pipe when the caller pauses between `.await` calls.
    pub async fn next_line(&mut self) -> Result<Option<String>, CargoStreamError> {
        loop {
            if let Some(line) = self.ready_lines.pop_front() {
                self.lines_emitted += 1;
                return Ok(Some(line));
            }
            if self.eof_flushed {
                return Ok(None);
            }
            match self.inner.next_chunk().await {
                Some(chunk) if chunk.stream == OutputStream::Stdout => {
                    self.pending_buf.extend_from_slice(&chunk.bytes);
                    self.extract_complete_lines()?;
                }
                Some(chunk) => {
                    self.stderr_bytes += chunk.bytes.len();
                    const MAX_TAIL: usize = 4096;
                    if self.stderr_tail.len() < MAX_TAIL {
                        let take = (MAX_TAIL - self.stderr_tail.len()).min(chunk.bytes.len());
                        self.stderr_tail.extend_from_slice(&chunk.bytes[..take]);
                    }
                }
                None => {
                    self.eof_flushed = true;
                    if !self.pending_buf.is_empty() {
                        let tail = std::mem::take(&mut self.pending_buf);
                        let line = String::from_utf8(tail).map_err(|_| {
                            CargoStreamError::InvalidOutput("non-UTF-8 stdout line".to_owned())
                        })?;
                        self.ready_lines
                            .push_back(line.trim_end_matches('\r').to_owned());
                    }
                }
            }
        }
    }

    fn extract_complete_lines(&mut self) -> Result<(), CargoStreamError> {
        while let Some(pos) = self.pending_buf.iter().position(|b| *b == b'\n') {
            let line_bytes: Vec<u8> = self.pending_buf.drain(..=pos).collect();
            let raw = String::from_utf8(line_bytes)
                .map_err(|_| CargoStreamError::InvalidOutput("non-UTF-8 stdout line".to_owned()))?;
            let stripped = raw.trim_end_matches(['\r', '\n']).to_owned();
            self.ready_lines.push_back(stripped);
        }
        Ok(())
    }

    /// Await the final process outcome, preserving primary failure reason and
    /// partial-output / cleanup status.
    pub async fn finish(self) -> Result<CargoStreamSummary, CargoStreamError> {
        let lines_emitted = self.lines_emitted;
        let stderr_bytes = self.stderr_bytes;
        let stderr_tail = self.stderr_tail;
        let outcome = self.inner.finish().await;
        match outcome.reason {
            TerminationReason::Completed(status) if status.success() => Ok(CargoStreamSummary {
                status,
                lines_emitted,
                stderr_bytes,
                partial: outcome.partial,
            }),
            TerminationReason::Completed(status) => Err(CargoStreamError::Exit {
                status,
                stderr_excerpt: String::from_utf8_lossy(&stderr_tail).trim().to_owned(),
            }),
            TerminationReason::Cancelled => Err(CargoStreamError::Cancelled(outcome.partial)),
            TerminationReason::TimedOut => Err(CargoStreamError::TimedOut(outcome.partial)),
            TerminationReason::OutputLimitExceeded { stream } => {
                Err(CargoStreamError::OutputLimitExceeded {
                    stream,
                    partial: outcome.partial,
                })
            }
            TerminationReason::SpawnFailed(std::io::ErrorKind::NotFound) => {
                Err(CargoStreamError::MissingProgram("cargo".to_owned()))
            }
            TerminationReason::SpawnFailed(kind) | TerminationReason::IoFailed(kind) => {
                Err(CargoStreamError::Run(SoldrError::CommandWait {
                    context: "Cargo streaming query".to_owned(),
                    source: std::io::Error::new(kind, "Cargo stream transport failed"),
                }))
            }
        }
    }
}

/// Typed async Cargo streaming client (Pilot #2, `soldr#5548`).
pub struct CargoStreamClient<'a> {
    manifest: Manifest<'a>,
    cancellation: Option<CancellationToken>,
    output_limits: OutputLimits,
}

impl<'a> CargoStreamClient<'a> {
    #[must_use]
    pub fn new(root: &'a Path) -> Self {
        Self::with_options(root, CargoStreamOptions::default())
    }

    #[must_use]
    pub fn with_options(root: &'a Path, options: CargoStreamOptions) -> Self {
        Self {
            manifest: Manifest::new(root, options),
            cancellation: None,
            output_limits: OutputLimits::default(),
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    #[must_use]
    pub fn with_output_limits(mut self, limits: OutputLimits) -> Self {
        self.output_limits = limits;
        self
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(self.manifest.deadline())
            .with_output_limits(self.output_limits);
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    /// Query `cargo --version` asynchronously.
    pub async fn version(&self) -> Result<CargoVersion, CargoStreamError> {
        let out =
            crate::core::tools::execute_async(&self.manifest, Request::Version, &self.policy())
                .await
                .map_err(map_soldr_error)?;
        if !out.status.success() {
            return Err(CargoStreamError::Exit {
                status: out.status,
                stderr_excerpt: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        let text = String::from_utf8(out.stdout)
            .map_err(|_| CargoStreamError::InvalidOutput("non-UTF-8 version output".to_owned()))?;
        CargoVersion::parse(&text)
    }

    /// Start streaming `cargo tree` output lines with bounded backpressure.
    pub async fn stream_tree(
        &self,
        manifest_path: Option<&Path>,
        depth: Option<usize>,
    ) -> Result<CargoLineStream, CargoStreamError> {
        let stream = crate::core::tools::spawn_streaming(
            &self.manifest,
            Request::Tree {
                manifest_path,
                depth,
            },
            self.policy(),
        )
        .map_err(map_soldr_error)?;
        Ok(CargoLineStream::new(stream))
    }

    /// Stream `cargo metadata --format-version 1` under bounded memory limits
    /// and decode a typed [`CargoMetadataSummary`].
    pub async fn metadata_summary(
        &self,
        manifest_path: Option<&Path>,
        no_deps: bool,
    ) -> Result<CargoMetadataSummary, CargoStreamError> {
        let mut stream = crate::core::tools::spawn_streaming(
            &self.manifest,
            Request::Metadata {
                manifest_path,
                no_deps,
            },
            self.policy(),
        )
        .map_err(map_soldr_error)?;
        let mut stdout = Vec::new();
        let mut stderr_tail = Vec::new();
        while let Some(chunk) = stream.next_chunk().await {
            match chunk.stream {
                OutputStream::Stdout => stdout.extend_from_slice(&chunk.bytes),
                OutputStream::Stderr => {
                    if stderr_tail.len() < 4096 {
                        let take = (4096 - stderr_tail.len()).min(chunk.bytes.len());
                        stderr_tail.extend_from_slice(&chunk.bytes[..take]);
                    }
                }
            }
        }
        let outcome = stream.finish().await;
        match outcome.reason {
            TerminationReason::Completed(status) if status.success() => {
                CargoMetadataSummary::parse_json(&stdout)
            }
            TerminationReason::Completed(status) => Err(CargoStreamError::Exit {
                status,
                stderr_excerpt: String::from_utf8_lossy(&stderr_tail).trim().to_owned(),
            }),
            TerminationReason::Cancelled => Err(CargoStreamError::Cancelled(outcome.partial)),
            TerminationReason::TimedOut => Err(CargoStreamError::TimedOut(outcome.partial)),
            TerminationReason::OutputLimitExceeded { stream } => {
                Err(CargoStreamError::OutputLimitExceeded {
                    stream,
                    partial: outcome.partial,
                })
            }
            TerminationReason::SpawnFailed(std::io::ErrorKind::NotFound) => {
                Err(CargoStreamError::MissingProgram("cargo".to_owned()))
            }
            TerminationReason::SpawnFailed(kind) | TerminationReason::IoFailed(kind) => {
                Err(CargoStreamError::Run(SoldrError::CommandWait {
                    context: "Cargo streaming query".to_owned(),
                    source: std::io::Error::new(kind, "Cargo metadata stream failed"),
                }))
            }
        }
    }
}

fn map_soldr_error(err: SoldrError) -> CargoStreamError {
    if let SoldrError::CommandWait { ref source, .. } = err {
        if source.kind() == std::io::ErrorKind::NotFound {
            return CargoStreamError::MissingProgram("cargo".to_owned());
        }
        if source.kind() == std::io::ErrorKind::Interrupted {
            return CargoStreamError::Cancelled(PartialOutputStatus {
                stdout: crate::core::tools::async_transport::PipeDrainState::Partial,
                stderr: crate::core::tools::async_transport::PipeDrainState::Partial,
                cleanup: crate::core::tools::async_transport::CleanupState::NotNeeded,
            });
        }
        if source.kind() == std::io::ErrorKind::TimedOut {
            return CargoStreamError::TimedOut(PartialOutputStatus {
                stdout: crate::core::tools::async_transport::PipeDrainState::Partial,
                stderr: crate::core::tools::async_transport::PipeDrainState::Partial,
                cleanup: crate::core::tools::async_transport::CleanupState::NotNeeded,
            });
        }
    }
    CargoStreamError::Run(err)
}

#[cfg(test)]
pub(super) fn test_cargo_program() -> CargoProgram {
    crate::core::EnvKey::Cargo
        .get_os()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map_or(CargoProgram::PathCargo, CargoProgram::Explicit)
}

#[cfg(test)]
mod manifest_conformance_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn block_on_single_thread<F: std::future::Future>(future: F) -> F::Output {
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("single-thread tokio runtime");
        rt.block_on(future)
    }

    #[test]
    fn parses_valid_and_rejects_malformed_cargo_outputs() {
        let ver = CargoVersion::parse("cargo 1.100.1 (abc1234 2026-10-01)\n").unwrap();
        assert_eq!(ver.release, "1.100.1");
        assert!(CargoVersion::parse("").is_err());
        assert!(CargoVersion::parse("rustc 1.100.1").is_err());

        let valid_meta = br#"{"workspace_root":"/tmp/ws","packages":[{"name":"a"}],"workspace_members":["a 0.1.0"]}"#;
        let summary = CargoMetadataSummary::parse_json(valid_meta).unwrap();
        assert_eq!(summary.workspace_root, PathBuf::from("/tmp/ws"));
        assert_eq!(summary.package_count, 1);
        assert_eq!(summary.workspace_members, vec!["a 0.1.0"]);
        assert!(CargoMetadataSummary::parse_json(b"not-json").is_err());
        assert!(CargoMetadataSummary::parse_json(b"{}").is_err());
    }

    #[test]
    fn missing_cargo_program_is_distinct_from_exit_and_cancellation() {
        block_on_single_thread(async {
            let client = CargoStreamClient::with_options(
                Path::new("."),
                CargoStreamOptions {
                    program: CargoProgram::Explicit(PathBuf::from(
                        "soldr-definitely-nonexistent-cargo-5548",
                    )),
                    ..CargoStreamOptions::default()
                },
            );
            let err = client.version().await.unwrap_err();
            assert!(
                matches!(err, CargoStreamError::MissingProgram(_)),
                "expected MissingProgram, got {err:?}"
            );

            let token = CancellationToken::new();
            token.cancel();
            let cancelled_client = CargoStreamClient::new(Path::new(".")).with_cancellation(token);
            let err = cancelled_client.stream_tree(None, Some(0)).await;
            assert!(
                matches!(err, Err(CargoStreamError::Cancelled(_))),
                "expected Cancelled before spawn"
            );
        });
    }

    #[test]
    fn streams_real_cargo_metadata_and_tree_on_single_thread_runtime() {
        block_on_single_thread(async {
            let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let manifest_path = tmp.path().join("Cargo.toml");
            let src_dir = tmp.path().join("src");
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::write(
                &manifest_path,
                "[package]\nname = \"soldr-async-stream-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
            std::fs::write(src_dir.join("lib.rs"), "pub fn ok() -> u32 { 1 }\n").unwrap();

            let client = CargoStreamClient::with_options(
                tmp.path(),
                CargoStreamOptions {
                    program: test_cargo_program(),
                    resolution: CargoResolutionMode::Default,
                    ..CargoStreamOptions::default()
                },
            );
            let version = client.version().await.unwrap();
            assert!(version.raw.starts_with("cargo "));

            let summary = client
                .metadata_summary(Some(&manifest_path), true)
                .await
                .unwrap();
            assert_eq!(summary.package_count, 1);
            assert!(!summary.workspace_members.is_empty());

            let mut stream = client
                .stream_tree(Some(&manifest_path), Some(0))
                .await
                .unwrap();
            let mut lines = Vec::new();
            while let Some(line) = stream.next_line().await.unwrap() {
                lines.push(line);
            }
            let done = stream.finish().await.unwrap();
            assert!(done.status.success());
            assert_eq!(done.lines_emitted, lines.len());
            assert!(lines
                .iter()
                .any(|l| l.contains("soldr-async-stream-fixture")));
        });
    }

    #[test]
    fn nonzero_exit_on_missing_manifest_is_distinct_error() {
        block_on_single_thread(async {
            let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let missing = tmp.path().join("NoSuchCargo.toml");
            let client = CargoStreamClient::with_options(
                tmp.path(),
                CargoStreamOptions {
                    program: test_cargo_program(),
                    ..CargoStreamOptions::default()
                },
            );
            let err = client
                .metadata_summary(Some(&missing), true)
                .await
                .unwrap_err();
            let CargoStreamError::Exit {
                status,
                stderr_excerpt,
            } = err
            else {
                panic!("expected Exit error for missing manifest, got {err:?}");
            };
            assert_ne!(
                status.code(),
                Some(86),
                "must invoke $CARGO rather than tripping the CI bare-cargo trap: {stderr_excerpt}"
            );
            assert!(
                !stderr_excerpt.contains("unsanctioned Soldr re-entrancy"),
                "must fail on missing manifest rather than re-entrancy guard: {stderr_excerpt}"
            );
        });
    }
}

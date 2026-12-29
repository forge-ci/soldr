//! Typed async GNU `gdb` batch thread-dump client (`soldr#5722`, `soldr#5511`).
//!
//! All `gdb` flags and batch expressions are confined to [`manifest`].

mod manifest;

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use crate::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken, OutputLimits};
use crate::core::tools::ToolManifest as _;
use crate::core::{NormalizedPath, SoldrError};

pub use manifest::GdbBatchBacktraceSpec;
use manifest::{validate_binary_path, GdbManifest, GdbRequest};

const DEFAULT_GDB_TIMEOUT: Duration = Duration::from_secs(12);

/// Typed client for non-interactive `gdb` batch backtrace dumps.
#[derive(Debug, Clone)]
pub struct GdbTool {
    gdb_bin: NormalizedPath,
    deadline: Duration,
    output_limits: OutputLimits,
    cancellation: Option<CancellationToken>,
}

impl GdbTool {
    /// Construct a `GdbTool` targeting `gdb_bin`.
    pub fn new(gdb_bin: impl AsRef<Path>) -> Result<Self, SoldrError> {
        let raw = gdb_bin.as_ref();
        validate_binary_path(raw)?;
        Ok(Self {
            gdb_bin: NormalizedPath::new(raw),
            deadline: DEFAULT_GDB_TIMEOUT,
            output_limits: OutputLimits::default(),
            cancellation: None,
        })
    }

    #[must_use]
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    #[must_use]
    pub fn with_output_limits(mut self, limits: OutputLimits) -> Self {
        self.output_limits = limits;
        self
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    fn manifest(&self) -> GdbManifest {
        GdbManifest::new(self.gdb_bin.clone(), self.deadline)
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy =
            AsyncCommandPolicy::new(self.deadline).with_output_limits(self.output_limits);
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    /// Purely render `gdb --quiet --batch --nx ... -p <pid>`.
    #[must_use]
    pub fn plan_batch_backtrace_all(&self, spec: GdbBatchBacktraceSpec) -> Command {
        self.manifest().render(GdbRequest::BatchBacktraceAll(spec))
    }

    /// Execute a bounded async `gdb` batch thread backtrace dump.
    pub async fn batch_backtrace_all(
        &self,
        spec: GdbBatchBacktraceSpec,
    ) -> Result<Output, SoldrError> {
        let manifest = self.manifest();
        let policy = self.policy();
        crate::core::tools::execute_async(&manifest, GdbRequest::BatchBacktraceAll(spec), &policy)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn async_batch_backtrace_executes_with_fake_gdb_and_respects_cancellation() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let fake_gdb = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-gdb",
                "Thread 1 (LWP 42):",
                "",
                0,
            );
            let tool = GdbTool::new(&fake_gdb).expect("valid gdb tool");
            let spec = GdbBatchBacktraceSpec::new(42).expect("valid pid");

            let out = tool
                .batch_backtrace_all(spec)
                .await
                .expect("fake gdb output");
            assert!(out.status.success());
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                "Thread 1 (LWP 42):"
            );

            let token = CancellationToken::new();
            token.cancel();
            let cancelled = tool
                .with_cancellation(token)
                .batch_backtrace_all(spec)
                .await
                .expect_err("cancelled call must fail");
            assert!(cancelled.to_string().contains("cancelled"), "{cancelled}");
        });
    }
}

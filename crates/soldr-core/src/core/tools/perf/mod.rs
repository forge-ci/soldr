//! Typed async Linux `perf` client (`soldr#5722`, `soldr#5511`, `soldr#5548`).
//!
//! All `perf` subcommands and flags are confined to [`manifest`]. Async
//! execution runs through [`crate::core::tools::execute_async`]; callers that
//! execute through an external bounded launcher (such as `soldr-daemon`'s
//! `running_process::run_std_command_bounded`) render pure `Command` plans via
//! [`PerfTool::plan_record_pid`] and [`PerfTool::plan_script_input`].

mod manifest;

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use crate::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken, OutputLimits};
use crate::core::tools::ToolManifest as _;
use crate::core::{NormalizedPath, SoldrError};

use manifest::{validate_path, PerfManifest, PerfRequest};
pub use manifest::{PerfRecordSpec, PerfScriptSpec};

const DEFAULT_PERF_TIMEOUT: Duration = Duration::from_secs(5);

/// Typed client for Linux `perf record` and `perf script`.
#[derive(Debug, Clone)]
pub struct PerfTool {
    perf_bin: NormalizedPath,
    deadline: Duration,
    output_limits: OutputLimits,
    cancellation: Option<CancellationToken>,
}

impl PerfTool {
    /// Construct a `PerfTool` targeting `perf_bin`.
    pub fn new(perf_bin: impl AsRef<Path>) -> Result<Self, SoldrError> {
        let raw = perf_bin.as_ref();
        validate_path("perf binary path", raw)?;
        Ok(Self {
            perf_bin: NormalizedPath::new(raw),
            deadline: DEFAULT_PERF_TIMEOUT,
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

    fn manifest(&self) -> PerfManifest {
        PerfManifest::new(self.perf_bin.clone(), self.deadline)
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy =
            AsyncCommandPolicy::new(self.deadline).with_output_limits(self.output_limits);
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    /// Purely render `perf record -F <freq> -g -p <pid> -o <out> -- sleep <secs>`.
    #[must_use]
    pub fn plan_record_pid(&self, spec: &PerfRecordSpec) -> Command {
        self.manifest().render(PerfRequest::RecordPid(spec))
    }

    /// Purely render `perf script -i <input_path>`.
    #[must_use]
    pub fn plan_script_input(&self, spec: &PerfScriptSpec) -> Command {
        self.manifest().render(PerfRequest::ScriptInput(spec))
    }

    /// Execute `perf record` asynchronously under the configured policy.
    pub async fn record_pid(&self, spec: &PerfRecordSpec) -> Result<Output, SoldrError> {
        let manifest = self.manifest();
        let policy = self.policy();
        crate::core::tools::execute_async(&manifest, PerfRequest::RecordPid(spec), &policy).await
    }

    /// Execute `perf script` asynchronously under the configured policy.
    pub async fn script_input(&self, spec: &PerfScriptSpec) -> Result<Output, SoldrError> {
        let manifest = self.manifest();
        let policy = self.policy();
        crate::core::tools::execute_async(&manifest, PerfRequest::ScriptInput(spec), &policy).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_rejects_empty_and_nul_binary_paths() {
        assert!(PerfTool::new("").is_err());
        assert!(PerfTool::new("/usr/bin/perf\0bad").is_err());
    }

    #[test]
    fn async_record_and_script_execute_with_fake_perf_and_respect_cancellation() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let fake_perf = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-perf",
                "perf-ok",
                "",
                0,
            );
            let tool = PerfTool::new(&fake_perf).expect("valid perf tool");
            let data = dir.path().join("on-cpu.perf.data");

            let rec = PerfRecordSpec::new(1234, 99, &data, 1).expect("record spec");
            let rec_out = tool.record_pid(&rec).await.expect("record output");
            assert!(rec_out.status.success());
            assert_eq!(String::from_utf8_lossy(&rec_out.stdout).trim(), "perf-ok");

            let scr = PerfScriptSpec::new(&data).expect("script spec");
            let scr_out = tool.script_input(&scr).await.expect("script output");
            assert!(scr_out.status.success());

            let token = CancellationToken::new();
            token.cancel();
            let cancelled = tool
                .clone()
                .with_cancellation(token)
                .script_input(&scr)
                .await
                .expect_err("cancelled call must fail");
            assert!(cancelled.to_string().contains("cancelled"), "{cancelled}");
        });
    }
}

//! Typed async `soldr-ui` CLI client (`soldr#5722`, `soldr#5511`, `soldr#5548`).
//!
//! All `soldr` subcommand strings and flags live strictly inside [`manifest`].
//! Execution runs asynchronously through [`crate::core::tools::async_transport`]
//! with bounded pipes, monotonic deadlines, and drop-safe process-group cleanup.

mod manifest;

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use crate::core::tools::async_transport::{
    execute_command_async, AsyncCommandOutcome, AsyncCommandPolicy, CancellationToken, OutputLimits,
};
use crate::core::tools::ToolManifest as _;
use crate::core::{NormalizedPath, SoldrError};

pub use manifest::SoldrUiRequest;
use manifest::{validate_executable, SoldrUiManifest};

/// Default per-command deadline matching `soldr-ui`'s historical 35s ceiling.
pub const DEFAULT_UI_COMMAND_DEADLINE: Duration = Duration::from_secs(35);

/// Typed async client for `soldr-ui`'s bounded `soldr` subprocess calls.
#[derive(Debug, Clone)]
pub struct SoldrUiTool {
    executable: NormalizedPath,
    deadline: Duration,
    output_limits: OutputLimits,
    cancellation: Option<CancellationToken>,
}

impl SoldrUiTool {
    /// Construct a `SoldrUiTool` bound to the canonical `soldr` executable path.
    pub fn new(executable: impl AsRef<Path>) -> Result<Self, SoldrError> {
        let raw = executable.as_ref();
        validate_executable(raw)?;
        Ok(Self {
            executable: NormalizedPath::new(raw),
            deadline: DEFAULT_UI_COMMAND_DEADLINE,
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

    fn manifest(&self) -> SoldrUiManifest {
        SoldrUiManifest::new(self.executable.clone(), self.deadline)
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy =
            AsyncCommandPolicy::new(self.deadline).with_output_limits(self.output_limits);
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    /// Purely render `request` into a `Command` without spawning.
    #[must_use]
    pub fn plan_request(&self, request: SoldrUiRequest) -> Command {
        self.manifest().render(request)
    }

    /// Execute `request` asynchronously and return the full structured
    /// [`AsyncCommandOutcome`] (including partial stdout/stderr and cleanup
    /// metadata on timeout, cancellation, or output-cap truncation).
    pub async fn execute(&self, request: SoldrUiRequest) -> AsyncCommandOutcome {
        let command = self.manifest().render(request);
        let policy = self.policy();
        execute_command_async(command, &policy).await
    }

    /// Execute `request` asynchronously via [`crate::core::tools::execute_async`].
    pub async fn run(&self, request: SoldrUiRequest) -> Result<Output, SoldrError> {
        let manifest = self.manifest();
        let policy = self.policy();
        crate::core::tools::execute_async(&manifest, request, &policy).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::core::tools::async_transport::{CleanupState, TerminationReason};

    fn write_unix_script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write unix script");
        crate::platform::fs::permissions::make_executable(&path).expect("make script executable");
        path
    }

    #[test]
    fn single_thread_tokio_progress_timeout_cancellation_and_no_orphan_tree() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let fake_ok = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-soldr-ok",
                r#"{"running":true}"#,
                "",
                0,
            );
            let tool = SoldrUiTool::new(&fake_ok).expect("valid tool");
            let out = tool
                .run(SoldrUiRequest::DaemonStatusJson)
                .await
                .expect("daemon status");
            assert!(out.status.success());
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                r#"{"running":true}"#
            );

            // Unix-only process-tree timeout + cancellation + single-thread progress checks.
            if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
                return;
            }

            let timeout_marker = dir.path().join("timeout-orphan");
            let hang_script = write_unix_script(
                dir.path(),
                "fake-soldr-hang",
                &format!(
                    "echo partial-err >&2\n(sleep 2; touch '{}') &\nwait",
                    timeout_marker.display()
                ),
            );
            let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let ticks_bg = std::sync::Arc::clone(&ticks);
            let ticker = kernal_api::rt::tokio::spawn(async move {
                let mut interval = kernal_api::rt::tokio::time::interval(Duration::from_millis(20));
                for _ in 0..8 {
                    interval.tick().await;
                    ticks_bg.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            });
            let timed_out = SoldrUiTool::new(&hang_script)
                .expect("hang tool")
                .with_deadline(Duration::from_millis(250))
                .execute(SoldrUiRequest::StatusJson)
                .await;
            ticker.await.expect("ticker progressed on single thread");
            assert!(
                ticks.load(std::sync::atomic::Ordering::Relaxed) >= 3,
                "single-thread Tokio runtime must keep ticking while child runs"
            );
            assert_eq!(timed_out.reason, TerminationReason::TimedOut);
            assert!(
                matches!(
                    timed_out.partial.cleanup,
                    CleanupState::TreeVerified | CleanupState::ProcessFallback
                ),
                "{timed_out:?}"
            );
            assert!(
                String::from_utf8_lossy(&timed_out.stderr).contains("partial-err"),
                "{timed_out:?}"
            );

            // Cooperative cancellation kills the process tree too.
            let cancel_marker = dir.path().join("cancel-orphan");
            let cancel_script = write_unix_script(
                dir.path(),
                "fake-soldr-cancel",
                &format!("(sleep 2; touch '{}') &\nwait", cancel_marker.display()),
            );
            let token = CancellationToken::new();
            let cancel_clone = token.clone();
            kernal_api::rt::tokio::spawn(async move {
                kernal_api::rt::tokio::time::sleep(Duration::from_millis(120)).await;
                cancel_clone.cancel();
            });
            let cancelled = SoldrUiTool::new(&cancel_script)
                .expect("cancel tool")
                .with_deadline(Duration::from_secs(5))
                .with_cancellation(token)
                .execute(SoldrUiRequest::DoctorJson)
                .await;
            assert_eq!(cancelled.reason, TerminationReason::Cancelled);

            kernal_api::rt::tokio::time::sleep(Duration::from_millis(2100)).await;
            assert!(
                !timeout_marker.exists(),
                "timed-out child descendant escaped process-group cleanup"
            );
            assert!(
                !cancel_marker.exists(),
                "cancelled child descendant escaped process-group cleanup"
            );
        });
    }
}

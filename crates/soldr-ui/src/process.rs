//! Bounded async `soldr` CLI execution backed by [`SoldrUiTool`] (`soldr#5722`).

use crate::model::Reply;
use soldr_core::core::tools::async_transport::{
    AsyncCommandOutcome, PipeDrainState, TerminationReason,
};
use soldr_core::core::tools::soldr_ui::{SoldrUiRequest, SoldrUiTool};

static TOOL: std::sync::OnceLock<SoldrUiTool> = std::sync::OnceLock::new();

pub fn set_executable(
    path: impl AsRef<std::path::Path>,
) -> Result<(), soldr_core::core::SoldrError> {
    let tool = SoldrUiTool::new(path)?;
    TOOL.set(tool)
        .map_err(|_| soldr_core::core::SoldrError::InvalidConfiguration {
            message: "UI executable is already configured".to_owned(),
        })
}

pub async fn command(request: SoldrUiRequest) -> Reply {
    let tool = TOOL.get().expect("configured by soldr ui");
    execute_with_tool(tool, request).await
}

pub(crate) async fn execute_with_tool(tool: &SoldrUiTool, request: SoldrUiRequest) -> Reply {
    let outcome = tool.execute(request).await;
    outcome_to_reply(request, outcome)
}

fn outcome_to_reply(request: SoldrUiRequest, outcome: AsyncCommandOutcome) -> Reply {
    let label = request.display_label();
    let stdout = String::from_utf8_lossy(&outcome.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&outcome.stderr).into_owned();
    let (success, diagnostic) = match outcome.reason {
        TerminationReason::Completed(status) => (
            status.success(),
            if status.success() {
                String::new()
            } else {
                format!("\nsoldr {label} exited {status}")
            },
        ),
        TerminationReason::TimedOut => (
            false,
            format!(
                "soldr {label} timed out after {:.0}s; cleanup: {:?}",
                outcome.elapsed.as_secs_f64(),
                outcome.partial.cleanup
            ),
        ),
        TerminationReason::Cancelled => (
            false,
            format!(
                "soldr {label} was cancelled; cleanup: {:?}",
                outcome.partial.cleanup
            ),
        ),
        TerminationReason::OutputLimitExceeded { stream } => (
            false,
            format!(
                "soldr {label} exceeded {stream} output limit; cleanup: {:?}",
                outcome.partial.cleanup
            ),
        ),
        TerminationReason::SpawnFailed(kind) => (false, format!("Could not launch soldr: {kind}")),
        TerminationReason::IoFailed(kind) => {
            (false, format!("Could not read soldr output: {kind}"))
        }
    };
    let out_error = match outcome.partial.stdout {
        PipeDrainState::Complete => String::new(),
        PipeDrainState::Partial => {
            "Output pipe stayed open after child exit; partial output retained".to_owned()
        }
        PipeDrainState::Truncated => {
            "Stdout exceeded output limit; partial output retained".to_owned()
        }
    };
    let err_error = match outcome.partial.stderr {
        PipeDrainState::Complete => String::new(),
        PipeDrainState::Partial => {
            "Error pipe stayed open after child exit; partial output retained".to_owned()
        }
        PipeDrainState::Truncated => {
            "Stderr exceeded output limit; partial output retained".to_owned()
        }
    };
    Reply {
        success: success && out_error.is_empty() && err_error.is_empty(),
        stdout,
        stderr: format!("{stderr}{diagnostic}{out_error}{err_error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::rt::tokio;
    use soldr_core::core::tools::async_transport::CancellationToken;
    use std::time::Duration;

    #[test]
    fn execute_with_tool_handles_success_failure_timeout_and_cancellation_on_single_thread() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("single-thread tokio runtime");
        rt.block_on(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let ok_bin = soldr_core::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-soldr-ui-ok",
                r#"{"running":true}"#,
                "",
                0,
            );
            let ok_tool = SoldrUiTool::new(&ok_bin).expect("ok tool");
            let ok_reply = execute_with_tool(&ok_tool, SoldrUiRequest::DaemonStatusJson).await;
            assert!(ok_reply.success, "{ok_reply:?}");
            assert_eq!(ok_reply.stdout.trim(), r#"{"running":true}"#);

            let fail_bin = soldr_core::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-soldr-ui-fail",
                "",
                "boom",
                3,
            );
            let fail_tool = SoldrUiTool::new(&fail_bin).expect("fail tool");
            let fail_reply = execute_with_tool(&fail_tool, SoldrUiRequest::Clean).await;
            assert!(!fail_reply.success);
            assert!(fail_reply.stderr.contains("boom"));
            assert!(fail_reply.stderr.contains("soldr clean exited"));

            let token = CancellationToken::new();
            token.cancel();
            let cancelled = execute_with_tool(
                &ok_tool.with_cancellation(token),
                SoldrUiRequest::StatusJson,
            )
            .await;
            assert!(!cancelled.success);
            assert!(cancelled.stderr.contains("cancelled"), "{cancelled:?}");

            if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
                return;
            }
            let marker = dir.path().join("ui-orphan-marker");
            let hang_bin = dir.path().join("fake-soldr-ui-hang");
            std::fs::write(
                &hang_bin,
                format!(
                    "#!/bin/sh\necho partial-ui-err >&2\n(sleep 2; touch '{}') &\nwait\n",
                    marker.display()
                ),
            )
            .expect("write hang script");
            soldr_platform::fs::permissions::make_executable(&hang_bin)
                .expect("make hang script executable");
            let hang_tool = SoldrUiTool::new(&hang_bin)
                .expect("hang tool")
                .with_deadline(Duration::from_millis(200));
            let timed_out = execute_with_tool(&hang_tool, SoldrUiRequest::DoctorJson).await;
            assert!(!timed_out.success);
            assert!(timed_out.stderr.contains("timed out"), "{timed_out:?}");
            assert!(timed_out.stderr.contains("partial-ui-err"), "{timed_out:?}");
            tokio::time::sleep(Duration::from_millis(2100)).await;
            assert!(
                !marker.exists(),
                "soldr-ui timeout must terminate descendant process tree"
            );
        });
    }
}

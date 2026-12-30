//! Deterministic RED -> GREEN tests for managed async command execution
//! (`soldr#5548`, `forge-ci/ci.yml#737`).
//!
//! Uses file/pipe/watch-channel synchronization rather than fragile sleep
//! races, runs on a single-thread Tokio runtime, and stays cfg-free outside
//! `soldr-platform` (`platform_cfg_boundary_ratchet.py`).

use super::*;
use crate::platform::host::facts::{os as host_os, HostOs};
use crate::platform::process::inspect::is_alive;
use std::path::Path;

fn single_thread_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("single-thread tokio runtime")
}

fn script_command(unix_script: &str, windows_ps_script: &str) -> Command {
    match host_os() {
        HostOs::Linux | HostOs::MacOs => {
            // Use `/bin/sh` so sibling tests cannot race on `PATH` lookup.
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", unix_script]);
            cmd
        }
        HostOs::Windows => {
            let mut cmd = Command::new("powershell");
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                windows_ps_script,
            ]);
            cmd
        }
    }
}

async fn wait_for_pid_file(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(raw) = tokio::fs::read_to_string(path).await {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                if pid > 0 {
                    return pid;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for child pid file {}",
            path.display()
        );
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_until_dead(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !is_alive(pid) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "owned process pid={pid} stayed alive after teardown"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn single_thread_executor_heartbeat_advances_while_child_blocks() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let rt = single_thread_rt();
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let pid_file = dir.path().join("child.pid");
        let pid_str = pid_file.display().to_string();
        let cmd = script_command(
            &format!("echo $$ > '{pid_str}.tmp' && mv '{pid_str}.tmp' '{pid_str}' && sleep 30"),
            &format!("$PID | Set-Content -Path '{pid_str}'; Start-Sleep -Seconds 30"),
        );

        let token = CancellationToken::new();
        let policy =
            AsyncCommandPolicy::new(Duration::from_secs(15)).with_cancellation(token.clone());

        let ticks = Arc::new(AtomicUsize::new(0));
        let ticks_bg = Arc::clone(&ticks);
        let token_bg = token.clone();
        let pid_file_bg = pid_file.clone();

        let (outcome, child_pid) = tokio::join!(execute_command_async(cmd, &policy), async move {
            let pid = wait_for_pid_file(&pid_file_bg).await;
            // Deterministic heartbeat on the SAME single-thread executor:
            // if the child wait blocked the thread, this loop could never run.
            for _ in 0..30 {
                ticks_bg.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
            token_bg.cancel();
            pid
        });

        assert!(ticks.load(Ordering::Relaxed) >= 30);
        assert_eq!(outcome.reason, TerminationReason::Cancelled);
        assert_eq!(outcome.partial.cleanup, CleanupState::TreeVerified);
        wait_until_dead(child_pid).await;
    });
}

#[test]
fn cancellation_before_start_never_spawns_process() {
    let rt = single_thread_rt();
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let sentinel = dir.path().join("should_not_exist");
        let sentinel_str = sentinel.display().to_string();
        let cmd = script_command(
            &format!("echo spawned > '{sentinel_str}'"),
            &format!("'spawned' | Set-Content -Path '{sentinel_str}'"),
        );

        let token = CancellationToken::new();
        token.cancel();
        let policy = AsyncCommandPolicy::new(Duration::from_secs(5)).with_cancellation(token);
        let outcome = execute_command_async(cmd, &policy).await;

        assert_eq!(outcome.reason, TerminationReason::Cancelled);
        assert_eq!(outcome.partial.cleanup, CleanupState::NotNeeded);
        assert!(!sentinel.exists(), "pre-cancelled command must not spawn");
    });
}

#[test]
fn cancellation_during_output_saturation_preserves_partial_and_reaps_child() {
    let rt = single_thread_rt();
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let pid_file = dir.path().join("flood.pid");
        let pid_str = pid_file.display().to_string();
        let cmd = script_command(
            &format!(
                "echo $$ > '{pid_str}.tmp' && mv '{pid_str}.tmp' '{pid_str}' && \
                 while true; do printf 'SATURATION_LINE_0123456789abcdef\\n'; done"
            ),
            &format!(
                "$PID | Set-Content -Path '{pid_str}'; \
                 while ($true) {{ Write-Output 'SATURATION_LINE_0123456789abcdef' }}"
            ),
        );

        let token = CancellationToken::new();
        let policy = AsyncCommandPolicy::new(Duration::from_secs(15))
            .with_output_limits(OutputLimits {
                max_stdout_bytes: 8 * 1024 * 1024,
                max_stderr_bytes: 1024 * 1024,
                read_chunk_bytes: 1024,
            })
            .with_cancellation(token.clone());

        let mut stream = AsyncCommandStream::spawn(cmd, policy).expect("spawn stream");
        let child_pid = wait_for_pid_file(&pid_file).await;
        let mut received = Vec::new();
        while received.len() < 4096 {
            let chunk = stream
                .next_chunk()
                .await
                .expect("expected saturation chunk");
            if chunk.stream == OutputStream::Stdout {
                received.extend_from_slice(&chunk.bytes);
            }
        }
        token.cancel();
        let outcome = stream.finish().await;

        assert_eq!(outcome.reason, TerminationReason::Cancelled);
        assert_eq!(outcome.partial.stdout, PipeDrainState::Partial);
        assert_eq!(outcome.partial.cleanup, CleanupState::TreeVerified);
        assert!(
            String::from_utf8_lossy(&received).contains("SATURATION_LINE_"),
            "partial streamed output must be preserved before cancellation"
        );
        wait_until_dead(child_pid).await;
    });
}

#[test]
fn output_limit_exceeded_stops_child_and_preserves_bounded_partial_bytes() {
    let rt = single_thread_rt();
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let pid_file = dir.path().join("limit.pid");
        let pid_str = pid_file.display().to_string();
        let cmd = script_command(
            &format!(
                "echo $$ > '{pid_str}.tmp' && mv '{pid_str}.tmp' '{pid_str}' && \
                 while true; do printf 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\\n'; done"
            ),
            &format!(
                "$PID | Set-Content -Path '{pid_str}'; \
                 while ($true) {{ Write-Output 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA' }}"
            ),
        );

        let policy =
            AsyncCommandPolicy::new(Duration::from_secs(15)).with_output_limits(OutputLimits {
                max_stdout_bytes: 512,
                max_stderr_bytes: 512,
                read_chunk_bytes: 256,
            });
        let outcome = execute_command_async(cmd, &policy).await;
        assert_eq!(
            outcome.reason,
            TerminationReason::OutputLimitExceeded {
                stream: OutputStream::Stdout
            }
        );
        assert_eq!(outcome.stdout.len(), 512);
        assert_eq!(outcome.partial.stdout, PipeDrainState::Truncated);
        assert_eq!(outcome.partial.cleanup, CleanupState::TreeVerified);

        if let Ok(raw) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                wait_until_dead(pid).await;
            }
        }
    });
}

#[test]
fn timeout_preserves_partial_output_and_reaps_child() {
    let rt = single_thread_rt();
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let pid_file = dir.path().join("timeout.pid");
        let pid_str = pid_file.display().to_string();
        let cmd = script_command(
            &format!(
                "echo $$ > '{pid_str}.tmp' && mv '{pid_str}.tmp' '{pid_str}' && \
                 printf 'PARTIAL_BEFORE_TIMEOUT\\n' && sleep 30"
            ),
            &format!(
                "$PID | Set-Content -Path '{pid_str}'; \
                 Write-Output 'PARTIAL_BEFORE_TIMEOUT'; Start-Sleep -Seconds 30"
            ),
        );

        let policy = AsyncCommandPolicy::new(Duration::from_millis(350))
            .with_cleanup_budget(Duration::from_secs(2));
        let outcome = execute_command_async(cmd, &policy).await;

        assert_eq!(outcome.reason, TerminationReason::TimedOut);
        assert_eq!(outcome.partial.stdout, PipeDrainState::Partial);
        assert_eq!(outcome.partial.cleanup, CleanupState::TreeVerified);
        assert!(
            String::from_utf8_lossy(&outcome.stdout).contains("PARTIAL_BEFORE_TIMEOUT"),
            "partial stdout must be preserved on timeout; got {:?}",
            String::from_utf8_lossy(&outcome.stdout)
        );

        if let Ok(raw) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                wait_until_dead(pid).await;
            }
        }
    });
}

#[test]
fn descendant_holding_pipe_open_after_root_exit_is_killed_on_timeout_and_cancel() {
    if matches!(host_os(), HostOs::Windows) {
        // POSIX process-group descendant pipe inheritance test.
        return;
    }
    let rt = single_thread_rt();
    rt.block_on(async {
        // Case A: timeout while grandchild holds stdout open after root exits.
        let cmd_timeout = script_command("sleep 30 & echo \"GC:$!\" ; exit 0", "");
        let policy_timeout = AsyncCommandPolicy::new(Duration::from_millis(350))
            .with_cleanup_budget(Duration::from_secs(2));
        let outcome = execute_command_async(cmd_timeout, &policy_timeout).await;
        assert_eq!(outcome.reason, TerminationReason::TimedOut);
        assert_eq!(outcome.partial.stdout, PipeDrainState::Partial);
        assert_eq!(outcome.partial.cleanup, CleanupState::TreeVerified);
        let stdout_text = String::from_utf8_lossy(&outcome.stdout);
        let gc_pid: u32 = stdout_text
            .lines()
            .find_map(|line| line.strip_prefix("GC:"))
            .and_then(|s| s.trim().parse().ok())
            .expect("grandchild pid in partial stdout");
        wait_until_dead(gc_pid).await;

        // Case B: cancellation AFTER root exits while grandchild holds stdout open.
        let cmd_cancel = script_command("sleep 30 & echo \"GC:$!\" ; exit 0", "");
        let token = CancellationToken::new();
        let policy_cancel = AsyncCommandPolicy::new(Duration::from_secs(15))
            .with_cleanup_budget(Duration::from_secs(2))
            .with_cancellation(token.clone());
        let mut stream = AsyncCommandStream::spawn(cmd_cancel, policy_cancel).expect("spawn");
        let mut captured = String::new();
        let gc_pid_cancel = loop {
            let chunk = stream.next_chunk().await.expect("expected GC pid chunk");
            captured.push_str(&String::from_utf8_lossy(&chunk.bytes));
            if let Some(pid) = captured
                .lines()
                .find_map(|line| line.strip_prefix("GC:"))
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                break pid;
            }
        };
        token.cancel();
        let outcome_cancel = stream.finish().await;
        assert_eq!(outcome_cancel.reason, TerminationReason::Cancelled);
        assert_eq!(outcome_cancel.partial.cleanup, CleanupState::TreeVerified);
        wait_until_dead(gc_pid_cancel).await;
    });
}

#[test]
fn dropped_future_and_dropped_stream_terminate_owned_child() {
    let rt = single_thread_rt();
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();

        // Part 1: Dropped execute_command_async future.
        let fut_pid_file = dir.path().join("drop_fut.pid");
        let fut_pid_str = fut_pid_file.display().to_string();
        let cmd_fut = script_command(
            &format!("echo $$ > '{fut_pid_str}.tmp' && mv '{fut_pid_str}.tmp' '{fut_pid_str}' && sleep 30"),
            &format!("$PID | Set-Content -Path '{fut_pid_str}'; Start-Sleep -Seconds 30"),
        );
        let policy = AsyncCommandPolicy::new(Duration::from_secs(15));
        let pid_from_fut = {
            let fut = execute_command_async(cmd_fut, &policy);
            tokio::pin!(fut);
            let wait_pid = wait_for_pid_file(&fut_pid_file);
            tokio::select! {
                _ = &mut fut => panic!("child should not have exited before drop"),
                pid = wait_pid => pid,
            }
            // `fut` is dropped here while child is live!
        };
        wait_until_dead(pid_from_fut).await;

        // Part 2: Dropped AsyncCommandStream consumer.
        let stream_pid_file = dir.path().join("drop_stream.pid");
        let stream_pid_str = stream_pid_file.display().to_string();
        let cmd_stream = script_command(
            &format!(
                "echo $$ > '{stream_pid_str}.tmp' && mv '{stream_pid_str}.tmp' '{stream_pid_str}' && sleep 30"
            ),
            &format!("$PID | Set-Content -Path '{stream_pid_str}'; Start-Sleep -Seconds 30"),
        );
        let pid_from_stream = {
            let _stream =
                AsyncCommandStream::spawn(cmd_stream, AsyncCommandPolicy::new(Duration::from_secs(15)))
                    .expect("spawn stream");
            wait_for_pid_file(&stream_pid_file).await
            // `_stream` is dropped here without calling finish()!
        };
        wait_until_dead(pid_from_stream).await;
    });
}

#[test]
fn runtime_shutdown_terminates_owned_child() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let pid_file = dir.path().join("shutdown.pid");
    let pid_str = pid_file.display().to_string();
    let cmd = script_command(
        &format!("echo $$ > '{pid_str}.tmp' && mv '{pid_str}.tmp' '{pid_str}' && sleep 30"),
        &format!("$PID | Set-Content -Path '{pid_str}'; Start-Sleep -Seconds 30"),
    );

    let child_pid = {
        let rt = single_thread_rt();
        let pid = rt.block_on(async {
            let policy = AsyncCommandPolicy::new(Duration::from_secs(15));
            let _handle = tokio::spawn(async move {
                let _ = execute_command_async(cmd, &policy).await;
            });
            wait_for_pid_file(&pid_file).await
        });
        // Dropping `rt` shuts down all pending tasks and drops OwnedChildGuard!
        drop(rt);
        pid
    };

    let check_rt = single_thread_rt();
    check_rt.block_on(wait_until_dead(child_pid));
}

#[test]
fn missing_program_and_nonzero_exit_are_distinct() {
    let rt = single_thread_rt();
    rt.block_on(async {
        let missing = Command::new("soldr-definitely-nonexistent-program-5548");
        let policy = AsyncCommandPolicy::new(Duration::from_secs(5));
        let outcome = execute_command_async(missing, &policy).await;
        assert_eq!(
            outcome.reason,
            TerminationReason::SpawnFailed(io::ErrorKind::NotFound)
        );
        let err = outcome
            .into_output("missing probe", "soldr-definitely-nonexistent-program-5548")
            .unwrap_err();
        let SoldrError::CommandWait { source, .. } = err else {
            panic!("expected CommandWait(NotFound), got {err:?}");
        };
        assert_eq!(source.kind(), io::ErrorKind::NotFound);

        let fail = script_command("printf 'err-msg\\n' >&2; exit 7", "exit 7");
        let outcome = execute_command_async(fail, &policy).await;
        let status = outcome.exit_status().expect("completed status");
        assert_eq!(status.code(), Some(7));
        assert_eq!(outcome.partial.stdout, PipeDrainState::Complete);
        assert_eq!(outcome.partial.stderr, PipeDrainState::Complete);
        assert_eq!(outcome.partial.cleanup, CleanupState::NotNeeded);
    });
}

#[test]
fn deadline_preserves_ready_output_without_waiting_or_exceeding_limits() {
    single_thread_rt().block_on(async {
        let policy =
            AsyncCommandPolicy::new(Duration::from_secs(1)).with_output_limits(OutputLimits {
                max_stdout_bytes: 4,
                max_stderr_bytes: 512,
                read_chunk_bytes: 256,
            });
        let deadline = tokio::time::Instant::now() - Duration::from_secs(1);
        let mut buffers = DrainBuffers::new();
        let reason = drain_pipes_concurrently(
            Some(&b"abcdef"[..]),
            Some(&[b'e'; 512][..]),
            &mut buffers,
            &policy,
            deadline,
        )
        .await;
        assert_eq!(reason, Some(TerminationReason::TimedOut));
        assert_eq!(buffers.stdout, b"abcd");
        assert_eq!(buffers.stdout_state, PipeDrainState::Truncated);
        assert_eq!(buffers.stderr, [b'e'; 256]);
        assert_eq!(buffers.stderr_state, PipeDrainState::Partial);

        // Both ends remain open. No read can complete, and the timeout
        // must return on the very first poll without a second timer.
        let (reader, writer) = tokio::io::duplex(1);
        let mut idle = DrainBuffers::new();
        let mut drain = std::pin::pin!(drain_pipes_concurrently(
            Some(reader),
            Some(writer),
            &mut idle,
            &policy,
            deadline,
        ));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert_eq!(
            std::future::Future::poll(drain.as_mut(), &mut context),
            std::task::Poll::Ready(Some(TerminationReason::TimedOut))
        );
    });
}

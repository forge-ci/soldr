//! Best-effort breach-dump forensics: on-CPU profile, off-CPU approximation,
//! and tokio task inventory alongside `cgroup.json` / `summary.json` (soldr#3053).
//!
//! Every collector returns a uniform [`ArtifactOutcome`] naming either the
//! written artifact path or the concrete reason it could not be produced:
//! - **On-CPU:** shells out to `perf record -g` under [`PERF_TIMEOUT`] rather
//!   than re-implementing `perf_event_open`, classifying missing binary,
//!   `perf_event_paranoid`, or timeout into `unavailable`.
//! - **Off-CPU approximation:** reads a windowed delta of
//!   `/proc/self/task/<tid>/schedstat` without elevated privileges; records
//!   the missing eBPF/ftrace (`sched_switch`) kernel-capability gap verbatim so
//!   the approximation is never mistaken for a true trace.
//! - **Task inventory:** always records stable `tokio::runtime::Handle::metrics()`
//!   counters, and reports `unavailable` for per-task detail unless a
//!   `tokio-console` recording is active.
//! - **No `#[cfg(target_os = ...)]`:** all OS gaps degrade via runtime probes
//!   to `unavailable_reason`.

use serde::{Deserialize, Serialize};
use soldr_core::core::tools::perf::{PerfRecordSpec, PerfScriptSpec, PerfTool};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Wall-clock bound applied to every shelled-out `perf` invocation. Chosen
/// to comfortably exceed the `sleep 1` sampling window `perf record` itself
/// runs for, while still failing fast if `perf` hangs (e.g. waiting on a
/// permission prompt that will never come).
const PERF_TIMEOUT: Duration = Duration::from_secs(5);

/// Capture ceiling for each `perf` invocation's stdout/stderr.
const PERF_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;

/// Window over which the off-CPU schedstat approximation is measured. Long
/// enough that a live thread accumulates a measurable delta, short enough
/// that this stays a cheap best-effort probe rather than a real profiling
/// session.
const OFF_CPU_WINDOW: Duration = Duration::from_millis(200);

/// Outcome of one forensics artifact capture: exactly one of `path` /
/// `unavailable_reason` is `Some`. Use [`ArtifactOutcome::written`] /
/// [`ArtifactOutcome::unavailable`] to construct one rather than the struct
/// literal, so that invariant cannot be violated by a call site forgetting
/// to clear the other field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactOutcome {
    pub path: Option<PathBuf>,
    pub unavailable_reason: Option<String>,
}

impl ArtifactOutcome {
    pub fn written(path: PathBuf) -> Self {
        ArtifactOutcome {
            path: Some(path),
            unavailable_reason: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        ArtifactOutcome {
            path: None,
            unavailable_reason: Some(reason.into()),
        }
    }
}

/// Best-effort on-CPU sampling profile of this process via `perf record`.
/// See module docs for why this shells out rather than vendoring
/// `perf_event_open`.
pub(crate) fn capture_on_cpu_profile(dir: &Path) -> ArtifactOutcome {
    capture_on_cpu_profile_with(dir, find_perf_on_path())
}

/// Core implementation with the `perf` binary path injectable, so tests can
/// exercise both "not found" and "found but fails" without depending on the
/// host's actual PATH.
pub(crate) fn capture_on_cpu_profile_with(
    dir: &Path,
    perf_bin: Option<PathBuf>,
) -> ArtifactOutcome {
    if !Path::new("/proc/self").is_dir() {
        return ArtifactOutcome::unavailable(
            "no /proc: on-CPU sampling via perf is Linux-only on this build",
        );
    }
    let Some(perf_bin) = perf_bin else {
        return ArtifactOutcome::unavailable("perf not found on PATH");
    };

    let paranoid = read_perf_event_paranoid();
    let data_path = dir.join("on-cpu.perf.data");
    let perf = match PerfTool::new(&perf_bin) {
        Ok(tool) => tool.with_deadline(PERF_TIMEOUT),
        Err(error) => {
            return ArtifactOutcome::unavailable(format!("invalid perf binary: {error}"));
        }
    };
    let record_spec = match PerfRecordSpec::new(std::process::id(), 99, &data_path, 1) {
        Ok(spec) => spec,
        Err(error) => {
            return ArtifactOutcome::unavailable(format!("invalid perf record spec: {error}"));
        }
    };
    let record = perf.plan_record_pid(&record_spec);

    let output = match run_bounded(record) {
        Ok(output) => output,
        Err(running_process::ProcessError::Timeout) => {
            return ArtifactOutcome::unavailable("perf record timed out");
        }
        Err(error) => {
            return ArtifactOutcome::unavailable(format!("failed to run perf record: {error}"));
        }
    };

    if output.exit_code != 0 {
        let paranoid_display = paranoid
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unreadable".to_string());
        let stderr = String::from_utf8_lossy(&output.stderr);
        let truncated = truncate_bytes(&stderr, 512);
        return ArtifactOutcome::unavailable(format!(
            "perf record failed (exit {code}, perf_event_paranoid={paranoid}): {stderr}",
            code = output.exit_code,
            paranoid = paranoid_display,
            stderr = truncated,
        ));
    }

    // Best-effort: turn the raw perf.data into a readable script. Failure
    // here does not invalidate the capture -- the raw perf.data is still a
    // valid, if less legible, artifact.
    let script_path = dir.join("on-cpu.perf-script.txt");
    if run_perf_script(&perf, &data_path, &script_path) {
        ArtifactOutcome::written(script_path)
    } else {
        ArtifactOutcome::written(data_path)
    }
}

/// Run `perf script -i <data_path>`, writing stdout to `dest`. Returns
/// whether it succeeded within [`PERF_TIMEOUT`].
fn run_perf_script(perf: &PerfTool, data_path: &Path, dest: &Path) -> bool {
    let Ok(spec) = PerfScriptSpec::new(data_path) else {
        return false;
    };
    let script = perf.plan_script_input(&spec);
    match run_bounded(script) {
        Ok(output) if output.exit_code == 0 => std::fs::write(dest, output.stdout).is_ok(),
        _ => false,
    }
}

/// Run `command` through `running_process`'s bounded launcher, the daemon's
/// sanctioned spawn path (soldr#2442), with [`PERF_TIMEOUT`] and
/// [`PERF_OUTPUT_LIMIT`]. The breach watchdog runs inside the Tokio runtime,
/// where the blocking adapter refuses to run, so the call is made from a
/// plain scoped thread with no runtime context.
fn run_bounded(
    command: Command,
) -> Result<running_process::RunOutput, running_process::ProcessError> {
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                running_process::run_std_command_bounded(
                    command,
                    Some(PERF_TIMEOUT),
                    PERF_OUTPUT_LIMIT,
                )
            })
            .join()
            .unwrap_or(Err(running_process::ProcessError::NotRunning))
    })
}

fn truncate_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut truncated: String = s.chars().take(max).collect();
        truncated.push_str("...(truncated)");
        truncated
    }
}

fn read_perf_event_paranoid() -> Option<i64> {
    std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

/// Locate an executable file named `perf` on `PATH`.
fn find_perf_on_path() -> Option<PathBuf> {
    let path_var = soldr_core::core::EnvKey::Path.get_os()?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("perf");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    // A regular file is enough: a non-runnable `perf` fails to launch and
    // that failure is already recorded as an `unavailable` outcome, so no
    // host-specific permission probe is needed here.
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// One thread's schedstat delta over the sampling window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct OffCpuThreadSample {
    tid: u32,
    comm: String,
    run_ns_delta: u64,
    wait_ns_delta: u64,
    off_cpu_ns_estimate: u64,
}

/// Best-effort approximation of off-CPU time per thread, via a windowed
/// `/proc/self/task/<tid>/schedstat` delta. See module docs for why this is
/// an approximation rather than a real `sched_switch` trace.
pub(crate) fn capture_off_cpu_approximation(dir: &Path) -> ArtifactOutcome {
    capture_off_cpu_approximation_with_window(dir, OFF_CPU_WINDOW)
}

/// Core implementation with the sampling window injectable so unit tests can
/// exercise the real `/proc/self/task/<tid>/schedstat` collector without
/// waiting a full [`OFF_CPU_WINDOW`].
pub(crate) fn capture_off_cpu_approximation_with_window(
    dir: &Path,
    window: Duration,
) -> ArtifactOutcome {
    let task_dir = Path::new("/proc/self/task");
    if !task_dir.is_dir() {
        return ArtifactOutcome::unavailable(
            "no /proc/self/task: off-CPU approximation is Linux-only",
        );
    }

    let before = read_all_schedstat(task_dir);
    std::thread::sleep(window);
    let after = read_all_schedstat(task_dir);

    let window_ns = window.as_nanos() as u64;
    let mut threads = Vec::new();
    for (tid, (run_after, wait_after, _)) in after {
        let Some((run_before, wait_before, _)) = before.get(&tid).copied() else {
            continue;
        };
        let run_delta = run_after.saturating_sub(run_before);
        let wait_delta = wait_after.saturating_sub(wait_before);
        let off_cpu_estimate = window_ns
            .saturating_sub(run_delta)
            .saturating_sub(wait_delta);
        let comm = read_comm(task_dir, tid).unwrap_or_else(|| "unknown".to_string());
        threads.push(OffCpuThreadSample {
            tid,
            comm,
            run_ns_delta: run_delta,
            wait_ns_delta: wait_delta,
            off_cpu_ns_estimate: off_cpu_estimate,
        });
    }

    let tracefs_readable = Path::new("/sys/kernel/tracing/events/sched/sched_switch").is_file()
        && std::fs::File::open("/sys/kernel/tracing/events/sched/sched_switch").is_ok();

    let payload = serde_json::json!({
        "method": "per-tid /proc/<tid>/schedstat delta",
        "kernel_capability": "sched_switch tracing requires CAP_PERFMON/CAP_SYS_ADMIN or \
             readable tracefs; unprivileged daemon uses schedstat deltas instead",
        "tracefs_readable": tracefs_readable,
        "window_ms": window.as_millis() as u64,
        "threads": threads,
    });

    let dest = dir.join("off-cpu-schedstat.json");
    match serde_json::to_vec_pretty(&payload) {
        Ok(body) => match std::fs::write(&dest, body) {
            Ok(()) => ArtifactOutcome::written(dest),
            Err(error) => ArtifactOutcome::unavailable(format!(
                "failed to write off-cpu-schedstat.json: {error}"
            )),
        },
        Err(error) => ArtifactOutcome::unavailable(format!(
            "failed to serialize off-cpu-schedstat.json: {error}"
        )),
    }
}

/// Read every readable `/proc/self/task/<tid>/schedstat` into
/// `tid -> (run_ns, wait_ns, timeslices)`. Unreadable individual entries
/// (a thread that exited mid-scan) are skipped rather than failing the
/// whole read.
fn read_all_schedstat(task_dir: &Path) -> std::collections::HashMap<u32, (u64, u64, u64)> {
    let mut out = std::collections::HashMap::new();
    let Ok(entries) = std::fs::read_dir(task_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(tid) = file_name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let schedstat_path = entry.path().join("schedstat");
        let Ok(body) = std::fs::read_to_string(&schedstat_path) else {
            continue;
        };
        if let Some(fields) = parse_schedstat(&body) {
            out.insert(tid, fields);
        }
    }
    out
}

/// Parse `/proc/<pid>/task/<tid>/schedstat`'s three whitespace-separated
/// fields: run_ns, wait_ns, timeslices. `None` on anything else.
fn parse_schedstat(s: &str) -> Option<(u64, u64, u64)> {
    let mut fields = s.split_whitespace();
    let run_ns = fields.next()?.parse::<u64>().ok()?;
    let wait_ns = fields.next()?.parse::<u64>().ok()?;
    let timeslices = fields.next()?.parse::<u64>().ok()?;
    if fields.next().is_some() {
        return None;
    }
    Some((run_ns, wait_ns, timeslices))
}

fn read_comm(task_dir: &Path, tid: u32) -> Option<String> {
    std::fs::read_to_string(task_dir.join(tid.to_string()).join("comm"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Runtime-wide tokio task metrics, when this process is inside a tokio
/// runtime. Kept independent of the `tokio-console` feature -- these
/// counters are stable, always-available tokio APIs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct TokioRuntimeCounters {
    num_workers: usize,
    num_alive_tasks: usize,
    global_queue_depth: usize,
}

/// Tokio task inventory: runtime-wide counters always, per-task detail only
/// when the `tokio-console` feature is enabled and a recording path is
/// available. See module docs for the two-tier rationale.
#[cfg(not(feature = "tokio-console"))]
pub(crate) fn capture_task_inventory(dir: &Path) -> ArtifactOutcome {
    capture_task_inventory_impl(dir, None)
}

#[cfg(feature = "tokio-console")]
pub(crate) fn capture_task_inventory(
    dir: &Path,
    console_record_path: Option<&Path>,
) -> ArtifactOutcome {
    capture_task_inventory_impl(dir, console_record_path)
}

fn capture_task_inventory_impl(dir: &Path, console_record_path: Option<&Path>) -> ArtifactOutcome {
    let runtime_json_path = dir.join("tokio-runtime.json");
    let runtime_written = write_tokio_runtime_json(&runtime_json_path);

    #[cfg(feature = "tokio-console")]
    {
        let Some(record_path) = console_record_path else {
            let reason = if runtime_written {
                "tokio-console enabled but no recording path configured (set \
                 SOLDR_DAEMON_TOKIO_CONSOLE_RECORD_PATH); tokio-runtime.json was written with \
                 runtime-wide counters"
                    .to_string()
            } else {
                "tokio-console enabled but no recording path configured (set \
                 SOLDR_DAEMON_TOKIO_CONSOLE_RECORD_PATH)"
                    .to_string()
            };
            return ArtifactOutcome::unavailable(reason);
        };
        if !record_path.is_file() {
            return ArtifactOutcome::unavailable(format!(
                "tokio-console recording path {} is not a file",
                record_path.display()
            ));
        }
        let dest = dir.join("tokio-console-record.bin");
        return match std::fs::copy(record_path, &dest) {
            Ok(_) => ArtifactOutcome::written(dest),
            Err(error) => ArtifactOutcome::unavailable(format!(
                "failed to copy tokio-console recording: {error}"
            )),
        };
    }

    #[cfg(not(feature = "tokio-console"))]
    {
        let _ = console_record_path;
        let reason = if runtime_written {
            "soldr-daemon built without the tokio-console feature; per-task inventory \
             unavailable (runtime counters in tokio-runtime.json)"
                .to_string()
        } else {
            "soldr-daemon built without the tokio-console feature; per-task inventory \
             unavailable"
                .to_string()
        };
        ArtifactOutcome::unavailable(reason)
    }
}

/// Best-effort write of `tokio-runtime.json`. Returns whether it was
/// written (either because a tokio runtime was current, or because the
/// write of an "unavailable" placeholder still counts as informative).
fn write_tokio_runtime_json(dest: &Path) -> bool {
    let Ok(handle) = kernal_api::rt::tokio::runtime::Handle::try_current() else {
        return false;
    };
    let metrics = handle.metrics();
    let counters = TokioRuntimeCounters {
        num_workers: metrics.num_workers(),
        num_alive_tasks: metrics.num_alive_tasks(),
        global_queue_depth: metrics.global_queue_depth(),
    };
    match serde_json::to_vec_pretty(&counters) {
        Ok(body) => std::fs::write(dest, body).is_ok(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_exactly_one_some(outcome: &ArtifactOutcome) {
        assert_eq!(
            outcome.path.is_some(),
            outcome.unavailable_reason.is_none(),
            "exactly one of path/unavailable_reason must be Some: {outcome:?}"
        );
    }

    #[test]
    fn artifact_outcome_written_sets_only_path() {
        let outcome = ArtifactOutcome::written(PathBuf::from("/tmp/example"));
        assert_exactly_one_some(&outcome);
        assert!(outcome.path.is_some());
    }

    #[test]
    fn artifact_outcome_unavailable_sets_only_reason() {
        let outcome = ArtifactOutcome::unavailable("nope");
        assert_exactly_one_some(&outcome);
        assert_eq!(outcome.unavailable_reason.as_deref(), Some("nope"));
    }

    #[test]
    fn parse_schedstat_valid() {
        assert_eq!(parse_schedstat("123 456 7"), Some((123, 456, 7)));
        assert_eq!(parse_schedstat("  1   2   3  \n"), Some((1, 2, 3)));
    }

    #[test]
    fn parse_schedstat_garbage() {
        assert_eq!(parse_schedstat(""), None);
        assert_eq!(parse_schedstat("1 2"), None);
        assert_eq!(parse_schedstat("1 2 3 4"), None);
        assert_eq!(parse_schedstat("a b c"), None);
    }

    #[test]
    fn on_cpu_profile_without_perf_binary_is_unavailable() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let outcome = capture_on_cpu_profile_with(dir.path(), None);
        assert_exactly_one_some(&outcome);
        if Path::new("/proc/self").is_dir() {
            assert!(
                outcome
                    .unavailable_reason
                    .as_deref()
                    .unwrap_or_default()
                    .contains("perf not found"),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn on_cpu_profile_with_nonexistent_perf_bin_does_not_panic() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let outcome = capture_on_cpu_profile_with(
            dir.path(),
            Some(PathBuf::from("/nonexistent/path/to/perf-binary-xyz")),
        );
        assert_exactly_one_some(&outcome);
        assert!(outcome.unavailable_reason.is_some());
    }

    #[test]
    fn off_cpu_approximation_writes_thread_samples_when_proc_available() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let outcome =
            capture_off_cpu_approximation_with_window(dir.path(), Duration::from_millis(20));
        if !Path::new("/proc/self/task").is_dir() {
            assert_exactly_one_some(&outcome);
            assert!(outcome.unavailable_reason.is_some());
            return;
        }
        assert_exactly_one_some(&outcome);
        let path = outcome.path.expect("written path");
        let body = std::fs::read_to_string(&path).expect("read off-cpu-schedstat.json");
        let json: serde_json::Value =
            serde_json::from_str(&body).expect("off-cpu-schedstat.json must be valid JSON");
        let threads = json["threads"]
            .as_array()
            .expect("threads must be an array");
        assert!(
            !threads.is_empty(),
            "threads array must be non-empty on a host with /proc/self/task: {json}"
        );
        assert!(json["kernel_capability"].is_string());
        assert!(json["tracefs_readable"].is_boolean());
    }

    #[test]
    fn task_inventory_without_feature_or_record_path_is_unavailable_with_reason() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        #[cfg(not(feature = "tokio-console"))]
        let outcome = capture_task_inventory(dir.path());
        #[cfg(feature = "tokio-console")]
        let outcome = capture_task_inventory(dir.path(), None);
        assert_exactly_one_some(&outcome);
        let reason = outcome
            .unavailable_reason
            .expect("must be unavailable with no feature/record path");
        assert!(!reason.is_empty());
    }
}

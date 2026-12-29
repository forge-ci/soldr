//! Typed process inspection and CPU-affinity operations (soldr#5520, #5524).
//!
//! Only the private [`ProcessOpsManifest`] spells `/bin/ps`, `tasklist`, or
//! `taskset` and their flags. All process IDs are validated as positive
//! `i32`-representable IDs so `u32::MAX` / `0` can never slip into process
//! lookups or signals.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::{
    execute_async, CommandError, CommandRunner, InvocationPlan, PlatformManifest, PrivilegeClass,
    StreamPolicy, SystemRunner,
};
use crate::platform::wait;

/// Validated single-process identifier (`1..=i32::MAX`).
///
/// Rejects `0` and values above `i32::MAX` so negative `pid_t` wraparound
/// (`-1` = all processes, `-N` = process group) is unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProcessId(u32);

impl ProcessId {
    /// Validate a raw process id as a single positive process identifier.
    pub fn new(raw: u32) -> Result<Self, CommandError> {
        if raw == 0 || i32::try_from(raw).is_err() {
            return Err(CommandError::InvalidInput {
                context: "process id",
                detail: format!("pid {raw} is outside the valid single-process range 1..=i32::MAX"),
            });
        }
        Ok(Self(raw))
    }

    /// Return the validated numeric PID.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// One row from a platform process table probe (`tasklist` or `ps`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessTableEntry {
    /// Process identifier.
    pub pid: ProcessId,
    /// Image or command name reported by the OS tool.
    pub name: String,
}

/// One row from `/bin/ps -A -o pid=,ppid=,rss=` (parent/child RSS tree table).
///
/// Uses raw `u32` for `pid` and `ppid` because macOS reports `kernel_task` as
/// `pid = 0, ppid = 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessTreeEntry {
    /// Process identifier (`0` is valid for kernel pseudo-processes).
    pub pid: u32,
    /// Parent process identifier.
    pub ppid: u32,
    /// Resident set size in KiB as reported by `ps`.
    pub rss_kib: u64,
}

/// Validated non-empty CPU core index list for `taskset -c`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuAffinityList(Vec<u32>);

impl CpuAffinityList {
    /// Validate a non-empty deduplicated list of CPU indices.
    pub fn new(mut cores: Vec<u32>) -> Result<Self, CommandError> {
        cores.sort_unstable();
        cores.dedup();
        if cores.is_empty() {
            return Err(CommandError::InvalidInput {
                context: "cpu affinity list",
                detail: "at least one CPU index is required".to_owned(),
            });
        }
        Ok(Self(cores))
    }

    /// Borrow the sorted, deduplicated CPU indices.
    #[must_use]
    pub fn cores(&self) -> &[u32] {
        &self.0
    }

    fn as_csv(&self) -> String {
        self.0
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

enum ProcessRequest<'a> {
    MacOsPsRss(ProcessId),
    MacOsPsCommandImage(ProcessId),
    UnixPsTreeRssTable,
    WindowsTaskList,
    UnixProcessTable,
    LinuxTasksetQuery(ProcessId),
    LinuxTasksetApply {
        pid: ProcessId,
        cpus: &'a CpuAffinityList,
    },
}

struct ProcessOpsManifest;

impl PlatformManifest for ProcessOpsManifest {
    type Request<'a> = ProcessRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> InvocationPlan {
        match request {
            ProcessRequest::MacOsPsRss(pid) => InvocationPlan::new(
                "/bin/ps",
                vec![
                    OsString::from("-o"),
                    OsString::from("rss="),
                    OsString::from("-p"),
                    OsString::from(pid.get().to_string()),
                ],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "macOS ps RSS probe",
            ),
            ProcessRequest::MacOsPsCommandImage(pid) => InvocationPlan::new(
                "/bin/ps",
                vec![
                    OsString::from("-p"),
                    OsString::from(pid.get().to_string()),
                    OsString::from("-o"),
                    OsString::from("comm="),
                ],
                Duration::from_secs(2),
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "macOS ps executable path probe",
            ),
            ProcessRequest::UnixPsTreeRssTable => InvocationPlan::new(
                "/bin/ps",
                vec![
                    OsString::from("-A"),
                    OsString::from("-o"),
                    OsString::from("pid=,ppid=,rss="),
                ],
                Duration::from_secs(5),
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "Unix ps process-tree RSS table",
            ),
            ProcessRequest::WindowsTaskList => InvocationPlan::new(
                "tasklist",
                vec![
                    OsString::from("/FO"),
                    OsString::from("CSV"),
                    OsString::from("/NH"),
                ],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "Windows tasklist process table",
            ),
            ProcessRequest::UnixProcessTable => InvocationPlan::new(
                "ps",
                vec![OsString::from("-eo"), OsString::from("pid=,comm=")],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "Unix ps process table",
            ),
            ProcessRequest::LinuxTasksetQuery(pid) => InvocationPlan::new(
                "taskset",
                vec![OsString::from("-pc"), OsString::from(pid.get().to_string())],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "Linux taskset affinity probe",
            ),
            ProcessRequest::LinuxTasksetApply { pid, cpus } => InvocationPlan::new(
                "taskset",
                vec![
                    OsString::from("-pc"),
                    OsString::from(cpus.as_csv()),
                    OsString::from(pid.get().to_string()),
                ],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::LocalMutation,
                "Linux taskset affinity update",
            ),
        }
    }
}

/// Async client for typed process probes and affinity mutations.
#[derive(Debug, Clone)]
pub struct ProcessOpsClient<R: CommandRunner = SystemRunner> {
    runner: Arc<R>,
}

impl Default for ProcessOpsClient<SystemRunner> {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessOpsClient<SystemRunner> {
    /// Construct a client backed by the real OS [`SystemRunner`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_runner(Arc::new(SystemRunner::new()))
    }
}

impl<R: CommandRunner + 'static> ProcessOpsClient<R> {
    /// Construct a client backed by an injected [`CommandRunner`].
    #[must_use]
    pub fn with_runner(runner: Arc<R>) -> Self {
        Self { runner }
    }

    /// Render the pure plan for probing macOS process RSS via `/bin/ps`.
    #[must_use]
    pub fn plan_ps_rss(&self, pid: ProcessId) -> InvocationPlan {
        ProcessOpsManifest.render(ProcessRequest::MacOsPsRss(pid))
    }

    /// Render the pure plan for probing macOS process image path via `/bin/ps`.
    #[must_use]
    pub fn plan_ps_image_path(&self, pid: ProcessId) -> InvocationPlan {
        ProcessOpsManifest.render(ProcessRequest::MacOsPsCommandImage(pid))
    }

    /// Render the pure plan for sampling the Unix process-tree RSS table via
    /// `/bin/ps -A -o pid=,ppid=,rss=`.
    #[must_use]
    pub fn plan_ps_tree_rss_table(&self) -> InvocationPlan {
        ProcessOpsManifest.render(ProcessRequest::UnixPsTreeRssTable)
    }

    /// Render the pure plan for enumerating Windows processes via `tasklist`.
    #[must_use]
    pub fn plan_windows_tasklist(&self) -> InvocationPlan {
        ProcessOpsManifest.render(ProcessRequest::WindowsTaskList)
    }

    /// Render the pure plan for enumerating Unix processes via `ps`.
    #[must_use]
    pub fn plan_unix_process_table(&self) -> InvocationPlan {
        ProcessOpsManifest.render(ProcessRequest::UnixProcessTable)
    }

    /// Render the pure plan for querying Linux CPU affinity via `taskset`.
    #[must_use]
    pub fn plan_taskset_query(&self, pid: ProcessId) -> InvocationPlan {
        ProcessOpsManifest.render(ProcessRequest::LinuxTasksetQuery(pid))
    }

    /// Render the pure plan for updating Linux CPU affinity via `taskset`.
    #[must_use]
    pub fn plan_taskset_apply(&self, pid: ProcessId, cpus: &CpuAffinityList) -> InvocationPlan {
        ProcessOpsManifest.render(ProcessRequest::LinuxTasksetApply { pid, cpus })
    }

    /// Probe resident set size (bytes) for `pid` via `/bin/ps`.
    /// Returns `Ok(None)` when the process has exited (`ps` exits 1 or empty).
    pub async fn ps_rss_bytes(&self, pid: ProcessId) -> Result<Option<u64>, CommandError> {
        let plan = self.plan_ps_rss(pid);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        decode_ps_rss_output(&plan, &out)
    }

    /// Probe the executable image path for `pid` via `/bin/ps`.
    /// Returns `Ok(None)` when the process has exited (`ps` exits 1 or empty).
    pub async fn ps_image_path(&self, pid: ProcessId) -> Result<Option<PathBuf>, CommandError> {
        let plan = self.plan_ps_image_path(pid);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        decode_ps_image_output(&plan, &out)
    }

    /// Sample the Unix process-tree RSS table via `/bin/ps -A -o pid=,ppid=,rss=`.
    pub async fn ps_tree_rss_table(&self) -> Result<Vec<ProcessTreeEntry>, CommandError> {
        let plan = self.plan_ps_tree_rss_table();
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        let text = out.stdout_utf8(plan.context())?;
        Ok(parse_ps_tree_rss_table(text))
    }

    /// Enumerate Windows processes via `tasklist /FO CSV /NH`.
    pub async fn windows_tasklist(&self) -> Result<Vec<ProcessTableEntry>, CommandError> {
        let plan = self.plan_windows_tasklist();
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        let text = out.stdout_utf8(plan.context())?;
        Ok(parse_windows_tasklist_csv(text))
    }

    /// Enumerate Unix processes via `ps -eo pid=,comm=`.
    pub async fn unix_process_table(&self) -> Result<Vec<ProcessTableEntry>, CommandError> {
        let plan = self.plan_unix_process_table();
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        let text = out.stdout_utf8(plan.context())?;
        Ok(parse_unix_ps_table(text))
    }

    /// Update CPU affinity for `pid` via `taskset -pc <cpus> <pid>`.
    pub async fn apply_cpu_affinity(
        &self,
        pid: ProcessId,
        cpus: &CpuAffinityList,
    ) -> Result<(), CommandError> {
        let plan = self.plan_taskset_apply(pid, cpus);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        Ok(())
    }
}

fn decode_ps_rss_output(
    plan: &InvocationPlan,
    out: &super::CommandOutput,
) -> Result<Option<u64>, CommandError> {
    if out.exit_code == Some(1) {
        return Ok(None);
    }
    if !out.success() {
        return Err(CommandError::UnexpectedExit {
            context: plan.context(),
            exit_code: out.exit_code,
            stderr_excerpt: out.redacted_stderr_excerpt(plan),
        });
    }
    let text = out.stdout_utf8(plan.context())?;
    parse_ps_rss_bytes(text)
}

fn decode_ps_image_output(
    plan: &InvocationPlan,
    out: &super::CommandOutput,
) -> Result<Option<PathBuf>, CommandError> {
    if out.exit_code == Some(1) {
        return Ok(None);
    }
    if !out.success() {
        return Err(CommandError::UnexpectedExit {
            context: plan.context(),
            exit_code: out.exit_code,
            stderr_excerpt: out.redacted_stderr_excerpt(plan),
        });
    }
    let text = out.stdout_utf8(plan.context())?;
    Ok(parse_ps_comm_path(text))
}

/// Parse `/bin/ps -o rss=` output (in KiB) into bytes.
pub fn parse_ps_rss_bytes(raw: &str) -> Result<Option<u64>, CommandError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let kib = trimmed
        .parse::<u64>()
        .map_err(|err| CommandError::MalformedOutput {
            context: "macOS ps RSS probe",
            detail: format!("expected integer KiB, got `{trimmed}`: {err}"),
        })?;
    kib.checked_mul(1024)
        .map(Some)
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "macOS ps RSS probe",
            detail: format!("RSS value `{kib}` KiB overflows u64 bytes"),
        })
}

/// Parse `/bin/ps -o comm=` output into an executable path.
#[must_use]
pub fn parse_ps_comm_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Parse `tasklist /FO CSV /NH` lines into typed process table entries.
#[must_use]
pub fn parse_windows_tasklist_csv(raw: &str) -> Vec<ProcessTableEntry> {
    let mut entries = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut fields = trimmed.split("\",\"");
        let Some(name_field) = fields.next() else {
            continue;
        };
        let Some(pid_field) = fields.next() else {
            continue;
        };
        let name = name_field.trim_matches('"').trim();
        let pid_str = pid_field.trim_matches('"').trim();
        if name.is_empty() {
            continue;
        }
        if let Ok(raw_pid) = pid_str.parse::<u32>() {
            if let Ok(pid) = ProcessId::new(raw_pid) {
                entries.push(ProcessTableEntry {
                    pid,
                    name: name.to_owned(),
                });
            }
        }
    }
    entries
}

/// Parse `/bin/ps -A -o pid=,ppid=,rss=` output into typed tree rows.
#[must_use]
pub fn parse_ps_tree_rss_table(raw: &str) -> Vec<ProcessTreeEntry> {
    raw.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            let ppid = fields.next()?.parse::<u32>().ok()?;
            let rss_kib = fields.next()?.parse::<u64>().ok()?;
            if fields.next().is_some() {
                return None;
            }
            Some(ProcessTreeEntry { pid, ppid, rss_kib })
        })
        .collect()
}

/// Parse `ps -eo pid=,comm=` lines into typed process table entries.
#[must_use]
pub fn parse_unix_ps_table(raw: &str) -> Vec<ProcessTableEntry> {
    let mut entries = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((pid_str, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let name = rest.trim();
        if name.is_empty() {
            continue;
        }
        if let Ok(raw_pid) = pid_str.parse::<u32>() {
            if let Ok(pid) = ProcessId::new(raw_pid) {
                entries.push(ProcessTableEntry {
                    pid,
                    name: name.to_owned(),
                });
            }
        }
    }
    entries
}

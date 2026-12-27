//! Resident-capacity admission and source-integrity guard for `soldr cargo fmt`.
//!
//! `cargo fmt` re-enters soldr via the `RUSTFMT` shim (`crate::toolchain::run_rustfmt`)
//! as plain `rustfmt` processes outside `CompileRequest` accounting. Each child holds
//! [`RUSTFMT_RESIDENT_PERMITS`] permit(s) from the daemon's shared compile-capacity
//! semaphore (`crate::daemon::client::acquire_resident_capacity`) for its lifetime,
//! bounding formatter fan-out alongside `rustc` without a protocol change or modifying
//! `CARGO_BUILD_JOBS` / `SOLDR_JOBS`.
//!
//! When no daemon is running, the controller intentionally starts the broker-owned
//! daemon and retries once (`soldr#3855`, `soldr#5506`) so concurrent `rustfmt`
//! children stay serialized under the shared compile-capacity semaphore (meanwhile
//! `cargo_front_door` `soldr#5466` bypasses front-door session IPC for `fmt`, and
//! `toolchain::run_rustfmt` skips this controller for `--no-cache`, metadata probe
//! flags, and nested runs sharing an outer resident lease). If admission still fails,
//! it logs recovery steps and [`RustfmtLeaseController::acquire`] returns `None` so
//! formatting still proceeds.
//!
//! [`SourceSnapshot`] captures every `.rs` file passed as an explicit CLI argument before
//! formatting and [`SourceSnapshot::restore_if_damaged`] atomically restores (temp file +
//! rename) any file left empty or unreadable after a failed run (covering root files passed
//! by `cargo fmt`, not discovered submodules).

/// Permits reserved from the daemon's compile-capacity semaphore for the
/// lifetime of a single cached rustfmt child.
///
/// One permit mirrors `crate::ci_test::nextest_resident_lease::
/// NEXTEST_RESIDENT_LEASE_PERMITS`'s conservative choice: it declares
/// rustfmt's resident footprint to the admission system without starving
/// concurrent compiler admissions of the same capacity
/// (`crates/soldr-core/src/core/jobs.rs` resolves the shared ceiling; this
/// module never reads or overrides it).
pub(crate) const RUSTFMT_RESIDENT_PERMITS: u32 = 1;

/// Abstraction over the daemon's resident-capacity lease so the acquire/
/// release scoping around a rustfmt child is unit-testable without a
/// running daemon. Production uses [`DaemonRustfmtLeaseController`]; tests
/// substitute a fixture that records calls.
pub(crate) trait RustfmtLeaseController {
    type Lease;

    /// Acquire before the rustfmt child is spawned. `None` means "proceed
    /// without a lease": the lease is a best-effort resource-contention
    /// mitigation, not a correctness requirement, so a daemon that is
    /// unreachable or refuses the reservation must not fail formatting.
    fn acquire(&self) -> Option<Self::Lease>;

    /// Release exactly once, on every exit path of the child it guarded --
    /// success, formatter failure, and spawn/poll error alike.
    fn release(&self, lease: Option<Self::Lease>);
}

/// Real daemon-backed lease controller.
pub(crate) struct DaemonRustfmtLeaseController {
    pub(crate) permits: u32,
}

impl RustfmtLeaseController for DaemonRustfmtLeaseController {
    type Lease = crate::daemon::client::ResidentCapacityLease;

    fn acquire(&self) -> Option<Self::Lease> {
        if crate::lint_steps::shares_resident_capacity() {
            return None;
        }
        let paths = match crate::core::SoldrPaths::new() {
            Ok(paths) => paths,
            Err(error) => {
                report_lease_unavailable(&format!("could not resolve daemon paths: {error}"));
                return None;
            }
        };
        let sock = crate::daemon::client::default_sock_path(&paths);
        let acquired = acquire_starting_daemon(
            || crate::daemon::client::acquire_lint_capacity(&sock, self.permits),
            || {
                crate::soldr_main::start_daemon_route(crate::soldr_main::DAEMON_START_ROUTE_BUDGET)
                    .map_err(|error| error.to_string())
            },
        );
        match acquired {
            Ok(lease) => {
                if crate::core::EnvKey::SoldrRustfmtAdmissionTrace.flag() {
                    eprintln!(
                        "soldr rustfmt: admitted with {} resident-capacity permit(s) (source: \
                         daemon compile capacity)",
                        lease.permits()
                    );
                }
                Some(lease)
            }
            Err(error) => {
                report_lease_unavailable(&error.to_string());
                None
            }
        }
    }

    fn release(&self, lease: Option<Self::Lease>) {
        let Some(lease) = lease else {
            return;
        };
        if let Err(error) = lease.finish() {
            eprintln!(
                "soldr rustfmt: resident-capacity lease release did not receive a daemon \
                 acknowledgement (soldr#2877): {error:?}"
            );
        }
    }
}

/// Typed failure modes returned by [`acquire_starting_daemon`] (`soldr#3855`,
/// `soldr#5506`).
#[derive(Debug)]
pub(crate) enum LeaseAcquireError {
    /// No daemon was running and starting the broker-owned daemon failed.
    DaemonStartFailed(String),
    /// Started the broker-owned daemon, but the follow-up lease request still failed.
    RetryAfterStartFailed(crate::daemon::client::ClientError),
    /// A running or faulted daemon refused/errored on the lease request.
    DaemonRefused(crate::daemon::client::ClientError),
}

impl std::fmt::Display for LeaseAcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DaemonStartFailed(error) => {
                write!(
                    f,
                    "no soldr-daemon was running and starting one failed: {error}"
                )
            }
            Self::RetryAfterStartFailed(error) => {
                write!(
                    f,
                    "started soldr-daemon but the lease request still failed: {error:?}"
                )
            }
            Self::DaemonRefused(error) => {
                write!(f, "the daemon refused the lease request: {error:?}")
            }
        }
    }
}

/// Reserve the lease, starting the broker-owned daemon first when none is
/// running (soldr#3855). The broker reaps an idle daemon once every
/// requester exits, so between builds `NotRunning` is the normal state, and
/// without a start every such formatter ran outside admission. Only
/// `NotRunning` triggers a start: any other error is a real daemon fault, and
/// waiting behind compile capacity is not an error at all.
pub(crate) fn acquire_starting_daemon<L>(
    mut try_acquire: impl FnMut() -> Result<L, crate::daemon::client::ClientError>,
    start_daemon: impl FnOnce() -> Result<(), String>,
) -> Result<L, LeaseAcquireError> {
    match try_acquire() {
        Ok(lease) => Ok(lease),
        Err(crate::daemon::client::ClientError::NotRunning) => {
            start_daemon().map_err(LeaseAcquireError::DaemonStartFailed)?;
            try_acquire().map_err(LeaseAcquireError::RetryAfterStartFailed)
        }
        Err(error) => Err(LeaseAcquireError::DaemonRefused(error)),
    }
}

/// Loud, actionable notice that this formatter runs without admission
/// (soldr#3815). Formatting still proceeds and keeps its own exit status.
fn report_lease_unavailable(reason: &str) {
    use std::io::IsTerminal as _;
    eprintln!(
        "{}",
        lease_unavailable_message(reason, std::io::stderr().is_terminal())
    );
}

pub(crate) fn lease_unavailable_message(reason: &str, color: bool) -> String {
    let text = format!(
        "soldr rustfmt: ERROR: could not reserve the resident-capacity lease (soldr#2877): \
         {reason}\n\
         soldr rustfmt: formatting continues WITHOUT daemon admission protection. Recover with:\n\
         soldr rustfmt:   soldr daemon status\n\
         soldr rustfmt:   soldr daemon stop && soldr daemon start\n\
         soldr rustfmt:   soldr logs paths   (daemon and broker logs)"
    );
    if color {
        format!("\x1b[1;31m{text}\x1b[0m")
    } else {
        text
    }
}

/// Drop guard that releases a controller's lease exactly once, on every exit
/// path of the closure it wraps -- including a panic unwinding through it.
struct LeaseReleaseGuard<'a, C: RustfmtLeaseController> {
    controller: &'a C,
    lease: Option<C::Lease>,
}

impl<'a, C: RustfmtLeaseController> Drop for LeaseReleaseGuard<'a, C> {
    fn drop(&mut self) {
        self.controller.release(self.lease.take());
    }
}

/// Runs `run` (spawning + waiting on a rustfmt child) with the
/// resident-capacity lease held for its whole duration, released
/// unconditionally afterward regardless of the outcome `run` produces --
/// including a panic, via a drop guard.
pub(crate) fn with_rustfmt_lease<C: RustfmtLeaseController, T>(
    controller: &C,
    run: impl FnOnce() -> T,
) -> T {
    let lease = controller.acquire();
    let _guard = LeaseReleaseGuard { controller, lease };
    run()
}

/// Snapshot of the pre-run bytes of every `.rs` file passed to rustfmt as an
/// explicit CLI argument, used to detect and repair a truncated write after
/// a failed formatter run. Files rustfmt discovers on its own beyond the
/// explicit arguments (module files reached via `mod` declarations) are not
/// covered -- `cargo fmt` always passes each target's root file explicitly.
pub(crate) struct SourceSnapshot {
    files: Vec<(std::path::PathBuf, Vec<u8>)>,
}

/// CLI flags whose value is a single following argument, never a source
/// file path, so the value must be skipped rather than captured.
const VALUE_TAKING_FLAGS: &[&str] = &[
    "--config",
    "--config-path",
    "--edition",
    "--emit",
    "--color",
    "--style-edition",
    "--print-config",
    "--files-with-diff",
    "--file-lines",
];

/// Returns `true` when `args` selects read-only `--check` mode (never writes
/// files, so neither `SourceSnapshot::capture` nor daemon lease startup is
/// needed; `soldr#5573`).
pub(crate) fn is_check_only_args(args: &[String]) -> bool {
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if VALUE_TAKING_FLAGS.contains(&arg.as_str()) {
            skip_next = true;
            continue;
        }
        if arg == "--check" {
            return true;
        }
    }
    false
}

pub(crate) fn invocation_bypasses_format_cache(args: &[String]) -> bool {
    !invocation_has_source_file(args)
}

fn invocation_has_source_file(args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if matches!(arg, "--help" | "-h" | "--version" | "-V") {
            return false;
        }
        if VALUE_TAKING_FLAGS.contains(&arg) {
            index += 2;
            continue;
        }
        if arg.starts_with("--") && arg.contains('=') {
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            index += 1;
            continue;
        }
        if arg.ends_with(".rs") {
            return true;
        }
        index += 1;
    }
    false
}

impl SourceSnapshot {
    /// Empty snapshot for read-only `--check` invocations (`soldr#5573`).
    pub(crate) fn empty() -> SourceSnapshot {
        SourceSnapshot { files: Vec::new() }
    }

    /// Capture the bytes of every argument that looks like a `.rs` source
    /// path: it does not start with `-`, ends in `.rs`, and resolves (via
    /// `cwd` for relative paths) to an existing regular file. Values that
    /// follow a flag in [`VALUE_TAKING_FLAGS`] are skipped even if they
    /// happen to end in `.rs`.
    pub(crate) fn capture(args: &[String], cwd: &std::path::Path) -> SourceSnapshot {
        let mut files = Vec::new();
        let mut skip_next = false;
        for arg in args {
            if skip_next {
                skip_next = false;
                continue;
            }
            if VALUE_TAKING_FLAGS.contains(&arg.as_str()) {
                skip_next = true;
                continue;
            }
            if arg.starts_with('-') || !arg.ends_with(".rs") {
                continue;
            }
            let path = std::path::Path::new(arg);
            let resolved = if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            };
            let Ok(metadata) = std::fs::symlink_metadata(&resolved) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Ok(bytes) = std::fs::read(&resolved) else {
                continue;
            };
            files.push((resolved, bytes));
        }
        SourceSnapshot { files }
    }

    /// When `succeeded` is `false`, rewrite (atomically) every captured file
    /// whose current content is empty while the snapshot was non-empty, or
    /// that cannot currently be read at all. Returns the paths that were
    /// restored. When `succeeded` is `true`, does nothing and returns an
    /// empty vector -- a legitimate, non-empty rewrite is never touched.
    pub(crate) fn restore_if_damaged(
        &self,
        succeeded: bool,
    ) -> std::io::Result<Vec<std::path::PathBuf>> {
        let mut restored = Vec::new();
        if succeeded {
            return Ok(restored);
        }
        for (path, original) in &self.files {
            if original.is_empty() {
                continue;
            }
            let damaged = match std::fs::read(path) {
                Ok(current) => current.is_empty(),
                Err(_) => true,
            };
            if !damaged {
                continue;
            }
            let tmp_path = {
                let mut name = path
                    .file_name()
                    .map(|n| n.to_os_string())
                    .unwrap_or_default();
                name.push(format!(".soldr-rustfmt-restore.{}", std::process::id()));
                path.with_file_name(name)
            };
            std::fs::write(&tmp_path, original)?;
            std::fs::rename(&tmp_path, path)?;
            eprintln!(
                "soldr rustfmt: restored {} after formatter failure (soldr#2877)",
                path.display()
            );
            restored.push(path.clone());
        }
        Ok(restored)
    }
}

#[cfg(test)]
#[path = "rustfmt_admission_tests.rs"]
mod tests;

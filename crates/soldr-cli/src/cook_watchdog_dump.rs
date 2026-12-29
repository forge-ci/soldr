//! Forensic dump + termination for a stalled `soldr cook` process tree
//! (soldr#3043 follow-up). Companion to `cook_watchdog.rs`; split out so the
//! watchdog's pure timing logic stays easy to read and unit test separately
//! from the process-inspection/termination side, which needs real PIDs.
//!
//! Native thread backtraces (`gdb` / `eu-stack`) are Linux-realistic tools
//! that are simply absent on other platforms -- the code checks `PATH` for
//! them rather than branching on OS, so the behavior degrades automatically
//! instead of needing a cfg.

use crate::core::SoldrPaths;
use crate::platform::process::metadata::{self, ProcessEntry};
use kernal_api::platform::process;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

const BACKTRACE_TOOL_TIMEOUT: Duration = Duration::from_secs(20);

/// One process captured into the dump.
struct ProcessSnapshot {
    pid: u32,
    parent_pid: Option<u32>,
    name: String,
    exe: Option<PathBuf>,
    cmd: Vec<String>,
    status: String,
    run_time_secs: u64,
}

/// Write a best-effort forensic dump of the current process's descendant
/// tree (the cook child: cargo, rustc wrappers, rustc, build scripts) plus
/// any discoverable soldr daemon/broker processes, under
/// `<cache>/logs/cook-stall-<timestamp>/`.
///
/// Every artifact inside is best-effort: a failure writing one file never
/// prevents the rest, because a partial dump remains far more useful than
/// none (mirrors `rss_ceiling::write_breach_dump`'s shape, soldr#3053).
pub(crate) fn write_stall_dump(paths: &SoldrPaths, phase: &str) -> std::io::Result<PathBuf> {
    let logs = paths.cache.join("logs");
    std::fs::create_dir_all(&logs)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(logs.join("cook-stall.lock"))?;
    // One writer across every wrapper process sharing this root. Never queue
    // diagnostic work behind another diagnostic.
    if kernal_api::fs_try_lock_exclusive(&lock).is_err() {
        return Ok(logs.join("cook-stall-suppressed"));
    }
    let table = metadata::snapshot();
    let this_pid = std::process::id();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let descendants: Vec<_> = descendants_of(&table, this_pid)
        .into_iter()
        .map(|entry| process_snapshot(entry, now))
        .collect();
    let services: Vec<_> = table
        .iter()
        .filter(|entry| entry.name.starts_with("soldr"))
        .map(|entry| process_snapshot(entry, now))
        .collect();
    let daemon_and_broker =
        soldr_service_processes_for_root(&services, this_pid, Some(&paths.root));

    // Identify only this selected root's daemon; unrelated roots and transient
    // CLI commands cannot reset the dump budget. Failed status is conservatively
    // grouped by root so a wedged daemon still has bounded diagnostics.
    let generation =
        crate::daemon::client::status(&crate::daemon::client::default_sock_path(paths))
            .map(|s| format!("{}:{}:{}", paths.cache.display(), s.pid, s.generation))
            .unwrap_or_else(|_| format!("{}:unreachable", paths.cache.display()));
    let mut fingerprint: Vec<_> = descendants
        .iter()
        .chain(daemon_and_broker.iter().copied())
        .map(|p| format!("{}:{}:{:?}:{}", p.pid, p.name, p.cmd, p.status))
        .collect();
    fingerprint.sort_unstable();
    let fingerprint = kernal_api::hash::blake3_bytes(fingerprint.join("\n").as_bytes())
        .to_hex()
        .to_string();
    if let Some(previous) = reusable_dump(&logs, &generation, &fingerprint)? {
        return Ok(previous);
    }
    let dir = logs.join(crate::cook_watchdog::stall_dump_dirname());
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("generation.txt"), generation)?;
    std::fs::write(dir.join("fingerprint.txt"), fingerprint)?;
    prune_dumps(&logs, 20)?;
    write_process_list(&dir.join("cook-descendants.txt"), &descendants)?;
    write_process_list(
        &dir.join("daemon-broker.txt"),
        daemon_and_broker.iter().copied(),
    )?;

    let backtrace_tool = detect_backtrace_tool();
    let mut backtrace_summary = String::new();
    // soldr#4204: never attach a stopping ptrace debugger (`gdb`/`eu-stack`) to
    // shared soldr-daemon or soldr-broker processes. Only capture native
    // backtraces for this cook command's own descendant processes; daemon and
    // broker metadata is still recorded non-destructively in `daemon-broker.txt`.
    for process in descendants.iter() {
        if let Some(tool) = backtrace_tool {
            match capture_native_backtrace(tool, process.pid) {
                Some(text) => {
                    let file = dir.join(format!("backtrace-{}.txt", process.pid));
                    let _ = std::fs::write(&file, text);
                    backtrace_summary.push_str(&format!(
                        "pid={} ({}): backtrace written to {}\n",
                        process.pid,
                        process.name,
                        file.display()
                    ));
                }
                None => {
                    backtrace_summary.push_str(&format!(
                        "pid={} ({}): backtrace unavailable\n",
                        process.pid, process.name
                    ));
                }
            }
        }
    }
    if backtrace_summary.is_empty() {
        backtrace_summary =
            format!("no native backtrace tool (gdb / eu-stack) found on PATH; phase={phase}\n");
    }
    std::fs::write(dir.join("backtraces-summary.txt"), backtrace_summary)?;

    let daemon_diag =
        crate::daemon::client::dump_diagnostics(&crate::daemon::client::default_sock_path(paths))
            .unwrap_or_else(|err| format!("daemon diagnostics dump unavailable: {err:?}\n"));
    let _ = std::fs::write(dir.join("daemon-diagnostics.txt"), daemon_diag);

    let summary = format!(
        "soldr cook stall dump\nphase={phase}\ncook_descendants={}\ndaemon_broker_processes={}\n",
        descendants.len(),
        daemon_and_broker.len(),
    );
    std::fs::write(dir.join("summary.txt"), summary)?;

    Ok(dir)
}

#[derive(clap::Subcommand, Debug, Clone)]
pub(crate) enum DumpsSubcommand {
    /// List recorded stall dump directories (newest first)
    List,
    /// Print the newest stall dump summary and daemon diagnostics
    Show,
    /// Acknowledge pending stall dumps so startup warnings clear
    Ack,
}

const DUMP_ACK_MARKER: &str = ".acked";

/// Return recorded stall dump directories under `<cache>/logs`, newest first.
pub(crate) fn list_stall_dumps(paths: &SoldrPaths) -> Vec<PathBuf> {
    let logs = paths.cache.join("logs");
    let Ok(entries) = std::fs::read_dir(&logs) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("cook-stall-"))
        })
        .collect();
    dirs.sort();
    dirs.reverse();
    dirs
}

/// Return a one-line warning when an unacknowledged stall dump is waiting (soldr#3813).
pub(crate) fn unacked_dump_warning(paths: &SoldrPaths) -> Option<String> {
    let newest = list_stall_dumps(paths)
        .into_iter()
        .find(|dir| !dir.join(DUMP_ACK_MARKER).exists())?;
    Some(format!(
        "soldr: a daemon stall dump is waiting at {}; attach it to an issue, then run 'soldr dumps ack'",
        newest.display()
    ))
}

/// Mark every recorded stall dump directory as acknowledged (soldr#3813).
pub(crate) fn ack_stall_dumps(paths: &SoldrPaths) -> std::io::Result<usize> {
    let mut acked = 0usize;
    for dir in list_stall_dumps(paths) {
        let marker = dir.join(DUMP_ACK_MARKER);
        if !marker.exists() {
            std::fs::write(&marker, b"acked\n")?;
            acked += 1;
        }
    }
    Ok(acked)
}

pub(crate) fn run_dumps_command(command: DumpsSubcommand) -> Result<(), crate::core::SoldrError> {
    let paths = SoldrPaths::new()?;
    match command {
        DumpsSubcommand::List => {
            let dumps = list_stall_dumps(&paths);
            if dumps.is_empty() {
                println!("no stall dumps recorded");
            } else {
                for dir in dumps {
                    let state = if dir.join(DUMP_ACK_MARKER).exists() {
                        "acked"
                    } else {
                        "unacked"
                    };
                    println!("{state}\t{}", dir.display());
                }
            }
        }
        DumpsSubcommand::Show => {
            let Some(newest) = list_stall_dumps(&paths).into_iter().next() else {
                println!("no stall dumps recorded");
                return Ok(());
            };
            println!("dump: {}", newest.display());
            for name in ["summary.txt", "daemon-diagnostics.txt"] {
                if let Ok(text) = std::fs::read_to_string(newest.join(name)) {
                    println!("--- {name} ---\n{text}");
                }
            }
        }
        DumpsSubcommand::Ack => {
            let count = ack_stall_dumps(&paths)?;
            println!("acknowledged {count} stall dump(s)");
        }
    }
    Ok(())
}

/// Whether the current test binary was invoked to run a single `--exact` test
/// in isolation (as `cargo nextest` or an isolated child spawn does) rather
/// than sharing a process with sibling lib tests (soldr#5380).
#[cfg(test)]
pub(crate) fn running_in_isolated_test_process() -> bool {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    is_isolated_test_argv(&args)
}

#[cfg(test)]
fn is_isolated_test_argv<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> bool {
    let mut has_exact = false;
    let mut positional_filters = 0usize;
    let mut skip_next_value = false;
    for raw in args {
        let arg = raw.as_ref();
        if skip_next_value {
            skip_next_value = false;
            continue;
        }
        if arg == "--" {
            continue;
        }
        if arg == "--exact" {
            has_exact = true;
            continue;
        }
        if matches!(
            arg.to_str(),
            Some(
                "--test-threads"
                    | "--format"
                    | "--color"
                    | "--logfile"
                    | "--skip"
                    | "--shuffle-seed"
            )
        ) {
            skip_next_value = true;
            continue;
        }
        if arg.to_str().is_some_and(|s| s.starts_with('-')) {
            continue;
        }
        positional_filters += 1;
    }
    has_exact && positional_filters == 1
}

/// Terminate every descendant of this process (the cook subprocess tree).
/// Best-effort: a process that already exited or refuses signals is simply
/// skipped, because the caller is already returning a hard error either way.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
pub(crate) fn terminate_cook_descendants() {
    #[cfg(test)]
    assert!(
        running_in_isolated_test_process(),
        "terminate_cook_descendants() signals every descendant of the current process and \
         must not run in a shared libtest process (soldr#5380); spawn the test in its own \
         isolated `--exact <test_name>` child process"
    );
    let table = metadata::snapshot();
    let current = std::process::id();
    // Capture each descendant before signaling anything, while the observed
    // tree still exists. Never signal the watchdog itself.
    let identities: Vec<_> = descendants_of(&table, current)
        .into_iter()
        .filter_map(|entry| match process::capture_identity(entry.pid) {
            process::ProcessIdentityCapture::Found(identity) => Some(identity),
            _ => None,
        })
        .collect();
    for identity in identities.into_iter().rev() {
        if matches!(
            process::signal_terminate(identity),
            Err(process::ProcessIdentityActionError::Unavailable(
                process::ProcessIdentityUnavailable::Unsupported
            ))
        ) {
            let _ = process::force_kill(identity);
        }
    }
}

fn process_snapshot(process: &ProcessEntry, now: u64) -> ProcessSnapshot {
    let pid = process.pid;
    let (cmd, _) = metadata::arguments_and_environment(pid);
    ProcessSnapshot {
        pid,
        parent_pid: process.parent_pid,
        name: process.name.clone(),
        exe: metadata::executable_path(pid),
        cmd,
        status: if process.running {
            "running"
        } else {
            "not running"
        }
        .into(),
        run_time_secs: metadata::start_time_unix(pid).map_or(0, |start| now.saturating_sub(start)),
    }
}

fn descendants_of(table: &[ProcessEntry], root_pid: u32) -> Vec<&ProcessEntry> {
    let mut result = Vec::new();
    let mut frontier = vec![root_pid];
    let mut visited = HashSet::from([root_pid]);
    while let Some(pid) = frontier.pop() {
        for candidate in table {
            if candidate.parent_pid == Some(pid) && visited.insert(candidate.pid) {
                result.push(candidate);
                frontier.push(candidate.pid);
            }
        }
    }
    result
}

/// Discover Soldr services for the forensic dump. Always exclude the
/// watchdog process because attaching would suspend its own timeout.
#[cfg(test)]
fn soldr_service_processes(table: &[ProcessSnapshot], current_pid: u32) -> Vec<&ProcessSnapshot> {
    soldr_service_processes_for_root(table, current_pid, None)
}

/// Scope discovered Soldr services to the current home/root when known so
/// unrelated homes' daemons/brokers are never scraped (soldr#4204).
fn soldr_service_processes_for_root<'a>(
    table: &'a [ProcessSnapshot],
    current_pid: u32,
    root_filter: Option<&std::path::Path>,
) -> Vec<&'a ProcessSnapshot> {
    let home_filter = root_filter
        .and_then(|root| root.parent())
        .map(|p| p.to_string_lossy().into_owned());
    let root_str = root_filter.map(|root| root.to_string_lossy().into_owned());
    table
        .iter()
        .filter(|process| {
            if process.pid == current_pid {
                return false;
            }
            let Some(exe) = process.exe.as_deref() else {
                return false;
            };
            if crate::broker_inventory::Role::of_process(exe, &process.cmd).is_none() {
                return false;
            }
            let Some(root_str) = root_str.as_deref() else {
                return true;
            };
            let exe_str = exe.to_string_lossy();
            exe_str.contains(root_str)
                || home_filter
                    .as_deref()
                    .is_some_and(|home| !home.is_empty() && exe_str.contains(home))
                || process.cmd.iter().any(|arg| arg.contains(root_str))
        })
        .collect()
}

fn write_process_list<'a>(
    path: &std::path::Path,
    processes: impl IntoIterator<Item = &'a ProcessSnapshot>,
) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    let mut processes = processes.into_iter().peekable();
    if processes.peek().is_none() {
        writeln!(file, "(none found)")?;
        return Ok(());
    }
    for process in processes {
        writeln!(
            file,
            "pid={} ppid={:?} name={} status={} run_time_secs={} cmd={:?}",
            process.pid,
            process.parent_pid,
            process.name,
            process.status,
            process.run_time_secs,
            process.cmd,
        )?;
    }
    Ok(())
}

/// A native thread-backtrace tool discovered on `PATH`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BacktraceTool {
    Gdb,
    EuStack,
}

fn detect_backtrace_tool() -> Option<BacktraceTool> {
    if which_on_path("gdb") {
        Some(BacktraceTool::Gdb)
    } else if which_on_path("eu-stack") {
        Some(BacktraceTool::EuStack)
    } else {
        None
    }
}

fn which_on_path(program: &str) -> bool {
    let Some(path_var) = crate::core::EnvKey::Path.get_os() else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let candidate = dir.join(program);
        candidate.is_file()
    })
}

/// Spawn `gdb -batch -p <pid> -ex "thread apply all bt"` (or `eu-stack -p
/// <pid>`) through `running_process`, bounded by `BACKTRACE_TOOL_TIMEOUT`.
/// Never a raw `std::process::Command` spawn (Dylint `ban_raw_process_creation`).
fn capture_native_backtrace(tool: BacktraceTool, pid: u32) -> Option<String> {
    use running_process::{CommandSpec, NativeProcess, ProcessConfig, StderrMode, StdinMode};

    let argv = match tool {
        BacktraceTool::Gdb => vec![
            "gdb".to_string(),
            "-batch".to_string(),
            "-p".to_string(),
            pid.to_string(),
            "-ex".to_string(),
            "thread apply all bt".to_string(),
        ],
        BacktraceTool::EuStack => vec!["eu-stack".to_string(), "-p".to_string(), pid.to_string()],
    };

    let config = ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: None,
        env: None,
        capture: true,
        stderr_mode: StderrMode::Pipe,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    };
    let process = NativeProcess::new(config);
    process.start().ok()?;
    let _ = process.wait(Some(BACKTRACE_TOOL_TIMEOUT));
    let mut out = String::new();
    for chunk in process.captured_stdout() {
        out.push_str(&String::from_utf8_lossy(&chunk));
    }
    // Stderr is preserved in the dump alongside stdout rather than
    // discarded: a failing `gdb`/`eu-stack` invocation explains itself on
    // stderr (e.g. "ptrace: Operation not permitted"), which is exactly the
    // detail a forensic dump needs.
    for chunk in process.captured_stderr() {
        out.push_str("--- stderr ---\n");
        out.push_str(&String::from_utf8_lossy(&chunk));
    }
    let _ = process.close();
    if out.trim().is_empty() {
        None
    } else {
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_backtraces_exclude_the_watchdog_process() {
        let snapshot = |pid, name: &str, arg: &str| ProcessSnapshot {
            pid,
            parent_pid: None,
            name: name.into(),
            exe: Some(PathBuf::from(name)),
            cmd: vec![arg.into()],
            status: String::new(),
            run_time_secs: 0,
        };
        let table = [
            snapshot(10, "soldr-daemon", "/bin/soldr-daemon"),
            snapshot(11, "soldr-daemon", "/bin/soldr-daemon"),
            snapshot(12, "soldr-dylint", "--crate-name=zccache_daemon"),
            snapshot(13, "soldr", "--target-dir=daemon-build"),
        ];

        let services = soldr_service_processes(&table, 10);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].pid, 11);
    }

    #[test]
    fn service_discovery_scopes_to_current_home_and_excludes_foreign_homes() {
        let snapshot = |pid, exe: &str| ProcessSnapshot {
            pid,
            parent_pid: None,
            name: "soldr-daemon".into(),
            exe: Some(PathBuf::from(exe)),
            cmd: vec![exe.into()],
            status: "running".into(),
            run_time_secs: 0,
        };
        let table = [
            snapshot(21, "/home/alice/.soldr/routes/r1/soldr-daemon"),
            snapshot(22, "/home/bob/.soldr/routes/r2/soldr-daemon"),
        ];
        let services = soldr_service_processes_for_root(
            &table,
            1,
            Some(std::path::Path::new("/home/alice/.soldr")),
        );
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].pid, 21);
    }

    #[test]
    fn isolated_test_argv_requires_single_exact_filter() {
        assert!(!is_isolated_test_argv::<&str>(&[]));
        assert!(!is_isolated_test_argv(&["cook_watchdog"]));
        assert!(!is_isolated_test_argv(&["--exact"]));
        assert!(!is_isolated_test_argv(&["--exact", "test_a", "test_b"]));
        assert!(is_isolated_test_argv(&[
            "--exact",
            "cook_watchdog::tests::run_with_watchdog_times_out_on_genuine_silence",
            "--nocapture",
        ]));
        assert!(is_isolated_test_argv(&[
            "--exact",
            "cook_watchdog::tests::run_with_watchdog_times_out_on_genuine_silence",
            "--test-threads",
            "1",
        ]));
    }

    /// soldr#5380: `terminate_cook_descendants` must refuse to run inside a
    /// shared libtest process so it can never SIGTERM sibling tests' children.
    #[test]
    fn terminate_cook_descendants_refuses_shared_test_process() {
        if !running_in_isolated_test_process() {
            let panicked = std::panic::catch_unwind(terminate_cook_descendants);
            assert!(
                panicked.is_err(),
                "terminate_cook_descendants must refuse to run in a shared libtest process"
            );
            return;
        }
        // When invoked under `cargo nextest` or `--exact`, re-invoke without
        // `--exact` so the refusal guard is exercised in a shared-mode argv.
        let mut child =
            std::process::Command::new(std::env::current_exe().expect("test executable"));
        child.args([
            "cook_watchdog_dump::tests::terminate_cook_descendants_refuses_shared_test_process",
            "--nocapture",
        ]);
        let output = crate::core::command_output_with_timeout(
            &mut child,
            "terminate_cook_descendants_refuses_shared_test_process",
        )
        .expect("spawn shared-mode refusal check");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "shared-mode refusal check failed (status={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
    }
}

fn dump_dirs(logs: &std::path::Path) -> std::io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(logs)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && entry
                .file_name()
                .to_string_lossy()
                .starts_with("cook-stall-")
        {
            dirs.push(entry.path());
        }
    }
    dirs.sort_by_key(|p| std::cmp::Reverse(std::fs::metadata(p).and_then(|m| m.modified()).ok()));
    Ok(dirs)
}
fn reusable_dump(
    logs: &std::path::Path,
    generation: &str,
    fingerprint: &str,
) -> std::io::Result<Option<PathBuf>> {
    for dir in dump_dirs(logs)? {
        let same_generation = std::fs::read_to_string(dir.join("generation.txt"))
            .ok()
            .as_deref()
            == Some(generation);
        let same_dump = std::fs::read_to_string(dir.join("fingerprint.txt"))
            .ok()
            .as_deref()
            == Some(fingerprint);
        let recent = std::fs::metadata(&dir)?
            .modified()?
            .elapsed()
            .unwrap_or_default()
            < Duration::from_secs(600);
        if same_generation && (recent || same_dump) {
            return Ok(Some(dir));
        }
    }
    Ok(None)
}
fn prune_dumps(logs: &std::path::Path, keep: usize) -> std::io::Result<()> {
    for dir in dump_dirs(logs)?.into_iter().skip(keep) {
        crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&dir)?;
    }
    Ok(())
}
#[cfg(test)]
mod retention_tests {
    use super::*;
    #[test]
    fn dump_rate_limit_dedup_and_pruning() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        for n in 0..25 {
            let dir = tmp.path().join(format!("cook-stall-{n:03}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("generation.txt"), "generation").unwrap();
            std::fs::write(dir.join("fingerprint.txt"), "same").unwrap();
            let age = std::time::SystemTime::now() - Duration::from_secs(900 - n);
            kernal_api::fs::set_file_mtime(&dir, kernal_api::fs::FileTime::from_system_time(age))
                .unwrap();
        }
        assert!(reusable_dump(tmp.path(), "generation", "changed")
            .unwrap()
            .is_none());
        assert!(reusable_dump(tmp.path(), "generation", "same")
            .unwrap()
            .is_some());
        let newest = tmp.path().join("cook-stall-024");
        kernal_api::fs::set_file_mtime(&newest, kernal_api::fs::FileTime::now()).unwrap();
        assert!(reusable_dump(tmp.path(), "generation", "changed")
            .unwrap()
            .is_some());
        assert!(reusable_dump(tmp.path(), "new-generation", "same")
            .unwrap()
            .is_none());
        prune_dumps(tmp.path(), 20).unwrap();
        assert_eq!(dump_dirs(tmp.path()).unwrap().len(), 20);
        for n in 0..5 {
            assert!(!tmp.path().join(format!("cook-stall-{n:03}")).exists());
        }
        for n in 5..25 {
            assert!(tmp.path().join(format!("cook-stall-{n:03}")).exists());
        }
    }

    #[test]
    fn list_warn_and_ack_stall_dumps_round_trip() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        assert!(list_stall_dumps(&paths).is_empty());
        assert!(unacked_dump_warning(&paths).is_none());

        let older = paths.cache.join("logs").join("cook-stall-20260101T000000Z");
        let newer = paths.cache.join("logs").join("cook-stall-20260102T000000Z");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::create_dir_all(&newer).unwrap();

        let listed = list_stall_dumps(&paths);
        assert_eq!(listed, vec![newer.clone(), older.clone()]);
        let warning = unacked_dump_warning(&paths).expect("unacked dump warning");
        assert!(
            warning.contains("cook-stall-20260102T000000Z"),
            "warning should point to newest dump: {warning}"
        );
        assert!(warning.contains("soldr dumps ack"));

        assert_eq!(ack_stall_dumps(&paths).unwrap(), 2);
        assert!(unacked_dump_warning(&paths).is_none());
        assert_eq!(ack_stall_dumps(&paths).unwrap(), 0);
    }
}

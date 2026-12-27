//! Linux detached spawn and exec mechanics.

use std::io;
use std::process::{Child, Command, ExitStatus};

/// Spawn `command` in its own process group so a tree kill can target the
/// whole group. (Full session detachment for the daemon is handled by
/// `running-process`, which owns process creation.)
pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
    // soldr#3098: spawns share, staged writes exclude.
    let _spawn = crate::platform::process::spawn_exclusion::spawn_shared();
    command.spawn()
}

/// Test seam for soldr#3098: spawn `command` but hold the child between
/// fork and exec for `hold`, so any descriptor it inherited from this
/// process stays open that long. With `spawn_guard` it takes the shared
/// spawn guard like every other funnel, so a staged write in progress makes
/// this block first; without it, it models a spawner outside soldr's lock
/// (soldr#3350).
pub fn spawn_holding_fork_window(
    command: &mut Command,
    hold: std::time::Duration,
    spawn_guard: bool,
) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure only sleeps, which is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            std::thread::sleep(hold);
            Ok(())
        });
    }
    let _spawn = spawn_guard.then(crate::platform::process::spawn_exclusion::spawn_shared);
    command.spawn()
}

/// Map an optional log file onto the running-process daemon stdio type.
pub fn daemon_stdio(log: Option<&std::fs::File>) -> running_process::DaemonStdio<'_> {
    let Some(log) = log else {
        return running_process::DaemonStdio::default();
    };
    running_process::DaemonStdio {
        stdout: running_process::DaemonStdioSource::File(log),
        stderr: running_process::DaemonStdioSource::File(log),
    }
}

/// Replace the current process image with `command` (exec). On success this
/// never returns; on failure it returns the exec error.
pub fn exec_or_status(command: &mut Command) -> io::Result<ExitStatus> {
    use std::os::unix::process::CommandExt;
    Err(command.exec())
}

/// Build the command that launches a shared daemon `binary` (soldr#4012).
///
/// A shared daemon serves every session on the host, but a plain spawn leaves
/// it in the cgroup of whichever session happened to start it, so that one
/// session's `memory.max` caps everyone's compiles. When `own_scope` is set,
/// this process sits under a finite memory limit, and a user systemd manager
/// answers, the daemon is started through `systemd-run --user --scope`: the
/// scope is registered for `systemd-run`'s own PID, which then execs the
/// daemon, so the PID and the parent (the reaping broker) are unchanged.
/// Otherwise the daemon is spawned directly, exactly as before.
pub fn daemon_command(binary: &std::path::Path, unit: &str, own_scope: bool) -> Command {
    use crate::platform::ops::PlatformManifest as _;

    let wrapper = own_scope
        .then(crate::platform::host::resources::HostResourceSnapshot::capture)
        .filter(|snapshot| snapshot.cgroup_limit_bytes.is_some())
        .and_then(|_| user_scope_launcher());
    let Some(systemd_run) = wrapper else {
        return Command::new(binary);
    };
    let manifest = SystemdRunManifest {
        binary: systemd_run,
    };
    let scope_unit = SystemdScopeUnit::from_label(unit);
    let plan = manifest.render(SystemdRunRequest::LaunchDaemon {
        daemon_binary: binary,
        unit: &scope_unit,
    });
    plan.to_command()
}

/// Validated, unique systemd unit name (`[A-Za-z0-9:_.\-]`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct SystemdScopeUnit(String);

impl SystemdScopeUnit {
    fn from_label(unit: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let safe: String = unit
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        Self(format!(
            "soldr-daemon-{safe}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

enum SystemdRunRequest<'a> {
    ProbeUserManager,
    LaunchDaemon {
        daemon_binary: &'a std::path::Path,
        unit: &'a SystemdScopeUnit,
    },
}

struct SystemdRunManifest {
    binary: std::path::PathBuf,
}

impl crate::platform::ops::PlatformManifest for SystemdRunManifest {
    type Request<'a> = SystemdRunRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> crate::platform::ops::InvocationPlan {
        use crate::bootstrap_env::EnvKey;
        use crate::platform::ops::{
            EnvPolicy, EnvVarName, EnvVarValue, InvocationPlan, PrivilegeClass, StreamPolicy,
        };
        use std::ffi::OsString;

        match request {
            SystemdRunRequest::ProbeUserManager => InvocationPlan::new(
                self.binary.as_os_str().to_owned(),
                vec![
                    OsString::from("--user"),
                    OsString::from("--scope"),
                    OsString::from("--quiet"),
                    OsString::from("--collect"),
                    OsString::from("--"),
                    OsString::from("true"),
                ],
                std::time::Duration::from_secs(10),
                StreamPolicy::Inherit,
                PrivilegeClass::ReadOnlyProbe,
                "systemd-run user manager scope probe",
            ),
            SystemdRunRequest::LaunchDaemon {
                daemon_binary,
                unit,
            } => {
                let mut bus_env = Vec::new();
                for key in [EnvKey::XdgRuntimeDir, EnvKey::DbusSessionBusAddress] {
                    if let (Ok(name), Some(value)) = (EnvVarName::parse(key.name()), key.get_os()) {
                        bus_env.push((name, EnvVarValue::plain(value)));
                    }
                }
                let env_policy = if bus_env.is_empty() {
                    EnvPolicy::Inherit
                } else {
                    EnvPolicy::InheritWith(bus_env)
                };
                InvocationPlan::new(
                    self.binary.as_os_str().to_owned(),
                    vec![
                        OsString::from("--user"),
                        OsString::from("--scope"),
                        OsString::from("--quiet"),
                        OsString::from("--collect"),
                        OsString::from("--slice=app.slice"),
                        OsString::from(format!("--unit={}", unit.as_str())),
                        OsString::from("--"),
                        daemon_binary.as_os_str().to_owned(),
                    ],
                    crate::platform::wait::LONG_CHILD,
                    StreamPolicy::Inherit,
                    PrivilegeClass::LocalMutation,
                    "systemd-run shared daemon scope launch",
                )
                .with_env_policy(env_policy)
            }
        }
    }
}

/// `systemd-run`, resolved once, only when a throwaway user scope can
/// actually be created here (no user manager in containers or CI images).
fn user_scope_launcher() -> Option<std::path::PathBuf> {
    use crate::platform::ops::{CommandRunner as _, PlatformManifest as _, SystemRunner};

    static LAUNCHER: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    LAUNCHER
        .get_or_init(|| {
            let path = crate::bootstrap_env::EnvKey::Path.get_os()?;
            let candidate = std::env::split_paths(&path)
                .map(|dir| dir.join("systemd-run"))
                .find(|candidate| candidate.is_file())?;
            let manifest = SystemdRunManifest {
                binary: candidate.clone(),
            };
            let plan = manifest.render(SystemdRunRequest::ProbeUserManager);
            let output = SystemRunner::new().execute(&plan).ok()?;
            output.success().then_some(candidate)
        })
        .clone()
}

#[cfg(test)]
mod daemon_scope_tests {
    use super::*;
    use crate::platform::ops::{PlatformManifest as _, PrivilegeClass};

    #[test]
    fn opting_out_spawns_the_daemon_directly() {
        let command = daemon_command(std::path::Path::new("/opt/soldr-daemon"), "route", false);
        assert_eq!(command.get_program(), "/opt/soldr-daemon");
        assert_eq!(command.get_args().count(), 0);
    }

    #[test]
    fn scope_manifest_execs_the_daemon_in_a_fresh_user_scope() {
        let manifest = SystemdRunManifest {
            binary: std::path::PathBuf::from("/usr/bin/systemd-run"),
        };
        let unit = SystemdScopeUnit::from_label("soldr v0.9/abc");
        let plan = manifest.render(SystemdRunRequest::LaunchDaemon {
            daemon_binary: std::path::Path::new("/opt/dir with space/soldr-daemon"),
            unit: &unit,
        });
        assert_eq!(plan.program(), "/usr/bin/systemd-run");
        assert_eq!(plan.privilege(), PrivilegeClass::LocalMutation);
        let args: Vec<String> = plan
            .args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[..5],
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--slice=app.slice"
            ]
        );
        assert!(
            args[5].starts_with("--unit=soldr-daemon-soldr-v0.9-abc-"),
            "{}",
            args[5]
        );
        assert_eq!(&args[6..], ["--", "/opt/dir with space/soldr-daemon"]);
    }

    #[test]
    fn scope_probe_manifest_is_read_only_and_bounded() {
        let manifest = SystemdRunManifest {
            binary: std::path::PathBuf::from("/usr/bin/systemd-run"),
        };
        let plan = manifest.render(SystemdRunRequest::ProbeUserManager);
        assert_eq!(plan.privilege(), PrivilegeClass::ReadOnlyProbe);
        assert_eq!(plan.deadline(), std::time::Duration::from_secs(10));
        let args: Vec<&str> = plan.args().iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            ["--user", "--scope", "--quiet", "--collect", "--", "true"]
        );
    }

    #[test]
    fn unit_names_are_unique_and_systemd_legal() {
        let first = SystemdScopeUnit::from_label("a/b c");
        let second = SystemdScopeUnit::from_label("a/b c");
        assert_ne!(first, second);
        assert!(first
            .as_str()
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')));
    }
}

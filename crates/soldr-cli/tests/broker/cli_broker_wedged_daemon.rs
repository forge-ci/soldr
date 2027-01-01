//! A daemon that is alive, holds the root and answers control, but accepts no
//! compiles. Every compile on the root used to fail until someone signalled it
//! by hand: the broker kept routing to it, a replacement broker could only
//! spawn successors that lost the root lock, and `soldr daemon stop` said
//! "not running".
//!
//! The state is produced by removing the two data sockets of a healthy daemon.
//! The incident produced it with `EMFILE` in both accept loops.

use crate::common;
use soldr_cli::core::CommandEnvExt as _;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// A daemon younger than this counts as still starting.
const PAST_STARTUP: Duration = Duration::from_secs(11);

struct Fixture {
    cache: PathBuf,
    home: PathBuf,
    _guard: common::BrokerHomeGuard,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let cache = common::unique_temp_dir(&format!("{label}-cache"));
        let home = common::unique_temp_dir(&format!("{label}-home"));
        let guard = common::BrokerHomeGuard::new(&cache, &home);
        Self {
            cache,
            home,
            _guard: guard,
        }
    }

    fn command(&self) -> Command {
        let mut command = common::isolated_soldr_command();
        command
            .env_key(soldr_cli::core::EnvKey::Home, &self.home)
            .env_key(soldr_cli::core::EnvKey::Userprofile, &self.home)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &self.cache)
            .current_dir(&self.home)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command()
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("run soldr {args:?}: {error}"))
    }

    fn succeed(&self, args: &[&str]) -> String {
        let output = self.run(args);
        let text = text(&output);
        assert!(output.status.success(), "soldr {args:?} failed:\n{text}");
        text
    }

    fn daemon_pid(&self) -> u32 {
        let output = self.succeed(&["daemon", "status", "--json"]);
        let json: serde_json::Value = output
            .lines()
            .find_map(|line| serde_json::from_str(line).ok())
            .unwrap_or_else(|| panic!("no JSON in daemon status:\n{output}"));
        json["pid"]
            .as_u64()
            .unwrap_or_else(|| panic!("no pid in daemon status:\n{output}")) as u32
    }

    /// Start a daemon, then take away both ways of giving it a compile.
    fn wedged_daemon(&self) -> u32 {
        self.succeed(&["daemon", "start"]);
        let pid = self.daemon_pid();
        std::thread::sleep(PAST_STARTUP);
        let mut removed = Vec::new();
        remove_data_sockets(&self.home, &mut removed);
        remove_data_sockets(&self.cache, &mut removed);
        assert_eq!(removed.len(), 2, "data sockets removed: {removed:?}");
        pid
    }

}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn remove_data_sockets(dir: &Path, removed: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_data_sockets(&path, removed);
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".session.sock") || name.ends_with(".handoff.sock") {
            std::fs::remove_file(&path).expect("remove data socket");
            removed.push(path);
        }
    }
}

/// Windows named pipes cannot be unlinked from outside their process.
fn unsupported_host() -> bool {
    matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    )
}

#[test]
fn daemon_stop_reaches_a_wedged_root_owner() {
    if unsupported_host() {
        return;
    }
    let fixture = Fixture::new("wedged-stop");
    let wedged = fixture.wedged_daemon();
    fixture.succeed(&["broker", "stop"]);

    let output = fixture.succeed(&["daemon", "stop"]);
    assert!(
        !output.contains("not running"),
        "`daemon stop` must stop the root's holder (pid {wedged}):\n{output}"
    );
    assert!(
        !soldr_platform::process::inspect::is_alive(wedged),
        "daemon {wedged} is still alive:\n{output}"
    );
}

/// The broker keeps the soft limit of whatever first started it and
/// its daemons inherit it. One started at 4096 left a daemon that ran out of
/// descriptors under load.
#[test]
fn broker_and_daemon_raise_an_inherited_low_open_file_limit() {
    use soldr_platform::process::open_files::{
        open_file_limits, process_open_file_soft_limit, set_open_file_soft_limit,
    };
    let Ok((soft, hard)) = open_file_limits() else {
        return;
    };
    const LOW: u64 = 1024;
    if hard <= LOW || process_open_file_soft_limit(std::process::id()).is_none() {
        return;
    }
    let fixture = Fixture::new("low-open-file-limit");
    // nextest runs each test in its own process; children inherit this.
    set_open_file_soft_limit(LOW).expect("lower the soft limit");
    fixture.succeed(&["daemon", "start"]);
    set_open_file_soft_limit(soft).expect("restore the soft limit");

    let daemon = fixture.succeed(&["daemon", "status"]);
    let broker = fixture.succeed(&["broker", "status"]);
    for (who, status) in [("daemon", &daemon), ("broker", &broker)] {
        let limit = status
            .lines()
            .find_map(|line| line.trim().strip_prefix("open-file limit: "))
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("{who} status shows no open-file limit:\n{status}"));
        assert!(limit > LOW, "{who} kept the inherited limit:\n{status}");
    }
}

//! A real broker and daemon must return to their starting socket count once
//! their clients are gone.
//!
//! Every route probe (the one before a build, or `soldr daemon start`) hangs up
//! right after the broker has answered. The broker relayed that close with a
//! call that does nothing on local sockets, so each probe left two sockets in
//! the broker and one in the daemon for good. After some hours the daemon ran
//! out of descriptors and every build on the host failed.

use crate::common;
use soldr_cli::core::CommandEnvExt as _;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Sends every connection through the relay instead of handing it to the
/// daemon. Read by debug builds of the broker only.
const DISABLE_HANDOFF: &str = "SOLDR_TEST_BROKER_DISABLE_HANDOFF";
const CLIENTS: usize = 12;

struct Fixture {
    cache: PathBuf,
    home: PathBuf,
    relay_everything: bool,
    _guard: common::BrokerHomeGuard,
}

impl Fixture {
    fn new(label: &str, relay_everything: bool) -> Self {
        let cache = common::unique_temp_dir(&format!("{label}-cache"));
        let home = common::unique_temp_dir(&format!("{label}-home"));
        let guard = common::BrokerHomeGuard::new(&cache, &home);
        Self {
            cache,
            home,
            relay_everything,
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
        if self.relay_everything {
            command.env(DISABLE_HANDOFF, "1");
        }
        command
    }

    fn succeed(&self, args: &[&str]) -> String {
        let output = self
            .command()
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("run soldr {args:?}: {error}"));
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "soldr {args:?} failed:\n{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    }

    fn pid(&self, who: &str, key: &str) -> u32 {
        let output = self.succeed(&[who, "status", "--json"]);
        let json: serde_json::Value = output
            .lines()
            .find_map(|line| serde_json::from_str(line).ok())
            .or_else(|| serde_json::from_str(&output).ok())
            .unwrap_or_else(|| panic!("no JSON in {who} status:\n{output}"));
        let pid = json[key].as_u64();
        pid.unwrap_or_else(|| panic!("no {key} in {who} status:\n{output}")) as u32
    }
}

/// The broker and the daemon, with the sockets each held before the clients.
struct Watched {
    processes: [(&'static str, u32); 2],
    before: [usize; 2],
}

impl Watched {
    fn start(fixture: &Fixture) -> Self {
        // The first start launches both; the second warms what a probe keeps.
        fixture.succeed(&["daemon", "start"]);
        fixture.succeed(&["daemon", "start"]);
        let processes = [
            ("broker", fixture.pid("broker", "broker_pid")),
            ("daemon", fixture.pid("daemon", "pid")),
        ];
        std::thread::sleep(Duration::from_secs(1));
        let before = processes.map(|(_, pid)| sockets(pid));
        Self { processes, before }
    }

    /// Closing is asynchronous, so allow it some time, far below a leak's life.
    fn assert_released(&self, clients: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let now = self.processes.map(|(_, pid)| sockets(pid));
            if now
                .iter()
                .zip(self.before)
                .all(|(now, before)| *now <= before)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "HANDLE LEAK DETECTED!!! {CLIENTS} {clients}: {:?} held {:?} before and {now:?} after",
                self.processes,
                self.before
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn sockets(pid: u32) -> usize {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap_or_else(|error| panic!("process {pid} must still run: {error}"))
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter(|target| target.to_string_lossy().starts_with("socket:"))
        .count()
}

/// The tests count sockets through `/proc`.
fn unsupported_host() -> bool {
    !Path::new("/proc/self/fd").exists()
}

#[test]
fn route_probes_leave_no_sockets_behind() {
    if unsupported_host() {
        return;
    }
    let fixture = Fixture::new("leak-probe", false);
    let watched = Watched::start(&fixture);
    for _ in 0..CLIENTS {
        fixture.succeed(&["daemon", "start"]);
    }
    watched.assert_released("route probes");
}

#[test]
fn killed_relayed_compile_clients_leave_no_sockets_behind() {
    kill_compile_clients("leak-relayed", true);
}

#[test]
fn killed_handed_off_compile_clients_leave_no_sockets_behind() {
    kill_compile_clients("leak-handed", false);
}

/// Kill clients half way through compiles that would run for another minute.
/// The daemon must drop each socket then, not when the compile would have
/// ended, or the leak check would report a normal kill.
fn kill_compile_clients(label: &str, relay_everything: bool) {
    if unsupported_host() {
        return;
    }
    let fixture = Fixture::new(label, relay_everything);
    let started = fixture.home.join("started");
    std::fs::create_dir_all(&started).expect("marker directory");
    let fake = fixture.home.join("fake");
    std::fs::create_dir_all(&fake).expect("fake toolchain directory");
    let rustc = fake.join("rustc");
    let real = common::rustup_which("rustc");
    std::fs::write(
        &rustc,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n  *soldr_slow_crate*) : > '{}'/$$; exec sleep 60 ;;\nesac\n\
             exec '{}' \"$@\"\n",
            started.display(),
            real
        ),
    )
    .expect("write fake rustc");
    soldr_platform::fs::permissions::make_executable(&rustc).expect("make it executable");
    let watched = Watched::start(&fixture);

    for index in 0..CLIENTS {
        let source = format!("a{index}.rs");
        std::fs::write(
            fixture.home.join(&source),
            format!("pub fn a{index}() {{}}\n"),
        )
        .expect("write source");
        let mut compile = fixture.command();
        compile.arg(&rustc).args([
            "--crate-name",
            &format!("soldr_slow_crate_{index}"),
            "--crate-type",
            "lib",
            &source,
        ]);
        let mut compile =
            common::tracked_child::spawn_tracked(&mut compile).expect("spawn compile");
        let deadline = Instant::now() + Duration::from_secs(60);
        while std::fs::read_dir(&started).expect("markers").count() <= index {
            assert!(Instant::now() < deadline, "compile {index} never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        compile.kill_now();
    }
    watched.assert_released("killed compile clients");
}

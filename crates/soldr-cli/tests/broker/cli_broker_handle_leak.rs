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

const CLIENTS: usize = 12;

struct Fixture {
    cache: PathBuf,
    home: PathBuf,
    relay_everything: bool,
    /// Sweep every 200 ms under a limit of `LOW_LIMIT`, so that a leak ends the
    /// daemon within the test.
    quick_to_exit: bool,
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
            quick_to_exit: false,
            _guard: guard,
        }
    }

    fn command(&self) -> Command {
        self.configure(common::isolated_soldr_command())
    }

    fn configure(&self, mut command: Command) -> Command {
        command
            .env_key(soldr_cli::core::EnvKey::Home, &self.home)
            .env_key(soldr_cli::core::EnvKey::Userprofile, &self.home)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &self.cache)
            .current_dir(&self.home)
            .stdin(Stdio::null());
        if self.relay_everything {
            // Debug builds of the broker only: relay instead of handing the
            // connection over to the daemon.
            command.env_key(soldr_cli::core::EnvKey::SoldrTestBrokerDisableHandoff, "1");
        }
        if self.quick_to_exit {
            command.env_key(soldr_cli::core::EnvKey::SoldrTestHandleLeakSweepMs, "200");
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

    fn status(&self, who: &str) -> serde_json::Value {
        let output = self.succeed(&[who, "status", "--json"]);
        output
            .lines()
            .find_map(|line| serde_json::from_str(line).ok())
            .or_else(|| serde_json::from_str(&output).ok())
            .unwrap_or_else(|| panic!("no JSON in {who} status:\n{output}"))
    }

    fn pid(&self, who: &str, key: &str) -> u32 {
        let json = self.status(who);
        let pid = json[key].as_u64();
        pid.unwrap_or_else(|| panic!("no {key} in {who} status:\n{json}")) as u32
    }

    /// Start both services with this hard limit, which they cannot raise.
    fn start_under_limit(&self, limit: u64) {
        let mut shell = Command::new("sh");
        common::scrub_outer_soldr_env(&mut shell);
        let output = self
            .configure(shell)
            .args([
                "-c",
                &format!("ulimit -n {limit} && exec \"$0\" daemon start"),
            ])
            .arg(common::soldr_bin())
            .output()
            .expect("run soldr daemon start");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// `soldr broker leaks`: its exit status and all it printed.
    fn leaks(&self, grace_secs: &str) -> (Option<i32>, String) {
        let output = self
            .command()
            .args(["broker", "leaks", "--grace-secs", grace_secs])
            .output()
            .expect("run soldr broker leaks");
        let text =
            [output.stdout, output.stderr].map(|text| String::from_utf8_lossy(&text).into_owned());
        (output.status.code(), text.concat())
    }

    fn assert_no_leaks(&self) {
        let (code, text) = self.leaks("10");
        assert_eq!(code, Some(0), "{text}");
        for service in ["soldr broker pid", "soldr-daemon pid"] {
            assert!(text.contains(service), "{service} was not checked:\n{text}");
        }
    }

    /// Connect to the daemon's session endpoint and never send a request, as a
    /// broker does that leaked its side of a relay.
    fn idle_sessions(&self, count: usize) -> Vec<impl Sized> {
        let broker = self.status("broker");
        let endpoint = broker["backends"][0]["backend_pipe"]
            .as_str()
            .unwrap_or_else(|| panic!("no daemon route in broker status:\n{broker}"));
        let budget = Duration::from_secs(10);
        (0..count)
            .map(|_| {
                soldr_platform::ipc::connect::connect_unix(Path::new(endpoint), budget, budget)
                    .expect("connect to the daemon")
            })
            .collect()
    }

    /// Put a `rustc` in place that runs `script` for the crates named
    /// `soldr_slow_*` and is the real one otherwise.
    fn slow_rustc(&self, script: &str) -> PathBuf {
        let directory = self.home.join("fake");
        std::fs::create_dir_all(&directory).expect("fake toolchain directory");
        let rustc = directory.join("rustc");
        let real = common::rustup_which("rustc");
        std::fs::write(
            &rustc,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n  *soldr_slow_crate*) {script} ;;\nesac\nexec '{real}' \"$@\"\n"
            ),
        )
        .expect("write fake rustc");
        soldr_platform::fs::permissions::make_executable(&rustc).expect("make it executable");
        rustc
    }

    fn slow_compile(&self, rustc: &Path, index: usize) -> Command {
        let source = format!("a{index}.rs");
        std::fs::write(self.home.join(&source), format!("pub fn a{index}() {{}}\n"))
            .expect("write source");
        let mut compile = self.command();
        compile.arg(rustc).args([
            "--crate-name",
            &format!("soldr_slow_crate_{index}"),
            "--crate-type",
            "lib",
            &source,
        ]);
        compile
    }
}

fn wait_until(what: &str, seconds: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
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
    fixture.assert_no_leaks();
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
    let rustc = fixture.slow_rustc(&format!(": > '{}'/$$; exec sleep 60", started.display()));
    let watched = Watched::start(&fixture);

    for index in 0..CLIENTS {
        let mut compile =
            common::tracked_child::spawn_tracked(&mut fixture.slow_compile(&rustc, index))
                .expect("spawn compile");
        wait_until("the start of a compile", 60, || {
            std::fs::read_dir(&started).expect("markers").count() > index
        });
        compile.kill_now();
    }
    watched.assert_released("killed compile clients");
    fixture.assert_no_leaks();
}

/// The broker holds the other end, so the kernel calls these sockets healthy.
#[test]
fn a_daemon_session_without_a_request_is_reported_as_a_leak() {
    if unsupported_host() {
        return;
    }
    let fixture = Fixture::new("leak-idle", false);
    Watched::start(&fixture);
    let idle = fixture.idle_sessions(3);
    let (code, text) = fixture.leaks("2");
    assert_eq!(code, Some(72), "{text}");
    let daemon = format!(
        "HANDLE LEAK DETECTED!!! soldr-daemon pid {}: 3 handles",
        fixture.pid("daemon", "pid")
    );
    assert!(text.contains(&daemon), "{text}");
    assert!(!text.contains("DETECTED!!! soldr broker"), "{text}");
    drop(idle);
    fixture.assert_no_leaks();
}

/// The point of the check: an agent that only runs `status`, once, is told.
#[test]
fn one_status_query_names_a_leak_and_reads_ok_without_one() {
    if unsupported_host() {
        return;
    }
    let mut fixture = Fixture::new("leak-status", true);
    fixture.quick_to_exit = true;
    for _ in 0..CLIENTS {
        fixture.succeed(&["daemon", "start"]);
    }
    for service in ["broker", "daemon"] {
        let verdict = || fixture.status(service)["resources"]["verdict"].clone();
        let deadline = Instant::now() + Duration::from_secs(20);
        while verdict() != "ok" && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        let text = fixture.succeed(&[service, "status"]);
        println!("{service} after {CLIENTS} clients hung up:\n{text}");
        assert!(text.contains("resources: OK"), "{service}:\n{text}");
    }

    let idle = fixture.idle_sessions(3);
    std::thread::sleep(Duration::from_secs(2));
    let status = fixture.status("daemon");
    let text = fixture.succeed(&["daemon", "status"]);
    println!("daemon with 3 leaked sessions:\n{text}");
    let resources = &status["resources"];
    assert_eq!(resources["verdict"], "leaking", "{status}");
    assert_eq!(resources["leaked_waiting_connections"], 3, "{status}");
    assert!(
        text.contains("resources: LEAKING - 3 connections got no request"),
        "{text}"
    );
    assert!(text.contains("next: soldr broker leaks"), "{text}");
    drop(idle);
    wait_until("a clean verdict", 20, || {
        fixture.status("daemon")["resources"]["leaked_waiting_connections"] == 0
    });
}

/// Far above what the services need, and low enough to leak a quarter of it.
const LOW_LIMIT: u64 = 1024;

#[test]
fn a_daemon_that_exits_for_its_leaks_costs_a_silent_compile_one_retry() {
    exit_during_compile("leak-exit-silent", false);
}

#[test]
fn a_daemon_that_exits_for_its_leaks_is_named_when_a_compile_cannot_retry() {
    exit_during_compile("leak-exit-loud", true);
}

/// Make the daemon leak a quarter of its limit while a compile runs. A compile
/// that has printed something cannot be retried, or it would print it twice.
fn exit_during_compile(label: &str, prints_first: bool) {
    if unsupported_host() {
        return;
    }
    let mut fixture = Fixture::new(label, false);
    fixture.quick_to_exit = true;
    let (started, finish) = (fixture.home.join("started"), fixture.home.join("finish"));
    let rustc = fixture.slow_rustc(&format!(
        "{}: > '{}'; n=0; while [ ! -e '{}' ] && [ $n -lt 900 ]; do n=$((n+1)); sleep 0.1; done",
        if prints_first {
            "echo warning-from-rustc >&2; "
        } else {
            ""
        },
        started.display(),
        finish.display()
    ));
    fixture.start_under_limit(LOW_LIMIT);
    let daemon = fixture.pid("daemon", "pid");

    let compile = common::tracked_child::spawn_tracked(&mut fixture.slow_compile(&rustc, 0))
        .expect("spawn compile");
    wait_until("the start of the compile", 60, || started.exists());
    let _leaked = fixture.idle_sessions(LOW_LIMIT as usize / 4);
    wait_until("the exit of the daemon", 60, || {
        !soldr_platform::process::inspect::is_alive(daemon)
    });
    std::fs::write(&finish, "").expect("let rustc finish");

    let output = compile.wait_bounded(Duration::from_secs(60)).into_output();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if prints_first {
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains("HANDLE LEAK DETECTED!!!"), "{stderr}");
    } else {
        assert!(output.status.success(), "{stderr}");
        assert!(stderr.contains("retrying once"), "{stderr}");
    }

    // The next build gets a new daemon, which names the exit of the old one.
    let next = fixture.slow_compile(&rustc, 1).output().expect("compile");
    assert!(
        next.status.success(),
        "{}",
        String::from_utf8_lossy(&next.stderr)
    );
    let status = fixture.status("daemon");
    assert_ne!(status["pid"].as_u64(), Some(u64::from(daemon)));
    assert_eq!(status["previous_exit"]["exit_code"], 72, "{status}");
    fixture.assert_no_leaks();
}

//! soldr#5310 with real processes: a daemon starting while a command holds the
//! root waits, takes over, and is not overtaken or blocked.

use prost::Message as _;
use soldr_cli::core::{CommandEnvExt as _, SoldrPaths};
use soldr_cli::daemon::lifecycle::{OfflineRootGuard, RootOwnershipGuard};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Barrier;
use std::time::{Duration, Instant};

use crate::common;
use crate::common::tracked_child::{spawn_tracked, TrackedChild};

/// A hang guard only; every step below is released by the event it waits for.
const HANG_BUDGET: Duration = Duration::from_secs(90);

/// Present in the working directory of a holder process this suite spawned.
const HOLD_REQUEST: &str = "hold-root-request";

struct Fixture {
    temp: kernal_api::fs::TemporaryDirectory,
}

impl Fixture {
    fn new() -> Self {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        for dir in ["root", "home"] {
            std::fs::create_dir_all(temp.path().join(dir)).expect("fixture dir");
        }
        Self { temp }
    }

    fn root(&self) -> PathBuf {
        self.temp.path().join("root")
    }

    fn home(&self) -> PathBuf {
        self.temp.path().join("home")
    }

    fn paths(&self) -> SoldrPaths {
        SoldrPaths::with_root(self.root())
    }
}

fn daemon_bin() -> PathBuf {
    common::soldr_daemon_bin()
}

fn spawn_daemon(fixture: &Fixture) -> TrackedChild {
    let root = fixture.root();
    let mut command = common::isolated_daemon::isolated_daemon_command(&daemon_bin(), &root);
    command
        .args(["--foreground", "--idle-timeout-secs", "120"])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &root)
        .env_key(soldr_cli::core::EnvKey::Home, fixture.home())
        .env_key(soldr_cli::core::EnvKey::Userprofile, fixture.home())
        .env_remove_key(soldr_cli::core::EnvKey::RustcWrapper)
        .stdin(Stdio::null());
    spawn_tracked(&mut command).expect("spawn soldr-daemon")
}

fn await_line(child: &mut TrackedChild, needle: &str) {
    assert!(
        child.wait_for_stderr(needle, Instant::now() + HANG_BUDGET),
        "no {needle:?} on stderr"
    );
}

/// The daemon is ready and is the one serving the root; then stop it.
fn assert_serving_then_stop(fixture: &Fixture, mut daemon: TrackedChild) {
    await_line(&mut daemon, "bringup phase=ready");
    let sock =
        common::isolated_daemon::isolated_daemon_control_endpoint(&daemon_bin(), &fixture.root());
    let status = soldr_cli::daemon::client::status(&sock).expect("status");
    assert_eq!(status.pid, daemon.pid());
    soldr_cli::daemon::client::shutdown(&sock).expect("shutdown");
    let exit = daemon.wait_bounded(HANG_BUDGET);
    assert!(!exit.timed_out, "{}", exit.disposition());
}

/// A state database that nobody else can open until this is dropped, which is
/// what a stalled disk looks like to the daemon.
fn lock_database(path: PathBuf) -> rusqlite::Connection {
    let holder = soldr_cli::cache_lib::sqlite_open::open_read_write(&path, Duration::ZERO)
        .expect("create database");
    holder
        .execute_batch("BEGIN EXCLUSIVE")
        .expect("lock database");
    holder
}

/// soldr#6053: the broker probes the SESSION endpoint as soon as the route
/// claim exists. Opening the state databases once took 37 s on a busy disk, so
/// every probe timed out and the broker refused a healthy daemon.
#[test]
fn a_daemon_answers_before_its_state_databases_open() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let builds = lock_database(soldr_cli::cache_lib::builds_db_path(&paths));
    let events = lock_database(soldr_cli::cache_lib::events_db_path(&paths));
    let cook = lock_database(soldr_cli::cache_lib::cook_db_path(&paths));

    let mut daemon = spawn_daemon(&fixture);
    await_line(&mut daemon, "bringup phase=endpoint_servers");
    assert!(
        !daemon.wait_for_stderr("bringup phase=state_store", Instant::now()),
        "the daemon waited for its databases before it answered"
    );

    drop((builds, events, cook));
    await_line(&mut daemon, "bringup phase=state_store");
    assert_serving_then_stop(&fixture, daemon);
}

/// What a recycled PID leaves behind: a claim naming a running process.
fn write_live_claim(paths: &SoldrPaths) {
    let claim = soldr_cli::daemon::backend_handle_adoption::current_daemon_process(paths, Some(30))
        .expect("claim");
    let dir = paths
        .cache
        .join("soldr-daemon")
        .join("generations")
        .join("soldr-daemon-stale");
    std::fs::create_dir_all(&dir).expect("generation dir");
    std::fs::write(
        dir.join("broker-route-claim.pb"),
        claim.to_proto().encode_to_vec(),
    )
    .expect("write claim");
}

/// This test binary, run as a command that takes the root and keeps it until
/// killed. Returns it with its answer: `true` when it got the root.
fn spawn_holder(fixture: &Fixture) -> (TrackedChild, bool) {
    let root = fixture.root();
    std::fs::write(root.join(HOLD_REQUEST), b"").expect("request");
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([
            "cli_daemon_offline_holder::hold_root_for_parent",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .current_dir(&root)
        .stdin(Stdio::piped());
    let mut child = spawn_tracked(&mut command).expect("spawn holder");
    assert!(
        child.wait_for_stdout("root-answer=", Instant::now() + HANG_BUDGET),
        "holder never answered"
    );
    let held = child.wait_for_stdout("root-answer=held", Instant::now());
    (child, held)
}

#[test]
#[ignore = "helper process: does nothing unless a sibling test asks"]
fn hold_root_for_parent() {
    if !Path::new(HOLD_REQUEST).exists() {
        return;
    }
    let paths = SoldrPaths::with_root(std::env::current_dir().expect("cwd"));
    let guard = OfflineRootGuard::try_acquire(&paths).expect("acquire");
    let answer = if guard.is_some() { "held" } else { "refused" };
    println!("\nroot-answer={answer}");
    // Until the parent kills this process, or goes away itself.
    let _ = std::io::stdin().read_line(&mut String::new());
}

#[test]
fn a_daemon_waits_for_a_command_and_takes_over() {
    let fixture = Fixture::new();
    let _broker = common::BrokerHomeGuard::new(&fixture.root(), &fixture.home());
    write_live_claim(&fixture.paths());
    let command = OfflineRootGuard::try_acquire(&fixture.paths())
        .expect("acquire")
        .expect("free root");

    let mut daemon = spawn_daemon(&fixture);
    await_line(&mut daemon, "waiting up to");
    drop(command);

    assert_serving_then_stop(&fixture, daemon);
}

#[test]
fn a_command_arriving_while_a_daemon_waits_stands_back() {
    if soldr_platform::host::facts::os() != soldr_platform::host::facts::HostOs::Linux {
        return; // Needs SIGSTOP to hold the daemon inside its wait.
    }
    let fixture = Fixture::new();
    let _broker = common::BrokerHomeGuard::new(&fixture.root(), &fixture.home());
    let paths = fixture.paths();
    let first = OfflineRootGuard::try_acquire(&paths)
        .expect("acquire")
        .expect("free root");
    let mut daemon = spawn_daemon(&fixture);
    await_line(&mut daemon, "waiting up to");

    signal(daemon.pid(), "-STOP");
    drop(first);
    let second = OfflineRootGuard::try_acquire(&paths).expect("acquire");
    let root_was_free = RootOwnershipGuard::try_acquire(&paths)
        .expect("probe")
        .is_some();
    signal(daemon.pid(), "-CONT");
    assert!(second.is_none(), "a newcomer overtook the waiting daemon");
    assert!(root_was_free, "the refusal must be the daemon's doing");

    assert_serving_then_stop(&fixture, daemon);
}

fn signal(pid: u32, name: &str) {
    let status = Command::new("kill")
        .args([name, &pid.to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "kill {name} {pid}: {status}");
}

#[test]
fn a_killed_command_leaves_no_block() {
    let fixture = Fixture::new();
    let _broker = common::BrokerHomeGuard::new(&fixture.root(), &fixture.home());
    let (mut holder, held) = spawn_holder(&fixture);
    assert!(held);
    let mut daemon = spawn_daemon(&fixture);
    await_line(&mut daemon, "waiting up to");

    holder.kill_now();

    assert_serving_then_stop(&fixture, daemon);
}

#[test]
fn two_commands_at_once_get_one_root_between_them() {
    let fixture = Fixture::new();
    let (mut first, first_held) = spawn_holder(&fixture);
    let (mut second, second_held) = spawn_holder(&fixture);
    assert!(first_held, "the first command takes a free root");
    assert!(!second_held, "the second is refused while the first holds");
    first.kill_now();
    second.kill_now();

    // And when they race: every racer keeps what it got until all have tried.
    const RACERS: usize = 8;
    let start = Barrier::new(RACERS);
    let tried = Barrier::new(RACERS);
    let paths = fixture.paths();
    let winners = std::thread::scope(|scope| {
        let racers: Vec<_> = (0..RACERS)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    let guard = OfflineRootGuard::try_acquire(&paths).expect("acquire");
                    tried.wait();
                    usize::from(guard.is_some())
                })
            })
            .collect();
        racers
            .into_iter()
            .map(|racer| racer.join().expect("racer"))
            .sum::<usize>()
    });
    assert_eq!(winners, 1);
}

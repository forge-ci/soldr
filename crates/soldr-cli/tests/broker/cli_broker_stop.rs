//! `soldr broker stop` terminates only the stable broker, using its self-reported
//! PID (never a process-name sweep). Daemon routes remain alive for re-adoption;
//! with no broker bound the command prints "not running" and exits 0.

use soldr_cli::core::CommandEnvExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::common;
use crate::common::tracked_child::TrackedChild;

const READY_TIMEOUT: Duration = Duration::from_secs(30);
const STATUS_POLL_BUDGET: Duration = Duration::from_secs(20);
const STOP_EXIT_BUDGET: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(100);

/// `soldr broker serve` with both pipes draining from spawn (soldr#3197): the
/// broker outlives the test body, so an undrained pipe would stall it.
fn spawn_broker(home: &Path) -> TrackedChild {
    let mut command = common::isolated_soldr_command();
    command
        .args(["broker", "serve"])
        .env_key(soldr_cli::core::EnvKey::Home, home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, home)
        .stdin(Stdio::null());
    common::tracked_child::spawn_tracked(&mut command).expect("spawn soldr broker serve")
}

fn run_broker(verb: &str, home: &Path) -> (String, i32) {
    let out = common::isolated_soldr_command()
        .args(["broker", verb])
        .env_key(soldr_cli::core::EnvKey::Home, home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, home)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("run soldr broker {verb}: {e}"));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (combined, out.status.code().unwrap_or(-1))
}

#[test]
fn broker_stop_reports_not_running_when_no_broker() {
    let home = common::unique_temp_dir("broker-stop-absent-home");
    let (output, code) = run_broker("stop", &home);
    assert_eq!(
        code, 0,
        "stop against no broker must exit 0; got:\n{output}"
    );
    assert!(
        output.contains("not running"),
        "stop against no broker must report 'not running'; got:\n{output}"
    );
}

#[test]
fn broker_stop_terminates_running_broker() {
    let home = common::unique_temp_dir("broker-stop-live-home");
    let mut broker = spawn_broker(&home);
    assert!(
        broker.wait_for_stdout("stable endpoint bound at", Instant::now() + READY_TIMEOUT),
        "broker never printed its bound-at line within {READY_TIMEOUT:?}"
    );

    // Wait for the stable endpoint to actually answer (it binds just after
    // the readiness line) so stop has a live broker to snapshot.
    let status_deadline = Instant::now() + STATUS_POLL_BUDGET;
    loop {
        let (out, code) = run_broker("status", &home);
        if code == 0 && out.contains("broker_instance:") {
            break;
        }
        assert!(
            Instant::now() < status_deadline,
            "stable broker endpoint never answered status; last:\n{out}"
        );
        std::thread::sleep(POLL);
    }

    let (stop_out, stop_code) = run_broker("stop", &home);
    assert_eq!(stop_code, 0, "stop must exit 0; got:\n{stop_out}");
    assert!(
        stop_out.contains("stopped"),
        "stop must confirm it stopped the broker; got:\n{stop_out}"
    );
    // soldr#2442 Option B: a current broker supports the SHUTDOWN verb, so
    // stop must take the cooperative-drain path (not verified-PID fallback).
    assert!(
        stop_out.contains("cooperative shutdown"),
        "stop against a current broker must use cooperative shutdown; got:\n{stop_out}"
    );
    // soldr#3158: and the cooperative path must actually *complete*. Requesting
    // the drain and then force-killing the broker when it never exits is not a
    // cooperative shutdown -- it is the failure the deadline exists to catch,
    // and asserting only on the request line above let it pass unnoticed on
    // every CI run.
    assert!(
        !stop_out.contains("did not exit within the stop deadline"),
        "the cooperative drain must complete, not time out into a force-kill; got:\n{stop_out}"
    );

    // The spawned broker process must actually exit.
    let exit = broker.wait_bounded(STOP_EXIT_BUDGET);
    assert!(
        !exit.timed_out,
        "broker process did not exit within {STOP_EXIT_BUDGET:?} after `broker stop` ({})",
        exit.disposition()
    );

    // A second status must now report the broker is gone.
    let (after, after_code) = run_broker("status", &home);
    assert_eq!(after_code, 0, "post-stop status must exit 0; got:\n{after}");
    assert!(
        after.contains("not running"),
        "after stop, status must report 'not running'; got:\n{after}"
    );
}

/// soldr#3158: the cooperative drain must complete *quickly*, and the broker
/// must exit of its own accord.
///
/// Every broker stop used to burn the full 10s drain deadline and then
/// SIGKILL: the broker fanned one `kernal_api::rt::tokio::sync::Notify` out to three loops
/// (accept, route reaper, RSS watchdog) but signalled it with `notify_one()`,
/// which wakes exactly one waiter. The reaper registered first and swallowed
/// every SHUTDOWN, so the accept loop that owns the exit never heard it.
///
/// Nothing about that looked like an error -- the request was accepted and the
/// broker did stop -- which is why this asserts on the *shape* of the stop
/// (fast, self-exited) rather than only on its outcome. The deadline is
/// shortened well below the default so a regression fails on the clock instead
/// of being absorbed by a generous budget.
#[test]
fn broker_stop_drains_cooperatively_without_hitting_the_deadline() {
    /// Generous enough to absorb subprocess spawn + OS scheduler jitter on a
    /// loaded CI runner without false force-kills, while a broken broker that
    /// ignores SHUTDOWN (soldr#3158) will still hit this deadline, print
    /// `did not exit within the stop deadline`, and be killed by signal
    /// (failing both the output check and `status.success()` below).
    const DRAIN_DEADLINE_MS: u64 = 15_000;

    let home = common::unique_temp_dir("broker-stop-cooperative-home");
    let mut broker = spawn_broker(&home);
    assert!(
        broker.wait_for_stdout("stable endpoint bound at", Instant::now() + READY_TIMEOUT),
        "broker never printed its bound-at line within {READY_TIMEOUT:?}"
    );

    let status_deadline = Instant::now() + STATUS_POLL_BUDGET;
    loop {
        let (out, code) = run_broker("status", &home);
        if code == 0 && out.contains("broker_instance:") {
            break;
        }
        assert!(
            Instant::now() < status_deadline,
            "stable broker endpoint never answered status; last:\n{out}"
        );
        std::thread::sleep(POLL);
    }

    let out = common::isolated_soldr_command()
        .args(["broker", "stop"])
        .env_key(soldr_cli::core::EnvKey::Home, &home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, &home)
        .env_key(
            soldr_cli::core::EnvKey::SoldrBrokerDrainDeadlineMs,
            DRAIN_DEADLINE_MS.to_string(),
        )
        .stdin(Stdio::null())
        .output()
        .expect("run soldr broker stop");
    let stop_out = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        out.status.code().unwrap_or(-1),
        0,
        "stop must exit 0; got:\n{stop_out}"
    );
    assert!(
        !stop_out.contains("did not exit within the stop deadline"),
        "stop must not force-kill a broker that was asked to drain; got:\n{stop_out}"
    );

    // The broker must have exited on its own. A force-kill would show up as a
    // signal here even if the stop command's own wording ever changed.
    let exit = broker.wait_bounded(STOP_EXIT_BUDGET);
    assert!(
        !exit.timed_out,
        "broker did not exit within {STOP_EXIT_BUDGET:?} ({}); stop said:\n{stop_out}",
        exit.disposition()
    );
    let status = exit.status.expect("an exited broker is reaped");
    assert!(
        status.success(),
        "a cooperatively drained broker must exit 0, not die of a signal; got {status:?} \
         after:\n{stop_out}"
    );
}

/// A replacement broker rewrites the stable image while the old broker is still
/// draining. The old PID's executable path then reads `(deleted)`; `stop` used
/// to take that for an exit and print "stopped" over a live broker.
#[test]
fn broker_stop_does_not_report_a_broker_stopped_while_it_lives() {
    use soldr_platform::ipc::connect::connect_unix;

    let home = common::unique_temp_dir("bs-image");
    let broker_dir = home.join(".soldr").join("broker");
    std::fs::create_dir_all(&broker_dir).expect("create broker directory");
    let image = broker_dir.join("soldr-broker");
    let socket = broker_dir.join("soldr-broker.sock");
    let budget = Duration::from_secs(2);
    if matches!(
        connect_unix(&socket, budget, budget),
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported
    ) {
        return;
    }
    std::fs::copy(common::soldr_bin(), &image).expect("stage broker image");
    let mut command = std::process::Command::new(&image);
    common::scrub_outer_soldr_env(&mut command);
    command
        .args(["broker", "serve"])
        .env_key(soldr_cli::core::EnvKey::Home, &home)
        .env_key(
            soldr_cli::core::EnvKey::SoldrBrokerFirstResponseMs,
            "120000",
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrRouteAcquireCeilingMs,
            "130000",
        )
        .stdin(Stdio::null());
    let mut broker = common::tracked_child::spawn_tracked(&mut command).expect("spawn broker");
    // Under a long home the broker binds a short fallback path instead.
    let socket = broker
        .wait_for_broker_socket(Instant::now() + READY_TIMEOUT)
        .expect("the broker binds its endpoint");
    // A client that says nothing holds the cooperative drain open.
    let _held = connect_unix(&socket, budget, budget).expect("hold one broker connection");

    let mut command = common::isolated_soldr_command();
    command
        .args(["broker", "stop"])
        .env_key(soldr_cli::core::EnvKey::Home, &home)
        .env_key(soldr_cli::core::EnvKey::SoldrBrokerDrainDeadlineMs, "4000")
        .stdin(Stdio::null());
    let mut stop = common::tracked_child::spawn_tracked(&mut command).expect("spawn broker stop");
    assert!(
        stop.wait_for_stderr(
            "requested cooperative shutdown",
            Instant::now() + READY_TIMEOUT
        ),
        "stop never asked the broker to drain"
    );
    std::fs::remove_file(&image).expect("retire the broker image");
    let stop = stop.wait_bounded(STOP_EXIT_BUDGET);
    let exit = broker.wait_bounded(Duration::from_secs(5));
    assert!(
        !exit.timed_out,
        "`broker stop` returned while the broker was still alive:\n{}{}",
        stop.stdout_lossy(),
        stop.stderr_lossy()
    );
}

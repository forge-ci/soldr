//! Fault injection for the broker's own listener: one failed `accept()` used to
//! end the serve loop and take the broker with it.
//!
//! Linux only: the fault is injected by lowering the broker's open-file limit
//! with `prlimit(1)` and reading it back from `/proc`.

use crate::common;
use soldr_cli::core::CommandEnvExt as _;
use soldr_platform::host::facts::{os, HostOs};
use soldr_platform::ipc::connect::connect_unix;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const READY_TIMEOUT: Duration = Duration::from_secs(60);

/// `(soft, hard)` open-file limits of `pid`, where `/proc` reports them.
fn open_file_limits_of(pid: u32) -> Option<(String, String)> {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
    let mut fields = limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?
        .split_whitespace();
    Some((fields.next()?.to_owned(), fields.next()?.to_owned()))
}

/// `false` where `prlimit(1)` is not installed.
fn set_soft_limit_of(pid: u32, soft: &str, hard: &str) -> bool {
    Command::new("prlimit")
        .arg(format!("--pid={pid}"))
        .arg(format!("--nofile={soft}:{hard}"))
        .stdin(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
fn the_broker_keeps_serving_after_accept_fails() {
    // Before anything is spawned: on Windows the home is `USERPROFILE`, so a
    // broker started with only `HOME` set would use the caller's own endpoint.
    if os() != HostOs::Linux {
        return;
    }
    let home = common::unique_temp_dir("broker-accept-fault-home");
    let broker_dir = home.join(".soldr").join("broker");
    std::fs::create_dir_all(&broker_dir).expect("create broker directory");
    let image = broker_dir.join("soldr-broker");
    std::fs::copy(common::soldr_bin(), &image).expect("stage broker image");
    let mut command = Command::new(&image);
    common::scrub_outer_soldr_env(&mut command);
    command
        .args(["broker", "serve"])
        .env_key(soldr_cli::core::EnvKey::Home, &home)
        .stdin(Stdio::null());
    let mut broker = common::tracked_child::spawn_tracked(&mut command).expect("spawn broker");
    let socket = broker
        .wait_for_broker_socket(Instant::now() + READY_TIMEOUT)
        .expect("the broker binds its endpoint");
    let pid = broker.pid();
    let Some((soft, hard)) = open_file_limits_of(pid) else {
        return;
    };

    // Below the descriptors already open, so the next `accept` gets `EMFILE`.
    if !set_soft_limit_of(pid, "3", &hard) {
        return;
    }
    let budget = Duration::from_secs(2);
    let queued = connect_unix(&socket, budget, budget);
    std::thread::sleep(Duration::from_millis(500));
    assert!(set_soft_limit_of(pid, &soft, &hard), "restore the limit");
    drop(queued.expect("the connection reaches the backlog"));

    assert!(
        broker.wait_for_exit(Duration::from_secs(2)).is_none(),
        "the broker exited on a failed accept"
    );
    let mut status = common::isolated_soldr_command();
    status
        .args(["broker", "status"])
        .env_key(soldr_cli::core::EnvKey::Home, &home)
        .stdin(Stdio::null());
    let status = common::tracked_child::spawn_tracked(&mut status)
        .expect("spawn broker status")
        .wait_bounded(READY_TIMEOUT);
    assert!(
        status.status.is_some_and(|status| status.success())
            && !status.stdout_lossy().contains("not running"),
        "the broker no longer answers:\n{}{}",
        status.stdout_lossy(),
        status.stderr_lossy()
    );
}

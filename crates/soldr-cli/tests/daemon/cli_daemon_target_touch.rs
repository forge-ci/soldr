//! Verify wrapper target-touch routing: when the daemon is present,
//! IPC populates `targets.sqlite3` with the workspace `target/` row;
//! when the daemon is absent, the client does not create or open the
//! state database directly.

use soldr_cli::core::CommandEnvExt as _;
use soldr_core::test_util::ScopedEnv;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::common;
use soldr_cli::cache_lib::target_registry::TargetRegistry;
use soldr_cli::daemon::client;
use soldr_cli::daemon::lifecycle;
use soldr_cli::daemon::protocol::Request;

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time went backwards")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("soldr-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("failed to create temp dir");
    dir
}

fn soldr_daemon_bin() -> PathBuf {
    let soldr = common::soldr_bin();
    let parent = soldr.parent().expect("CARGO_BIN_EXE_soldr has a parent");
    let stem = if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        "soldr-daemon.exe"
    } else {
        "soldr-daemon"
    };
    parent.join(stem)
}

struct DaemonProc {
    child: Option<Child>,
    sock: PathBuf,
}

impl DaemonProc {
    fn sock(&self) -> &Path {
        &self.sock
    }

    fn spawn(cache_root: &Path, home_root: &Path) -> Self {
        Self::spawn_with_serve_pause(cache_root, home_root, None)
    }

    /// With `serve_pause`, the daemon holds between claiming its control
    /// endpoint and serving it (soldr#3169), and this returns as soon as the
    /// route claim is published instead of waiting for `status` to answer.
    fn spawn_with_serve_pause(
        cache_root: &Path,
        home_root: &Path,
        serve_pause: Option<Duration>,
    ) -> Self {
        let (mut cmd, sock) = {
            // Both `isolated_daemon_command` and `isolated_daemon_control_endpoint`
            // read ambient `HOME` when `sun_path` falls back to the broker dir.
            // Hold `TEST_PROCESS_ENV_LOCK` across both derivations so a sibling
            // test swapping `HOME` via `ScopedEnv` cannot give the daemon and
            // client two different socket paths.
            let _env_guard = soldr_core::test_util::TEST_PROCESS_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let bin = soldr_daemon_bin();
            let cmd = common::isolated_daemon::isolated_daemon_command(&bin, cache_root);
            let sock = common::isolated_daemon::isolated_daemon_control_endpoint(&bin, cache_root);
            (cmd, sock)
        };
        // Capture stderr to a file: when a lane-specific failure appears (the
        // aarch64-darwin target-run lane lost every RecordTargetTouch write
        // while status round-trips worked), the daemon's own diagnostics are
        // the only evidence, and Stdio::null() was discarding them.
        let stderr_log = std::fs::File::create(daemon_stderr_path(cache_root))
            .expect("create daemon stderr log");
        cmd.args(["--foreground", "--idle-timeout-secs", "60"])
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, cache_root)
            .env_key(soldr_cli::core::EnvKey::Home, home_root)
            .env_key(soldr_cli::core::EnvKey::Userprofile, home_root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_log));
        if let Some(pause) = serve_pause {
            cmd.env_key(
                soldr_cli::core::EnvKey::SoldrTestDaemonServePauseMs,
                pause.as_millis().to_string(),
            );
        }
        let child = cmd.spawn().expect("spawn soldr-daemon");
        let deadline = Instant::now() + Duration::from_secs(40);
        let pid_path = cache_root
            .join("cache")
            .join("soldr-daemon")
            .join("broker-route-claim.pb");
        let mut status_ok = false;
        while Instant::now() < deadline {
            if pid_path.exists() && (serve_pause.is_some() || client::status(&sock).is_ok()) {
                status_ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            status_ok,
            "daemon control endpoint never answered status within 40s; daemon stderr:\n{}",
            daemon_stderr_tail(cache_root)
        );
        Self {
            child: Some(child),
            sock,
        }
    }
}

fn daemon_stderr_path(cache_root: &Path) -> PathBuf {
    cache_root.join("daemon-stderr.log")
}

fn daemon_stderr_tail(cache_root: &Path) -> String {
    let text = std::fs::read_to_string(daemon_stderr_path(cache_root)).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(40);
    lines[start..].join("\n")
}

impl Drop for DaemonProc {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = client::shutdown(&self.sock);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn registry_row_exists(cache_root: &Path, target_path: &Path) -> Option<i64> {
    // Tolerant of transient `SQLITE_BUSY` contention or an uncreated
    // `targets.sqlite3` before the daemon's first write: a failed open during
    // a poll means "no observation this round", not a test failure.
    let db_path = cache_root.join("targets.sqlite3");
    let registry = TargetRegistry::open(&db_path).ok()?;
    registry
        .get(target_path)
        .ok()
        .flatten()
        .map(|row| row.last_used)
}

fn wait_for_persisted_touch_and_clean_shutdown(
    daemon: &mut DaemonProc,
    sock: &Path,
    cache_root: &Path,
    target: &Path,
) {
    // Poll through `list_target_registry` (which flushes the daemon's
    // `target_touch_batcher` deterministically, soldr#4534) until the async
    // touch task has enqueued and flushed the row, rather than relying on a
    // fixed 300ms sleep (soldr#5668).
    let flush_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < flush_deadline {
        let _ = client::list_target_registry(sock);
        if registry_row_exists(cache_root, target).is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    let _ = client::shutdown(sock);
    if let Some(mut child) = daemon.child.take() {
        let exit_deadline = Instant::now() + Duration::from_secs(30);
        let mut exited = false;
        while Instant::now() < exit_deadline {
            if let Ok(Some(_)) = child.try_wait() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "daemon did not exit cleanly within 30s after shutdown; daemon stderr:\n{}",
                daemon_stderr_tail(cache_root)
            );
        }
    }
}

#[test]
fn unavailable_daemon_does_not_open_state_db() {
    let cache_root = unique_temp_dir("target-touch-fallback-cache");
    let home_root = unique_temp_dir("target-touch-fallback-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let target = cache_root.join("dev").join("workspace").join("target");
    std::fs::create_dir_all(&target).expect("seed target dir");

    let _env_guard = soldr_core::test_util::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _scope = [
        ScopedEnv::set(soldr_cli::core::EnvKey::SoldrCacheDir, &cache_root),
        ScopedEnv::set(soldr_cli::core::EnvKey::Home, &home_root),
        ScopedEnv::set(soldr_cli::core::EnvKey::Userprofile, &home_root),
    ];
    let paths = soldr_cli::core::SoldrPaths::new().expect("paths");

    let db_path = cache_root.join("targets.sqlite3");
    client::record_target_touch_or_fallback(&paths, &target);

    assert!(
        !db_path.exists(),
        "unavailable daemon must not cause the client to create or open {}",
        db_path.display()
    );
}

#[test]
fn daemon_path_writes_via_ipc_when_available() {
    let cache_root = unique_temp_dir("target-touch-daemon-cache");
    let home_root = unique_temp_dir("target-touch-daemon-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let target = cache_root.join("dev").join("workspace").join("target");
    std::fs::create_dir_all(&target).expect("seed target dir");

    let mut daemon = DaemonProc::spawn(&cache_root, &home_root);

    // Derive the control endpoint BEFORE EnvScope swaps HOME: when the
    // executable-scoped socket path overflows `sun_path` (long temp dirs —
    // macOS `/var/folders/...`, Docker harness roots), the derivation falls
    // back to a path under the ambient HOME's broker dir. The daemon bound
    // using the spawn-time ambient env, so the client must derive under that
    // same env or it dials a socket nothing listens on — which made this
    // test fail deterministically on exactly those hosts while passing on
    // short-`/tmp` Linux runners.
    let sock = daemon.sock().to_path_buf();

    let _env_guard = soldr_core::test_util::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _scope = [
        ScopedEnv::set(soldr_cli::core::EnvKey::SoldrCacheDir, &cache_root),
        ScopedEnv::set(soldr_cli::core::EnvKey::Home, &home_root),
        ScopedEnv::set(soldr_cli::core::EnvKey::Userprofile, &home_root),
    ];
    let paths = soldr_cli::core::SoldrPaths::new().expect("paths");

    // soldr#3374: the claim lives under the daemon's generation key, which
    // this test process cannot derive from its own executable.
    let live = || {
        common::route_claim::with_published_generation(&cache_root, || lifecycle::is_live(&paths))
            .is_some()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if live() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(live(), "daemon never published a live route claim");

    let mut submitted = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match client::submit_fire_and_forget(
            &sock,
            &Request::RecordTargetTouch {
                path: target.display().to_string(),
                unix_seconds: 1_700_000_000,
            },
        ) {
            Ok(()) => {
                submitted = true;
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    assert!(submitted, "fire-and-forget submit never succeeded");

    // Submit an acknowledged touch, round-trip a status probe to confirm the
    // control loop is live, shut the daemon down cleanly so buffered writes
    // flush, and then read the persisted row from `targets.sqlite3`.
    let receipt = client::submit_awaiting_receipt(
        &sock,
        &Request::RecordTargetTouch {
            path: target.display().to_string(),
            unix_seconds: 1_700_000_000,
        },
    )
    .expect("acknowledged target touch");
    assert_eq!(receipt, client::ReceiptAck::Acknowledged);
    wait_for_persisted_touch_and_clean_shutdown(&mut daemon, &sock, &cache_root, &target);

    let row = registry_row_exists(&cache_root, &target);

    // Failure triage aid: distinguish "this platform/path cannot take the
    // write at all" from "the daemon never processed the frame" by writing a
    // sentinel row directly from the test process.
    let direct_probe = TargetRegistry::open(&cache_root.join("targets.sqlite3"))
        .map_err(|error| error.to_string())
        .and_then(|registry| {
            registry
                .upsert_with_time(Path::new("probe-sentinel"), 1)
                .map_err(|error| error.to_string())
        });
    assert!(
        row.is_some(),
        "daemon never wrote the target registry row for {}; \
         direct write from the test process: {direct_probe:?}; daemon stderr:\n{}",
        target.display(),
        daemon_stderr_tail(&cache_root)
    );
    assert_eq!(row, Some(1_700_000_000));
}

/// soldr#3169: a starting daemon is reachable -- route claim published, control
/// endpoint claimed -- before it has built the state it serves requests with.
/// A touch landing in that window used to wait out the client's 200 ms ack
/// bound for an accept loop that did not exist yet, then print "delivery is
/// unconfirmed" for a touch that was in fact delivered moments later. Receipt
/// needs no state, so it must be acknowledged at once.
#[test]
fn a_touch_during_daemon_bringup_is_acknowledged_before_serving_starts() {
    // Strictly exceeds the 2s client receipt-ack deadline (`ReceiptRetry`),
    // so a regression that delays ack until serving starts still fails both
    // `ReceiptAck::Acknowledged` and `acknowledged_after < SERVE_PAUSE`.
    const SERVE_PAUSE: Duration = Duration::from_millis(2200);
    let cache_root = unique_temp_dir("target-touch-bringup-cache");
    let home_root = unique_temp_dir("target-touch-bringup-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let target = cache_root.join("dev").join("workspace").join("target");
    std::fs::create_dir_all(&target).expect("seed target dir");
    let mut daemon = DaemonProc::spawn_with_serve_pause(&cache_root, &home_root, Some(SERVE_PAUSE));
    let sock = daemon.sock().to_path_buf();
    let claimed = Instant::now();
    let touch = Request::RecordTargetTouch {
        path: target.display().to_string(),
        unix_seconds: 1_700_000_000,
    };
    let receipt = loop {
        match client::submit_awaiting_receipt(&sock, &touch) {
            Ok(receipt) => break receipt,
            Err(error) => {
                assert!(
                    claimed.elapsed() < SERVE_PAUSE,
                    "the control endpoint never took a touch during bringup: {error:?}\n\
                     daemon stderr:\n{}",
                    daemon_stderr_tail(&cache_root)
                );
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    };
    let acknowledged_after = claimed.elapsed();
    assert_eq!(
        receipt,
        client::ReceiptAck::Acknowledged,
        "a touch during bringup must be acknowledged, not left to the ack bound\n\
         daemon stderr:\n{}",
        daemon_stderr_tail(&cache_root)
    );
    assert!(
        acknowledged_after < SERVE_PAUSE,
        "the ack came {acknowledged_after:?} after the route claim, not inside the \
         {SERVE_PAUSE:?} bringup pause: receipt waited for the daemon to start serving"
    );

    // Receipt is not the whole contract: once bringup finishes and the daemon
    // starts serving, the queued touch must be persisted. Wait for status to
    // succeed (proving serving started), then cleanly shut down the daemon so
    // the batcher flushes to `targets.sqlite3`.
    let serve_deadline = Instant::now() + SERVE_PAUSE + Duration::from_secs(20);
    while Instant::now() < serve_deadline && client::status(&sock).is_err() {
        std::thread::sleep(Duration::from_millis(20));
    }
    wait_for_persisted_touch_and_clean_shutdown(&mut daemon, &sock, &cache_root, &target);
    assert_eq!(
        registry_row_exists(&cache_root, &target),
        Some(1_700_000_000),
        "an acknowledged bringup touch was never recorded\ndaemon stderr:\n{}",
        daemon_stderr_tail(&cache_root)
    );
}

/// soldr#3169: `CookTouch` rides the same fire-and-forget transport, which
/// waits for a receipt ack, but the daemon never sent one -- so every cook
/// hydrate hit paid the full ack bound and printed the missing-ack line.
#[test]
fn a_cook_touch_is_acknowledged() {
    let cache_root = unique_temp_dir("cook-touch-ack-cache");
    let home_root = unique_temp_dir("cook-touch-ack-home");
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let daemon = DaemonProc::spawn(&cache_root, &home_root);
    let sock = daemon.sock();

    let receipt = client::submit_awaiting_receipt(sock, &Request::CookTouch { sha256: [0xAB; 32] })
        .expect("submit cook touch");
    assert_eq!(
        receipt,
        client::ReceiptAck::Acknowledged,
        "the daemon must acknowledge a cook touch's receipt\ndaemon stderr:\n{}",
        daemon_stderr_tail(&cache_root)
    );
}

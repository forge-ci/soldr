//! soldr#5298: the pause between attempts of one catalogue part, on a clock
//! that advances without sleeping.

use std::sync::Arc;
use std::time::Duration;

use kernal_api::hash::Sha256Hasher;
use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use kernal_api::rt::tokio::net::TcpListener;

use super::*;
use crate::core::CommandEnvExt as _;
use crate::fetch::manifest_lookup::download_mirror_tests::MirrorEnv;
use crate::platform::sync::Mutex as SyncMutex;

#[derive(Default)]
struct FakeClock {
    pauses: SyncMutex<Vec<Duration>>,
}

impl FakeClock {
    fn now(&self) -> Duration {
        self.pauses.lock().iter().sum()
    }
}

impl PartClock for FakeClock {
    fn sleep(&self, delay: Duration) -> PartSleep {
        self.pauses.lock().push(delay);
        Box::pin(std::future::ready(()))
    }
}

struct Run {
    result: Result<(), String>,
    requests: usize,
    pauses: Vec<Duration>,
}

/// Fetch one part from a server that answers `failure` until the clock reads
/// `outage`, then serves the body.
fn run(failure: &'static str, outage: Duration) -> Run {
    let _no_mirror = MirrorEnv::unset();
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let clock = Arc::new(FakeClock::default());
        let requests = Arc::new(SyncMutex::new(0usize));
        let (server_clock, server_requests) = (clock.clone(), requests.clone());
        kernal_api::rt::tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = [0; 2048];
                let _ = socket.read(&mut request).await;
                *server_requests.lock() += 1;
                let (status, body) = if server_clock.now() < outage {
                    (failure, "")
                } else {
                    ("200 OK", "abcd")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let cache = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        std::fs::create_dir_all(cache.path().join("parts")).expect("parts dir");
        let sha256 = Sha256Hasher::digest(b"abcd")
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let part = Part {
            number: 1,
            size_bytes: 4,
            sha256,
            urls: vec![format!("http://{address}/part")],
        };
        let result = materialize_catalogue_parts_on(cache.path(), &[part], clock.clone())
            .await
            .map(drop)
            .map_err(|error| error.to_string());
        let requests = *requests.lock();
        let pauses = clock.pauses.lock().clone();
        Run {
            result,
            requests,
            pauses,
        }
    })
}

const FOREVER: Duration = Duration::from_secs(3600);

#[test]
fn a_brief_503_with_retry_after_zero_is_outlasted() {
    let run = run(
        "503 Service Unavailable\r\nRetry-After: 0",
        Duration::from_secs(3),
    );
    assert_eq!(run.result, Ok(()));
}

#[test]
fn a_brief_502_is_outlasted() {
    assert_eq!(
        run("502 Bad Gateway", Duration::from_secs(3)).result,
        Ok(())
    );
}

#[test]
fn a_lasting_outage_pauses_on_the_shared_schedule_and_says_so() {
    let run = run("503 Service Unavailable\r\nRetry-After: 0", FOREVER);
    assert_eq!(run.requests, 4);
    assert_eq!(run.pauses.len(), 3, "{:?}", run.pauses);
    for (pause, base) in run.pauses.iter().zip([5u64, 10, 20]) {
        let base = Duration::from_secs(base);
        assert!(*pause >= base && *pause <= base + base / 4, "{pause:?}");
    }
    let error = run.result.expect_err("outage never ends");
    assert!(error.contains("after 4 attempts"), "{error}");
}

#[test]
fn retry_after_lengthens_the_pause_within_the_total_limit() {
    let run = run("503 Service Unavailable\r\nRetry-After: 60", FOREVER);
    assert_eq!(
        run.pauses,
        vec![Duration::from_secs(60); 2],
        "a third 60 s pause would pass the limit"
    );
    assert_eq!(run.requests, 3);
}

#[test]
fn a_404_is_not_retried() {
    let run = run("404 Not Found", FOREVER);
    assert!(run.result.is_err());
    assert_eq!((run.requests, run.pauses.len()), (1, 0));
}

#[test]
#[ignore = "subprocess helper"]
fn retried_part_child() {
    assert_eq!(
        run("502 Bad Gateway", Duration::from_secs(3)).result,
        Ok(())
    );
}

/// The stderr of one retried part fetch, in a process of its own.
fn retried_part_stderr(quiet: &str) -> String {
    let module = module_path!().split_once("::").expect("crate prefix").1;
    let mut command = std::process::Command::new(std::env::current_exe().expect("test executable"));
    command
        .args([
            "--exact",
            &format!("{module}::retried_part_child"),
            "--ignored",
            "--nocapture",
        ])
        .env_key(crate::core::EnvKey::SoldrInternalQuietDiagnostics, quiet);
    // nextest's slow-timeout bounds a hang first; this is only a backstop.
    let output = crate::platform::wait::output_for(&mut command, Duration::from_secs(600))
        .expect("run child test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "child did not run: {stdout}");
    stderr
}

/// soldr#2554: `soldr env --json` callers merge the two streams, so a retry
/// that succeeds must not say anything when diagnostics are suppressed.
#[test]
fn a_retried_part_is_quiet_under_machine_readable_output() {
    let stderr = retried_part_stderr("1");
    assert!(!stderr.contains("catalogue part"), "{stderr}");
    // The same fetch does report itself otherwise.
    let stderr = retried_part_stderr("0");
    assert!(
        stderr.contains("catalogue part 1 attempt 1 failed"),
        "{stderr}"
    );
}

/// soldr#5858: attempt 1 uses a tighter header deadline than retries so a
/// blackholed Fastly/CDN edge fails over twice as fast without shrinking
/// valid retries.
#[test]
fn attempt_one_uses_shorter_header_timeout_and_retries_escalate() {
    use super::super::catalogue_lookup::{
        CATALOGUE_PART_FIRST_ATTEMPT_HEADER_TIMEOUT, MANIFEST_FETCH_TIMEOUT,
    };

    assert_eq!(
        CATALOGUE_PART_FIRST_ATTEMPT_HEADER_TIMEOUT,
        Duration::from_secs(15)
    );
    assert_eq!(MANIFEST_FETCH_TIMEOUT, Duration::from_secs(30));
    assert_eq!(
        part_retry::header_timeout(1),
        CATALOGUE_PART_FIRST_ATTEMPT_HEADER_TIMEOUT
    );
    for attempt in [2, 3, 4] {
        assert_eq!(
            part_retry::header_timeout(attempt),
            MANIFEST_FETCH_TIMEOUT,
            "attempt {attempt} must escalate to MANIFEST_FETCH_TIMEOUT"
        );
    }

    let custom = part_retry::PartHeaderTimeouts {
        first_attempt: Duration::from_millis(100),
        retry_attempt: Duration::from_millis(500),
    };
    assert_eq!(custom.for_attempt(1), Duration::from_millis(100));
    assert_eq!(custom.for_attempt(2), Duration::from_millis(500));
    assert_eq!(custom.for_attempt(3), Duration::from_millis(500));
}

struct BlackholeRun {
    result: Result<(), String>,
    requests: usize,
    pauses: Vec<Duration>,
    elapsed: Duration,
}

/// Fetch one part from a mock server that blackholes attempt 1 headers (holds
/// the socket open without replying) and replies to attempt 2 after
/// `attempt_two_delay`.
fn run_blackholed_attempt_one(
    header_timeouts: part_retry::PartHeaderTimeouts,
    attempt_two_delay: Duration,
) -> BlackholeRun {
    let _no_mirror = MirrorEnv::unset();
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let clock = Arc::new(FakeClock::default());
        let requests = Arc::new(SyncMutex::new(0usize));
        let server_requests = requests.clone();
        let server = kernal_api::rt::tokio::spawn(async move {
            let mut blackholed_sockets = Vec::new();
            loop {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = [0; 2048];
                let _ = socket.read(&mut request).await;
                let attempt = {
                    let mut count = server_requests.lock();
                    *count += 1;
                    *count
                };
                if attempt == 1 {
                    // Blackhole headers: keep the TCP socket open without writing.
                    blackholed_sockets.push(socket);
                    continue;
                }
                if !attempt_two_delay.is_zero() {
                    kernal_api::rt::tokio::time::sleep(attempt_two_delay).await;
                }
                let response =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd";
                let _ = socket.write_all(response).await;
            }
        });
        let cache = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        std::fs::create_dir_all(cache.path().join("parts")).expect("parts dir");
        let sha256 = Sha256Hasher::digest(b"abcd")
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let part = Part {
            number: 1,
            size_bytes: 4,
            sha256,
            urls: vec![format!("http://{address}/part")],
        };
        let started = std::time::Instant::now();
        let result =
            materialize_catalogue_parts_with(cache.path(), &[part], clock.clone(), header_timeouts)
                .await
                .map(drop)
                .map_err(|error| error.to_string());
        let elapsed = started.elapsed();
        server.abort();
        let requests = *requests.lock();
        let pauses = clock.pauses.lock().clone();
        BlackholeRun {
            result,
            requests,
            pauses,
            elapsed,
        }
    })
}

#[test]
fn blackholed_attempt_one_headers_recover_quickly_on_attempt_two() {
    let run = run_blackholed_attempt_one(
        part_retry::PartHeaderTimeouts {
            first_attempt: Duration::from_millis(150),
            retry_attempt: Duration::from_millis(2_000),
        },
        Duration::from_millis(10),
    );
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.requests, 2);
    assert_eq!(run.pauses.len(), 1);
    assert!(
        run.elapsed < Duration::from_millis(1_500),
        "attempt 1 should time out at the short 150ms deadline, not the 2000ms retry deadline; took {:?}",
        run.elapsed
    );
}

#[test]
fn attempt_two_escalates_to_longer_retry_header_timeout() {
    let run = run_blackholed_attempt_one(
        part_retry::PartHeaderTimeouts {
            first_attempt: Duration::from_millis(150),
            retry_attempt: Duration::from_millis(2_000),
        },
        // Longer than first_attempt (150ms), well within retry_attempt (2000ms).
        Duration::from_millis(350),
    );
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.requests, 2);
    assert_eq!(run.pauses.len(), 1);
    assert!(
        run.elapsed < Duration::from_millis(1_800),
        "attempt 1 should time out at 150ms and attempt 2 should finish near 350ms; took {:?}",
        run.elapsed
    );
}

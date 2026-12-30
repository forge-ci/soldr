use kernal_api::crypto::ed25519::{verify_strict, SigningKey};
use kernal_api::rt::futures_util::{SinkExt, StreamExt};
use kernal_api::rt::tokio::{net::TcpListener, sync::watch};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use soldr_agent::{
    backoff::Backoff, checks, config::Config, host_identity, proto::*, runtime, status::Status,
};
use std::{path::Path, time::Duration};
use tokio_tungstenite::tungstenite::Message;

fn fixture(name: &str) -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(
            Path::new("tests/fixtures/signal-proto").join(format!("{name}.json")),
        )
        .unwrap(),
    )
    .unwrap()
}
fn roundtrip<T: Serialize + DeserializeOwned>(name: &str) {
    let json = fixture(name);
    let typed: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(typed).unwrap(), json, "{name}");
}
#[derive(Serialize, Deserialize)]
struct SignatureVector {
    layout: String,
    secret_seed_hex: String,
    public_key_hex: String,
    nonce_bytes_hex: String,
    nonce: String,
    name: String,
    signing_input_hex: String,
    signature_hex: String,
}
#[test]
fn every_protocol_fixture_roundtrips() {
    for name in ["server-challenge", "server-ping"] {
        roundtrip::<ToHost>(name);
    }
    for name in [
        "host-hello-dist",
        "host-hello-no-dist",
        "host-heartbeat-dist",
        "host-heartbeat-no-dist",
        "host-pong-passing",
        "host-pong-failing",
    ] {
        roundtrip::<FromHost>(name);
    }
    for name in [
        "server-close-authentication-refused",
        "server-close-connection-ended",
    ] {
        roundtrip::<ServerClose>(name);
        let close: ServerClose = serde_json::from_value(fixture(name)).unwrap();
        assert_eq!(close.code, close.reason.code());
        assert_eq!(close.reason.as_str(), fixture(name)["reason"]);
    }
    roundtrip::<SignatureVector>("signing-vector");
    let names = std::fs::read_dir(Path::new("tests/fixtures/signal-proto"))
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            (p.extension().is_some_and(|s| s == "json")).then_some(p)
        })
        .count();
    assert_eq!(
        names, 11,
        "add every newly copied fixture to this conformance test"
    );
}
fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}
fn vector_key(path: &Path) -> host_identity::HostKey {
    let vector = fixture("signing-vector");
    std::fs::write(path, unhex(vector["secret_seed_hex"].as_str().unwrap())).unwrap();
    host_identity::load_or_create(path).unwrap()
}
#[test]
fn signature_vector_and_shared_peer_identity() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let key = vector_key(&dir.path().join("host.key"));
    let v = fixture("signing-vector");
    let nonce = v["nonce"].as_str().unwrap();
    let name = v["name"].as_str().unwrap();
    let input = unhex(v["signing_input_hex"].as_str().unwrap());
    let sig = unhex(v["signature_hex"].as_str().unwrap());
    let public = unhex(v["public_key_hex"].as_str().unwrap());
    assert_eq!(
        decode(nonce).unwrap(),
        unhex(v["nonce_bytes_hex"].as_str().unwrap())
    );
    assert_eq!(signing_bytes(nonce, name), input);
    assert_eq!(decode(&key.public_key()).unwrap(), public);
    assert_eq!(decode(&key.sign_challenge(nonce, name)).unwrap(), sig);
    let peer_key = key.peer_secret_key();
    assert_eq!(
        peer_key.public().to_string(),
        v["public_key_hex"].as_str().unwrap()
    );
    let shared_public = SigningKey::from_seed(&peer_key.to_bytes()).public_key();
    assert_eq!(shared_public.as_slice(), public);
    let signature = sig.try_into().unwrap();
    verify_strict(&shared_public, &input, &signature).unwrap();
    assert!(verify_strict(
        &shared_public,
        &signing_bytes(nonce, "other-host"),
        &signature
    )
    .is_err());
}
#[test]
fn keygen_is_atomic_private_and_idempotent() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = dir.path().join("host.key");
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(move || host_identity::load_or_create(&path).unwrap().public_key())
        })
        .collect();
    let keys: Vec<_> = threads
        .into_iter()
        .map(|t| soldr_platform::wait::join_for(t, Duration::from_secs(5)).unwrap())
        .collect();
    assert!(keys.iter().all(|key| key == &keys[0]));
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 32);
    if let Some(mode) = soldr_platform::fs::permissions::mode(&path) {
        assert_eq!(mode & 0o777, 0o600);
    }
    std::fs::write(&path, b"invalid key").unwrap();
    assert!(host_identity::load_or_create(&path).is_err());
    assert_eq!(std::fs::read(path).unwrap(), b"invalid key");
}
fn config(url: &str, root: &Path) -> Config {
    Config::parse(&format!("name = 'fixture-host'\nrole = 'shared'\nsignal_url = '{url}'\nhealth_bind = '127.0.0.1:0'\nstate_dir = '{}'\nsoldr_root = '{}'\n",root.display(),root.display())).unwrap()
}
#[test]
fn config_requires_secure_signal_and_lan_health() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let c = config("https://signal.forge-ci.com", root.path());
    assert_eq!(
        c.connect_url().unwrap().as_str(),
        "wss://signal.forge-ci.com/v1/hosts/connect"
    );
    for url in [
        "ws://192.168.1.2",
        "https://user:secret@example.com",
        "wss://example.com/?token=x",
    ] {
        assert!(Config::parse(&format!("name='node'\nrole='runner'\nsignal_url='{url}'")).is_err());
    }
    assert!(Config::parse(
        "name='node'\nrole='runner'\nsignal_url='wss://example.com'\nhealth_bind='8.8.8.8:9099'"
    )
    .is_err());
    assert!(Config::parse(
        "name='node'\nrole='runner'\nsignal_url='wss://example.com'\nunknown=true"
    )
    .is_err());
}
#[test]
fn backoff_schedule_uses_a_deterministic_clock_and_caps_at_30s() {
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        kernal_api::rt::tokio::time::pause();
        let mut backoff = Backoff::default();
        for expected in [1, 2, 4, 8, 16, 30, 30] {
            let delay = backoff.next_delay(0);
            assert_eq!(delay, Duration::from_secs(expected));
            let start = kernal_api::rt::tokio::time::Instant::now();
            kernal_api::rt::tokio::time::advance(delay).await;
            assert_eq!(start.elapsed(), delay);
        }
        backoff.reset();
        assert_eq!(backoff.next_delay(0), Duration::from_secs(1));
        assert!(backoff.next_delay(u32::MAX) <= Duration::from_secs(2));
    });
}
#[expect(
    clippy::result_large_err,
    reason = "test server callback has a fixed tungstenite error type"
)]
#[test]
fn loopback_challenge_hello_heartbeat_ping_pong_and_status() {
    if !Path::new("/proc/sys/kernel/random/boot_id").is_file() {
        eprintln!("skipped: phone-home integration requires Linux /proc boot facts");
        return;
    }
    let rt = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let key = vector_key(&dir.path().join("host.key"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c = config(
            &format!("ws://{}", listener.local_addr().unwrap()),
            dir.path(),
        );
        let (stop, rx) = watch::channel(false);
        let agent = kernal_api::rt::tokio::spawn(runtime::run_with_heartbeat_interval(
            c,
            key,
            rx,
            Duration::from_millis(100),
        ));
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_hdr_async(
            stream,
            |req: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                assert_eq!(req.uri().path(), "/v1/hosts/connect");
                Ok(response)
            },
        )
        .await
        .unwrap();
        ws.send(Message::Text(
            fixture("server-challenge").to_string().into(),
        ))
        .await
        .unwrap();
        let message = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let FromHost::Hello(hello) = serde_json::from_str(&message).unwrap() else {
            panic!("expected hello")
        };
        let v = fixture("signing-vector");
        let public: [u8; 32] = unhex(v["public_key_hex"].as_str().unwrap())
            .try_into()
            .unwrap();
        verify_strict(
            &public,
            &signing_bytes(v["nonce"].as_str().unwrap(), &hello.name),
            &decode(&hello.sig).unwrap().try_into().unwrap(),
        )
        .unwrap();
        assert!(!hello.boot_id.is_empty());
        assert_eq!(hello.role, Role::Shared);
        let heartbeat = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(matches!(
            serde_json::from_str::<FromHost>(&heartbeat).unwrap(),
            FromHost::Heartbeat { .. }
        ));
        ws.send(Message::Text(fixture("server-ping").to_string().into()))
            .await
            .unwrap();
        let (id, checks) = loop {
            let reply = ws.next().await.unwrap().unwrap().into_text().unwrap();
            match serde_json::from_str::<FromHost>(&reply).unwrap() {
                FromHost::Pong { id, checks } => break (id, checks),
                FromHost::Heartbeat { .. } => continue,
                FromHost::Hello(_) => panic!("unexpected repeated hello"),
            }
        };
        assert_eq!(id, 42);
        assert!(checks.iter().any(|c| c.name == "disk:/"));
        assert_eq!(Status::read(dir.path()).unwrap().state, "connected");
        stop.send(true).unwrap();
        agent.await.unwrap().unwrap();
        assert_eq!(Status::read(dir.path()).unwrap().state, "stopped");
    });
}
#[test]
fn load_failure_fails_open_with_warning_and_health_is_fresh() {
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let mut c = config("ws://127.0.0.1:1", dir.path());
        let load = dir.path().join("load.json");
        c.host_load_file = Some(load.clone());
        let (l, _, checks) = checks::capacity(&c).await;
        // soldr#4337: an unreadable ledger reserves nothing and warns; it must
        // not fail health or reserve the whole host.
        assert_eq!(l.gh_cpus_reserved, 0);
        assert!(checks[0].ok && checks[0].detail.starts_with("warning:"));
        // The dispatcher's real ledger (no `cpus`, extra `cap`/`updated_at`).
        std::fs::write(
            &load,
            r#"{"gh_jobs_running": 6, "gh_cpus_reserved": 24, "cap": 24, "updated_at": 1795913932.8}"#,
        )
        .unwrap();
        let (l, _, checks) = checks::capacity(&c).await;
        assert_eq!((l.gh_jobs_running, l.gh_cpus_reserved), (6, 24));
        assert!(l.cpus > 0 && checks.is_empty());
        std::fs::write(
            load,
            r#"{"cpus":8,"gh_jobs_running":1,"gh_cpus_reserved":2}"#,
        )
        .unwrap();
        let (l, _, checks) = checks::capacity(&c).await;
        assert_eq!(l.gh_cpus_reserved, 2);
        assert!(checks.is_empty());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = kernal_api::rt::tokio::spawn(runtime::health_server(listener, std::sync::Arc::new(c)));
        use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = kernal_api::rt::tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        s.read_to_string(&mut response).await.unwrap();
        let health: Health =
            serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let expected = if health.checks.iter().all(|c| c.ok) {
            "HTTP/1.1 200"
        } else {
            "HTTP/1.1 503"
        };
        assert!(response.starts_with(expected));
        assert!(health.checks.iter().any(|c| c.name == "disk:/"));
        server.abort();
    });
}

// Drive the real probe through spawn, then hold only the test clock while
// the shell writes stderr and starts its descendant. A delayed executor
// cannot consume the timeout before the fixture has established its state.
async fn start_probe<F: std::future::Future>(
    probe: F,
    ready: std::path::PathBuf,
    on_ready: impl FnOnce(),
) -> F::Output {
    use kernal_api::rt::tokio;
    tokio::time::pause();
    tokio::pin!(probe);
    assert!(kernal_api::rt::futures_util::poll!(&mut probe).is_pending());
    // spawn_blocking inhibits paused-clock auto-advance during real I/O.
    tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        while !ready.is_file() {
            assert!(
                started.elapsed() < checks::PROBE_LIMIT,
                "descendant failed to start"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    })
    .await
    .unwrap();
    on_ready();
    tokio::time::resume();
    probe.await
}

#[test]
fn probe_timeout_preserves_stderr_and_kills_descendants() {
    if !Path::new("/proc/sys/kernel/random/boot_id").is_file() {
        eprintln!("skipped: child probe fixture requires the Linux host agent environment");
        return;
    }
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let marker = dir.path().join("escaped");
        let ready = dir.path().join("timeout-ready");
        let hang_probe = dir.path().join("fake-dist-timeout-probe");
        std::fs::write(
            &hang_probe,
            format!(
                "#!/bin/sh\necho probe-stderr >&2\n(: > '{}'; sleep 1; touch '{}') &\nwait\n",
                ready.display(),
                marker.display()
            ),
        )
        .unwrap();
        soldr_platform::fs::permissions::make_executable(&hang_probe).unwrap();

        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticks_bg = std::sync::Arc::clone(&ticks);
        let ticker = kernal_api::rt::tokio::spawn(async move {
            let mut interval = kernal_api::rt::tokio::time::interval(Duration::from_millis(25));
            for _ in 0..8 {
                interval.tick().await;
                ticks_bg.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let result = start_probe(
            checks::probe_agent_health_cmd(&hang_probe.to_string_lossy(), &[]),
            ready,
            || {},
        )
        .await
        .unwrap();
        ticker.await.unwrap();
        assert!(
            ticks.load(std::sync::atomic::Ordering::Relaxed) >= 3,
            "single-thread Tokio runtime must keep progressing during probe"
        );
        assert!(!result.ok);
        assert!(result.detail.contains("timed out"), "{}", result.detail);
        assert!(result.detail.contains("probe-stderr"), "{}", result.detail);

        // Cancellation must also terminate the descendant tree.
        let ready = dir.path().join("cancel-ready");
        let cancel_marker = dir.path().join("cancel-escaped");
        let cancel_probe = dir.path().join("fake-dist-cancel-probe");
        std::fs::write(
            &cancel_probe,
            format!(
                "#!/bin/sh\n(: > '{}'; sleep 1; touch '{}') &\nwait\n",
                ready.display(),
                cancel_marker.display()
            ),
        )
        .unwrap();
        soldr_platform::fs::permissions::make_executable(&cancel_probe).unwrap();
        let token = soldr_fetch::core::tools::async_transport::CancellationToken::new();
        let program = cancel_probe.to_string_lossy();
        let probe =
            checks::probe_agent_health_cmd_with_cancellation(&program, &[], Some(token.clone()));
        let cancelled = start_probe(probe, ready, || token.cancel()).await.unwrap();
        assert!(!cancelled.ok);
        assert!(
            cancelled.detail.contains("cancelled"),
            "{}",
            cancelled.detail
        );

        kernal_api::rt::tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(!marker.exists(), "timeout must kill the descendant too");
        assert!(
            !cancel_marker.exists(),
            "cancellation must kill the descendant too"
        );

        let fail_probe = dir.path().join("fake-dist-fail-probe");
        std::fs::write(&fail_probe, "#!/bin/sh\necho diagnostic >&2\nexit 7\n").unwrap();
        soldr_platform::fs::permissions::make_executable(&fail_probe).unwrap();
        let result = checks::probe_agent_health_cmd(&fail_probe.to_string_lossy(), &[])
            .await
            .unwrap();
        assert!(!result.ok);
        assert!(result.detail.contains("diagnostic"), "{}", result.detail);

        // Reviewed passthrough boundary refuses fixed tools like `sh` / `git`.
        let err = checks::probe_agent_health_cmd("sh", &["-c".into(), "true".into()])
            .await
            .err()
            .expect("fixed tool sh must be rejected");
        assert!(err.to_string().contains("refuses fixed tool `sh`"), "{err}");
    });
}

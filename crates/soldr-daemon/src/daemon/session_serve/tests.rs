//! End-to-end test for the SESSION codec-bridge (soldr#2388 Step 6c): a **real
//! rustc compile** driven client → `serve_session_compile` → embedded zccache →
//! `SessionFrame`s, over an in-memory duplex. The executable form of fable5's
//! answer-A ruling: the SESSION compile flows through the embedded service and
//! its output comes back as SessionFrames carrying `cache_outcome`/`compile_id`
//! — with **no spawned child at the session layer** (zccache owns any rustc
//! child internally).

use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use running_process::broker::backend_handle::DaemonProcess;
use running_process::broker::protocol::Endpoint;
use running_process::broker::protocol_v2::{
    session_frame, SessionEnvVar, SessionExit, SessionFrame,
};
use running_process::broker::session_codec::{encode_session_frame, try_decode_session_frame};

use super::serve_session_compile;
use crate::core::SoldrPaths;
use crate::daemon::db::EventKind;
use crate::daemon::event_batcher::EventBatcher;
use crate::zccache_embedded::SoldrZccacheService;

/// Build session the e2e compile reports its lifecycle under.
const SESSION_ID: u64 = 3224;

fn test_daemon_identity() -> DaemonProcess {
    let endpoint = Endpoint {
        namespace_id: "shared".into(),
        path: "rpb-session-e2e".into(),
    };
    DaemonProcess::current_process(endpoint, Some(30)).expect("current-process identity")
}

/// Drain every `SessionFrame` off `client` until EOF, reporting whether a
/// terminal `Exit` frame ever arrived. Used by the disconnect test: a compile
/// aborted for client-disconnect must NOT ship an `Exit` (the wrapper is gone).
async fn drain_frames_saw_exit<R>(client: &mut R) -> bool
where
    R: kernal_api::rt::tokio::io::AsyncRead + Unpin,
{
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut saw_exit = false;
    loop {
        while let Some(decoded) = try_decode_session_frame(&buf).expect("decode session frame") {
            let consumed = decoded.consumed;
            if matches!(decoded.frame.kind, Some(session_frame::Kind::Exit(_))) {
                saw_exit = true;
            }
            buf.drain(..consumed);
        }
        let n = client.read(&mut chunk).await.expect("read from bridge");
        if n == 0 {
            return saw_exit;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Read `SessionFrame`s off `client` until the terminal `Exit`, returning the
/// accumulated stdout and the exit frame.
async fn read_until_exit<R>(client: &mut R) -> (Vec<u8>, SessionExit)
where
    R: kernal_api::rt::tokio::io::AsyncRead + Unpin,
{
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut stdout = Vec::new();
    loop {
        while let Some(decoded) = try_decode_session_frame(&buf).expect("decode session frame") {
            let consumed = decoded.consumed;
            let kind = decoded.frame.kind.clone();
            buf.drain(..consumed);
            match kind {
                Some(session_frame::Kind::Stdout(b)) => stdout.extend_from_slice(&b),
                Some(session_frame::Kind::Stderr(_)) => {}
                Some(session_frame::Kind::Exit(exit)) => return (stdout, exit),
                _ => {}
            }
        }
        let n = client.read(&mut chunk).await.expect("read from bridge");
        assert!(n > 0, "bridge closed before sending Exit");
        buf.extend_from_slice(&chunk[..n]);
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn session_compile_e2e_real_rustc_through_the_bridge() {
    kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            // Real rustc + the repo's pinned toolchain, mirroring the
            // embedded-service compile test in `zccache_embedded`.
            let current_dir = std::env::current_dir().expect("cwd");
            let repo = current_dir
                .ancestors()
                .find(|c| c.join("rust-toolchain.toml").is_file())
                .expect("find repo rust-toolchain.toml");
            let pinned = crate::core::read_rust_toolchain_manifest(repo)
                .expect("read rust-toolchain.toml")
                .channel
                .expect("rust-toolchain.toml declares a channel");
            let rustc = crate::test_support::rustc_from_env_or_path();

            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let project = temp.path().join("workspace");
            std::fs::create_dir_all(project.join("src")).expect("create src dir");
            std::fs::write(
                project.join("src/lib.rs"),
                "pub fn session_answer() -> u32 { 1651 }\n",
            )
            .expect("write source");

            // SessionStart carries the command the client would have exec'd:
            // program = rustc path, args = the rustc arguments.
            let args: Vec<String> = vec![
                "--edition".into(),
                "2021".into(),
                "--crate-type".into(),
                "lib".into(),
                "--crate-name".into(),
                "soldr_session_e2e".into(),
                "--emit=metadata".into(),
                "-C".into(),
                "metadata=ses1".into(),
                "--out-dir".into(),
                // Absolute, so the compile's lifecycle resolves a workspace
                // target dir the way a cargo-driven compile does (soldr#3224).
                project.join("target/debug/deps").display().to_string(),
                "src/lib.rs".into(),
            ];
            let mut env: Vec<SessionEnvVar> = soldr_core::core::snapshot_vars()
                .filter(|(k, _)| {
                    k != "RUSTUP_TOOLCHAIN"
                        && k != soldr_cache::cache_lib::SOLDR_BUILD_SESSION_ID_ENV_VAR
                })
                .map(|(key, value)| SessionEnvVar { key, value })
                .collect();
            env.push(SessionEnvVar {
                key: "RUSTUP_TOOLCHAIN".into(),
                value: pinned,
            });
            env.push(SessionEnvVar {
                key: soldr_cache::cache_lib::SOLDR_BUILD_SESSION_ID_ENV_VAR.into(),
                value: SESSION_ID.to_string(),
            });
            let start = super::SessionStart {
                program: rustc.display().to_string(),
                args,
                cwd: project.display().to_string(),
                env,
                clear_inherited_env: true,
                environment_policy: running_process::broker::protocol_v2::EnvironmentPolicy::Clear
                    as i32,
            };

            // Real embedded zccache service in an isolated temp root.
            let daemon = test_daemon_identity();
            let paths = SoldrPaths::with_root(temp.path().join("root"));
            let service = SoldrZccacheService::start(&paths, &daemon)
                .await
                .expect("start embedded zccache service");
            let db_path = temp.path().join("state.sqlite3");
            let batcher = EventBatcher::start(db_path.clone());

            // Drive the bridge and the client concurrently over one duplex
            // (join!, not spawn: the bridge borrows &service/&paths).
            let (mut client, server) = kernal_api::rt::tokio::io::duplex(1 << 20);
            let client_fut = async {
                let hello = encode_session_frame(
                    &SessionFrame {
                        kind: Some(session_frame::Kind::Start(start)),
                    },
                    0,
                )
                .expect("encode SessionStart");
                client.write_all(&hello).await.expect("send SessionStart");
                client.flush().await.expect("flush");
                read_until_exit(&mut client).await
            };

            let (bridge_res, (stdout, exit)) = kernal_api::rt::tokio::join!(
                serve_session_compile(server, &service, &paths, Some(&batcher)),
                client_fut
            );
            bridge_res.expect("bridge serve ok");

            assert_eq!(
                exit.code,
                0,
                "real rustc compile must succeed over SESSION; stdout={}",
                String::from_utf8_lossy(&stdout)
            );
            assert!(
                exit.metadata
                    .contains_key(crate::daemon::session_sink::META_CACHE_OUTCOME),
                "SessionExit.metadata carries cache_outcome (no observability regression)"
            );
            assert!(
                exit.metadata
                    .contains_key(crate::daemon::session_sink::META_COMPILE_ID),
                "SessionExit.metadata carries compile_id"
            );

            // soldr#3224: build history is aggregated from these events.
            // Before the fix the SESSION route recorded none, so every
            // `soldr daemon builds` row read `crates=0 slowest=(none)`.
            batcher.flush().await.expect("flush build-history events");
            let events = crate::daemon::db::list_events_for_session(&db_path, SESSION_ID)
                .expect("list build-history events");
            let kinds: Vec<EventKind> = events.iter().map(|event| event.kind.clone()).collect();
            // soldr#4703: CompileStart is no longer persisted to SQLite (kept
            // in EventBatcher's bounded in-memory ring buffer); CompileEnd is
            // persisted and carries the duration `builds slow` ranks by.
            assert_eq!(
                kinds,
                [EventKind::CompileEnd],
                "a SESSION compile persists CompileEnd to SQLite"
            );
            for event in &events {
                assert_eq!(event.crate_name.as_deref(), Some("soldr_session_e2e"));
            }
            assert!(
                events[0].duration_us.is_some(),
                "CompileEnd carries the duration `builds slow` ranks by"
            );
            let in_mem_kinds: Vec<EventKind> = batcher
                .recent_compile_events()
                .into_iter()
                .map(|event| event.kind)
                .collect();
            assert_eq!(
                in_mem_kinds,
                [EventKind::CompileStart, EventKind::CompileEnd],
                "in-memory ring buffer retains both CompileStart and CompileEnd"
            );
        });
}

#[test]
fn session_client_disconnect_mid_compile_aborts_without_reply() {
    kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let current_dir = std::env::current_dir().expect("cwd");
            let repo = current_dir
                .ancestors()
                .find(|c| c.join("rust-toolchain.toml").is_file())
                .expect("find repo rust-toolchain.toml");
            let pinned = crate::core::read_rust_toolchain_manifest(repo)
                .expect("read rust-toolchain.toml")
                .channel
                .expect("rust-toolchain.toml declares a channel");
            let rustc = crate::test_support::rustc_from_env_or_path();

            // A fresh isolated root guarantees a COLD compile — a real rustc
            // spawn, not an instant zccache hit — so the client-disconnect
            // deterministically wins the race against a still-pending compile.
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let project = temp.path().join("workspace");
            std::fs::create_dir_all(project.join("src")).expect("create src dir");
            std::fs::write(
                project.join("src/lib.rs"),
                "pub fn disc() -> u32 { 4242 }\n",
            )
            .expect("write source");

            let args: Vec<String> = vec![
                "--edition".into(),
                "2021".into(),
                "--crate-type".into(),
                "lib".into(),
                "--crate-name".into(),
                "soldr_session_disc".into(),
                "--emit=metadata".into(),
                "-C".into(),
                "metadata=disc1".into(),
                "--out-dir".into(),
                "target/debug/deps".into(),
                "src/lib.rs".into(),
            ];
            let mut env: Vec<SessionEnvVar> = soldr_core::core::snapshot_vars()
                .filter(|(k, _)| k != "RUSTUP_TOOLCHAIN")
                .map(|(key, value)| SessionEnvVar { key, value })
                .collect();
            env.push(SessionEnvVar {
                key: "RUSTUP_TOOLCHAIN".into(),
                value: pinned,
            });
            let start = super::SessionStart {
                program: rustc.display().to_string(),
                args,
                cwd: project.display().to_string(),
                env,
                clear_inherited_env: true,
                environment_policy: running_process::broker::protocol_v2::EnvironmentPolicy::Clear
                    as i32,
            };

            let daemon = test_daemon_identity();
            let paths = SoldrPaths::with_root(temp.path().join("root"));
            let service = SoldrZccacheService::start(&paths, &daemon)
                .await
                .expect("start embedded zccache service");

            let (mut client, server) = kernal_api::rt::tokio::io::duplex(1 << 20);
            let client_fut = async {
                let hello = encode_session_frame(
                    &SessionFrame {
                        kind: Some(session_frame::Kind::Start(start)),
                    },
                    0,
                )
                .expect("encode SessionStart");
                client.write_all(&hello).await.expect("send SessionStart");
                client.flush().await.expect("flush");
                // Close the write half before the compile can finish. The
                // daemon's disconnect probe (biased `select!`, reader first)
                // reads EOF while the zccache compile future is still pending
                // on the rustc spawn, so the disconnect deterministically
                // wins. The read half stays open so we can prove the daemon
                // shipped NO reply.
                client.shutdown().await.expect("shutdown write half");
                drain_frames_saw_exit(&mut client).await
            };

            let (bridge_res, saw_exit) = kernal_api::rt::tokio::join!(
                serve_session_compile(server, &service, &paths, None),
                client_fut
            );
            bridge_res.expect("bridge serve returns Ok even on client disconnect");
            assert!(
                !saw_exit,
                "a client that disconnected mid-compile must not receive an Exit frame — \
                     the SESSION path must cancel the in-flight compile, not run it to completion",
            );
        });
}

#[test]
fn session_compile_panic_emits_infra_stderr_and_exit_instead_of_silent_close() {
    kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let paths = SoldrPaths::with_root(temp.path().join("root"));
            let (mut client, mut server) = kernal_api::rt::tokio::io::duplex(1 << 16);

            let panic_fut = Box::pin(async {
                panic!("simulated internal compile task panic for soldr#4763");
                #[allow(unreachable_code)]
                Ok(crate::zccache_embedded::CompileDone {
                    exit_code: 0,
                    cached: false,
                    cache_outcome: 0,
                })
            });
            let (_output_tx, output_rx) = kernal_api::rt::tokio::sync::mpsc::unbounded_channel();

            let reader_fut = async {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut stderr = Vec::new();
                loop {
                    while let Some(decoded) =
                        try_decode_session_frame(&buf).expect("decode session frame")
                    {
                        let consumed = decoded.consumed;
                        let kind = decoded.frame.kind.clone();
                        buf.drain(..consumed);
                        match kind {
                            Some(session_frame::Kind::Stderr(b)) => stderr.extend_from_slice(&b),
                            Some(session_frame::Kind::Exit(exit)) => return (stderr, exit),
                            _ => {}
                        }
                    }
                    let n = client.read(&mut chunk).await.expect("read from bridge");
                    assert!(
                        n > 0,
                        "bridge must emit Stderr + infra Exit on panic instead of closing silently"
                    );
                    buf.extend_from_slice(&chunk[..n]);
                }
            };

            let (dispatch_res, (stderr, exit)) = kernal_api::rt::tokio::join!(
                super::dispatch_compile_future(
                    panic_fut,
                    output_rx,
                    &paths,
                    None,
                    &mut server,
                    None
                ),
                reader_fut
            );
            dispatch_res.expect("panicking compile future must be handled cleanly");
            assert_eq!(exit.code, super::SESSION_INFRA_EXIT_CODE);
            let stderr_text = String::from_utf8_lossy(&stderr);
            assert!(
                stderr_text.contains("simulated internal compile task panic for soldr#4763"),
                "expected panic message in Stderr frame, got: {stderr_text}"
            );
        });
}

async fn run_session_compile(
    service: &SoldrZccacheService,
    paths: &SoldrPaths,
    start: super::SessionStart,
) -> (Vec<u8>, SessionExit) {
    let (mut client, server) = kernal_api::rt::tokio::io::duplex(1 << 20);
    let client_fut = async {
        let hello = encode_session_frame(
            &SessionFrame {
                kind: Some(session_frame::Kind::Start(start)),
            },
            0,
        )
        .expect("encode SessionStart");
        client.write_all(&hello).await.expect("send SessionStart");
        client.flush().await.expect("flush SessionStart");
        read_until_exit(&mut client).await
    };
    let (serve_res, result) = kernal_api::rt::tokio::join!(
        serve_session_compile(server, service, paths, None),
        client_fut
    );
    serve_res.expect("serve_session_compile ok");
    result
}

fn pinned_session_env() -> Vec<SessionEnvVar> {
    let current_dir = std::env::current_dir().expect("cwd");
    let repo = current_dir
        .ancestors()
        .find(|c| c.join("rust-toolchain.toml").is_file())
        .expect("find repo rust-toolchain.toml");
    let pinned = crate::core::read_rust_toolchain_manifest(repo)
        .expect("read rust-toolchain.toml")
        .channel
        .expect("rust-toolchain.toml declares a channel");
    let mut env: Vec<SessionEnvVar> = soldr_core::core::snapshot_vars()
        .filter(|(k, _)| k != "RUSTUP_TOOLCHAIN")
        .map(|(key, value)| SessionEnvVar { key, value })
        .collect();
    env.push(SessionEnvVar {
        key: "RUSTUP_TOOLCHAIN".into(),
        value: pinned,
    });
    env
}

fn rustc_lib_args(
    crate_name: &str,
    tag: &str,
    out_dir: &std::path::Path,
    extra: &[String],
    src: &str,
) -> Vec<String> {
    let mut args = vec![
        "--edition".into(),
        "2021".into(),
        "--crate-type".into(),
        "lib".into(),
        "--crate-name".into(),
        crate_name.into(),
        "--emit=metadata,link".into(),
        "-C".into(),
        format!("metadata={tag}"),
        "-C".into(),
        format!("extra-filename=-{tag}"),
        "--out-dir".into(),
        out_dir.display().to_string(),
    ];
    args.extend(extra.iter().cloned());
    args.push(src.into());
    args
}

#[test]
fn session_compile_extern_crate_survives_corrupt_fjall_kv_and_exec_kv_collision() {
    kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let rustc = crate::test_support::rustc_from_env_or_path();
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let project = temp.path().join("workspace");
            let out_dir = project.join("target/debug/deps");
            std::fs::create_dir_all(project.join("src")).expect("create src dir");
            std::fs::create_dir_all(&out_dir).expect("create out dir");
            std::fs::write(
                project.join("src/dep.rs"),
                "pub fn answer() -> u32 { 4763 }\n",
            )
            .expect("write dep.rs");
            std::fs::write(
                project.join("src/app.rs"),
                "pub fn doubled() -> u32 { dep_4763::answer() * 2 }\n",
            )
            .expect("write app.rs");

            let daemon = test_daemon_identity();
            let paths = SoldrPaths::with_root(temp.path().join("root"));

            // Pre-populate BOTH a corrupt `fjall-kv/` (which previously panicked on the
            // Tokio worker thread on `--extern` compiles) and a legacy `kv/` directory.
            let version_root = crate::zccache_embedded::embedded_cache_root(&paths)
                .join(zccache::core::config::versioned_subdir());
            let corrupt_fjall = version_root.join(zccache::core::kv_store::FJALL_KV_DIR_NAME);
            std::fs::create_dir_all(corrupt_fjall.join("99.jnl")).expect("corrupt jnl dir");
            std::fs::create_dir_all(corrupt_fjall.join("keyspaces").join("not-a-number"))
                .expect("corrupt keyspace dir");
            std::fs::write(corrupt_fjall.join("version"), [b'F', b'J', b'L', 3])
                .expect("write version marker");
            std::fs::create_dir_all(version_root.join("kv").join("exec-probe-v1"))
                .expect("create exec kv dir");

            let service = SoldrZccacheService::start(&paths, &daemon)
                .await
                .expect("start embedded zccache service");
            let make_start = |args: Vec<String>| super::SessionStart {
                program: rustc.display().to_string(),
                args,
                cwd: project.display().to_string(),
                env: pinned_session_env(),
                clear_inherited_env: true,
                environment_policy: running_process::broker::protocol_v2::EnvironmentPolicy::Clear
                    as i32,
            };

            // 1. Compile `dep_4763` (no --extern) to produce an `.rmeta` + `.rlib`.
            let dep_args = rustc_lib_args("dep_4763", "dep4763", &out_dir, &[], "src/dep.rs");
            let (_, exit1) = run_session_compile(&service, &paths, make_start(dep_args)).await;
            assert_eq!(exit1.code, 0, "dep crate must compile cleanly");

            // 2. Compile `app_4763` WITH `--extern dep_4763=...rmeta`: must NOT
            //    panic or drop the SESSION relay despite corrupt `fjall-kv/`.
            let dep_rmeta = out_dir.join("libdep_4763-dep4763.rmeta");
            assert!(dep_rmeta.is_file(), "dep rmeta must exist");
            let app_extra = vec![
                "-L".into(),
                format!("dependency={}", out_dir.display()),
                "--extern".into(),
                format!("dep_4763={}", dep_rmeta.display()),
            ];
            let app_args =
                rustc_lib_args("app_4763", "app4763", &out_dir, &app_extra, "src/app.rs");
            let (_, exit2) = run_session_compile(&service, &paths, make_start(app_args)).await;
            assert_eq!(
                exit2.code, 0,
                "--extern crate must compile cleanly even with corrupt fjall-kv/ and existing kv/"
            );
            service
                .shutdown(zccache::embedded::ShutdownMode::Graceful)
                .await
                .expect("shutdown embedded service");
        });
}

#[path = "stream_tests.rs"]
mod stream_tests;

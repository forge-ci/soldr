//! soldr#3800: SESSION output is forwarded while the compile runs, so Cargo
//! sees rustc's `.rmeta` notification before the `.rlib` exists.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kernal_api::rt::tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use kernal_api::rt::tokio::sync::{mpsc, oneshot};
use running_process::broker::protocol_v2::{session_frame, SessionExit, SessionFrame};
use running_process::broker::session_codec::{encode_session_frame, try_decode_session_frame};

use super::{pinned_session_env, rustc_lib_args, test_daemon_identity};
use crate::core::SoldrPaths;
use crate::zccache_embedded::{CompileDone, CompileOutput, SoldrZccacheService};

const DONE: CompileDone = CompileDone {
    exit_code: 0,
    cached: false,
    cache_outcome: crate::daemon::protocol::CacheOutcome::Miss,
};

fn runtime() -> kernal_api::rt::tokio::runtime::Runtime {
    kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// Decodes `SessionFrame`s off a client stream one at a time.
struct FrameReader<R> {
    stream: R,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    fn new(stream: R) -> Self {
        Self {
            stream,
            buf: Vec::new(),
        }
    }

    /// The next frame, or `None` at EOF.
    async fn next(&mut self) -> Option<session_frame::Kind> {
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(decoded) = try_decode_session_frame(&self.buf).expect("decode frame") {
                let consumed = decoded.consumed;
                let kind = decoded.frame.kind.clone();
                self.buf.drain(..consumed);
                return kind;
            }
            let n = self.stream.read(&mut chunk).await.expect("read frames");
            if n == 0 {
                return None;
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }
}

/// The compile cannot finish until the client has seen its first chunk. The
/// buffered relay deadlocks here; the streaming relay completes.
#[test]
fn output_reaches_the_client_before_the_compile_finishes() {
    runtime().block_on(async {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().join("root"));
        let (client, mut server) = kernal_api::rt::tokio::io::duplex(1 << 16);
        let (output_tx, output_rx) = mpsc::unbounded_channel();
        let (seen_tx, seen_rx) = oneshot::channel::<()>();
        let compile = Box::pin(async move {
            output_tx
                .send(CompileOutput::Stderr(b"{\"emit\":\"metadata\"}\n".to_vec()))
                .expect("send");
            seen_rx.await.expect("client saw the first chunk");
            // A signal note is emitted just before Done; it must precede Exit.
            output_tx
                .send(CompileOutput::Stderr(b"note: signal\n".to_vec()))
                .expect("send");
            Ok(DONE)
        });
        let client_fut = async {
            let mut frames = FrameReader::new(client);
            let first = frames.next().await;
            assert!(
                matches!(&first, Some(session_frame::Kind::Stderr(b)) if b == b"{\"emit\":\"metadata\"}\n"),
                "first frame is the live chunk, got {first:?}"
            );
            seen_tx.send(()).expect("compile still waiting");
            let second = frames.next().await;
            assert!(
                matches!(&second, Some(session_frame::Kind::Stderr(b)) if b == b"note: signal\n"),
                "the final stderr chunk precedes Exit, got {second:?}"
            );
            assert!(matches!(
                frames.next().await,
                Some(session_frame::Kind::Exit(SessionExit { code: 0, .. }))
            ));
        };
        let (res, ()) = kernal_api::rt::tokio::time::timeout(Duration::from_secs(30), async {
            kernal_api::rt::tokio::join!(
                super::super::dispatch_compile_future(
                    compile,
                    output_rx,
                    &paths,
                    None,
                    &mut server,
                    None
                ),
                client_fut
            )
        })
        .await
        .expect("streaming relay must not wait for the compile before writing output");
        res.expect("dispatch ok");
    });
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A wrapper that disappears after reading some streamed output still cancels
/// the compile, and gets no `Exit`.
#[test]
fn disconnect_mid_stream_drops_the_compile() {
    runtime().block_on(async {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().join("root"));
        let (client, mut server) = kernal_api::rt::tokio::io::duplex(1 << 16);
        let (output_tx, output_rx) = mpsc::unbounded_channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = DropFlag(Arc::clone(&dropped));
        let compile = Box::pin(async move {
            let _flag = flag;
            output_tx
                .send(CompileOutput::Stdout(b"partial".to_vec()))
                .expect("send");
            kernal_api::rt::tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok(DONE)
        });
        let client_fut = async {
            let mut frames = FrameReader::new(client);
            let first = frames.next().await;
            assert!(matches!(first, Some(session_frame::Kind::Stdout(_))));
            drop(frames);
        };
        let (res, ()) = kernal_api::rt::tokio::time::timeout(Duration::from_secs(30), async {
            kernal_api::rt::tokio::join!(
                super::super::dispatch_compile_future(
                    compile,
                    output_rx,
                    &paths,
                    None,
                    &mut server,
                    None
                ),
                client_fut
            )
        })
        .await
        .expect("disconnect must cancel promptly");
        res.expect("a client disconnect is not a daemon error");
        assert!(
            dropped.load(Ordering::SeqCst),
            "compile future dropped on disconnect"
        );
    });
}

/// A body heavy enough in optimized codegen that the `.rlib` is clearly later
/// than the `.rmeta`.
fn heavy_source() -> String {
    let mut src = String::new();
    for i in 0..400 {
        let rotate = i % 63 + 1;
        let modulus = i % 7;
        src.push_str(&format!(
            "#[inline(never)] pub fn f{i}(x: &[u64]) -> u64 {{ let mut a = {i}u64; \
             for (j, v) in x.iter().enumerate() {{ \
             a = a.wrapping_mul(6364136223846793005).wrapping_add(*v ^ j as u64).rotate_left({rotate}); \
             if a % 7 == {modulus} {{ a ^= a >> 13; }} }} a }}\n"
        ));
    }
    src
}

#[derive(Debug, Default)]
struct Observed {
    stderr: Vec<u8>,
    /// (rmeta exists, rlib exists) when the metadata notification arrived.
    at_metadata: Option<(bool, bool)>,
    exit: Option<SessionExit>,
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
async fn observe_compile(
    service: &SoldrZccacheService,
    paths: &SoldrPaths,
    start: super::super::SessionStart,
    rmeta: &std::path::Path,
    rlib: &std::path::Path,
) -> Observed {
    let (client, server) = kernal_api::rt::tokio::io::duplex(1 << 20);
    let client_fut = async {
        let (read, mut write) = kernal_api::rt::tokio::io::split(client);
        let hello = encode_session_frame(
            &SessionFrame {
                kind: Some(session_frame::Kind::Start(start)),
            },
            0,
        )
        .expect("encode SessionStart");
        write.write_all(&hello).await.expect("send SessionStart");
        write.flush().await.expect("flush");
        let mut frames = FrameReader::new(read);
        let mut observed = Observed::default();
        while let Some(kind) = frames.next().await {
            match kind {
                session_frame::Kind::Stderr(bytes) => {
                    if observed.at_metadata.is_none()
                        && bytes
                            .windows(b"\"emit\":\"metadata\"".len())
                            .any(|w| w == b"\"emit\":\"metadata\"")
                    {
                        observed.at_metadata = Some((rmeta.is_file(), rlib.is_file()));
                    }
                    observed.stderr.extend_from_slice(&bytes);
                }
                session_frame::Kind::Exit(exit) => {
                    observed.exit = Some(exit);
                    break;
                }
                _ => {}
            }
        }
        observed
    };
    let (serve, observed) = kernal_api::rt::tokio::join!(
        super::super::serve_session_compile(server, service, paths, None),
        client_fut
    );
    serve.expect("serve_session_compile ok");
    observed
}

#[test]
fn session_compile_forwards_metadata_artifact_before_exit() {
    runtime().block_on(async {
        let rustc = crate::test_support::rustc_from_env_or_path();
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let project = temp.path().join("workspace");
        let out_dir = project.join("target/debug/deps");
        std::fs::create_dir_all(project.join("src")).expect("create src");
        std::fs::create_dir_all(&out_dir).expect("create out dir");
        std::fs::write(project.join("src/lib.rs"), heavy_source()).expect("write source");

        let paths = SoldrPaths::with_root(temp.path().join("root"));
        let service = SoldrZccacheService::start(&paths)
            .await
            .expect("start embedded zccache service");
        let extra: Vec<String> = [
            "--json=artifacts",
            "--error-format=json",
            "-C",
            "opt-level=3",
            "-C",
            "codegen-units=1",
        ]
        .map(String::from)
        .to_vec();
        let args = rustc_lib_args("soldr_rmeta3800", "r3800", &out_dir, &extra, "src/lib.rs");
        let start = || super::super::SessionStart {
            program: rustc.display().to_string(),
            args: args.clone(),
            cwd: project.display().to_string(),
            env: pinned_session_env(),
            clear_inherited_env: true,
            environment_policy: running_process::broker::protocol_v2::EnvironmentPolicy::Clear
                as i32,
        };
        let rmeta = out_dir.join("libsoldr_rmeta3800-r3800.rmeta");
        let rlib = out_dir.join("libsoldr_rmeta3800-r3800.rlib");

        let cold = observe_compile(&service, &paths, start(), &rmeta, &rlib).await;
        let exit = cold.exit.as_ref().expect("cold compile sends Exit");
        assert_eq!(
            exit.code,
            0,
            "cold compile succeeds; stderr={}",
            String::from_utf8_lossy(&cold.stderr)
        );
        assert_eq!(
            cold.at_metadata,
            Some((true, false)),
            "the metadata notification must arrive while codegen still runs: the \
             .rmeta published, the .rlib not yet (soldr#3800)"
        );
        assert!(rlib.is_file(), "the rlib exists once Exit arrives");

        let warm = observe_compile(&service, &paths, start(), &rmeta, &rlib).await;
        assert_eq!(warm.exit.as_ref().map(|exit| exit.code), Some(0));
        assert_eq!(
            warm.stderr, cold.stderr,
            "a cache hit replays the same stderr bytes the live compile streamed"
        );
        service
            .shutdown(zccache::embedded::ShutdownMode::Graceful)
            .await
            .expect("shutdown embedded service");
    });
}

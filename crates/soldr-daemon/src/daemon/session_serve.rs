//! SESSION `0x5350` compile serve — the codec-bridge (soldr#2388 Step 6c / #2365).
//!
//! fable5's answer-A ruling: a SESSION compile is a **transport swap**, not a new
//! execution path. This handler reads the opening `SessionStart` (raw rustc argv +
//! env + cwd carried on the wire), converts it with the *shared* daemon-side
//! parser ([`build_compile_request_from`]), runs it through the **embedded zccache
//! service** — the same execution the retired direct-IPC compile verb used — and streams
//! stdout/stderr back as `SessionFrame`s *while the compile runs* (soldr#3800, via
//! [`forward_while_compiling`]), then the terminal `Exit`, through a
//! [`SessionCompileSink`]. There is **no spawned child at the session layer**;
//! zccache owns any rustc child internally.
//!
//! Failure attribution (no-silent-fallback invariant): a compile-service error is
//! rendered as a `SessionFrame::Stderr` diagnostic plus a terminal `Exit` carrying
//! the distinct [`SESSION_INFRA_EXIT_CODE`] — never a silent close, and never a
//! bare compiler verdict.

use kernal_api::log::tracing;
use kernal_api::rt::tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use kernal_api::rt::tokio::sync::mpsc::UnboundedReceiver;

use running_process::broker::protocol_v2::{session_frame, SessionStart};
use running_process::broker::session_codec::try_decode_session_frame;

use crate::core::SoldrPaths;
use crate::daemon::compile_delivery::UndeliveredKind;
use crate::daemon::compile_request::build_compile_request_from;
use crate::daemon::compile_sink::CompileOutputSink;
use crate::daemon::disconnect::{
    race_against_disconnect, race_compile_with_lifecycle, record_undelivered, DispatchOutcome,
};
use crate::daemon::event_batcher::EventBatcher;
use crate::daemon::server::next_compile_id;
use crate::daemon::session_sink::SessionCompileSink;
use crate::daemon::session_stream::{
    finish_stream, forward_while_compiling, report_write_failure, PumpOutcome, StreamContext,
    StreamStats,
};
use crate::zccache_embedded::{CompileDone, CompileOutput, SoldrZccacheService};

/// Distinct nonzero exit surfaced when the SESSION compile fails for an
/// infrastructure reason (compile-service error / protocol error) rather than a
/// compiler verdict. Chosen outside rustc's own exit range so the wrapper can
/// attribute it to soldr, not to the code being compiled.
pub(crate) const SESSION_INFRA_EXIT_CODE: i32 = 111;
/// `cache_outcome` sentinel for an infra failure (not a real cache decision).
const SESSION_INFRA_CACHE_OUTCOME: crate::daemon::protocol::CacheOutcome =
    crate::daemon::protocol::CacheOutcome::InfraFailure;

/// Serve one SESSION compile connection: read the opening `SessionStart`, build
/// the request via the shared parser, and dispatch it through the embedded
/// zccache service, streaming output back as `SessionFrame`s.
///
/// # Errors
///
/// A transport error, or a protocol error reading the opening frame. A
/// compile-service error is NOT an `Err` — it is reported to the client as a
/// diagnostic `Stderr` + infra `Exit` (never a silent close).
pub(crate) async fn serve_session_compile<IO>(
    mut io: IO,
    compile_service: &SoldrZccacheService,
    paths: &SoldrPaths,
    event_batcher: Option<&EventBatcher>,
) -> std::io::Result<()>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    let start = read_session_start(&mut io).await?;
    let recv_unix_ms = soldr_core::startup_profile::unix_ms_now();

    #[cfg(debug_assertions)]
    test_pause_after_session_start(&start).await;

    // SessionStart carries the command the client would have exec'd:
    // `program` is the compiler path, `args` the compiler arguments. The shared
    // parser expects `[compiler, ...args]` (argv[0] = compiler).
    let mut argv = Vec::with_capacity(start.args.len() + 1);
    argv.push(start.program);
    argv.extend(start.args);
    let env: Vec<(String, String)> = start
        .env
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect();
    let req = build_compile_request_from(&argv, start.cwd, env);

    let profiling_crate = soldr_core::startup_profile::profiling_enabled_in(&req.env).then(|| {
        soldr_core::startup_profile::crate_name_from_args(&req.args)
            .unwrap_or_default()
            .to_string()
    });
    let dispatch =
        dispatch_compile_session_boxed(compile_service, paths, req, &mut io, event_batcher);
    if let Some(crate_name) = profiling_crate {
        return crate::daemon::compile_profile::scope(crate_name, recv_unix_ms, dispatch).await;
    }
    dispatch.await
}

/// Heap-box `dispatch_compile_session` behind a non-inlined callee boundary so
/// `serve_session_compile` and `serve_session_connection` stay small even
/// without LLVM stack-slot coloring (soldr#4993).
#[inline(never)]
fn dispatch_compile_session_boxed<'a, IO>(
    compile_service: &'a SoldrZccacheService,
    paths: &'a SoldrPaths,
    req: crate::daemon::protocol::CompileRequest,
    io: &'a mut IO,
    event_batcher: Option<&'a EventBatcher>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + 'a>>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    Box::pin(dispatch_compile_session(
        compile_service,
        paths,
        req,
        io,
        event_batcher,
    ))
}

#[cfg(debug_assertions)]
async fn test_pause_after_session_start(start: &SessionStart) {
    let value = |name: &str| {
        start
            .env
            .iter()
            .find(|entry| entry.key == name)
            .map(|entry| entry.value.as_str())
    };
    let Some(milliseconds) = value("SOLDR_TEST_SESSION_COMPILE_PAUSE_MS")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
    else {
        return;
    };
    if let Some(path) = value("SOLDR_TEST_SESSION_COMPILE_READY_FILE") {
        let _ = std::fs::write(path, b"session-started\n");
    }
    kernal_api::rt::tokio::time::sleep(std::time::Duration::from_millis(milliseconds)).await;
}

/// Catch unwinding panics inside an `Unpin` compile future so a daemon-side
/// panic never silently drops the SESSION relay before emitting a diagnostic
/// `Stderr` + terminal infra `Exit` frame (soldr#4763).
struct CatchUnwindFuture<F>(F);

impl<F: std::future::Future + Unpin> std::future::Future for CatchUnwindFuture<F> {
    type Output = Result<F::Output, String>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let inner = &mut self.get_mut().0;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::pin::Pin::new(inner).poll(cx)
        })) {
            Ok(std::task::Poll::Ready(out)) => std::task::Poll::Ready(Ok(out)),
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Err(payload) => std::task::Poll::Ready(Err(panic_payload_message(payload))),
        }
    }
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Run `req` through the embedded zccache service and stream its output as
/// `SessionFrame`s while it runs, via `SoldrZccacheService::compile_streaming`
/// and [`forward_while_compiling`] (soldr#3800).
///
/// Cancel-on-disconnect (soldr#2388 Step 9): the compile is raced against the
/// client's read side via [`race_against_disconnect`] (or
/// [`race_compile_with_lifecycle`], which records build history around it). A wrapper that dies
/// mid-compile closes its end of the relayed SESSION connection; the daemon
/// sees EOF and drops the zccache future at the `select!` boundary, so the
/// rustc child it owns is reaped instead of running to completion for output
/// no one will read. Without this the SESSION path — the one Phase 2 wants to
/// make the default — silently violated "kill client mid-compile → daemon
/// cancels that unit" while the control path honored it.
async fn dispatch_compile_session<IO>(
    compile_service: &SoldrZccacheService,
    paths: &SoldrPaths,
    req: crate::daemon::protocol::CompileRequest,
    io: &mut IO,
    event_batcher: Option<&EventBatcher>,
) -> std::io::Result<()>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    let lifecycle = req.lifecycle.clone();
    // Unbounded: zccache's callback is synchronous and must never drop output.
    // The pump drains it as fast as the client reads.
    let (output_tx, output_rx) = kernal_api::rt::tokio::sync::mpsc::unbounded_channel();
    // Box the compile future behind a non-inlined callee boundary before it
    // enters the disconnect `select!` so the caller never reserves stack space
    // for the inner compile state machine (soldr#4993).
    let compile_fut = compile_request_boxed(compile_service, req, output_tx);
    dispatch_compile_future(compile_fut, output_rx, paths, lifecycle, io, event_batcher).await
}

#[inline(never)]
fn compile_request_boxed<'a>(
    compile_service: &'a SoldrZccacheService,
    req: crate::daemon::protocol::CompileRequest,
    output_tx: kernal_api::rt::tokio::sync::mpsc::UnboundedSender<CompileOutput>,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<CompileDone, crate::zccache_embedded::EmbeddedServiceError>,
            > + Send
            + 'a,
    >,
> {
    Box::pin(compile_service.compile_streaming(req, move |output| {
        let _ = output_tx.send(output);
    }))
}

async fn dispatch_compile_future<IO, F>(
    compile_fut: F,
    mut output: UnboundedReceiver<CompileOutput>,
    paths: &SoldrPaths,
    lifecycle: Option<crate::daemon::protocol::CompileLifecycle>,
    io: &mut IO,
    event_batcher: Option<&EventBatcher>,
) -> std::io::Result<()>
where
    IO: AsyncRead + AsyncWrite + Unpin,
    F: std::future::Future<
            Output = Result<CompileDone, crate::zccache_embedded::EmbeddedServiceError>,
        > + Unpin,
{
    let compile_id = next_compile_id();
    let ctx = StreamContext {
        paths,
        compile_id: &compile_id,
        lifecycle: lifecycle.as_ref(),
        inner_started: std::time::Instant::now(),
        total: std::time::Instant::now(),
    };
    // The read half watches for the wrapper going away while the write half
    // forwards output; both halves are live for the whole compile.
    let (mut reader, mut writer) = kernal_api::rt::tokio::io::split(&mut *io);
    let mut sink = SessionCompileSink::new(&mut writer);
    let mut stats = StreamStats::default();
    let pump = forward_while_compiling(
        &mut sink,
        &mut output,
        CatchUnwindFuture(compile_fut),
        &mut stats,
    );
    // soldr#3224: record CompileStart/CompileEnd for build history. This is
    // the route every cacheable compile takes; the legacy control-wire path was
    // the only one recording them, so every `soldr daemon builds` row read
    // `crates=0 slowest=(none)`.
    let outcome = match event_batcher {
        Some(batcher) => {
            race_compile_with_lifecycle(&mut reader, pump, lifecycle.as_ref(), batcher).await
        }
        None => race_against_disconnect(&mut reader, pump).await,
    };
    match outcome {
        DispatchOutcome::Completed(PumpOutcome::Finished(Ok(Ok(done)))) => {
            finish_stream(&mut sink, done, &stats, &ctx).await
        }
        DispatchOutcome::Completed(PumpOutcome::Finished(Ok(Err(err)))) => {
            // Infra failure — report it to the client, never a silent close and
            // never a compiler verdict (fable5 no-silent-fallback / infra≠verdict).
            // Output already streamed stays; the infra Exit follows it.
            let msg = format!(
                "soldr: SESSION compile could not run (infrastructure error, not a \
                 compiler error): {err}\n"
            );
            emit_infra_failure(&mut sink, &msg, &compile_id).await
        }
        DispatchOutcome::Completed(PumpOutcome::Finished(Err(panic_msg))) => {
            // soldr#4763: an unwinding panic inside a compile task previously
            // dropped the socket with zero frames written, surfacing as an
            // opaque `SESSION relay closed before Exit`. Emit an explicit
            // infra diagnostic + terminal Exit instead.
            tracing::error!(
                target: "soldr::daemon::compile_stream",
                compile_id = compile_id.as_str(),
                panic = panic_msg.as_str(),
                "SESSION compile task panicked",
            );
            let msg = format!(
                "soldr: SESSION compile panicked inside soldr-daemon (infrastructure error, \
                 not a compiler error): {panic_msg}\n"
            );
            emit_infra_failure(&mut sink, &msg, &compile_id).await
        }
        DispatchOutcome::Completed(PumpOutcome::WriteFailed(err)) => {
            // The compile future was dropped inside the pump, reaping rustc.
            Err(report_write_failure(&ctx, "stream_chunk", err, None))
        }
        DispatchOutcome::ClientDisconnected(reason) => {
            // The wrapper is gone — the relayed SESSION connection closed
            // mid-compile, so the embedded zccache future was dropped at the
            // `select!` boundary and its rustc child reaped. Don't write a
            // reply into a dead pipe; record the disconnect so postmortems can
            // count it.
            record_undelivered(
                paths,
                &compile_id,
                lifecycle.as_ref(),
                ctx.inner_started,
                UndeliveredKind::ClientDisconnected,
                &reason.detail(),
                None,
            );
            tracing::info!(
                target: "soldr::daemon::compile_stream",
                compile_id = compile_id.as_str(),
                reason = reason.detail().as_str(),
                "SESSION client disconnected during compile — aborting in-flight work",
            );
            Ok(())
        }
    }
}

/// Report an infrastructure failure as a `Stderr` diagnostic plus the distinct
/// [`SESSION_INFRA_EXIT_CODE`] `Exit`.
async fn emit_infra_failure<W: AsyncWrite + Unpin>(
    sink: &mut SessionCompileSink<'_, W>,
    msg: &str,
    compile_id: &str,
) -> std::io::Result<()> {
    sink.emit_stderr_chunk(msg.as_bytes()).await?;
    sink.emit_done(
        SESSION_INFRA_EXIT_CODE,
        false,
        SESSION_INFRA_CACHE_OUTCOME,
        compile_id,
    )
    .await
}

/// Read the mandatory opening `SessionStart` frame off `io` using the sans-io
/// `session_codec` (`try_decode_session_frame`) over a growing read buffer —
/// exactly `[1][u32 len][Frame{0x5350}]` bytes, no over-read past the frame.
async fn read_session_start<IO>(io: &mut IO) -> std::io::Result<SessionStart>
where
    IO: AsyncRead + Unpin,
{
    let mut buf: Vec<u8> = Vec::new();
    // Heap-allocate the read scratch buffer so it does not inflate the
    // `serve_session_compile` async state machine across `.await` (soldr#4993).
    let mut chunk = vec![0u8; 4096];
    loop {
        match try_decode_session_frame(&buf) {
            Ok(Some(decoded)) => {
                return match decoded.frame.kind {
                    Some(session_frame::Kind::Start(start)) => Ok(start),
                    other => Err(std::io::Error::other(format!(
                        "SESSION must open with SessionStart, got {other:?}"
                    ))),
                };
            }
            Ok(None) => {
                let n = io.read(&mut chunk).await?;
                if n == 0 {
                    return Err(std::io::Error::other(
                        "SESSION connection closed before SessionStart",
                    ));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) => {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, err));
            }
        }
    }
}

#[cfg(test)]
mod tests;

//! Live SESSION relay of a running compile (soldr#3800).
//!
//! The daemon used to wait for the whole compile (codegen, link, staged
//! publication) before writing a single `SessionFrame`, so Cargo saw rustc's
//! `{"emit":"metadata"}` notification only when the `.rlib` was already done
//! and lost its rmeta pipelining on every cold build. [`forward_while_compiling`]
//! writes each output chunk as soon as the embedded service produces it, and
//! [`finish_stream`] writes the terminal `Exit` with the per-compile telemetry
//! the buffered path recorded.
//!
//! Disconnect handling is unchanged: the pump runs inside
//! [`crate::daemon::disconnect::race_against_disconnect`] on the read half of
//! the connection, so a wrapper that goes away still drops the compile.

use kernal_api::rt::tokio::io::AsyncWrite;
use kernal_api::rt::tokio::sync::mpsc::UnboundedReceiver;

use crate::daemon::compile_sink::CompileOutputSink;
use crate::daemon::protocol::{CompileLifecycle, CHUNK_BYTES};
use crate::daemon::session_sink::SessionCompileSink;
use crate::zccache_embedded::{CompileDone, CompileOutput};

/// How [`forward_while_compiling`] ended.
pub(crate) enum PumpOutcome<T> {
    /// The compile future finished and every chunk it produced was written.
    Finished(T),
    /// Writing a chunk failed. The compile future has been dropped, which
    /// reaps its compiler child: nobody is left to read its output.
    WriteFailed(std::io::Error),
}

/// Bytes, frames and write time per stream, for `compile_trace`.
#[derive(Debug, Default)]
pub(crate) struct StreamStats {
    stdout_bytes: usize,
    stderr_bytes: usize,
    stdout_chunks: usize,
    stderr_chunks: usize,
    stdout_write_us: u64,
    stderr_write_us: u64,
}

/// Drive `compile` and, while it runs, write every chunk arriving on `output`
/// to `sink`. Output is preferred over completion (`biased`), and whatever is
/// still queued when the compile finishes is written before returning, so no
/// chunk is lost or reordered relative to the terminal `Exit`.
pub(crate) async fn forward_while_compiling<W, F>(
    sink: &mut SessionCompileSink<'_, W>,
    output: &mut UnboundedReceiver<CompileOutput>,
    compile: F,
    stats: &mut StreamStats,
) -> PumpOutcome<F::Output>
where
    W: AsyncWrite + Unpin,
    F: std::future::Future + Unpin,
{
    let mut compile = compile;
    loop {
        kernal_api::rt::tokio::select! {
            biased;
            Some(chunk) = output.recv() => {
                if let Err(err) = emit(sink, chunk, stats).await {
                    return PumpOutcome::WriteFailed(err);
                }
            }
            result = &mut compile => {
                while let Ok(chunk) = output.try_recv() {
                    if let Err(err) = emit(sink, chunk, stats).await {
                        return PumpOutcome::WriteFailed(err);
                    }
                }
                return PumpOutcome::Finished(result);
            }
        }
    }
}

async fn emit<W: AsyncWrite + Unpin>(
    sink: &mut SessionCompileSink<'_, W>,
    chunk: CompileOutput,
    stats: &mut StreamStats,
) -> std::io::Result<()> {
    let started = std::time::Instant::now();
    let (is_stdout, bytes) = match chunk {
        CompileOutput::Stdout(bytes) => (true, bytes),
        CompileOutput::Stderr(bytes) => (false, bytes),
    };
    for piece in bytes.chunks(CHUNK_BYTES) {
        if is_stdout {
            sink.emit_stdout_chunk(piece).await?;
        } else {
            sink.emit_stderr_chunk(piece).await?;
        }
    }
    let elapsed = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let frames = bytes.len().div_ceil(CHUNK_BYTES);
    if is_stdout {
        stats.stdout_bytes += bytes.len();
        stats.stdout_chunks += frames;
        stats.stdout_write_us = stats.stdout_write_us.saturating_add(elapsed);
    } else {
        stats.stderr_bytes += bytes.len();
        stats.stderr_chunks += frames;
        stats.stderr_write_us = stats.stderr_write_us.saturating_add(elapsed);
    }
    Ok(())
}

/// Per-compile context for [`finish_stream`] and write-failure attribution.
pub(crate) struct StreamContext<'a> {
    pub(crate) paths: &'a crate::core::SoldrPaths,
    pub(crate) compile_id: &'a str,
    pub(crate) lifecycle: Option<&'a CompileLifecycle>,
    pub(crate) inner_started: std::time::Instant,
    pub(crate) total: std::time::Instant,
}

/// Write the terminal `Exit` for a streamed compile and record its telemetry.
pub(crate) async fn finish_stream<W: AsyncWrite + Unpin>(
    sink: &mut SessionCompileSink<'_, W>,
    done: CompileDone,
    stats: &StreamStats,
    ctx: &StreamContext<'_>,
) -> std::io::Result<()> {
    kernal_api::log::tracing::debug!(
        target: "soldr::daemon::compile_stream",
        exit_code = done.exit_code,
        cached = done.cached,
        cache_outcome = done.cache_outcome.to_wire(),
        stdout_bytes = stats.stdout_bytes,
        stderr_bytes = stats.stderr_bytes,
        stdout_chunks = stats.stdout_chunks,
        stderr_chunks = stats.stderr_chunks,
        "compile done — streaming reply complete",
    );
    let record = |name: &str, value: u64| {
        crate::daemon::compile_trace::record(name, value, ctx.compile_id);
    };
    record("wire_stdout", stats.stdout_write_us);
    record("wire_stderr", stats.stderr_write_us);
    let wire_done_started = std::time::Instant::now();
    let res = sink
        .emit_done(
            done.exit_code,
            done.cached,
            done.cache_outcome,
            ctx.compile_id,
        )
        .await
        .map_err(|err| report_write_failure(ctx, "done", err, Some(done.exit_code)));
    record("wire_done", micros(wire_done_started));
    record("total_dispatch", micros(ctx.total));
    // Co-record per-compile output bytes for cross-axis analysis.
    record("stdout_bytes", stats.stdout_bytes as u64);
    record("stderr_bytes", stats.stderr_bytes as u64);
    res
}

/// Record a reply that could not be written (soldr#1857). `exit_code` is
/// `None` when the write failed while the compile was still running.
pub(crate) fn report_write_failure(
    ctx: &StreamContext<'_>,
    stage: &str,
    err: std::io::Error,
    exit_code: Option<i32>,
) -> std::io::Error {
    crate::daemon::disconnect::report_reply_write_failure(
        ctx.paths,
        ctx.compile_id,
        ctx.lifecycle,
        ctx.inner_started,
        stage,
        err,
        exit_code,
    )
}

fn micros(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

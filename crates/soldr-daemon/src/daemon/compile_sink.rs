//! Output sink for streamed compile results (soldr#2388).
//!
//! Streams an embedded-zccache compile's stdout, stderr, and exit through
//! [`CompileOutputSink`]. Its implementation (`session_sink::SessionCompileSink`)
//! encodes `SessionFrame::Stdout/Stderr/Exit` via `session_codec` with
//! `cache_outcome` / `compile_id` on `SessionExit.metadata`.
//!
//! Transport-only: execution stays in the embedded zccache service, and
//! per-compile telemetry (`compile_trace`, tracing) stays in the caller.

/// Transport for one compile's streamed output. The daemon's compile engine is
/// generic over this so the embedded-zccache execution is shared across wires.
///
/// `async fn` in a crate-internal trait: the `async_fn_in_trait` lint warns
/// about the absent `Send` bound for *public* traits; this trait never leaves
/// the crate and its only callers `.await` the futures inline on the daemon's
/// own task, so the auto-trait leakage the lint guards against cannot occur.
#[allow(async_fn_in_trait)]
pub(crate) trait CompileOutputSink {
    /// Emit one stdout chunk (already sized to at most `CHUNK_BYTES`).
    async fn emit_stdout_chunk(&mut self, chunk: &[u8]) -> std::io::Result<()>;
    /// Emit one stderr chunk.
    async fn emit_stderr_chunk(&mut self, chunk: &[u8]) -> std::io::Result<()>;
    /// Emit the terminal result: exit code, cache attribution, and the
    /// per-compile id, which the SESSION sink carries on `SessionExit.metadata`.
    async fn emit_done(
        &mut self,
        exit_code: i32,
        cached: bool,
        cache_outcome: crate::daemon::protocol::CacheOutcome,
        compile_id: &str,
    ) -> std::io::Result<()>;
}

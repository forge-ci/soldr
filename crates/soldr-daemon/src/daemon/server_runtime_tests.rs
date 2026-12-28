//! Regression tests for soldr#4993: cross-platform 8 MiB daemon Tokio worker
//! stacks and bounded compile-path async future sizes.

use super::{build_daemon_runtime, DAEMON_WORKER_STACK_SIZE_BYTES};

/// Recursive stack probe that touches every 4 KiB page across `depth` frames of
/// 64 KiB each so it cannot skip a guard page on any OS.
#[inline(never)]
fn probe_worker_stack(depth: usize, seed: u8) -> u8 {
    let mut frame = [seed; 64 * 1024];
    for offset in (0..frame.len()).step_by(4096) {
        frame[offset] = seed.wrapping_add((offset >> 12) as u8);
    }
    let touched = std::hint::black_box(&frame);
    let local = touched[0] ^ touched[frame.len() - 1];
    if depth <= 1 {
        local
    } else {
        local ^ probe_worker_stack(depth - 1, local.wrapping_add(1))
    }
}

/// The daemon runtime must provision at least an 8 MiB stack on every platform
/// (soldr#4993).
#[test]
fn daemon_worker_stack_size_constant_is_at_least_8_mib() {
    const {
        assert!(
            DAEMON_WORKER_STACK_SIZE_BYTES >= 8 * 1024 * 1024,
            "DAEMON_WORKER_STACK_SIZE_BYTES must be >= 8 MiB"
        );
    }
    assert_eq!(
        std::hint::black_box(DAEMON_WORKER_STACK_SIZE_BYTES),
        8 * 1024 * 1024
    );
}

/// A 3 MiB worker-thread stack probe (48 x 64 KiB frames) overflows Tokio's
/// default 2 MiB worker stack (SIGABRT) and succeeds on the 8 MiB daemon worker
/// stack configured for soldr#4993.
#[test]
fn daemon_runtime_worker_supports_deep_stack_frame() {
    let runtime = build_daemon_runtime(1, 2).expect("build daemon runtime");
    let handle = runtime.spawn(async { probe_worker_stack(48, 0x5a) });
    let checksum = runtime
        .block_on(handle)
        .expect("worker task must not panic or overflow stack");
    std::hint::black_box(checksum);
}

fn future_size_of<A, F: std::future::Future>(_: impl FnOnce(A) -> F) -> usize {
    std::mem::size_of::<F>()
}

/// Guard the top-level compile-path future sizes so async additions cannot
/// silently re-inflate daemon worker stack frames (soldr#4993).
#[test]
fn compile_path_future_sizes_stay_bounded() {
    use crate::core::SoldrPaths;
    use crate::daemon::event_batcher::EventBatcher;
    use crate::daemon::protocol::CompileRequest;
    use crate::daemon::session_endpoint::{
        serve_session_connection, CompileServiceReadiness, SessionMux,
    };
    use crate::daemon::session_serve::serve_session_compile;
    use crate::zccache_embedded::SoldrZccacheService;
    use kernal_api::rt::tokio::io::DuplexStream;

    let serve_session_connection_size = future_size_of(
        |(io, readiness, paths, mux): (
            DuplexStream,
            &CompileServiceReadiness,
            &SoldrPaths,
            &SessionMux,
        )| { serve_session_connection(io, readiness, paths, mux) },
    );
    let serve_session_compile_size = future_size_of(
        |(io, service, paths, batcher): (
            DuplexStream,
            &SoldrZccacheService,
            &SoldrPaths,
            Option<&EventBatcher>,
        )| { serve_session_compile(io, service, paths, batcher) },
    );
    let soldr_zccache_compile_size =
        future_size_of(|(service, req): (&SoldrZccacheService, CompileRequest)| {
            service.compile(req)
        });
    let zccache_compile_size = future_size_of(
        |(service, req): (
            &zccache::embedded::ZccacheService,
            zccache::embedded::CompileRequest,
        )| { service.compile(req) },
    );
    let zccache_compile_with_options_size = future_size_of(
        |(service, req, opts): (
            &zccache::embedded::ZccacheService,
            zccache::embedded::CompileRequest,
            zccache::embedded::CompileOptions,
        )| { service.compile_with_options(req, opts) },
    );
    let zccache_compile_streaming_size = future_size_of(
        |(service, req, opts): (
            &zccache::embedded::ZccacheService,
            zccache::embedded::CompileRequest,
            zccache::embedded::CompileOptions,
        )| { service.compile_streaming_with_options(req, opts, |_chunk| {}) },
    );

    // Top-level daemon session/adapter futures must stay well under 4 KiB
    // (before soldr#4993, inline 4 KiB read buffers and unboxed dispatch pushed
    // `serve_session_connection` to 4,944 B and `serve_session_compile` to
    // 4,688 B).
    const MAX_SESSION_AND_ADAPTER_FUTURE_BYTES: usize = 4 * 1024;
    // Embedded zccache compile futures must stay under 16 KiB even in
    // unoptimized debug builds.
    const MAX_EMBEDDED_COMPILE_FUTURE_BYTES: usize = 16 * 1024;

    assert!(
        serve_session_connection_size <= MAX_SESSION_AND_ADAPTER_FUTURE_BYTES,
        "serve_session_connection future size {serve_session_connection_size} exceeds \
         {MAX_SESSION_AND_ADAPTER_FUTURE_BYTES} bytes"
    );
    assert!(
        serve_session_compile_size <= MAX_SESSION_AND_ADAPTER_FUTURE_BYTES,
        "serve_session_compile future size {serve_session_compile_size} exceeds \
         {MAX_SESSION_AND_ADAPTER_FUTURE_BYTES} bytes"
    );
    assert!(
        soldr_zccache_compile_size <= MAX_SESSION_AND_ADAPTER_FUTURE_BYTES,
        "SoldrZccacheService::compile future size {soldr_zccache_compile_size} exceeds \
         {MAX_SESSION_AND_ADAPTER_FUTURE_BYTES} bytes"
    );
    assert!(
        zccache_compile_size <= MAX_EMBEDDED_COMPILE_FUTURE_BYTES,
        "ZccacheService::compile future size {zccache_compile_size} exceeds \
         {MAX_EMBEDDED_COMPILE_FUTURE_BYTES} bytes"
    );
    assert!(
        zccache_compile_with_options_size <= MAX_EMBEDDED_COMPILE_FUTURE_BYTES,
        "ZccacheService::compile_with_options future size {zccache_compile_with_options_size} \
         exceeds {MAX_EMBEDDED_COMPILE_FUTURE_BYTES} bytes"
    );
    assert!(
        zccache_compile_streaming_size <= MAX_EMBEDDED_COMPILE_FUTURE_BYTES,
        "ZccacheService::compile_streaming_with_options future size \
         {zccache_compile_streaming_size} exceeds {MAX_EMBEDDED_COMPILE_FUTURE_BYTES} bytes"
    );
}

/// soldr#5665: graceful shutdown must wait (bounded) for active
/// resident-capacity leases to release instead of severing them immediately
/// when `inflight_compiles == 0`.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn drain_inflight_activity_waits_for_active_resident_lease_to_release() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let temp = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    let paths = crate::core::SoldrPaths::with_root(temp.path().to_path_buf());
    let leases = Arc::new(AtomicUsize::new(1));
    let releaser_leases = Arc::clone(&leases);
    let releaser = kernal_api::rt::tokio::spawn(async move {
        kernal_api::rt::tokio::time::sleep(Duration::from_millis(50)).await;
        releaser_leases.store(0, Ordering::Release);
    });

    let started = Instant::now();
    let drained = super::drain_inflight_activity_with(
        &paths,
        || 0,
        || leases.load(Ordering::Acquire),
        Duration::from_secs(2),
        Duration::from_millis(10),
        "test-graceful-shutdown",
    )
    .await;
    releaser.await.expect("releaser task");
    assert!(drained, "drain should succeed once resident lease releases");
    assert!(
        started.elapsed() >= Duration::from_millis(40),
        "drain returned before resident lease released: {:?}",
        started.elapsed()
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn drain_inflight_activity_bounds_stuck_resident_lease() {
    use std::time::{Duration, Instant};

    let temp = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    let paths = crate::core::SoldrPaths::with_root(temp.path().to_path_buf());
    let started = Instant::now();
    let drained = super::drain_inflight_activity_with(
        &paths,
        || 0,
        || 1,
        Duration::from_millis(80),
        Duration::from_millis(10),
        "test-bounded-shutdown",
    )
    .await;
    assert!(!drained, "stuck resident lease must hit drain timeout");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "stuck resident lease drain must stay bounded: {:?}",
        started.elapsed()
    );
}

# Stream Download Architecture

`crates/soldr-fetch/src/fetch/stream_download.rs` implements bounded-memory response-body downloads for release and toolchain assets.

Metadata requests retain short response-wide deadlines. Archive payloads use `stream_download` instead: every received chunk resets the idle timer, so healthy multi-gigabyte transfers are not terminated by elapsed wall time, while stalled or truncated responses remain retryable.

## Transparent HTTP Range Segmentation and Fallback Safety

`stream_response_to_temp_file` (and `stream_response_to_temp_file_with_safety_timeout`) transparently attempts N-way HTTP `Range` segmentation before falling back to single-stream download. Centralizing request construction and download policy in `stream_download` lets every asset fetcher (`syslib_common.rs`, `xwin_cache.rs`, `archive.rs`, `llvm.rs`, `zig.rs`, `apple_sdk.rs`, `rustup_init.rs`, `manifest_lookup.rs`) inherit segmented transfers without call-site changes.

When an already-sent `Response` reaches `stream_response_to_temp_file`, its `Content-Length` and `Accept-Ranges` headers are already available without an extra probe request:

1. If the headers indicate a large, range-capable payload, `stream_download` leaves the original response body unread and issues N parallel `Range` requests through an internal client.
2. If segmentation is skipped or fails for any reason, the unread original `Response` is streamed by the single-stream loop.

Because segmentation can only add a parallel fast path and never discards the working single-stream response before completion, it is enabled by default with an opt-out environment switch (`SOLDR_SEGMENTED_DOWNLOAD=0`). Against typical CDN origins (`media.githubusercontent.com`, GitHub release signed URLs), single-stream transfers plateau near ~2 MB/s while N-way segmentation scales through N=16 (~8–10x throughput, matching `aria2c -x16`).

## Protocol Inheritance (HTTP/1.x vs Negotiated HTTP/2+)

Some callers pin `AssetProtocol::Http1Only` on their single-stream client to avoid large-binary transfer stalls on certain origins, while others allow protocol negotiation. Because the segmented fan-out builds its own client and only receives the caller's completed `Response`, it infers the protocol policy from `response.version()`:

- If the initial response negotiated HTTP/1.x (either pinned or server-chosen), the segmented client pins HTTP/1-only.
- If the initial response negotiated HTTP/2+, the segmented client allows free protocol negotiation.

This preserves caller protocol pins without threading extra parameters through every call site.

## Three Clocks per Segment Attempt

Each segment attempt is governed by three independent clocks:

1. **Connect / TTFB (`SOLDR_DOWNLOAD_CONNECT_TIMEOUT_SECS`, default 10 s)** — spans request issuance to first response headers, re-armed on every redirect hop. Because automatic redirect handling shares one future across all hops, the segmented client disables automatic redirects (`redirect::Policy::none()`) and follows hops manually via `send_with_hop_timeout`, each under its own timeout. Expiry triggers a normal per-segment retry.
2. **Stall watchdog (`SOLDR_DOWNLOAD_STALL_TIMEOUT_SECS`, default 30 s)** — arms once body streaming starts (after headers arrive) and resets on every received chunk. Slow TLS handshakes or slow origin TTFB are bounded by clock 1, not clock 2.
3. **Whole-operation deadline (`SOLDR_DOWNLOAD_TIMEOUT_SECS`, disabled by default)** — spans the entire `stream_response_to_temp_file` call, covering both segmented attempts and any single-stream fallback.

Time spent waiting for a connection-pool permit does not count against any clock: a segment acquires its permit first and only then starts clock 1, preventing busy-pool FIFO queueing from producing spurious connect timeouts.

## Two Connection Pools (Bulk vs Quick)

Two process-wide, non-borrowing pools bound total concurrent connections:

- **Bulk (`SOLDR_DOWNLOAD_MAX_SOCKETS`, default 16)** — serves every segment of a segmented download and any single-stream download above the quick threshold or with unknown `Content-Length`. Clocks, retries, and permit preemption apply here.
- **Quick (`SOLDR_DOWNLOAD_QUICK_POOL`, default 4)** — plain FIFO with no preemption. Serves control-plane requests (catalogue JSON, API probes, redirect-resolution HEADs) and whole downloads whose known `Content-Length` is at or below `SOLDR_DOWNLOAD_QUICK_THRESHOLD_BYTES` (default 4 MiB).

The quick threshold also serves as the minimum size for segmentation, so there is a single size boundary: anything small enough for Quick is never segmented. Responses without `Content-Length` always route to Bulk so an unbounded transfer cannot starve Quick.

There is no cross-pool borrowing; total concurrent payload + control connections are bounded by `bulk + quick`. This keeps small catalogue/manifest fetches responsive while `soldr prepare` saturates Bulk with large toolchain bundles.

## Permit Preemption (Bulk Only)

A Bulk permit starts in the `PENDING` state while connecting across redirect hops, and transitions to `STREAMING` once the first payload byte is ready to be read. `STREAMING` permits are never preempted; Quick permits enter `STREAMING` immediately on acquisition.

A background scheduler tick (~1 s) may preempt a `PENDING` Bulk permit for a waiting FIFO caller only when all three conditions hold:

1. At least one waiter is queued.
2. The holder has been `PENDING` for at least the ~2 s grace period.
3. The holder has been preempted fewer than 2 times (anti-livelock cap, after which it becomes non-preemptible so uniformly slow networks still converge).

Preemption is not treated as an error: the preempted segment re-queues FIFO for a fresh permit without consuming its per-segment retry budget, and preemptions are tracked separately from retries. Tail hedging (speculatively duplicating slow pending segments onto idle permits) is intentionally omitted to keep the state machine simple.

## Cross-Origin Redirects Strip `Authorization`

Because the segmented client follows redirects manually, `send_with_hop_timeout` compares `(scheme, host, port)` between the original URL and each resolved redirect target. Any `Authorization: Bearer` header (supplied via `SOLDR_TOOLCHAIN_AUTH_TOKEN`) is sent only on same-origin hops and stripped on cross-origin redirects, matching standard HTTP client security behavior.

## Three Independent Control Switches

Three orthogonal controls govern separate layers:

1. **Slicing (`SOLDR_SEGMENTED_DOWNLOAD`)** — controls whether large, range-capable downloads are split into N parallel requests. Disabling slicing forces single-connection transfers, while still respecting pool limits.
2. **Capping (`SOLDR_DOWNLOAD_MAX_SOCKETS`, `SOLDR_DOWNLOAD_QUICK_POOL`)** — sets the concurrency limit for each pool. Setting a pool to `0` disables pooling for that pool entirely (no permits, bookkeeping, or scheduler tick).
3. **QoS (Bulk vs Quick routing and Bulk preemption)** — governs allocation and reclamation of contested capacity whenever capping is active.

## Environment Knobs

Every knob falls back to its default when unset or unparseable; for the two pool-size knobs, `0` is an explicit sentinel meaning uncapped.

| Knob | Env var | Default | Unit |
|---|---|---|---|
| Enable/disable segmentation | `SOLDR_SEGMENTED_DOWNLOAD` | enabled (`off`/`0`/`false`/`no` disables) | bool |
| Segment count | `SOLDR_SEGMENTED_DOWNLOAD_N` | `16` | count, clamped to `[2, 16]` |
| Connect/TTFB timeout | `SOLDR_DOWNLOAD_CONNECT_TIMEOUT_SECS` | `10` | seconds |
| Stall watchdog | `SOLDR_DOWNLOAD_STALL_TIMEOUT_SECS` | `30` | seconds |
| Per-segment retry limit | `SOLDR_DOWNLOAD_SEGMENT_RETRIES` | `3` | count, clamped to `[0, 10]` |
| Whole-operation deadline | `SOLDR_DOWNLOAD_TIMEOUT_SECS` | disabled | seconds |
| Bulk pool size | `SOLDR_DOWNLOAD_MAX_SOCKETS` | `16` | count, `0` = uncapped |
| Quick pool size | `SOLDR_DOWNLOAD_QUICK_POOL` | `4` | count, `0` = uncapped |
| Quick / segmentation threshold | `SOLDR_DOWNLOAD_QUICK_THRESHOLD_BYTES` | `4194304` (4 MiB) | bytes |
| Bearer auth token | `SOLDR_TOOLCHAIN_AUTH_TOKEN` | unset | token string |

## Retry Composition

Per-segment retries operate as an inner layer inside a single `stream_response_to_temp_file` call and do not multiply with outer `fetch::retry::with_backoff` / `with_asset_backoff` wrappers:

- A stalled or failed segment retries only its own byte range, resuming from bytes already written.
- Preemptions re-queue without incrementing the retry counter.
- The outer caller retry loop is reached only if segmented transfer exhausts its per-segment retries *and* the single-stream fallback also fails.

## Implementation Notes

- **Scheduler-task lifecycle**: `SocketPool::new` spawns its preemption tick without a shutdown handle; this is appropriate for process-wide singletons but would need cancellation support if pools were ever created per request.
- **Positional file writes**: `write_at` / `write_at_all` execute synchronous positional I/O on the async task rather than `tokio::task::spawn_blocking`, which is sufficient for current local disk write sizes.
- **No URL probe reuse**: Each request and redirect hop resolves independently rather than caching resolved redirect URLs across segments, preserving per-hop origin checks for `Authorization`.

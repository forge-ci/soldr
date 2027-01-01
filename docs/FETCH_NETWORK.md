# Fetch network boundary

All production HTTP client traffic goes through `soldr-fetch`. The boundary is
`crates/soldr-fetch/src/fetch/stream_download.rs` and the few modules split out
of it. Callers choose a bounded control request or a streamed asset request.
They do not build clients, send requests, or write their own retry loop around
a client.

Control requests use distinct connection, header, and small-body deadlines.
Asset downloads use a connection/header deadline, a progress-resetting idle
watchdog, and a six-hour global safety ceiling. They stream directly into a
temporary file while incrementally computing SHA-256; callers only receive a
completed temporary file after the stream succeeds. A failed asset attempt is
therefore retried from a clean temporary file, never resumed from unverified
partial bytes.

## Typed failures (#6008)

`SoldrError::Network` holds a `NetworkError`: a `NetworkFailureKind`, the HTTP
status and `Retry-After` if there were any, whether a repeat can help, and a
message for people. The kinds have the same names as in
`.github/scripts/network_client.py`, and a test compares the two lists.

- **The kind comes from a type or a status, never from a message.**
  `kernal_api::http::failure_kind` walks the error's source chain. Use
  `NetworkFailureKind::Other` where there is no type to read.
- **Retry decisions read `is_retryable()`.** A 4xx answer is final, except 408,
  425 and 429. GitHub's 403 counts as `rate-limited`. A rejected certificate has
  the kind `tls` and is final too.
- **A wrong digest or size is never retried.** It is not a network error.
- **Every failed attempt is logged** with its kind, never with a token, a query
  or user information.

## Enforcement

`ban_raw_network_access` covers the production code of every Soldr crate.
Exceptions are exact module paths in the lint, each with a reason. Some may only
read a response body that the boundary handed to them. Servers
(`kernal_api::http_server`), local IPC and tests are out of scope.

A dependency guard (`tests/test_fetch_network_boundary.py`) also keeps the HTTP
client features owned by `soldr-fetch` and `reqwest` out of every manifest.

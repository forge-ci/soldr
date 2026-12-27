# Async Typed Command Execution (`soldr#5548`, `forge-ci/ci.yml#737`)

This document specifies Soldr's managed async command transport, lifecycle
state machine, and proof assumptions for typed tool families across Rust and
Python.

## Canonical Chain

```
validated constructor options + AsyncCommandPolicy
  -> named async operation (`git.worktree_state().await?` / `await git.worktree_state()`)
  -> pure, side-effect-free ToolManifest::render(...)
  -> async execution layer (canonicalize workspace trust, spawn owned process tree)
  -> concurrent bounded stdout/stderr drain + single monotonic deadline + cancellation
  -> eagerly decoded typed outcome
```

No public synchronous command twins exist on migrated tool families (`Git`,
`CargoStreamClient`, `AsyncGitClient`, `AsyncCargoClient`). Synchronous OS/CLI
entrypoints own one outer Tokio runtime boundary (`drive_from_sync_entrypoint`),
never a nested runtime inside library code.

## Separation of Pure Serialization and Lifecycle Transitions

### Pure Serialization Layer (Zero I/O, Zero Side Effects)

- Registered manifests (`crates/soldr-core/src/core/tools/<tool>/manifest.rs`
  and `ci/_tools/async_*_manifest.py`) alone spell executable names, flags,
  argument boundaries, and environment keys.
- Option validation (closed enums, `Revision`, `CommitId`, pathspec NUL/empty
  checks) runs synchronously before launch without touching the filesystem or
  spawning processes.
- Blocking filesystem resolution (e.g. canonicalizing a workspace root for
  `RepositoryTrust::Workspace`) is deferred to the async execution layer
  (`tokio::fs::canonicalize`) under the operation's single monotonic deadline.

### Execution Lifecycle State Machine

Each invocation transitions monotonically through:

```
Admitted
  ├─(pre-cancelled)──────────────────────────────► Terminal(Cancelled, spawned=false)
  ├─(canonicalize / resolve fails or times out)──► Terminal(TimedOut | IoFailed)
  └─(spawn_owned_async)
      ├─(ENOENT)─────────────────────────────────► Terminal(SpawnFailed(NotFound))
      ├─(other spawn error)──────────────────────► Terminal(SpawnFailed(kind))
      └─Running(owned_pgid_or_tree, stdout_rx, stderr_rx)
          ├─(both pipes EOF & child exits)───────► Terminal(Completed(status))
          ├─(stdout/stderr exceeds cap)──────────► Teardown(OutputLimitExceeded)
          ├─(monotonic deadline expires)─────────► Teardown(TimedOut)
          ├─(CancellationToken / task cancel)────► Teardown(Cancelled)
          └─(future / stream dropped)────────────► DropKill(kill_process_group_now)

Teardown(primary_reason) [bounded by cleanup_budget]
  ├─ signal owned process group (SIGTERM) / Windows descendant tree
  ├─ wait asynchronously up to min(100ms, cleanup_budget)
  ├─ escalate (SIGKILL to owned process group / TerminateProcess)
  ├─ reap root child within remaining cleanup_budget
  └─► Terminal(primary_reason, partial_output, cleanup_verified)
```

### Invariants

1. **Single terminal outcome:** every invocation ends in exactly one
   `TerminationReason` (`Completed`, `TimedOut`, `Cancelled`,
   `OutputLimitExceeded`, `SpawnFailed`, `IoFailed`).
2. **Primary reason preserved:** a subsequent teardown or pipe close error
   never overwrites the primary failure (`TimedOut`, `Cancelled`,
   `OutputLimitExceeded`).
3. **No incomplete drain labeled success:** if the root child exits while a
   descendant still holds stdout/stderr open, the invocation stays in `Running`
   until pipes reach EOF, the monotonic deadline expires, or cancellation
   terminates the owned process group.
4. **Zero leaked tasks:** structured concurrency drives stdout/stderr drains
   and child waits inside the caller's future (no detached background tasks).
5. **Bounded backpressure:** buffered operations enforce explicit
   `OutputLimits`; streaming operations pull chunks on demand directly from
   the OS pipe (`AsyncCommandStream::next_chunk` / `async for`).
6. **Scoped process-tree ownership:** only the child's own newly created
   process group (Unix `process_group(0)` / `start_new_session=True`) or
   identity-verified Windows descendant tree is signaled — never unrelated
   processes.

## Explicit Proof & OS Assumptions

- **Single-thread fairness:** Tokio's `current_thread` runtime and Python's
  `asyncio` event loop make progress on sibling tasks/coroutines as long as no
  transport step executes unbounded blocking syscalls on the executor thread.
- **Unix process groups:** requires the child not to call `setsid()` /
  `setpgid()` into a new session outside the parent-assigned process group;
  Linux additionally arms `PR_SET_PDEATHSIG(SIGKILL)` against parent crash.
- **Windows descendants:** verified tree termination uses ToolHelp snapshots
  and `(pid, creation_filetime)` identity tokens (`soldr-platform`), bounded by
  `cleanup_budget`.
- **External tool semantics:** Git and Cargo output formats depend on the
  installed tool version on `PATH`; malformed or unexpected output is decoded
  fail-closed into typed `InvalidOutput` / `MALFORMED_OUTPUT` errors and never
  treated as attestation credit.

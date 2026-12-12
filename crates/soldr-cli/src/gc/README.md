# `soldr-cli::gc`

Garbage collection for the soldr cache: the `soldr gc` command surface and the
automatic sweeper that runs alongside builds.

| File | Responsibility |
|---|---|
| `mod.rs` | Module wiring and the `gc` command entry points |
| `auto.rs` | The automatic sweeper — throttling, root-wide maintenance lease, and the tiered passes |
| `pressure.rs` | Disk-pressure override (<10% free, hysteresis to 15%, <5% loud critical warning) backed by precomputed SQLite shortlist with per-target locking, per-volume lock, and no-progress cooldown (soldr#4227, soldr#4489 §3) |
| `inventory_sync.rs` | Off-pressure-path SQLite target inventory reconciliation, private `SOLDR_CACHE_DIR` root inbox draining, and local git ancestry merge-evidence verification (soldr#4227, soldr#4489 §4) |
| `purge.rs` | Explicit `soldr gc purge` (`--all`, `--older-than`, `--larger-than`) |
| `rustup_toolchain.rs` | `gc purge --kind rustup_toolchain` (soldr#3507) — enumerates the caller + managed rustup homes, protects the active/default/pin toolchains, and delegates deletion to `rustup toolchain uninstall` |. `--unused-days N` keeps toolchains used within N days (stamps from `toolchain_store.rs`, soldr#4027)
| `disk.rs` | Free-space probing that decides which pressure tier applies |
| `cargo_native.rs` | `cargo`-native GC (`registry/src`, git checkouts) and `gc sweep` |
| `target_walker.rs`, `walks.rs` | Directory traversal used to size and prune `target/` trees |
| `discovery.rs` | Bridges the `target_walker` into registry-shaped rows so auto-GC sees targets the registry never recorded |
| `stale_targets.rs` | `auto_gc.stale_target_days` pass (default 3 days): evicts idle `target/` dirs (measured from soldr's last-build record, not mtime) and idle private `SOLDR_CACHE_DIR` roots regardless of disk pressure, once a day, then runs the dedupe pass (soldr#4031, soldr#4489 §2) |
| `target_dedupe.rs` | Content-addressed dedupe of immutable `deps/` and build-script `out/` artifacts across worktrees, `soldr gc dedupe`, shared/unique byte accounting (soldr#4033) |
| `root_registry.rs` | Host registry of private `SOLDR_CACHE_DIR` roots under `~/.soldr/roots/` (one JSON record per root, hourly `last_used` refresh) (soldr#4828) |
| `orphan_roots.rs` | `soldr gc roots [--purge]` and the hourly auto pass: finds registered roots, `~/.soldr/scopes/*` and roots left in temp/scratch dirs, and reclaims the idle (single-name files only; hardlinked toolchain-store files are ignored), unlocked, unreferenced ones. The auto pass deletes only scopes and temp/scratch roots; `SOLDR_ORPHAN_ROOT_GC_HOURS` (default 24, `0` = off) (soldr#4828) |
| `tests.rs` | Shared unit tests for the module |

## Auto-GC ordering

`run_auto_gc_background` gates legacy root-wide maintenance (scratch, stale
versions, offline event prune, install source, offline cook GC) behind the
root-wide `MaintenanceLease` / `build_active` check, while target stale removal
(Spec §2) and disk-pressure override (Spec §3) always proceed using per-target
non-blocking `.cargo-lock` probes so an active build in checkout A never
starves GC of idle checkout B.

Tier-0 work is unconditional and bounded: it runs even when the volume is above
the pressure trigger, so nothing can grow without limit between firings.
Anything gated behind a tier is best-effort by design.

Default disk-pressure headroom scales to volume capacity; custom absolute
thresholds remain absolute unless a percentage is configured. See
[`docs/API.md`](../../../../docs/API.md#invocation-fallback-and-cargo-volume-gc-issue-323).

## Scratch reclamation

`sweep_stale_scratch` reclaims aged entries from the scratch root
(`core::temp`). Scratch deliberately lives *beside* the cache rather than inside
it — same filesystem, so `temp` → `cache` renames stay atomic, but outside
`<cache>/**` so cache maintenance cannot reach into it. That isolation is why
this sweep has to exist: no other pass will ever see those files.

It is deliberately **not** gated on the state DB existing. A machine whose DB
was never created is exactly where scratch accumulates unnoticed.

# Managed frontend admission (#4980)

Use `ZCCACHE_FRONTEND_JOBS=adaptive soldr cargo build` to try the scheduler.
Unset the variable to restore the existing managed default for subsequent
builds, including on a running daemon. An explicit integer keeps its existing
meaning. Set 1 for deterministic diagnostics. Cargo job limits, codegen
units, Nextest and the runner borrowing switch are independent.

The wrapper samples available parallelism, cgroup CPU quota and memory
headroom on every invocation. The daemon removes the transport values
before cache lookup. On an eligible nightly or dev compiler miss, a callback
on the embedded host permit samples the worker after admission. A stable
compiler, a probe, a build script, a Dylint driver or a unit with its own
concurrency flag receives no adaptive arguments. Uncached routes such as
`soldr --no-cache cargo build` bypass this policy.

The smaller client and worker budgets bound new reservations. The daemon
charges each extra worker a whole slot from the same ledger as other
compilers and resident work. It tries 8, 4, 2 then 1 without waiting for
optional workers. Cancellation, errors and normal exit drop the same guard.
Existing compilers retain their widths when available CPU falls.

The following are trial settings. A waiting compiler or high worker PSI
(memory some/full 1/0.1%, CPU 20/10%) suppresses growth. Leave 2 GiB plus
the unit's measured peak (1 GiB initially) available, then allow one extra
worker per quarter of the peak, at least 256 MiB. Unknown headroom gives
one worker. Previous compiler occupancy below 250 ms, 1 s or 3 s caps the
next launch at 1, 2 or 4 respectively. The bounded 4096-key timing
map lives in the daemon. See `frontend unit=` in daemon-spawn.log for the
caller and worker limits, queue depth, wait, previous duration, chosen width
and reason. The wrapper cannot transfer the daemon's CPU accounting to a
different cgroup. Check placement separately.

## Pilot decision

Keep the current compiler default. Hold broader runner rollout. The
[workspace runner trial](https://github.com/forge-ci/soldr/issues/4981#issuecomment-7688076999)
crossed the small-job p95 rollback threshold. The synthetic results below
favor runner-only throughput, with considerable variation and a slower
host-service probe. Adaptive scheduling did reduce CPU consumption in the
joint run. It did not give a consistent latency win.

All measurements used Linux on a shared Threadripper 3990X,
nightly-2026-08-15, tmpfs, incremental and cook hydration off. Each fixture
is a standalone Rust 2024 library with debug info disabled. Generate N
functions by substituting i from 0 through N−1 into
`pub fn f{i}(x:usize)->usize{(0..x).map(|n|n+{i}).sum()}`.
The test checks that f23(5) equals 125.

### Width sweep

[Raw width samples](frontend-widths.csv) use 750 functions per crate.
Run one client, then two simultaneously with separate workspaces, targets
and eight-CPU client affinity (32–39), sharing a wider daemon. Reverse
client count and width order for the second pass. Each batch starts with
an empty target. Change a source comment per invocation to force a miss.
Use `soldr cargo` with build, edit and rebuild, check, clippy, then
test --no-run, all with --lib and --offline. Run the resulting tests.
Each test executable passed. The shared daemon reports aggregate cache
counts, which may appear in both concurrent logs or only one. All reported
counts were misses. Default and fixed 8 have the same effective setting.

| Clients | Width | Build s | Edit s | Check s | Clippy s | Test compile s | Jobs/h | CPU s/batch |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | default | 1.33 | 1.13 | .93 | 1.01 | 1.06 | 3298 | .60 |
| 1 | 1 | 1.43 | 1.73 | 1.13 | 1.01 | 1.21 | 2768 | .65 |
| 1 | 2 | 1.34 | 1.33 | 1.03 | .95 | 1.15 | 3110 | .57 |
| 1 | 4 | 1.20 | 1.23 | .93 | .93 | 1.06 | 3365 | .57 |
| 1 | 8 | 1.15 | 1.12 | .93 | .95 | 1.04 | 3465 | .55 |
| 1 | adaptive | 1.25 | 1.32 | .97 | .94 | 1.18 | 3177 | .57 |
| 2 | default | 1.19 | 1.27 | .94 | 1.01 | 1.09 | 6540 | 1.06 |
| 2 | 1 | 1.41 | 1.35 | 1.05 | 1.07 | 1.54 | 5612 | 1.07 |
| 2 | 2 | 1.39 | 1.42 | 1.51 | 1.08 | 1.22 | 5437 | 1.09 |
| 2 | 4 | 1.31 | 1.30 | 1.08 | .96 | 1.18 | 6176 | 1.09 |
| 2 | 8 | 1.31 | 1.27 | .95 | .96 | 1.11 | 6423 | 1.10 |
| 2 | adaptive | 1.48 | 1.47 | 1.12 | 1.06 | 1.25 | 5624 | 1.11 |

Wall times are two-sample means. CPU approximates client plus daemon and
reaped child time. Sampled RSS sums observed compiler, client and daemon
RSS and can double-count shared pages. Launch time includes setup through
first compiler observation. A question mark denotes an unobserved value.

### Independent runner and compiler switches (#4981)

[Raw paired runs](frontend-joint.csv) are in ABCD then DCBA order.
Each batch uses a 12-CPU parent on CPUs 32–43, one 1-CPU hard peer and
three simultaneous isolated services. Each has a private home, daemon,
empty compiler store and target, and a ready SDK. Service weights are
1212 for the 3,800-function crate and 303 for each of two 750-function
crates. Baseline quotas are 4 and 2 CPUs, borrowing ceilings 8 and 4.
Nextest width stayed at 4. Use `soldr cargo build --locked --offline --lib`
cold, repeat in an empty target, then add an integer constant and change
its value on each subsequent edit. Each small job runs four edits and each
large one runs one. Every daemon was in its client's cgroup.

| Cell | Large cold s, paired | Jobs/h | Large p50/p95 s | Small p50/p95 s | CPU s/batch | Peak GiB | Service p95 ms |
|---|---|---:|---:|---:|---:|---:|---:|
| A control | 4.32 / 8.19 | 4011 | 3.67 / 8.19 | 1.85 / 6.33 | 68.05 | 4.69 | 14.82 |
| B runner | 5.07 / 5.69 | 5109 | 2.67 / 5.69 | 1.32 / 3.97 | 61.56 | 4.63 | 25.20 |
| C compiler | 5.12 / 7.18 | 4731 | 3.74 / 7.18 | 1.40 / 3.73 | 47.08 | 4.46 | 15.40 |
| D combined | 7.58 / 6.19 | 4665 | 3.61 / 7.58 | 1.36 / 5.39 | 52.84 | 4.59 | 16.49 |

The two cold pairs disagree on direction for every treatment against A.
P95 uses nearest rank across phases (six large and 24 small observations
per cell). Jobs/hour extrapolates 15 build invocations per batch. CPU
includes the hard peer and uses the pool counter delta. Service time
measures a local systemd status query. CSV cgroup counters are cumulative.
Launch delay is the first observed compiler time and includes cold startup.
Only eligible adaptive misses report actual admission wait. There is no
hosted queue measurement. No OOM kills or retries occurred. I/O some
avg10 was zero at batch end.

All 24 cold builds missed. Their archives matched byte-for-byte across
policies for each size. All 24 warm replays hit and matched their cold
SHA-256. The remaining 72 edits missed. Pressure held adaptive cold runs
at one worker. A separate constrained-client probe saw a wider daemon
later launch eight frontend workers, a fixed override of four work on
a two-CPU client and stable 1.98.1 receive no nightly flag.

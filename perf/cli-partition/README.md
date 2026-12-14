# Measuring the Soldr workspace

This Linux experiment measures the time from launching Soldr to completing
a build of Soldr itself (#4960). Read [PERF.md](../../PERF.md) before running
it. The downstream Perf Matrix has different fixtures and cache objectives.

## Reproducing the baseline

Use a quiet worker with the pinned nightly, a fixed installed Soldr, Git,
GNU sed, uv, and enough scratch space for a second target tree. Run from
the repository root. Choose a **new** path outside the checkout.

```bash
bash perf/cli-partition/baseline.sh /tmp/soldr-baseline-4961 15c597c9c1d88fb9e890580e1058523a8fac5458
```

The script takes a Git archive so edits never reach the checkout. It runs
one build at a time. It leaves the archive, target tree and results in that
directory. Keep the same Soldr version and compiler settings across layouts.
Leave the Cargo and Soldr job budgets at their defaults. Incremental
compilation is off throughout so each dirty compilation unit is fully rebuilt.

1. Build the CLI with an empty target tree and compiler cache bypassed.
   Cold here refers to compiled artifacts. Package downloads and the OS
   page cache may be warm.
2. Compile all workspace tests without running them, retaining the first
   build's artifacts. This counts moved unit tests and the additional
   test configuration of the library. Compare identical test inventories.
3. Three times, clean workspace packages only and rebuild the CLI, keeping
   third-party artifacts. Then change the GC pressure threshold, the
   dispatcher disk threshold and a public symbol in soldr-core one at a
   time. Each edit has distinct content. Check the rebuilt package list
   for each scenario. The source states accumulate across iterations.
4. Repeat the workspace clean and CLI build twice with normal managed caching.
   Inspect the measured HIT and MISS totals. The first managed run may
   already have hits from earlier sessions. Cargo-fresh dependencies and
   Soldr cache hits are distinct.

To measure another workload, run the driver from the disposable archive.
Supply driver options before the source revision. The remaining arguments
after the new output directory are Cargo arguments.

```bash
uv run --no-project --python 3.13 python "$repo/ci/cli_partition.py" \
    --expect soldr-cli "$sha" results/check check -p soldr-cli
```

Each invocation writes a log, the Cargo timing report and a JSON sample.
Keep paths, flags and logs private until reviewed for publication. A failed
build, stale report, empty rebuild, absent expected package or unexpected
cache mode invalidates the sample. The parser reads the pinned nightly's
embedded UNIT_DATA. Update the fixture if that format changes.

## Reading the measurements

- Use wall seconds for comparisons. Unit work sums durations, counting
  overlap. Span runs from first start to last finish. Neither includes
  all the overhead measured by the outer clock.
- Unit starts are relative to Cargo's timing origin. Unlock lists contain
  original Cargo indices, which can be sparse. Metadata unlocks can occur
  before code generation completes. These lists identify the last prerequisite
  to unblock a unit. Use the dependency graph for the full edge set.
- Frontend, codegen and link durations come from nightly section timings.
  Missing data is null. Cache hits and wrappers may hide compiler phases.
- Linux RUSAGE_CHILDREN gives peak single-child RSS in KiB and child CPU
  seconds. These exclude detached daemons and do not measure aggregate RAM.
  Use the same worker for both sides. Check background load and report noise.
- Keep rustc self-profiles separate from scored runs. From an unedited
  disposable archive, run the following and check that the test invocation
  passes the test harness flag to rustc.

```bash
export CARGO_INCREMENTAL=0
soldr --no-cache cargo rustc --locked -p soldr-cli --lib -- -Zself-profile=profiles/lib
soldr --no-cache cargo rustc --locked -p soldr-cli --lib --profile test -v -- -Zself-profile=profiles/test
```

## Reference measurements at 15c597c9c

The [compressed JSON samples](baseline/) were collected with Soldr 0.9.67
and rustc 1.99.0-nightly d453bdd8f on Linux x64 (Threadripper 3990X,
128 logical CPUs, 252 GiB RAM). Frontend parallelism was left at the
toolchain default. Each sample includes system load. This shared host had
variable background activity, so treat these as a baseline for designing
paired comparisons. No other experimental builds ran concurrently.
These first samples predate the CPU-seconds field, retain the literal
tracked Cargo configuration instead of its digest and normalize the Soldr
path to its basename.

| Scenario | Wall seconds in run order | Median seconds | Rebuilt units | Max child MiB |
| --- | --- | ---: | --- | ---: |
| Cold | 78.49 | 78.49 | 631 | 1935 |
| Workspace test compilation after build | 57.12 | 57.12 | 60 | 2525 |
| Warm dependencies | 30.97, 31.62, 31.92 | 31.62 | 15 each | 1958 |
| GC edit | 21.35, 24.37, 22.76 | 22.76 | 2 each | 2001 |
| Dispatch edit | 23.10, 21.85, 23.96 | 23.10 | 2 each | 1957 |
| Shared core edit | 33.98, 31.17, 39.09 | 33.98 | 10 each | 1964 |

Both local edits rebuilt the CLI library and binary every time. On the cold
run, the CLI library started at 56.83 seconds and took 19.90 seconds,
including 10.7 seconds of frontend and 8.7 seconds of code generation.
The final binary took 1.01 seconds. On the test run, the CLI test library
finished at 56.11 seconds, after fetch and daemon tests finished at 24.78
and 34.97 seconds respectively. A shorter individual fetch or daemon test
build would leave the longest test unit unchanged.

For example, to inspect the CLI units with their outgoing unlock edges:

```bash
gzip -dc perf/cli-partition/baseline/tests.json.gz | jq '.report.units[] | select(.package == "soldr-cli")'
```

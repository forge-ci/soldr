---
type: concept
title: "SPD Test Speed & Anti-Log-Spam CI Ergonomics Retrospective (OKF-010)"
description: "Measured Wave-1 & Wave-2 timings, console log line counts, SPD-1..7 + #5739-#5741 lessons, and the forge-ci/ci.yml Proto-Policy"
sources: "forge-ci/soldr#5684, #5692, #5701, #5700, #5697, #5693, #5706, #5707, #5699, #5710, #5715, #5739, #5740, #5741, forge-ci/ci.yml#754"
status: active
stale_after: 2027-06-30
---

# SPD Test Speed & Anti-Log-Spam CI Ergonomics Retrospective (`OKF-010`)

## The trap

Six bottlenecks pushed `Linux x64` to **`27m 12s`** (`9m 31s` Nextest) and froze `github.com` logs:
1. **Denylist broker spin-up (`SPD-1`):** `version --json` hashed (`2.1s`), copied+`fsync()`-ed (`5.7s`), and spawned `soldr-broker` (`8,540ms` vs `67ms`, **127×**).
2. **Cold binary identity & staging (`SPD-2`):** Re-hashing 100+ MiB debug binaries and copying+`fsync()`-ing throwaway test images.
3. **Wrapper tax (`SPD-3`):** Nested `/bin/sh` + `/proc/*/environ` scans across 5,389 unit tests (`159–271ms`/test).
4. **4-thread throttle + `opt-level=0` deps + subprocess polling (`SPD-4`):** `(16384-8192)/2048=4` threads starved Dell runners while hot deps ran unoptimized and `IsolatedDaemon` polled CLI every 50 ms.
5. **Cargo `--config` drop (`#5715`):** Pre- vs post-subcommand `--config` mutated fingerprints, causing a hidden **`4m 30s`** recompile.
6. **Monolithic step, verbose libtest, & probe daemons (`SPD-5`–`7`, Wave 2):** One `13m 47s` step dumped `7,399` L (`1,475 KiB`); Step #37 still emitted `5,421` `... ok` lines; 15 `compile_boundaries` probes spun `392.2s` of cold daemons; `main` re-ran `5m 31s` `Lint & Dylint` and ran `Python tests` on Rust `forge-pool`.

## How it showed up

Wave 1 (`2afae5e49`: [52238657077](https://github.com/forge-ci/soldr/actions/runs/52238657077), Auto Release [52244817163](https://github.com/forge-ci/soldr/actions/runs/52244817163)) and Wave 2 (`#5739`–`#5741`; MQ [52369612596](https://github.com/forge-ci/soldr/actions/runs/52369612596), `main` [52373041528](https://github.com/forge-ci/soldr/actions/runs/52373041528) & [52374397424](https://github.com/forge-ci/soldr/actions/runs/52374397424)) proved single-slot `MQ=5` speedups:

| Step / Metric | Baseline [161369268749](https://github.com/forge-ci/soldr/actions/runs/52184181615/job/161369268749) | Wave 1 `main` [161555820011](https://github.com/forge-ci/soldr/actions/runs/52238657077/job/161555820011) | Wave 1 PR [161595580918](https://github.com/forge-ci/soldr/actions/runs/52243499752/job/161595580918) | Wave 2 `#5741` [161984079177](https://github.com/forge-ci/soldr/actions/runs/52369612596/job/161984079177) |
| --- | --- | --- | --- | --- |
| **Total `Linux x64`** | **`27m 12s`** (`1,632s`) | **`19m 01s`** (`1,141s`) | **`12m 29s`** (`749s`) | **`10m 53s`** (`653s`, **2.50×**) |
| `1. Lint & Dylint` (#35) | *(folded)* | `5m 31s` (`3,876` L) | *Skipped* | *Skipped (MQ + non-full `main`)* |
| `2. Compile bins` (#36) | *(folded)* | `2m 46s` (`1,188` L) | `3m 16s` (`1,702` L) | `2m 45s` (`0` recompiles) |
| `3. Unit & Guards` (#37) | *(folded; ~`190s`)* | `1m 18s` (`7,451` L) | `1m 12s` (`7,457` L) | **`1m 12s`** (**`2,065` L / `298 KiB`**, `1` `ok`) |
| `4. Integration` (#38) | *(folded; `571.1s`)* | `2m 05s` (`183` L) | `1m 57s` (`181` L) | **`1m 01s`** (**2.05×** vs W1; **`180` L / `16.5 KiB`**) |
| `5. Dep` + `6. Summary` | *(folded)* | `7s` + `<1s` | `6s` + `<1s` | `6s` + `<1s` |
| **Total Rust tests** | **`9m 31s`** (`571.1s`) | **`3m 23s`** (**2.81×**) | **`3m 09s`** (**3.02×**) | **`2m 13s`** (`133s`, **4.29× / -76.7%**) |

- **Wave 1:** `#5701` (`SPD-1`, `-171.3s`), `#5700` (`SPD-2`, `18.1×`), `#5697` (`SPD-3`, `271->17.5ms`, `-10m 41s`), `#5693` (`SPD-4`, `4->16` threads, `opt-level=1/3`, IPC), `#5706` (`SPD-5`), `#5707` (`SPD-6`), `#5699` (`SPD-7`), `#5710`, `#5715` (`TEST_PROCESS_ENV_LOCK` 16,275+ runs 0 flakes; `--config` fix `-4m 30s`).
- **Wave 2:** `#5739` (fixed 3 red scheduled acceptance workflows); `#5740` (skipped Step #35 on non-full `main` after `Lint`; offloaded `Python tests` to `ubuntu-24.04`, green in `1m 57s`–`2m 02s`); `#5741` (Step #37 `--quiet` `7,457->2,065` L; `SOLDR_BROKER_AUTOSPAWN=0`/`SOLDR_CACHE_ENABLED=0` in `compile_boundaries` cut `392.2s->0.66s` local; `soldr-cold-start-linux` `max-threads = 3->6` cut Step #38 `2m 05s->1m 01s`).

## The rule

Follow the fleet **Proto-Policy** ([`forge-ci/ci.yml#754`](https://github.com/forge-ci/ci.yml/pull/754), `docs/proto-policy-test-speed-and-log-ergonomics.md` — **Advisory, Non-Blocking**):
1. Use an explicit broker allowlist; opt ephemeral compiler-probe tests out (`SOLDR_BROKER_AUTOSPAWN=0`, `SOLDR_CACHE_ENABLED=0`).
2. Use `.note.gnu.build-id`, preserved hash memoization, and hardlink/skip-`fsync` test staging.
3. Keep wrappers on the clean-root fast path (skip `/proc`, UID/cgroup reap, lazy monitors, `opt-level=3`).
4. Run unit/guard tests in-process (`TEST_PROCESS_ENV_LOCK`, `-- --quiet`); keep integration tests in Nextest `[profile.ci]` with RSS-tuned `test-groups`; pass Cargo `--config` **after** subcommands.
5. Split validation into discrete steps (`status-level="fail"`, JUnit + `$GITHUB_STEP_SUMMARY`), skip duplicate inline lint after upstream `Lint`, offload non-Rust jobs off `forge-pool`, and narrow Merkle verdicts per crate.

**Wave 3 Frontier (`< 60s` tests & `< 1k` lines):** parallel multi-binary unit runner, fast unit/cargo/broker-daemon suites, and trimming Cargo's per-binary `Running unittests` banners in quiet mode.

## Checks

- Fleet Proto-Policy: [`forge-ci/ci.yml#754`](https://github.com/forge-ci/ci.yml/pull/754) (`docs/proto-policy-test-speed-and-log-ergonomics.md`).
- Code: [`_build-and-test.yml`](../../.github/workflows/_build-and-test.yml), [`ci_plan.py`](../../.github/scripts/ci_plan.py), [`nextest.toml`](../../.config/nextest.toml), [`render_nextest_summary.py`](../../.github/scripts/render_nextest_summary.py).
- OKF guards: [`test_agent_docs_policy.py`](../../tests/test_agent_docs_policy.py) and `ci/rule_health_audit.py` (`RHA-005`).

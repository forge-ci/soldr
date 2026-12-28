---
type: concept
title: "SPD Test Speed & Anti-Log-Spam CI Ergonomics Retrospective (OKF-010)"
description: "Measured before/after timings, console log line counts, SPD-1..SPD-7 + #5710/#5715 root causes, and the evolving forge-ci/ci.yml Proto-Policy"
sources: "forge-ci/soldr#5684, #5692, #5701, #5700, #5697, #5693, #5706, #5707, #5699, #5710, #5715, forge-ci/ci.yml#754"
status: active
stale_after: 2027-06-30
---

# SPD Test Speed & Anti-Log-Spam CI Ergonomics Retrospective (`OKF-010`)

## The trap

Six bottlenecks pushed `Linux x64` validation to **`27m 12s`** (`9m 31s` Nextest) and froze `github.com` logs:
1. **Denylist broker spin-up (`SPD-1`):** `version --json` hashed (`2.1s`), copied+`fsync()`-ed (`5.7s`), and spawned `soldr-broker` (`8,540ms` vs `67ms`, **127× slower**).
2. **Cold binary identity & staging (`SPD-2`):** Re-hashing 100+ MiB debug binaries and copying+`fsync()`-ing ephemeral test images.
3. **Wrapper tax (`SPD-3`):** Nested `/bin/sh` + host `/proc/*/environ` scans across 5,389 unit tests (`159–271ms`/test; `0` `< 40ms`).
4. **4-thread throttle + `opt-level=0` deps + subprocess polling (`SPD-4`):** `(16384-8192)/2048 = 4` threads starved Dell runners with `16 GiB` free while hot deps ran unoptimized and `IsolatedDaemon` polled CLI status every 50 ms.
5. **Cargo Clap `global=true` `--config` drop (`#5715`):** Pre- vs. post-subcommand `--config` placement changed fingerprints, causing a hidden **`4m 30s`** double-compile between compile and unit stages.
6. **Monolithic step & log spam (`SPD-5`–`SPD-7`):** One `13m 47s` step dumped `7,399` lines (`1,475 KiB`; `15,258` raw lines / `3.0 MiB`), and `verdict/profiles.rs` used repo-wide `inputs: ["**/*"]`.

## How it showed up

Single-slot `SPD-1`..`SPD-7` + `#5710`/`#5715` kept full `MQ=5` Dell throughput and proved **100% green** on `main` (`2afae5e49`: CI [52238657077](https://github.com/forge-ci/soldr/actions/runs/52238657077), Auto Release [52244817163](https://github.com/forge-ci/soldr/actions/runs/52244817163)) and warm PR `#5722` ([52243499752](https://github.com/forge-ci/soldr/actions/runs/52243499752)):

| Step / Metric | Baseline [161369268749](https://github.com/forge-ci/soldr/actions/runs/52184181615/job/161369268749) | `main` [161555820011](https://github.com/forge-ci/soldr/actions/runs/52238657077/job/161555820011) | Warm PR [161595580918](https://github.com/forge-ci/soldr/actions/runs/52243499752/job/161595580918) |
| --- | --- | --- | --- |
| **Total `Linux x64` job** | **`27m 12s`** (`1,632s`) | **`19m 01s`** (`1,141s`, +cold Lint) | **`12m 29s`** (`749s`, **2.18×**) |
| Monolithic step (#34) | `13m 47s` (`7,399` L / `1,475 KiB`) | *Split into 6 steps* | *Split into 5 active steps* |
| `1. Lint & Dylint` (#35) | *(folded)* | `5m 31s` (`3,876` L / `336 KiB`) | *Skipped (sibling `Lint`)* |
| `2. Compile test bins` (#36) | *(folded)* | `2m 46s` (`1,188` L / `100 KiB`) | `3m 16s` (`1,702` L / `142 KiB`) |
| `3. Unit & Guards` (#37) | *(folded; ~`190s`)* | **`1m 18s`** (`0` recompiles, `7,451` L*) | **`1m 12s`** (`0` recompiles, `7,457` L*) |
| `4. Integration` (#38) | *(folded; `571.1s`)* | **`2m 05s`** (**`183` L / `16.9 KiB`**) | **`1m 57s`** (**`181` L / `16.7 KiB`**) |
| `5. Dep` + `6. Summary` | *(folded)* | `7s` (`214` L) + `<1s` (`157` L) | `6s` (`214` L) + `<1s` (`~157` L) |
| **Total Rust tests (~6,230+)** | **`9m 31s`** (`571.1s`) | **`3m 23s`** (`203s`, **2.81×**) | **`3m 09s`** (`189s`, **3.02×**) |

*\*Log audit:* Nextest `[profile.ci]` cut Step #38 **40× by lines** (`7,399->181–183`) and **87× by bytes** (`1,475->16.9 KiB`). Step #37 still printed `5,421` libtest `... ok` lines (`7,451` L / `925 KiB`) without `-- --quiet`.

**PRs:** **SPD-1** `#5701` (`#5683`, allowlist `-171.3s`) · **SPD-2** `#5700` (`#5685`, `--build-id=fast`/memo/hardlink `18.1×`) · **SPD-3** `#5697` (`#5689`, wrapper `271->17.5ms`, `-10m 41s`) · **SPD-4** `#5693` (`#5686`, `4->16` threads, `opt-level=1/3`, direct IPC) · **SPD-5** `#5706` (`#5688`, `--stage`, in-process units, `[profile.ci]` + JUnit) · **SPD-6** `#5707` (`#5690`, 6 steps, no double `/bin/sh`) · **SPD-7** `#5699` (`#5687`, per-crate Merkle verdicts) · **Hardening** `#5710` (`UntilTestBinaryRuns`, drop 4 GiB cap) & `#5715` (`TEST_PROCESS_ENV_LOCK` 5/5=16,275+ runs 0 flakes; `--config` mirror fix `-4m 30s`, Step #37 `5m 18s->1m 18s`).

## The rule

Follow the evolving fleet **Proto-Policy** ([`forge-ci/ci.yml#754`](https://github.com/forge-ci/ci.yml/pull/754), `docs/proto-policy-test-speed-and-log-ergonomics.md` — **`Status: Proto-Policy (Evolving — Advisory, Non-Blocking)`**, zero blocking lints):
1. Use an explicit broker allowlist; skip daemon spin-up on read-only CLI verbs.
2. Use `.note.gnu.build-id`, preserved hash memoization, and hardlink/skip-`fsync` test staging.
3. Keep test wrappers on the clean-root fast path (skip `/proc`, UID/cgroup reap, lazy monitors, `opt-level=3`).
4. Run unit/guard tests in-process under `TEST_PROCESS_ENV_LOCK` at full concurrency; keep stateful integration tests in Nextest `[profile.ci]`; pass Cargo `--config` identically **after** subcommands.
5. Split CI validation into discrete steps with compact logs (`status-level="fail"`, JUnit + `$GITHUB_STEP_SUMMARY`) and per-crate Merkle verdicts.

**Next Evolution Frontier (toward `< 60s` tests & `< 1k` lines):** (1) pass `-- --quiet` to libtest in Step #37 (`7,451-><300` L); (2) split/tune heavy daemon/cold-start tests (`soldr-cold-start-linux`); (3) skip redundant `1. Lint & Dylint` (`5m 31s`) on `main`/MQ when sibling `Lint`/`pr-attest` proved the tree; (4) route `Python tests` off saturated `forge-pool`.

## Checks

- Fleet Proto-Policy (advisory, non-blocking): [`forge-ci/ci.yml#754`](https://github.com/forge-ci/ci.yml/pull/754) (`da0f846`).
- Implementation: [`_build-and-test.yml`](../../.github/workflows/_build-and-test.yml), [`nextest.toml`](../../.config/nextest.toml), [`render_nextest_summary.py`](../../.github/scripts/render_nextest_summary.py).
- OKF guards: [`test_agent_docs_policy.py`](../../tests/test_agent_docs_policy.py) and `ci/rule_health_audit.py` (`RHA-005`).

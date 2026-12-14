# Which CLI partition should we keep?

Use `ci/cli_score.py model` to decide which cuts deserve a prototype, then
`ci/cli_score.py score` to compare measured builds. Both commands take a JSON
plan and print JSON. Sample paths are relative to the plan. Each sample is
one plain or gzip-compressed [benchmark result](README.md).

## Screening the first cuts

On the warm dependency build at `15c597c9c`, the daemon's frontend ended
at 6.96 s. Its first observed metadata consumer started at 9.21 s. The
facade started at 9.94 s, leaving only 0.73 s of slack for a sibling that
needs daemon metadata. The model uses the first observed start of a unit
unblocked by metadata as a conservative readiness estimate. Where Cargo
records no such edge, it uses frontend completion, falling back to full
duration if the frontend timing is missing.

For a new library, supply its dependencies, the seconds of compilation
moved out of the facade and how much of that is frontend time. The
frontend estimate controls when the facade can start. For reuse, name an
existing leaf library. The model appends the work to that library and
keeps its original start and metadata delay as lower bounds. Only consider
independent siblings verified against the source graph.

This sensitivity analysis moves 5%, 10% or 15% of both the facade's 19.59 s
duration and 10.35 s frontend. These fractions and 100 ms startup overhead
are assumptions. The early cut assumes GC policy can be isolated from
daemon code. The two-way split puts half of the 10% into a planning
library with a fetch dependency. It tests whether an extra unit could hide
more work. Regenerate from the repository root.

```bash
uv run --no-project --python 3.13 python - <<'PY'
import gzip, json
from pathlib import Path

sample = Path("perf/cli-partition/baseline/warm1.json.gz").resolve()
units = json.loads(gzip.decompress(sample.read_bytes()))["report"]["units"]
cli = next(u for u in units if u["package"] == "soldr-cli" and not u["target"])
cuts = {}
for percent in (5, 10, 15):
    for name, package in (("new", "soldr-cli-gc"), ("reuse", "soldr-cli-diagnostics")):
        cuts[f"{name}-{percent}"] = [{
            "package": package,
            "ready_after": ["soldr-core", "soldr-cache", "soldr-daemon"],
            "duration": cli["duration"] * percent / 100,
            "frontend": cli["frontend"] * percent / 100,
        }]
cuts["early"] = [dict(cuts["new-10"][0], ready_after=["soldr-core", "soldr-cache"])]
half = cuts["new-5"][0]
cuts["wide"] = [half, dict(half, package="soldr-cli-plan", ready_after=["soldr-fetch"])]
with open("screen.json", "x") as f:
    json.dump(dict(sample=str(sample), jobs=8, overhead=0.1, layouts=cuts), f)
PY
uv run --no-project --python 3.13 python ci/cli_score.py model screen.json
```

| Layout | Added crates | One available slot (s) | Eight available slots (s) |
|---|---:|---:|---:|
| Baseline | 0 | 30.97 | 30.97 |
| Reuse diagnostics, 5% | 0 | 30.76 | 30.01 |
| New GC, 5% | 1 | 30.34 | 29.99 |
| Reuse diagnostics, 10% | 0 | 30.76 | 29.55 |
| New GC, 10% | 1 | 30.34 | 29.41 |
| Reuse diagnostics, 15% | 0 | 30.76 | 29.08 |
| New GC, 15% | 1 | 30.34 | 28.95 |
| Early GC, 10% | 1 | 29.01 | 29.01 |
| GC and planning, 5% each | 2 | 29.36 | 29.01 |

Only the baseline is measured. The small estimated gap between reuse and
a new crate makes both worth testing. Removing a late dependency might
save as much time as widening the graph at the same total work.

`jobs` is the slot budget available to the changed siblings and facade
after upstream work. Set it to 1 in the plan for the constrained case.
The model holds upstream timings, earliest facade start, binary link
and other tail costs fixed. An edit to a moved unit rebuilds it and
the facade, a dispatch edit only the facade. Edit estimates omit upstream
time and retain the tail. The model assumes metadata is usable immediately,
no contention beyond slots, no new generic work and no cache hits. Actual
rebuilds, test code, peak memory and link cost can change the ranking.

## Measuring finalists

Freeze the plan **before** comparing alternatives. The default weights
assign 20% each to GC and dispatch edits, 25% to rebuilding workspace
crates with warm dependencies, and 35% to compiling all workspace tests.
Edits deserve a large combined share because both paths change often.
The split between warm builds and tests gives the broader test workload
more influence. These are proposed priorities. Override `weights` in the
plan for a separate sensitivity analysis.

Run one worker at a time with the same toolchain, host, settings, test
inventory and source changes on each side. Alternate baseline then
candidate with candidate then baseline. Reset each workload to the same
starting cache state. Keep distinct compiler frontend settings and managed
cache regimes in separate comparisons. Report cold builds, checks, Clippy,
bootstrap, release linking, shared-interface edits and managed cache hits
separately before acting on the primary score.

Each pair lists **baseline first** regardless of execution order. This
one-pair example demonstrates the schema. Append more pairs to each array
and add one entry per candidate under `layouts`.

```json
{
  "weights": {"gc": 20, "dispatch": 20, "warm": 25, "tests": 35},
  "layouts": {
    "gc": {
      "added": 1,
      "pairs": {
        "gc": [["base/gc1.json.gz", "split/gc1.json.gz"]],
        "dispatch": [["base/dispatch1.json.gz", "split/dispatch1.json.gz"]],
        "warm": [["base/warm1.json.gz", "split/warm1.json.gz"]],
        "tests": [["base/tests1.json.gz", "split/tests1.json.gz"]]
      }
    }
  }
}
```

```bash
uv run --no-project --python 3.13 python ci/cli_score.py score pairs.json
```

- For every workload report median wall seconds, median paired difference
  (candidate minus baseline), and median paired ratio (candidate divided
  by baseline). A ratio below 1 means a faster build. Weight the ratios,
  so a long workload cannot dominate by duration alone.
- Use 4,000 deterministic bootstrap draws with seed 4963. Resample whole
  pairs independently within each workload, recompute each median ratio
  and combine the weighted medians for every draw. Report central 95%
  percentile intervals. With seven pairs these intervals are approximate.
  Add runs for a borderline result or inconsistent run-order effects.
- Require seven distinct pairs per workload and an overall interval below
  1. Flag a workload's median paired wall regression over 5% or median
  paired child RSS regression over 15%. These limits allow modest noise
  above the 3% practical tolerance while protecting edits and memory.
  Investigate flags before adoption. A short pilot cannot win.
- Keep the baseline if it is within 3% of the best eligible score.
  Otherwise prefer the fewest added crates within 3% of that score,
  breaking ties by measured ratio. Treat an inconclusive result as a
  reason to gather more evidence.
- Per-pair diagnostics include summed link sections (which may overlap),
  child CPU seconds if available, peak single-child RSS in KiB, cache
  counters and rebuilt unit count. A null means unavailable. Check actual
  cache counts and logs, especially for detached daemon work. The scorer
  compares settings except directory paths and executable location. It
  cannot verify execution order, host identity or contents of worktrees.

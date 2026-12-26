"""windows-gnu must not ship DWARF inside its CI images (soldr#2883).

`x86_64-pc-windows-gnu` is the only target soldr builds where rustc has no
sidecar to put debug info in:

    $ rustc --print split-debuginfo --target x86_64-pc-windows-gnu
    off
    $ rustc --print split-debuginfo --target x86_64-pc-windows-msvc
    packed

So `debug = "line-tables-only"` on the `ci-nextest` profile lands DWARF inside
every PE for that target, while MSVC writes a `.pdb` the nextest archive never
carries. Measured on one CI run of the same commit, the gnu test archive was
3,491,930,139 B against msvc's 248,561,683 B — 14x — and every process start
on the lane cost ~0.42 s against msvc's ~0.02 s.

Windows pays that twice: the broker copies the daemon image per route, and the
OS loads it per process. That is what put `soldr daemon start` past its 60 s
route budget on the gnu lane while the msvc lane ran the same test in 20.6 s.

The override that fixes it is one line of workflow env, which is exactly the
kind of thing that gets dropped in a future edit with no test to notice. Hence
this file.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest
import yaml
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
CROSS_BUILD = REPO_ROOT / ".github" / "workflows" / "_ci-cross-build-linux.yml"
CROSS_TARGET_PLAN: Any = load_script_module(
    REPO_ROOT / ".github" / "scripts" / "cross_target_plan.py",
    "cross_target_plan_debuginfo_test",
)
TARGET_RUN = REPO_ROOT / ".github" / "workflows" / "_ci-target-run.yml"
CI = REPO_ROOT / ".github" / "workflows" / "ci.yml"

# Cargo's profile-override spelling: CARGO_PROFILE_<PROFILE>_<KEY>, with the
# profile name uppercased and `-` folded to `_`.
OVERRIDE = "CARGO_PROFILE_CI_NEXTEST_DEBUG"
STRIP_OVERRIDE = "CARGO_PROFILE_CI_NEXTEST_STRIP"


@pytest.fixture(scope="module")
def cross_build_steps() -> list[dict]:
    doc = yaml.safe_load(CROSS_BUILD.read_text(encoding="utf-8"))
    return doc["jobs"]["cross-build"]["steps"]


def find_step(steps: list[dict], needle: str) -> dict:
    for step in steps:
        if needle in (step.get("run") or ""):
            return step
    raise AssertionError(f"no step runs {needle!r}")


def test_the_gnu_lane_drops_debuginfo(cross_build_steps: list[dict]) -> None:
    step = find_step(cross_build_steps, OVERRIDE)
    assert f"{OVERRIDE}=false" in step["run"], step["run"]
    assert "GITHUB_ENV" in step["run"], "the override must reach later steps"


def test_the_gnu_lane_strips_linked_symbols_and_debuginfo(
    cross_build_steps: list[dict],
) -> None:
    """Drop precompiled DWARF and COFF symbol/string tables on windows-gnu.

    `CARGO_PROFILE_CI_NEXTEST_DEBUG=false` stops rustc from emitting new DWARF
    for workspace crates, but `[profile.ci-nextest]` sets `strip = "none"`, so
    MinGW GNU ld still appends precompiled DWARF plus a 44-117 MiB COFF symbol
    + string table to every windows-gnu PE (forge-ci/gh-runner#558,
    soldr#4544). `strip = "symbols"` passes `-Wl,--strip-all` at link time,
    matching windows-msvc (whose `.pdb` is never archived) while preserving PE
    SEH unwinding.
    """
    debug_step = find_step(cross_build_steps, OVERRIDE)
    strip_step = find_step(cross_build_steps, STRIP_OVERRIDE)
    assert strip_step is debug_step, (
        "strip override must share the pc-windows-gnu scoped env step"
    )
    assert f"{STRIP_OVERRIDE}=symbols" in strip_step["run"], strip_step["run"]
    assert "GITHUB_ENV" in strip_step["run"], "the override must reach later steps"

    doc = yaml.safe_load(CROSS_BUILD.read_text(encoding="utf-8"))
    job_env = doc["jobs"]["cross-build"].get("env") or {}
    assert STRIP_OVERRIDE not in job_env, (
        "strip override must stay scoped to windows-gnu, not job-wide env"
    )

    step_names = [s.get("name") or "" for s in cross_build_steps]
    strip_idx = cross_build_steps.index(strip_step)
    build_idx = step_names.index("Cross-build soldr (ci-nextest profile)")
    archive_idx = step_names.index("Build nextest archive")
    assert strip_idx < build_idx < archive_idx, (
        "strip override must run before Cross-build soldr and Build nextest archive"
    )


def test_the_override_is_scoped_to_windows_gnu(cross_build_steps: list[dict]) -> None:
    """Scope is the whole point.

    Applied unconditionally this would strip soldr#1168's line tables from
    Linux and macOS target-run backtraces too — where rustc *does* offer a
    sidecar and the size problem does not exist.
    """
    condition = find_step(cross_build_steps, OVERRIDE).get("if", "")
    assert condition == "steps.target_plan.outputs.is_windows_gnu == 'true'", condition


def cross_built_targets() -> list[str]:
    """Every target `ci.yml` actually hands to the cross-build workflow.

    Read rather than hard-coded: a new triple must be evaluated against the
    condition automatically, or this test only ever checks the targets that
    existed when it was written.
    """
    doc = yaml.safe_load(CI.read_text(encoding="utf-8"))
    targets = [
        job["with"]["target"]
        for job in doc["jobs"].values()
        if isinstance(job, dict)
        and str(job.get("uses", "")).endswith("_ci-cross-build-linux.yml")
        and isinstance(job.get("with"), dict)
        and "target" in job["with"]
    ]
    assert targets, "found no cross-build jobs in ci.yml"
    return targets


def test_the_condition_selects_gnu_windows_targets_and_no_others(
    cross_build_steps: list[dict],
) -> None:
    """Evaluate the real Stage-1 predicate against the real target list.

    `_ci-cross-build-linux.yml` delegates target classification to
    `cross_target_plan.py` (GEN-043 / soldr#5418) so the workflow checks the
    flat boolean `steps.target_plan.outputs.is_windows_gnu == 'true'`. Verify
    both the wiring and that `classify_target_family` selects every
    `*-pc-windows-gnu` target and no others.
    """
    condition = find_step(cross_build_steps, OVERRIDE).get("if", "")
    assert condition == "steps.target_plan.outputs.is_windows_gnu == 'true'", condition

    selected = [
        t
        for t in cross_built_targets()
        if CROSS_TARGET_PLAN.classify_target_family(t).is_windows_gnu
    ]
    expected = [t for t in cross_built_targets() if t.endswith("-pc-windows-gnu")]
    assert selected == expected, (
        f"is_windows_gnu selects {selected}, expected exactly {expected}"
    )
    assert selected, "no windows-gnu target is being cross-built at all"


def test_the_reason_travels_with_the_override(cross_build_steps: list[dict]) -> None:
    """A bare env assignment would read as a tuning knob someone may retune.

    The `--print split-debuginfo` output is the fact that makes this override
    correct rather than arbitrary, so it has to be next to it.
    """
    step = find_step(cross_build_steps, OVERRIDE)
    body = (step.get("name") or "") + CROSS_BUILD.read_text(encoding="utf-8")
    assert "split-debuginfo" in body
    assert "soldr#2883" in body


def test_the_target_run_listing_reports_sizes() -> None:
    """The number that explains the lane must be visible in the lane's log."""
    doc = yaml.safe_load(TARGET_RUN.read_text(encoding="utf-8"))
    steps = doc["jobs"]["target-run"]["steps"]
    listing = next(
        step for step in steps if (step.get("name") or "") == "List artifact contents"
    )
    run = listing["run"]
    assert "-printf" in run, "the listing must print sizes, not just paths"
    # The fallback matters: `find -printf` is GNU-only and this step also runs
    # on the macOS runners, whose BSD find would otherwise fail the step.
    assert run.count("find artifact/") >= 2, run

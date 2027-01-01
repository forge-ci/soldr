"""Cache speed and size reports cannot fail a job on the release path (soldr#5962).

A report that is slow, over budget or broken says nothing about whether the
build is correct, so it must not turn a release candidate red. Checks that
protect correctness are listed separately and must keep failing the job.
"""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"


@dataclass(frozen=True)
class StepRef:
    """One named step; ``job`` is the workflow's job id."""

    workflow: str
    job: str
    step: str

    def __str__(self) -> str:
        return f"{self.workflow}:{self.job}:{self.step}"


HOST = ("_build-and-test.yml", "build-and-test")
CROSS = ("_ci-cross-build-linux.yml", "cross-build")
ACTION = ("setup-soldr-action.yml", "smoke")

UNCACHED_BUILD = StepRef(
    *HOST, "Assert the build did not silently run uncached (soldr#1838)"
)
STAGE_TREES = StepRef(
    *HOST,
    "Stage Dylint libraries and analysis trees for Actions cache save (soldr#5798)",
)
STAGE_TIER_2 = StepRef(
    *HOST, "Stage Tier-2 zccache store for Actions cache save (soldr#4442)"
)
STAGE_DRIVER = StepRef(*HOST, "Stage Dylint driver for Actions cache save (soldr#4442)")
DOGFOOD_TRIM = StepRef(
    *ACTION, "Measure, prune and trim the dogfood zccache store (soldr#3398)"
)

REPORTS = [
    UNCACHED_BUILD,
    STAGE_DRIVER,
    DOGFOOD_TRIM,
    StepRef(
        *HOST,
        "Check warm compile budget and zccache hit rate (soldr#5476, report-only)",
    ),
    StepRef(*HOST, "Ratchet third-party compiles (soldr#3040, report-only)"),
    StepRef(*HOST, "Check Forge codegen plugin alignment (soldr#5474)"),
    StepRef(*HOST, "Snapshot Dylint library stage-skip marker"),
    STAGE_TREES,
    STAGE_TIER_2,
    StepRef(*HOST, "Clean up Actions cache staging directory (soldr#4442)"),
    StepRef(*ACTION, "Report dogfood compiler cache hits"),
    StepRef("ci.yml", "wheel-cross-verify", "Inventory wheel rust-cache inputs"),
    StepRef("ci.yml", "queue-cache-janitor", "Evict down to the cache budget"),
    StepRef(
        "ci-pre.yml", "cache-janitor", "Sweep reclaimable and evictable cache entries"
    ),
    StepRef("ci-pre.yml", "cache-budget", "Repository Actions cache budget"),
]

# A failure here can mean wrong build output or a half-copied cache.
BLOCKING = [
    StepRef(*HOST, "Assert managed toolchain homes did not leak (soldr#1799)"),
    StepRef(*HOST, "Verify embedded zccache feature graph (soldr#2901)"),
    StepRef(*HOST, "Attach restored Tier-2 zccache object store (soldr#4442)"),
    StepRef(
        *HOST,
        "Attach restored Dylint driver and prepared-plan marker (soldr#4442)",
    ),
    StepRef(*HOST, "Attach restored Dylint trees to the node cache slot"),
    StepRef(
        "ci.yml",
        "lint",
        "Attach restored Dylint driver and prepared-plan marker (soldr#4442)",
    ),
    StepRef("ci.yml", "lint", "Attach restored Dylint trees to the node cache slot"),
    StepRef(
        "ci.yml",
        "wheel-cross-verify",
        "Scope node cache root to this soldr version",
    ),
    StepRef(
        "ci.yml",
        "reld-dogfood-proof-linux",
        "Scope node cache root to this soldr version",
    ),
    StepRef(*CROSS, "Scope node cache root to this soldr version"),
    StepRef(*CROSS, "Validate warm Windows cache restoration (ci-nextest binary)"),
    StepRef(*CROSS, "Validate warm Windows cache restoration (nextest archive)"),
]

# Workflows a release candidate runs, directly or through ci.yml.
RELEASE_PATH = [
    "ci.yml",
    "_build-and-test.yml",
    "_ci-cross-build-linux.yml",
    "_ci-target-run.yml",
    "setup-soldr-action.yml",
    "auto-release.yml",
]


@dataclass(frozen=True)
class WorkflowStep:
    """The step fields these tests read; ``None`` means the key is absent."""

    id: str
    condition: str
    run: str
    continue_on_error: object
    fail_on_error: object


def _step(ref: StepRef) -> WorkflowStep:
    text = (WORKFLOWS / ref.workflow).read_text(encoding="utf-8")
    steps = yaml.safe_load(text)["jobs"][ref.job]["steps"]
    matches = [step for step in steps if step.get("name") == ref.step]
    assert len(matches) == 1, f"{ref}: found {len(matches)} steps"
    raw = matches[0]
    return WorkflowStep(
        id=raw.get("id", ""),
        condition=str(raw.get("if", "")),
        run=raw.get("run", ""),
        continue_on_error=raw.get("continue-on-error"),
        fail_on_error=raw.get("with", {}).get("fail-on-error"),
    )


@pytest.mark.parametrize("ref", REPORTS, ids=str)
def test_cache_report_cannot_fail_its_job(ref: StepRef) -> None:
    assert _step(ref).continue_on_error is True


@pytest.mark.parametrize("ref", BLOCKING, ids=str)
def test_correctness_check_still_fails_its_job(ref: StepRef) -> None:
    assert _step(ref).continue_on_error is None


def test_cook_failure_never_fails_a_build() -> None:
    cook = _step(StepRef(*CROSS, "Restore cooked dependency cache"))
    assert cook.fail_on_error is False


@pytest.mark.parametrize("workflow", RELEASE_PATH)
def test_release_path_does_not_gate_on_seed_hits_or_cook_size(workflow: str) -> None:
    """These sat inside build steps or as whole jobs, so they had to go."""
    text = (WORKFLOWS / workflow).read_text(encoding="utf-8")
    assert "verify_bootstrap_cache.py" not in text
    assert "cook-size-gate" not in text


def test_cook_size_is_measured_weekly_on_its_own() -> None:
    document = yaml.safe_load(
        (WORKFLOWS / "cook-size-gate.yml").read_text(encoding="utf-8")
    )
    triggers = document.get("on", document.get(True))
    assert set(triggers) == {"schedule", "workflow_dispatch"}


def test_no_test_depends_on_which_releases_are_published() -> None:
    assert not (ROOT / "tests/test_bootstrap_zccache_pin.py").exists()
    assert not (ROOT / ".github/scripts/check_bootstrap_zccache.py").exists()


@pytest.mark.parametrize(
    ("stage", "save"),
    [
        (STAGE_DRIVER, "Save Dylint driver and prepared-plan marker"),
        (
            STAGE_TREES,
            "Save Dylint libraries and analysis trees (soldr#3047)",
        ),
        (STAGE_TIER_2, "Save Tier-2 zccache object store (soldr#3102)"),
    ],
    ids=["dylint-driver", "dylint-trees", "tier-2"],
)
def test_a_failed_stage_is_never_saved(stage: StepRef, save: str) -> None:
    """The stage step writes ``staged`` last, so a partial copy leaves it unset."""
    stage_id = _step(stage).id
    assert stage_id
    condition = _step(StepRef(stage.workflow, stage.job, save)).condition
    assert f"steps.{stage_id}.outputs.staged == 'true'" in condition


def test_a_failed_dogfood_trim_is_never_saved() -> None:
    trim_id = _step(DOGFOOD_TRIM).id
    assert trim_id
    save = _step(StepRef(*ACTION, "Save dogfood build cache (soldr#3047)"))
    assert f"steps.{trim_id}.outcome == 'success'" in save.condition


def test_uncached_build_report_is_quiet_when_no_driver_was_built() -> None:
    script = _step(UNCACHED_BUILD).run
    assert script.index('[[ ! -x "$source_soldr" ]]') < script.index("status --json")

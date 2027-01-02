"""RED -> GREEN tests for Release Blackout Immunity (forge-ci/soldr#5465).

Covers all Phase C deliverables using pure dataclass inputs (zero direct env
var testing inside decision logic):
1. Dell `CARGO_BUILD_JOBS` / `SOLDR_JOBS` uncapping via `release_plan.py`
   (automatic on both Forge and hosted runners).
2. All 8 `GEN-043e` transitive-skip gates + `release-completeness` in
   `auto-release.yml` (static DAG simulation proving RED on bare
   `needs.<gate>.outputs.<flag> == 'true'` and GREEN on canonical
   `always() && !cancelled() && ...`).
3. `RUN-006` (`forge-quick`, `timeout-minutes: 5`, sparse checkout) on
   `prepare`, `full_ci_gate`, `verify_github_release`, `release-completeness`,
   plus opt-in `run_advisory_macos_replay`.
4. `CB-6` (`CircuitBreakerId.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE`) pure
   dataclass checks: 23h red -> OK vs 25h red -> RED, valid <48h fleet-patch
   lease -> OK vs expired >48h / invalid / over-48h lease -> RED, plus
   `ci/fleet_patch_lease.py` CLI and `ci/push_pipeline_guard.py` integration.
5. `ci/release_watchdog.py` idempotent alert planner, dry-run canary evaluator,
   and `.github/workflows/release-watchdog.yml` 6h + weekly schedule contract.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
import sys
from collections.abc import Sequence
from dataclasses import dataclass, replace
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import cast

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
for _p in (ROOT / "src", ROOT / "ci", ROOT / ".github" / "scripts"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

import fleet_patch_lease as fpl  # noqa: E402  # pylint: disable=wrong-import-position
import pipeline_health as ph  # noqa: E402  # pylint: disable=wrong-import-position
import push_pipeline_guard as ppg  # noqa: E402  # pylint: disable=wrong-import-position
import release_completeness as comp  # noqa: E402  # pylint: disable=wrong-import-position
import release_plan as rp  # noqa: E402  # pylint: disable=wrong-import-position
import release_watchdog as rw  # noqa: E402  # pylint: disable=wrong-import-position
import verify_pypi_wheels as verify_pypi  # noqa: E402  # pylint: disable=wrong-import-position

FIXED_NOW = datetime(2026, 12, 26, 20, 0, 0, tzinfo=timezone.utc)
WORKFLOWS = ROOT / ".github" / "workflows"
AUTO_RELEASE_YML = WORKFLOWS / "auto-release.yml"
WATCHDOG_YML = WORKFLOWS / "release-watchdog.yml"

FORGE_QUICK_RUNS_ON = (
    "${{ vars.FORGE_QUICK_LABELS != '' && ((!github.base_ref && !github.event.pull_request)"
    " || github.event.pull_request.head.repo.full_name == github.repository)"
    " && fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04' }}"
)


@dataclass(frozen=True)
class _Stage2GateSpec:
    job_id: str
    gate_id: str
    flag: str


@dataclass(frozen=True)
class _YamlStep:
    uses: str
    run: str
    env_keys: frozenset[str]
    has_sparse_checkout: bool


@dataclass(frozen=True)
class _YamlJob:
    job_id: str
    runs_on: object
    timeout_minutes: object
    if_expr: str
    needs: tuple[str, ...]
    steps: tuple[_YamlStep, ...]


@dataclass(frozen=True)
class _WorkflowJobs:
    entries: tuple[_YamlJob, ...]

    def by_id(self, job_id: str) -> _YamlJob:
        for entry in self.entries:
            if entry.job_id == job_id:
                return entry
        raise KeyError(job_id)

    def ids(self) -> frozenset[str]:
        return frozenset(entry.job_id for entry in self.entries)


EIGHT_STAGE2_GATES: tuple[_Stage2GateSpec, ...] = (
    _Stage2GateSpec("smoke_macos_x64", "pre_smoke_gate", "allow_smoke"),
    _Stage2GateSpec("smoke_macos_arm64", "pre_smoke_gate", "allow_smoke"),
    _Stage2GateSpec("smoke_windows", "pre_smoke_gate", "allow_smoke"),
    _Stage2GateSpec("publish", "pre_publish_gate", "allow_publish_github"),
    _Stage2GateSpec("verify_github_release", "post_github_gate", "allow_verify_github"),
    _Stage2GateSpec("publish-pypi", "post_verify_gate", "allow_publish_pypi"),
    _Stage2GateSpec("smoke-published-dylint", "post_pypi_gate", "allow_smoke_dylint"),
    _Stage2GateSpec("publish-npm", "post_pypi_gate", "allow_publish_npm"),
)

_CANONICAL_STAGE2_RE = re.compile(
    r"^always\(\)\s*&&\s*!cancelled\(\)\s*&&\s*"
    r"needs\.(?P<gate>[A-Za-z0-9_-]+)\.result\s*==\s*'success'\s*&&\s*"
    r"fromJSON\(needs\.(?P=gate)\.outputs\.plan\)\.(?P<flag>[A-Za-z0-9_-]+)$"
)


def _strip_gha(expr: str) -> str:
    cleaned = expr.strip()
    if cleaned.startswith("${{") and cleaned.endswith("}}"):
        return cleaned[3:-2].strip()
    return cleaned


def _parse_yaml_step(raw_step: object) -> _YamlStep:
    assert isinstance(raw_step, dict)
    step = cast(dict[str, object], raw_step)
    env_block = step.get("env")
    env_keys: frozenset[str] = (
        frozenset(str(k) for k in cast(dict[object, object], env_block))
        if isinstance(env_block, dict)
        else frozenset()
    )
    with_block = step.get("with")
    has_sparse = (
        bool(cast(dict[object, object], with_block).get("sparse-checkout"))
        if isinstance(with_block, dict)
        else False
    )
    return _YamlStep(
        uses=str(step.get("uses") or ""),
        run=str(step.get("run") or ""),
        env_keys=env_keys,
        has_sparse_checkout=has_sparse,
    )


def _load_yaml_jobs(path: Path) -> _WorkflowJobs:
    raw: object = yaml.safe_load(path.read_text(encoding="utf-8"))
    assert isinstance(raw, dict)
    jobs_obj = cast(dict[str, object], raw).get("jobs")
    assert isinstance(jobs_obj, dict)
    entries: list[_YamlJob] = []
    for jid, raw_job in cast(dict[str, object], jobs_obj).items():
        if not isinstance(raw_job, dict):
            continue
        job = cast(dict[str, object], raw_job)
        needs_raw = job.get("needs")
        if isinstance(needs_raw, str):
            needs: tuple[str, ...] = (needs_raw,)
        elif isinstance(needs_raw, list):
            needs = tuple(str(item) for item in cast(list[object], needs_raw))
        else:
            needs = ()
        steps_raw = job.get("steps")
        steps = (
            tuple(_parse_yaml_step(s) for s in cast(list[object], steps_raw))
            if isinstance(steps_raw, list)
            else ()
        )
        entries.append(
            _YamlJob(
                job_id=jid,
                runs_on=job.get("runs-on"),
                timeout_minutes=job.get("timeout-minutes"),
                if_expr=str(job.get("if") or ""),
                needs=needs,
                steps=steps,
            )
        )
    return _WorkflowJobs(entries=tuple(entries))


@dataclass(frozen=True)
class SimulatedJobVerdict:
    """Result of simulating GitHub Actions' implicit-success() evaluation."""

    would_run: bool
    reason: str


def _simulate_gha_stage2_consumer(
    job_if: str,
    *,
    upstream_has_skipped_or_failed_ancestor: bool,
    gate_output_true: bool,
    cancelled: bool = False,
) -> SimulatedJobVerdict:
    """Model GitHub Actions job `if:` evaluation for a Stage-2 gate consumer.

    When a job `if:` lacks a status-check function (`always()` / `cancelled()`
    / `failure()`), GitHub implicitly prepends `success() && (...)`. If an
    upstream optional leg in the DAG was skipped or failed (e.g., `build` on
    `promote_run_id`, `verify_github_release` on immutable release, or
    `publish-pypi` on npm recovery), implicit `success()` evaluates False and
    silently skips the consumer even when the Stage-1 gate emitted `'true'`.
    """
    body = _strip_gha(job_if)
    has_status_fn = any(fn in body for fn in ("always()", "cancelled()", "failure()"))
    if not has_status_fn and upstream_has_skipped_or_failed_ancestor:
        return SimulatedJobVerdict(
            would_run=False,
            reason="implicit success() skipped Stage-2 consumer due to skipped/failed ancestor",
        )
    if cancelled and "!cancelled()" in body:
        return SimulatedJobVerdict(would_run=False, reason="workflow cancelled")
    if not gate_output_true:
        return SimulatedJobVerdict(would_run=False, reason="gate output is false")
    return SimulatedJobVerdict(
        would_run=True, reason="canonical gate allowed execution"
    )


# ---------------------------------------------------------------------------
# 1. Dell CARGO_BUILD_JOBS / SOLDR_JOBS uncapping in release_plan.py
# ---------------------------------------------------------------------------


def test_dell_release_concurrency_and_hosted_are_uncapped() -> None:
    dell = rp.compute_build_concurrency(rp.BuildConcurrencyInput(forge_ci=True))
    assert dell.fleet is rp.RunnerFleet.FORGE_DELL
    assert dell.policy is rp.ConcurrencyPolicy.UNCAPPED
    assert dell.cargo_build_jobs is None
    assert dell.soldr_jobs is None
    # Uncapped Dell must NOT write empty CARGO_BUILD_JOBS= to GITHUB_ENV.
    dell_env_keys = {entry.key for entry in dell.github_env_entries()}
    assert "CARGO_BUILD_JOBS" not in dell_env_keys
    assert "SOLDR_JOBS" not in dell_env_keys

    hosted = rp.compute_build_concurrency(rp.BuildConcurrencyInput(forge_ci=False))
    assert hosted.fleet is rp.RunnerFleet.HOSTED
    assert hosted.policy is rp.ConcurrencyPolicy.UNCAPPED
    assert hosted.cargo_build_jobs is None
    assert hosted.soldr_jobs is None
    hosted_map = {entry.key: entry.value for entry in hosted.github_env_entries()}
    assert "CARGO_BUILD_JOBS" not in hosted_map
    assert "SOLDR_JOBS" not in hosted_map


def test_apply_build_concurrency_strips_stale_caps_on_dell_and_hosted() -> None:
    dell_env: dict[str, str] = {"CARGO_BUILD_JOBS": "2", "SOLDR_JOBS": "2", "KEEP": "1"}
    rp.apply_build_concurrency(
        dell_env, rp.compute_build_concurrency(rp.BuildConcurrencyInput(forge_ci=True))
    )
    assert "CARGO_BUILD_JOBS" not in dell_env
    assert "SOLDR_JOBS" not in dell_env
    assert dell_env["KEEP"] == "1"

    hosted_env: dict[str, str] = {"KEEP": "1"}
    rp.apply_build_concurrency(
        hosted_env,
        rp.compute_build_concurrency(rp.BuildConcurrencyInput(forge_ci=False)),
    )
    assert "CARGO_BUILD_JOBS" not in hosted_env
    assert "SOLDR_JOBS" not in hosted_env


def test_build_env_cli_roundtrip_for_dell_and_hosted(tmp_path: Path) -> None:
    dell_env_file = tmp_path / "dell.env"
    dell_out_file = tmp_path / "dell.out"
    assert (
        rp.main(
            [
                "build-env",
                "--forge-ci",
                "1",
                "--github-env",
                str(dell_env_file),
                "--github-output",
                str(dell_out_file),
            ]
        )
        == 0
    )
    dell_env_text = dell_env_file.read_text(encoding="utf-8")
    assert "CARGO_BUILD_JOBS=" not in dell_env_text
    assert "SOLDR_JOBS=" not in dell_env_text
    assert "uncapped=true" in dell_out_file.read_text(encoding="utf-8")

    hosted_env_file = tmp_path / "hosted.env"
    hosted_out_file = tmp_path / "hosted.out"
    assert (
        rp.main(
            [
                "build-env",
                "--forge-ci",
                "0",
                "--github-env",
                str(hosted_env_file),
                "--github-output",
                str(hosted_out_file),
            ]
        )
        == 0
    )
    hosted_env_text = hosted_env_file.read_text(encoding="utf-8")
    assert "CARGO_BUILD_JOBS=" not in hosted_env_text
    assert "SOLDR_JOBS=" not in hosted_env_text
    assert "uncapped=true" in hosted_out_file.read_text(encoding="utf-8")


def test_auto_release_build_job_has_no_hardcoded_job_caps() -> None:
    jobs = _load_yaml_jobs(AUTO_RELEASE_YML)
    build_steps = jobs.by_id("build").steps
    for step in build_steps:
        assert "CARGO_BUILD_JOBS" not in step.env_keys
        assert "SOLDR_JOBS" not in step.env_keys
    assert any("release_plan.py build-env" in step.run for step in build_steps)


# ---------------------------------------------------------------------------
# 2. All 8 GEN-043e transitive-skip gates + RUN-006 on release control jobs
# ---------------------------------------------------------------------------


def test_transitive_skip_dag_red_vs_green_across_all_8_stage2_gates() -> None:
    # RED reproduction: bare `needs.<gate>.outputs.<flag> == 'true'` is
    # transitively skipped whenever an upstream optional leg was skipped.
    for spec in EIGHT_STAGE2_GATES:
        bare_expr = f"needs.{spec.gate_id}.outputs.{spec.flag} == 'true'"
        red = _simulate_gha_stage2_consumer(
            bare_expr,
            upstream_has_skipped_or_failed_ancestor=True,
            gate_output_true=True,
        )
        assert not red.would_run, f"RED case must reproduce skip for {spec.job_id}"

    # GREEN verification: every single one of the 8 live Stage-2 jobs (plus
    # release-completeness) in auto-release.yml carries the canonical GEN-043e
    # expression and runs cleanly when its Stage-1 gate allows it.
    jobs = _load_yaml_jobs(AUTO_RELEASE_YML)
    all_checked = (
        *EIGHT_STAGE2_GATES,
        _Stage2GateSpec(
            "release-completeness", "post_publish_gate", "allow_completeness"
        ),
    )
    for spec in all_checked:
        job = jobs.by_id(spec.job_id)
        assert spec.gate_id in job.needs, (spec.job_id, spec.gate_id)
        raw_if = job.if_expr
        match = _CANONICAL_STAGE2_RE.fullmatch(_strip_gha(raw_if))
        assert match is not None, (
            f"auto-release.yml:{spec.job_id} missing canonical GEN-043e guard: {raw_if!r}"
        )
        assert match.group("gate") == spec.gate_id
        assert match.group("flag") == spec.flag

        green = _simulate_gha_stage2_consumer(
            raw_if,
            upstream_has_skipped_or_failed_ancestor=True,
            gate_output_true=True,
        )
        assert green.would_run, (spec.job_id, green.reason)

        cancelled = _simulate_gha_stage2_consumer(
            raw_if,
            upstream_has_skipped_or_failed_ancestor=True,
            gate_output_true=True,
            cancelled=True,
        )
        assert not cancelled.would_run, spec.job_id


def test_run_006_release_control_jobs_route_to_forge_quick_and_advisory_replay_is_opt_in() -> (
    None
):
    jobs = _load_yaml_jobs(AUTO_RELEASE_YML)
    for control_job in (
        "prepare",
        "full_ci_gate",
        "verify_github_release",
        "release-completeness",
    ):
        job = jobs.by_id(control_job)
        assert job.runs_on == FORGE_QUICK_RUNS_ON, control_job
        assert job.timeout_minutes == 5, control_job
        assert any(
            s.uses.startswith(
                "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
            )
            and s.has_sparse_checkout
            for s in job.steps
        ), control_job
        assert not any(s.uses.startswith("actions/setup-python@") for s in job.steps), (
            control_job
        )

    # Advisory 46m x86_64 Recovery guest replay is opt-in (default off).
    default_plan = rp.compute_plan(
        rp.ReleasePlanInput(
            dry_run=False,
            should_release=True,
            should_publish_github_release=True,
            should_publish_pypi=True,
            should_publish_npm=True,
            github_release_immutable=False,
            promote_run_id="",
            npm_release_ref="",
            ref="refs/heads/main",
            macos_arm64_runner="macos-15",
        )
    )
    assert default_plan.run_advisory_macos_replay is False
    opted_in_plan = rp.compute_plan(
        rp.ReleasePlanInput(
            dry_run=False,
            should_release=True,
            should_publish_github_release=True,
            should_publish_pypi=True,
            should_publish_npm=True,
            github_release_immutable=False,
            promote_run_id="",
            npm_release_ref="",
            ref="refs/heads/main",
            macos_arm64_runner="macos-15",
            run_advisory_macos_replay=True,
        )
    )
    assert opted_in_plan.run_advisory_macos_replay is True
    assert (
        jobs.by_id("e2e_macos_x64_build").if_expr
        == "${{ fromJSON(needs.prepare.outputs.plan).run_advisory_macos_replay }}"
    )
    assert (
        jobs.by_id("e2e_macos_x64_replay").if_expr
        == "${{ fromJSON(needs.prepare.outputs.plan).run_advisory_macos_replay }}"
    )


# ---------------------------------------------------------------------------
# 3. CB-6 Red-Release (>= 24h) & 48h Fleet-Patch Lease Watchdog (pure dataclass)
# ---------------------------------------------------------------------------


def _release_run(
    run_id: int,
    conclusion: ph.RunConclusion,
    hours_ago: float,
    *,
    dry_run: bool = False,
) -> ph.WorkflowRun:
    created = (FIXED_NOW - timedelta(hours=hours_ago)).strftime("%Y-%m-%dT%H:%M:%SZ")
    title = f"Release {'dry run ' if dry_run else ''}{'a' * 12}"
    return ph.WorkflowRun(
        run_id=run_id,
        name="Auto Release",
        workflow_file="auto-release.yml",
        event="workflow_dispatch",
        head_branch="main",
        head_sha="a" * 40,
        status=ph.RunStatus.COMPLETED,
        conclusion=conclusion,
        html_url=f"https://github.com/forge-ci/soldr/actions/runs/{run_id}",
        created_at=created,
        display_title=title,
    )


def _inactive_lease() -> fpl.LeaseEvaluationInput:
    return fpl.LeaseEvaluationInput(
        present=False, lease=None, parse_error=None, now=FIXED_NOW
    )


def _lease_input(
    *,
    issued_hours_ago: float,
    duration_hours: float,
    patch_version: str = "0.9.70+dell.1",
    tracking_issue: str = "forge-ci/soldr#5465",
) -> fpl.LeaseEvaluationInput:
    issued = FIXED_NOW - timedelta(hours=issued_hours_ago)
    expires = issued + timedelta(hours=duration_hours)
    return fpl.LeaseEvaluationInput(
        present=True,
        lease=fpl.FleetPatchLease(
            patch_version=patch_version,
            issued_at=issued,
            expires_at=expires,
            tracking_issue=tracking_issue,
        ),
        parse_error=None,
        now=FIXED_NOW,
    )


def test_cb6_23h_red_release_is_ok_and_25h_red_release_is_red() -> None:
    sig_23h = ph.evaluate_cb6_release_blackout(
        ph.ReleaseBlackoutInput(
            auto_release_runs=(_release_run(7001, ph.RunConclusion.FAILURE, 23.0),),
            fleet_patch_lease=_inactive_lease(),
            now=FIXED_NOW,
        )
    )
    assert sig_23h.code is ph.CircuitBreakerId.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE
    assert sig_23h.level is ph.SignalLevel.OK

    sig_25h = ph.evaluate_cb6_release_blackout(
        ph.ReleaseBlackoutInput(
            auto_release_runs=(
                _release_run(7003, ph.RunConclusion.FAILURE, 2.0),
                _release_run(7002, ph.RunConclusion.FAILURE, 25.0),
            ),
            fleet_patch_lease=_inactive_lease(),
            now=FIXED_NOW,
        )
    )
    assert sig_25h.code is ph.CircuitBreakerId.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE
    assert sig_25h.level is ph.SignalLevel.RED
    assert "25.0h" in sig_25h.summary
    assert "7002" in sig_25h.summary
    assert sig_25h.urls == ("https://github.com/forge-ci/soldr/actions/runs/7003",)


def test_cb6_broken_red_streak_and_dry_run_failures_do_not_false_alarm() -> None:
    # A green run 10h ago resets the contiguous blackout window.
    broken_streak = ph.evaluate_cb6_release_blackout(
        ph.ReleaseBlackoutInput(
            auto_release_runs=(
                _release_run(7103, ph.RunConclusion.FAILURE, 2.0),
                _release_run(7102, ph.RunConclusion.SUCCESS, 10.0),
                _release_run(7101, ph.RunConclusion.FAILURE, 30.0),
            ),
            fleet_patch_lease=_inactive_lease(),
            now=FIXED_NOW,
        )
    )
    assert broken_streak.level is ph.SignalLevel.OK

    # A 40h-old dry-run failure does not count as a production release blackout.
    dry_run_only = ph.evaluate_cb6_release_blackout(
        ph.ReleaseBlackoutInput(
            auto_release_runs=(
                _release_run(7201, ph.RunConclusion.FAILURE, 40.0, dry_run=True),
                _release_run(7200, ph.RunConclusion.SUCCESS, 50.0),
            ),
            fleet_patch_lease=_inactive_lease(),
            now=FIXED_NOW,
        )
    )
    assert dry_run_only.level is ph.SignalLevel.OK


def test_cb6_unpublished_cargo_version_47h_ok_vs_49h_red() -> None:
    ok_sig = ph.evaluate_cb6_release_blackout(
        ph.ReleaseBlackoutInput(
            auto_release_runs=(_release_run(7300, ph.RunConclusion.SUCCESS, 50.0),),
            fleet_patch_lease=_inactive_lease(),
            now=FIXED_NOW,
            cargo_version_unpublished_since=FIXED_NOW - timedelta(hours=47),
        )
    )
    assert ok_sig.level is ph.SignalLevel.OK

    red_sig = ph.evaluate_cb6_release_blackout(
        ph.ReleaseBlackoutInput(
            auto_release_runs=(_release_run(7300, ph.RunConclusion.SUCCESS, 50.0),),
            fleet_patch_lease=_inactive_lease(),
            now=FIXED_NOW,
            cargo_version_unpublished_since=FIXED_NOW - timedelta(hours=49),
        )
    )
    assert red_sig.level is ph.SignalLevel.RED
    assert "49.0h" in red_sig.summary


def test_cb6_fleet_patch_lease_valid_under_48h_vs_expired_over_48h() -> None:
    # Valid lease issued 12h ago for 48h window (36h remaining) -> OK.
    valid_input = _lease_input(issued_hours_ago=12.0, duration_hours=48.0)
    valid_eval = fpl.evaluate_fleet_patch_lease(valid_input)
    assert valid_eval.status is fpl.LeaseStatus.ACTIVE_VALID
    assert not valid_eval.is_violation
    cb6_ok = ph.evaluate_cb6_release_blackout(
        ph.ReleaseBlackoutInput(
            auto_release_runs=(_release_run(7400, ph.RunConclusion.SUCCESS, 1.0),),
            fleet_patch_lease=valid_input,
            now=FIXED_NOW,
        )
    )
    assert cb6_ok.level is ph.SignalLevel.OK

    # Expired lease issued 50h ago with 48h window (2h overdue) -> RED.
    expired_input = _lease_input(issued_hours_ago=50.0, duration_hours=48.0)
    expired_eval = fpl.evaluate_fleet_patch_lease(expired_input)
    assert expired_eval.status is fpl.LeaseStatus.EXPIRED
    assert expired_eval.is_violation
    cb6_red = ph.evaluate_cb6_release_blackout(
        ph.ReleaseBlackoutInput(
            auto_release_runs=(_release_run(7400, ph.RunConclusion.SUCCESS, 1.0),),
            fleet_patch_lease=expired_input,
            now=FIXED_NOW,
        )
    )
    assert cb6_red.level is ph.SignalLevel.RED
    assert "EXPIRED" in cb6_red.summary

    # Window exceeding 48h -> DURATION_EXCEEDED / RED.
    overlong_eval = fpl.evaluate_fleet_patch_lease(
        _lease_input(issued_hours_ago=1.0, duration_hours=72.0)
    )
    assert overlong_eval.status is fpl.LeaseStatus.DURATION_EXCEEDED
    assert overlong_eval.is_violation

    # Malformed parse error -> INVALID / RED.
    invalid_eval = fpl.evaluate_fleet_patch_lease(
        fpl.LeaseEvaluationInput(
            present=True, lease=None, parse_error="malformed TOML", now=FIXED_NOW
        )
    )
    assert invalid_eval.status is fpl.LeaseStatus.INVALID
    assert invalid_eval.is_violation


def test_fleet_patch_lease_cli_and_push_guard_block_on_expired_toml(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    lease_file = tmp_path / "fleet-patch-lease.toml"
    # Absent file -> exit 0 (Lane.GUARDS green).
    assert (
        fpl.main(["--lease-file", str(lease_file), "--now", FIXED_NOW.isoformat()]) == 0
    )

    # Valid <48h TOML -> exit 0.
    lease_file.write_text(
        'patch_version = "0.9.70+dell.1"\n'
        'issued_at = "2026-12-26T00:00:00Z"\n'
        'expires_at = "2026-12-28T00:00:00Z"\n'
        'tracking_issue = "forge-ci/soldr#5465"\n',
        encoding="utf-8",
    )
    assert (
        fpl.main(["--lease-file", str(lease_file), "--now", FIXED_NOW.isoformat()]) == 0
    )

    # Expired >48h TOML -> exit 1 (Lane.GUARDS fails!) AND blocks ./push!
    lease_file.write_text(
        'patch_version = "0.9.70+dell.1"\n'
        'issued_at = "2026-12-24T00:00:00Z"\n'
        'expires_at = "2026-12-26T00:00:00Z"\n'
        'tracking_issue = "forge-ci/soldr#5465"\n',
        encoding="utf-8",
    )
    assert (
        fpl.main(["--lease-file", str(lease_file), "--now", FIXED_NOW.isoformat()]) == 1
    )
    assert "EXPIRED" in capsys.readouterr().err

    def _never_called(_args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        raise AssertionError("network should not be needed when local lease is expired")

    decision = ppg.evaluate_push_guard(
        branch="feat/unrelated",
        runner=_never_called,
        lease_path=lease_file,
        clock=lambda: FIXED_NOW,
    )
    assert decision.outcome is ppg.GuardOutcome.BLOCK_RED_PIPELINE
    assert decision.exit_code == 2
    assert "CB-6" in decision.message


# ---------------------------------------------------------------------------
# 4. Watchdog alert idempotency, weekly dry-run canary, & workflow contract
# ---------------------------------------------------------------------------


def test_watchdog_issue_action_is_single_and_idempotent() -> None:
    red_signal = ph.SignalReport(
        code=ph.CircuitBreakerId.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE,
        title="Release Blackout / Patch Lease",
        level=ph.SignalLevel.RED,
        summary="Auto Release continuously red for 26.0h",
        urls=("https://github.com/forge-ci/soldr/actions/runs/9001",),
    )
    ok_signal = ph.SignalReport(
        code=ph.CircuitBreakerId.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE,
        title="Release Blackout / Patch Lease",
        level=ph.SignalLevel.OK,
        summary="no active >=24h Auto Release blackout",
    )
    existing = rw.ExistingWatchdogIssue(
        number=5999,
        title=rw.WATCHDOG_ISSUE_TITLE,
        html_url="https://github.com/forge-ci/soldr/issues/5999",
    )

    open_act = rw.plan_watchdog_issue_action(
        rw.WatchdogIssueInput(
            signal=red_signal,
            existing_issue=None,
            repo="forge-ci/soldr",
            checked_at="2026-12-26T20:00:00Z",
        )
    )
    assert open_act.kind is rw.WatchdogActionKind.OPEN_ISSUE
    assert open_act.title == rw.WATCHDOG_ISSUE_TITLE

    comment_act = rw.plan_watchdog_issue_action(
        rw.WatchdogIssueInput(
            signal=red_signal,
            existing_issue=existing,
            repo="forge-ci/soldr",
            checked_at="2026-12-26T20:00:00Z",
        )
    )
    assert comment_act.kind is rw.WatchdogActionKind.COMMENT_EXISTING
    assert comment_act.issue_number == 5999

    close_act = rw.plan_watchdog_issue_action(
        rw.WatchdogIssueInput(
            signal=ok_signal,
            existing_issue=existing,
            repo="forge-ci/soldr",
            checked_at="2026-12-26T20:00:00Z",
        )
    )
    assert close_act.kind is rw.WatchdogActionKind.CLOSE_RESOLVED
    assert close_act.issue_number == 5999

    noop_act = rw.plan_watchdog_issue_action(
        rw.WatchdogIssueInput(
            signal=ok_signal,
            existing_issue=None,
            repo="forge-ci/soldr",
            checked_at="2026-12-26T20:00:00Z",
        )
    )
    assert noop_act.kind is rw.WatchdogActionKind.NOOP


def test_weekly_dry_run_canary_passes_on_live_contract_and_catches_regressions() -> (
    None
):
    assert rw.main(["canary"]) == 0

    raw_rows = tuple(
        rp.RawMatrixRow(
            name=row.name,
            runner=row.runner,
            target=row.target,
            setup_target=row.setup_target,
            binary=row.binary,
        )
        for row in comp.build_matrix()
    )
    broken = rw.evaluate_canary(
        rw.CanaryCheckInput(
            plan=rp.compute_plan(
                rp.ReleasePlanInput(
                    dry_run=True,
                    should_release=True,
                    should_publish_github_release=False,
                    should_publish_pypi=False,
                    should_publish_npm=False,
                    github_release_immutable=False,
                    promote_run_id="",
                    npm_release_ref="",
                    ref="refs/heads/main",
                    macos_arm64_runner="macos-15",
                )
            ),
            raw_target_count=len(raw_rows),
            enriched_matrix=rp.enrich_build_matrix(raw_rows, should_sign_windows=True),
            execution_failures=(),
            # RED: simulating accidental regression re-capping Dell runners.
            dell_concurrency=replace(
                rp.compute_build_concurrency(rp.BuildConcurrencyInput(forge_ci=True)),
                cargo_build_jobs=2,
            ),
            hosted_concurrency=rp.compute_build_concurrency(
                rp.BuildConcurrencyInput(forge_ci=False)
            ),
        )
    )
    assert not broken.ok
    assert any("UNCAPPED" in f for f in broken.failures)


def test_release_watchdog_workflow_contract() -> None:
    raw: object = yaml.safe_load(WATCHDOG_YML.read_text(encoding="utf-8"))
    assert isinstance(raw, dict)
    doc = cast(dict[object, object], raw)
    triggers = cast(dict[str, object], doc.get("on", doc.get(True)))
    schedules = cast(list[dict[str, object]], triggers["schedule"])
    crons = {str(item["cron"]) for item in schedules}
    assert "0 */6 * * *" in crons
    assert "0 6 * * 0" in crons
    assert "workflow_dispatch" in triggers

    jobs = _load_yaml_jobs(WATCHDOG_YML)
    assert jobs.ids() == frozenset({"watchdog", "dry_run_canary"})
    for job in jobs.entries:
        assert job.runs_on == FORGE_QUICK_RUNS_ON, job.job_id
        assert job.timeout_minutes == 5, job.job_id


def test_jobs_that_upload_the_release_run_on_github_runners() -> None:
    """Run 53239545176 timed out: the forge uplink sent 483 MB in 20 minutes."""
    jobs = _load_yaml_jobs(AUTO_RELEASE_YML)
    for job_id in ("publish", "publish-pypi", "publish-npm", "dev_publish"):
        assert jobs.by_id(job_id).runs_on == "ubuntu-24.04", job_id


def test_pypi_visibility_check_ends_before_its_job_does() -> None:
    """The check must report the missing files itself, not be killed with the job."""
    job_minutes = (
        _load_yaml_jobs(AUTO_RELEASE_YML).by_id("publish-pypi").timeout_minutes
    )
    assert isinstance(job_minutes, int)
    assert verify_pypi.DEFAULT_TIMEOUT_SECONDS <= job_minutes * 60 / 2


@pytest.mark.parametrize(
    ("argv", "expected"),
    [
        ((), False),
        (("--dry-run",), True),
        (("--dry-run", "true"), True),
        (("--dry-run", "false"), False),
        # A scheduled run has no inputs, so it must report for real.
        (("--dry-run", ""), False),
    ],
)
def test_watchdog_dry_run_reads_the_workflow_input(
    argv: tuple[str, ...], expected: bool
) -> None:
    assert rw.build_parser().parse_args(["watchdog", *argv]).dry_run is expected

"""Exhaustive state-machine tests for `.github/scripts/release_plan.py` (soldr#5396, #5403, #5404).

Covers:
- Run 51879679274 regression (`build_sdist=failure`, `smoke_macos_arm64=cancelled`)
- Split-brain npm publish hazard (`smoke_windows=failure`, `smoke_macos_arm64=success`)
- Dry-run Windows signing on `main` / tag vs feature branch (`AADSTS7002131`)
- `promote_run_id` skipping `build` + `build_sdist` cleanly
- `github_release_immutable` + `force_pypi_publish` recovery
- `npm_release_ref` recovery path
- Workflow cancellation (`cancelled=True` or any `cancelled` upstream job)
- `macos_arm64_runner` override (`#5403`)
- Enriched build matrix typed booleans
"""

from __future__ import annotations

import ast
import json
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "release_plan.py"
COMPLETENESS = REPO_ROOT / ".github" / "scripts" / "release_completeness.py"
PLAN = load_script_module(SCRIPT, "release_plan")
COMP = load_script_module(COMPLETENESS, "release_completeness_for_plan")


def _plan(
    *,
    dry_run: bool = False,
    should_release: bool = True,
    should_publish_github_release: bool = True,
    should_publish_pypi: bool = True,
    should_publish_npm: bool = True,
    github_release_immutable: bool = False,
    promote_run_id: str = "",
    npm_release_ref: str = "",
    ref: str = "refs/heads/main",
    macos_arm64_runner: str = "macos-15",
    commit_sha: str = "",
    event: str = "workflow_dispatch",
):
    return PLAN.compute_plan(
        PLAN.ReleasePlanInput(
            dry_run=dry_run,
            should_release=should_release,
            should_publish_github_release=should_publish_github_release,
            should_publish_pypi=should_publish_pypi,
            should_publish_npm=should_publish_npm,
            github_release_immutable=github_release_immutable,
            promote_run_id=promote_run_id,
            npm_release_ref=npm_release_ref,
            ref=ref,
            macos_arm64_runner=macos_arm64_runner,
            commit_sha=commit_sha,
            event=PLAN.parse_dispatch_event(event),
        )
    )


class _OutputEntryLike(Protocol):
    @property
    def key(self) -> str: ...

    @property
    def value(self) -> str: ...


class _JobResultLike(Protocol):
    @property
    def value(self) -> str: ...


class _NeedEntryLike(Protocol):
    @property
    def job_id(self) -> str: ...

    @property
    def result(self) -> _JobResultLike: ...

    @property
    def outputs(self) -> tuple[_OutputEntryLike, ...]: ...


@dataclass(frozen=True)
class GateResult:
    entries: tuple[_OutputEntryLike, ...]

    def __getitem__(self, key: str) -> str:
        for entry in self.entries:
            if entry.key == key:
                return str(entry.value)
        raise KeyError(key)

    def __eq__(self, other: object) -> bool:
        if isinstance(other, GateResult):
            return self.entries == other.entries
        if isinstance(other, Mapping):
            actual = {str(entry.key): str(entry.value) for entry in self.entries}
            return actual == dict(other)
        return NotImplemented


@dataclass(frozen=True)
class JobOutputBundle:
    job_id: str
    outputs: GateResult


@dataclass(frozen=True)
class NeedStatuses:
    entries: tuple[_NeedEntryLike, ...]

    def with_override(self, job_id: str, result: str) -> NeedStatuses:
        updated: list[_NeedEntryLike] = []
        replaced = False
        for entry in self.entries:
            if entry.job_id == job_id:
                updated.append(
                    PLAN.NeedEntry(
                        job_id=job_id,
                        result=PLAN.parse_job_result(result),
                        outputs=entry.outputs,
                    )
                )
                replaced = True
            else:
                updated.append(entry)
        if not replaced:
            updated.append(
                PLAN.NeedEntry(job_id=job_id, result=PLAN.parse_job_result(result))
            )
        return NeedStatuses(entries=tuple(updated))


def _eval(
    stage: str,
    plan,
    needs: Mapping[str, str] | NeedStatuses,
    *,
    pre_outputs: JobOutputBundle | None = None,
    event: str = "workflow_dispatch",
    force_pypi_publish: bool = False,
    cancelled: bool = False,
) -> GateResult:
    if isinstance(needs, NeedStatuses):
        raw_entries: list[_NeedEntryLike] = list(needs.entries)
    else:
        raw_entries = [
            PLAN.NeedEntry(job_id=k, result=PLAN.parse_job_result(v))
            for k, v in needs.items()
        ]
    final_entries: list[_NeedEntryLike] = []
    for entry in raw_entries:
        if pre_outputs is not None and entry.job_id == pre_outputs.job_id:
            final_entries.append(
                PLAN.NeedEntry(
                    job_id=entry.job_id,
                    result=entry.result,
                    outputs=pre_outputs.outputs.entries,
                )
            )
        else:
            final_entries.append(entry)
    inp = PLAN.GateInputs(
        plan=plan,
        needs=PLAN.ParsedNeeds(entries=tuple(final_entries)),
        event=PLAN.parse_dispatch_event(event),
        force_pypi_publish=force_pypi_publish,
        cancelled=cancelled,
    )
    return GateResult(
        entries=tuple(PLAN.evaluate_gate(PLAN.parse_gate_stage(stage), inp))
    )


def _green_pre_publish_needs() -> NeedStatuses:
    jobs = (
        "prepare",
        "full_ci_gate",
        "build",
        "build_sdist",
        "smoke_macos_x64",
        "smoke_macos_arm64",
        "smoke_windows",
        "release_execution_contract",
    )
    return NeedStatuses(
        entries=tuple(
            PLAN.NeedEntry(job_id=job, result=PLAN.JobResult.SUCCESS) for job in jobs
        )
    )


class TestReleasePlan:
    @pytest.mark.parametrize(
        ("dry_run", "ref", "expected_sign", "expected_allow_unsigned"),
        [
            (False, "refs/heads/main", True, False),
            (True, "refs/heads/main", True, False),
            (False, "refs/heads/feat/test", False, True),
            (False, "refs/tags/v0.9.70", False, True),
            (True, "refs/tags/v0.9.70", False, True),
            (True, "refs/heads/feat/dry-run", False, True),
            (True, "refs/pull/5396/merge", False, True),
            (False, "refs/pull/5396/merge", False, True),
        ],
    )
    def test_windows_signing_skips_all_non_main_refs(
        self,
        dry_run: bool,
        ref: str,
        expected_sign: bool,
        expected_allow_unsigned: bool,
    ) -> None:
        plan = _plan(
            dry_run=dry_run,
            should_publish_github_release=not dry_run,
            should_publish_pypi=not dry_run,
            should_publish_npm=not dry_run,
            ref=ref,
        )
        assert plan.should_sign_windows is expected_sign
        assert plan.allow_unsigned_windows_smoke is expected_allow_unsigned
        assert plan.windows_smoke_flags == (
            "--allow-unsigned" if expected_allow_unsigned else ""
        )

    def test_macos_arm64_runner_override_and_default(self) -> None:
        assert _plan(macos_arm64_runner="").macos_arm64_runner == "macos-15"
        assert _plan(macos_arm64_runner="   ").macos_arm64_runner == "macos-15"
        assert (
            _plan(macos_arm64_runner="macos-15-xlarge").macos_arm64_runner
            == "macos-15-xlarge"
        )

    def test_enriched_build_matrix_replaces_negative_target_exclusions(self) -> None:
        raw = [
            PLAN.RawMatrixRow(
                name=row.name,
                runner=row.runner,
                target=row.target,
                setup_target=row.setup_target,
                binary=row.binary,
            )
            for row in COMP.build_matrix()
        ]
        signed = PLAN.enrich_build_matrix(raw, should_sign_windows=True)
        unsigned = PLAN.enrich_build_matrix(raw, should_sign_windows=False)
        by_target_signed = {row.target: row for row in signed}
        by_target_unsigned = {row.target: row for row in unsigned}

        host_wheel_targets = [row.target for row in signed if row.smoke_host_wheel]
        assert host_wheel_targets == ["x86_64-unknown-linux-gnu"]
        assert by_target_signed["x86_64-pc-windows-msvc"].sign_windows is True
        assert by_target_signed["aarch64-pc-windows-msvc"].sign_windows is True
        assert by_target_unsigned["x86_64-pc-windows-msvc"].sign_windows is False
        assert by_target_unsigned["aarch64-pc-windows-msvc"].sign_windows is False
        assert by_target_signed["x86_64-unknown-linux-gnu"].sign_windows is False
        assert by_target_signed["x86_64-unknown-linux-gnu"].check_glibc is True
        assert by_target_signed["aarch64-unknown-linux-musl"].is_native_arm64_musl
        assert by_target_signed["x86_64-pc-windows-msvc"].stage_debug_symbols is False
        assert by_target_signed["x86_64-apple-darwin"].stage_debug_symbols is True


class TestReleaseGates:
    def test_run_51879679274_blocks_verify_dylint_npm_and_completeness(self) -> None:
        """Exact regression for run 51879679274 (soldr#5396):
        build_sdist=failure, smoke_macos_arm64=cancelled -> publish skipped,
        verify_github_release skipped, publish-pypi skipped,
        smoke-published-dylint skipped, publish-npm skipped,
        release-completeness skipped.
        """
        plan = _plan()
        pre_needs = (
            _green_pre_publish_needs()
            .with_override("build_sdist", "failure")
            .with_override("smoke_macos_arm64", "cancelled")
        )

        pre = _eval("pre-publish", plan, pre_needs)
        assert pre == {
            "pre_publish_ok": "false",
            "allow_publish_github": "false",
            "allow_publish_pypi_base": "false",
            "allow_publish_npm_base": "false",
        }

        after_gh = _eval(
            "after-github",
            plan,
            {"prepare": "success", "pre_publish_gate": "success", "publish": "skipped"},
        )
        assert after_gh == {"allow_verify_github": "false"}

        after_verify = _eval(
            "after-verify",
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "verify_github_release": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        )
        assert after_verify == {"allow_publish_pypi": "false"}

        after_pypi = _eval(
            "after-pypi",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        )
        assert after_pypi == {
            "allow_smoke_dylint": "false",
            "allow_publish_npm": "false",
        }

        post = _eval(
            "post-publish",
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "skipped",
                "smoke-published-dylint": "skipped",
                "publish-npm": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        )
        assert post == {"allow_completeness": "false"}

    def test_windows_smoke_failure_blocks_npm_even_when_macos_arm64_succeeds(
        self,
    ) -> None:
        """Closes the split-brain npm hazard where smoke_windows failed but
        smoke_macos_arm64 succeeded."""
        plan = _plan()
        pre_needs = _green_pre_publish_needs().with_override("smoke_windows", "failure")

        pre = _eval("pre-publish", plan, pre_needs)
        assert pre["pre_publish_ok"] == "false"
        assert pre["allow_publish_github"] == "false"
        assert pre["allow_publish_npm_base"] == "false"

        after_pypi = _eval(
            "after-pypi",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        )
        assert after_pypi == {
            "allow_smoke_dylint": "false",
            "allow_publish_npm": "false",
        }

    def test_normal_green_release_flows_through_all_stages(self) -> None:
        plan = _plan()
        assert _eval(
            "pre-smoke",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "build": "success",
                "build_sdist": "success",
            },
        ) == {"allow_smoke": "true"}

        pre = _eval("pre-publish", plan, _green_pre_publish_needs())
        assert pre == {
            "pre_publish_ok": "true",
            "allow_publish_github": "true",
            "allow_publish_pypi_base": "true",
            "allow_publish_npm_base": "true",
        }

        assert _eval(
            "after-github",
            plan,
            {"prepare": "success", "pre_publish_gate": "success", "publish": "success"},
        ) == {"allow_verify_github": "true"}

        assert _eval(
            "after-verify",
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "verify_github_release": "success",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        ) == {"allow_publish_pypi": "true"}

        assert _eval(
            "after-pypi",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "pre_publish_gate": "success",
                "publish": "success",
                "verify_github_release": "success",
                "publish-pypi": "success",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        ) == {
            "allow_smoke_dylint": "true",
            "allow_publish_npm": "true",
        }

        assert _eval(
            "post-publish",
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "success",
                "verify_github_release": "success",
                "publish-pypi": "success",
                "smoke-published-dylint": "success",
                "publish-npm": "success",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        ) == {"allow_completeness": "true"}

    def test_promote_run_id_allows_skipped_build_and_sdist(self) -> None:
        plan = _plan(promote_run_id="999999")
        assert plan.run_build is False
        assert plan.run_build_sdist is False
        assert plan.run_smoke is True

        assert _eval(
            "pre-smoke",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "build": "skipped",
                "build_sdist": "skipped",
            },
        ) == {"allow_smoke": "true"}

        pre_needs = (
            _green_pre_publish_needs()
            .with_override("build", "skipped")
            .with_override("build_sdist", "skipped")
        )
        pre = _eval("pre-publish", plan, pre_needs)
        assert pre["pre_publish_ok"] == "true"
        assert pre["allow_publish_github"] == "true"

    def test_pre_smoke_gate_short_circuits_when_build_sdist_fails(self) -> None:
        """P0-3: if build_sdist fails, block all hosted macOS/Windows smokes."""
        plan = _plan()
        inp = PLAN.GateInputs(
            plan=plan,
            needs=PLAN.ParsedNeeds(
                entries=(
                    PLAN.NeedEntry("prepare", PLAN.JobResult.SUCCESS),
                    PLAN.NeedEntry("full_ci_gate", PLAN.JobResult.SUCCESS),
                    PLAN.NeedEntry("build", PLAN.JobResult.SUCCESS),
                    PLAN.NeedEntry("build_sdist", PLAN.JobResult.FAILURE),
                )
            ),
            event=PLAN.DispatchEvent.WORKFLOW_DISPATCH,
            force_pypi_publish=False,
            cancelled=False,
        )
        evaluation = PLAN.evaluate_gate_with_diagnostics(PLAN.GateStage.PRE_SMOKE, inp)
        assert evaluation.plan == PLAN.PreSmokeGatePlan(allow_smoke=False)
        assert evaluation.diagnostics[0].blocking_job is PLAN.ReleaseJob.BUILD_SDIST
        assert evaluation.diagnostics[0].actual_status is PLAN.JobResult.FAILURE

    def test_dry_run_never_publishes_or_runs_post_publish_verifiers(self) -> None:
        plan = _plan(
            dry_run=True,
            should_release=True,
            should_publish_github_release=False,
            should_publish_pypi=False,
            should_publish_npm=False,
        )
        pre = _eval("pre-publish", plan, _green_pre_publish_needs())
        assert pre == {
            "pre_publish_ok": "true",
            "allow_publish_github": "false",
            "allow_publish_pypi_base": "false",
            "allow_publish_npm_base": "false",
        }
        assert _eval(
            "after-github",
            plan,
            {"prepare": "success", "pre_publish_gate": "success", "publish": "skipped"},
        ) == {"allow_verify_github": "false"}
        assert _eval(
            "after-pypi",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        ) == {
            "allow_smoke_dylint": "false",
            "allow_publish_npm": "false",
        }
        assert _eval(
            "post-publish",
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "skipped",
                "smoke-published-dylint": "skipped",
                "publish-npm": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        ) == {"allow_completeness": "false"}

    def test_immutable_github_release_with_force_pypi_publish_recovers_pypi_and_npm(
        self,
    ) -> None:
        plan = _plan(
            should_publish_github_release=False,
            should_publish_pypi=True,
            should_publish_npm=True,
            github_release_immutable=True,
        )
        pre = _eval("pre-publish", plan, _green_pre_publish_needs())
        assert pre["pre_publish_ok"] == "true"
        assert pre["allow_publish_github"] == "false"

        assert _eval(
            "after-github",
            plan,
            {"prepare": "success", "pre_publish_gate": "success", "publish": "skipped"},
        ) == {"allow_verify_github": "false"}

        # Without force_pypi_publish, PyPI stays blocked when verify skipped.
        assert _eval(
            "after-verify",
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "verify_github_release": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
            force_pypi_publish=False,
        ) == {"allow_publish_pypi": "false"}

        # With force_pypi_publish on workflow_dispatch, PyPI + Dylint + npm + completeness run.
        assert _eval(
            "after-verify",
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "verify_github_release": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
            force_pypi_publish=True,
        ) == {"allow_publish_pypi": "true"}

        assert _eval(
            "after-pypi",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "success",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        ) == {
            "allow_smoke_dylint": "true",
            "allow_publish_npm": "true",
        }

        assert _eval(
            "post-publish",
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "success",
                "smoke-published-dylint": "success",
                "publish-npm": "success",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        ) == {"allow_completeness": "true"}

    def test_immutable_github_release_skips_pypi_when_already_published_but_runs_dylint_and_npm(
        self,
    ) -> None:
        plan = _plan(
            should_publish_github_release=False,
            should_publish_pypi=False,
            should_publish_npm=True,
            github_release_immutable=True,
        )
        pre = _eval("pre-publish", plan, _green_pre_publish_needs())
        assert pre["pre_publish_ok"] == "true"

        after_pypi = _eval(
            "after-pypi",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        )
        assert after_pypi == {
            "allow_smoke_dylint": "true",
            "allow_publish_npm": "true",
        }

    def test_npm_release_ref_recovery_runs_only_full_ci_gate_and_publish_npm(
        self,
    ) -> None:
        plan = _plan(npm_release_ref="v0.9.69")
        assert plan.is_npm_recovery is True
        assert plan.run_full_ci_gate is True
        assert plan.run_build is False
        assert plan.run_smoke is False
        assert plan.run_execution_contract is False

        pre = _eval(
            "pre-publish",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "build": "skipped",
                "build_sdist": "skipped",
                "smoke_macos_x64": "skipped",
                "smoke_macos_arm64": "skipped",
                "smoke_windows": "skipped",
                "release_execution_contract": "skipped",
            },
        )
        assert pre["pre_publish_ok"] == "false"
        assert pre["allow_publish_github"] == "false"
        assert pre["allow_publish_npm_base"] == "true"

        after_pypi = _eval(
            "after-pypi",
            plan,
            {
                "prepare": "success",
                "full_ci_gate": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "skipped",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        )
        assert after_pypi == {
            "allow_smoke_dylint": "false",
            "allow_publish_npm": "true",
        }

        post = _eval(
            "post-publish",
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "skipped",
                "verify_github_release": "skipped",
                "publish-pypi": "skipped",
                "smoke-published-dylint": "skipped",
                "publish-npm": "success",
            },
            pre_outputs=JobOutputBundle("pre_publish_gate", pre),
        )
        assert post == {"allow_completeness": "false"}

    def test_cancelled_run_denies_every_gate(self) -> None:
        plan = _plan()
        assert _eval(
            "pre-publish", plan, _green_pre_publish_needs(), cancelled=True
        ) == {
            "pre_publish_ok": "false",
            "allow_publish_github": "false",
            "allow_publish_pypi_base": "false",
            "allow_publish_npm_base": "false",
        }
        assert _eval(
            "after-github",
            plan,
            {"prepare": "success", "pre_publish_gate": "success", "publish": "success"},
            cancelled=True,
        ) == {"allow_verify_github": "false"}


def test_cli_plan_and_gate_roundtrip(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out_plan = tmp_path / "plan.out"
    matrix = json.dumps(
        [
            {
                "name": "Win x64",
                "runner": "ubuntu-24.04",
                "target": "x86_64-pc-windows-msvc",
                "setup_target": "x86_64-pc-windows-msvc",
                "binary": "soldr.exe",
            }
        ]
    )
    assert (
        PLAN.main(
            [
                "plan",
                "--dry-run",
                "true",
                "--should-release",
                "true",
                "--ref",
                "refs/heads/feat/dry-run",
                "--macos-arm64-runner",
                "macos-15-large",
                "--build-matrix-json",
                matrix,
                "--github-output",
                str(out_plan),
            ]
        )
        == 0
    )
    kv = dict(
        line.split("=", 1) for line in out_plan.read_text(encoding="utf-8").splitlines()
    )
    assert set(kv) == {"plan", "build_matrix"}
    plan_payload = json.loads(kv["plan"])
    assert plan_payload["should_sign_windows"] is False
    assert plan_payload["allow_unsigned_windows_smoke"] is True
    assert plan_payload["windows_smoke_flags"] == "--allow-unsigned"
    assert plan_payload["macos_arm64_runner"] == "macos-15-large"
    enriched = json.loads(kv["build_matrix"])
    assert enriched[0]["sign_windows"] is False

    out_gate = tmp_path / "gate.out"
    monkeypatch.setenv("PLAN_JSON", kv["plan"])
    monkeypatch.setenv(
        "NEEDS_JSON",
        json.dumps(
            {
                entry.job_id: {"result": entry.result.value}
                for entry in _green_pre_publish_needs().entries
            }
        ),
    )
    assert (
        PLAN.main(["gate", "--stage", "pre-publish", "--github-output", str(out_gate)])
        == 0
    )
    gate_kv = dict(
        line.split("=", 1) for line in out_gate.read_text(encoding="utf-8").splitlines()
    )
    assert set(gate_kv) == {"plan"}
    gate_payload = json.loads(gate_kv["plan"])
    assert gate_payload["pre_publish_ok"] is True
    assert gate_payload["allow_publish_github"] is False


def test_release_plan_script_is_stdlib_only() -> None:
    tree = ast.parse(SCRIPT.read_text(encoding="utf-8"))
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name not in {"__future__", "soldr"} and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib


class TestPublishStageAndSmokeDiagnostics:
    """RED -> GREEN tests for forge-ci/soldr#5459 Finding 1.

    Synthetic failed PyPI, skipped smoke, failed smoke, and good smoke must
    each produce an actionable explanation naming the blocking job, expected vs
    actual status, run link, next action, and whether artifact verification ran.
    """

    @staticmethod
    def _run_context():
        return PLAN.RunContext(
            server_url="https://github.com",
            repository="forge-ci/soldr",
            run_id="52099999999",
            run_attempt="2",
        )

    @staticmethod
    def _post_publish_inputs(
        plan,
        statuses: Mapping[str, str],
        *,
        pre_publish_ok: bool = True,
        cancelled: bool = False,
    ):
        entries = []
        for job_id, res in statuses.items():
            outputs = (
                (PLAN.OutputEntry("pre_publish_ok", PLAN.bool_wire(pre_publish_ok)),)
                if job_id == "pre_publish_gate"
                else ()
            )
            entries.append(
                PLAN.NeedEntry(
                    job_id=job_id,
                    result=PLAN.parse_job_result(res),
                    outputs=outputs,
                )
            )
        return PLAN.GateInputs(
            plan=plan,
            needs=PLAN.ParsedNeeds(entries=tuple(entries)),
            event=PLAN.DispatchEvent.WORKFLOW_DISPATCH,
            force_pypi_publish=False,
            cancelled=cancelled,
        )

    def test_failed_pypi_explains_upstream_publish_failure_and_verification_did_not_run(
        self,
    ) -> None:
        plan = _plan()
        inp = self._post_publish_inputs(
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "success",
                "verify_github_release": "success",
                "publish-pypi": "failure",
                "smoke-published-dylint": "skipped",
                "publish-npm": "skipped",
            },
        )
        diag = PLAN.diagnose_published_dylint_smoke(
            inp, run_context=self._run_context()
        )
        assert diag.outcome is PLAN.SmokeRequirementOutcome.UPSTREAM_PUBLISH_FAILED
        assert diag.passed is False
        assert diag.blocking_job is PLAN.ReleaseJob.PUBLISH_PYPI
        assert diag.actual_status is PLAN.JobResult.FAILURE
        assert diag.verification_ran is False
        assert diag.verification_execution is PLAN.VerificationExecution.DID_NOT_RUN

        rendered = diag.render()
        assert "publish-pypi" in rendered
        assert "expected" in rendered.lower() and "success" in rendered.lower()
        assert "failure" in rendered.lower()
        assert "artifact verification ran: no" in rendered.lower()
        assert (
            "https://github.com/forge-ci/soldr/actions/runs/52099999999/attempts/2"
            in rendered
        )
        assert "next action:" in rendered.lower()

        # after-pypi gate denial must also explain why allow_smoke_dylint &
        # allow_publish_npm were denied instead of emitting only booleans.
        after_pypi = PLAN.evaluate_gate_with_diagnostics(
            PLAN.GateStage.AFTER_PYPI, inp, run_context=self._run_context()
        )
        assert GateResult(after_pypi.outputs) == {
            "allow_smoke_dylint": "false",
            "allow_publish_npm": "false",
        }
        report = after_pypi.render_report()
        assert "allow_smoke_dylint" in report
        assert "publish-pypi" in report
        assert "failure" in report
        assert (
            "https://github.com/forge-ci/soldr/actions/runs/52099999999/attempts/2"
            in report
        )

    def test_skipped_smoke_after_green_publish_is_distinguished_from_upstream_failure(
        self,
    ) -> None:
        plan = _plan()
        inp = self._post_publish_inputs(
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "success",
                "verify_github_release": "success",
                "publish-pypi": "success",
                "smoke-published-dylint": "skipped",
                "publish-npm": "success",
            },
        )
        diag = PLAN.diagnose_published_dylint_smoke(
            inp, run_context=self._run_context()
        )
        assert diag.outcome is PLAN.SmokeRequirementOutcome.SMOKE_SKIPPED
        assert diag.passed is False
        assert diag.blocking_job is PLAN.ReleaseJob.SMOKE_PUBLISHED_DYLINT
        assert diag.actual_status is PLAN.JobResult.SKIPPED
        assert diag.verification_ran is False
        assert diag.verification_execution is PLAN.VerificationExecution.DID_NOT_RUN

        rendered = diag.render()
        assert "smoke-published-dylint" in rendered
        assert "skipped" in rendered.lower()
        assert "artifact verification ran: no" in rendered.lower()
        assert "post_pypi_gate" in rendered
        assert (
            "https://github.com/forge-ci/soldr/actions/runs/52099999999/attempts/2"
            in rendered
        )

    def test_failed_smoke_reports_actual_smoke_failure_and_verification_ran(
        self,
    ) -> None:
        plan = _plan()
        inp = self._post_publish_inputs(
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "success",
                "verify_github_release": "success",
                "publish-pypi": "success",
                "smoke-published-dylint": "failure",
                "publish-npm": "success",
            },
        )
        diag = PLAN.diagnose_published_dylint_smoke(
            inp, run_context=self._run_context()
        )
        assert diag.outcome is PLAN.SmokeRequirementOutcome.SMOKE_FAILED
        assert diag.passed is False
        assert diag.blocking_job is PLAN.ReleaseJob.SMOKE_PUBLISHED_DYLINT
        assert diag.actual_status is PLAN.JobResult.FAILURE
        assert diag.verification_ran is True
        assert diag.verification_execution is PLAN.VerificationExecution.RAN_AND_FAILED

        rendered = diag.render()
        assert "smoke-published-dylint" in rendered
        assert "failure" in rendered.lower()
        assert "artifact verification ran: yes" in rendered.lower()
        assert "smoke-published-dylint-windows-x64-log" in rendered
        assert (
            "https://github.com/forge-ci/soldr/actions/runs/52099999999/attempts/2"
            in rendered
        )

    def test_good_smoke_reports_passed_verification(self) -> None:
        plan = _plan()
        inp = self._post_publish_inputs(
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "success",
                "verify_github_release": "success",
                "publish-pypi": "success",
                "smoke-published-dylint": "success",
                "publish-npm": "success",
            },
        )
        diag = PLAN.diagnose_published_dylint_smoke(
            inp, run_context=self._run_context()
        )
        assert diag.outcome is PLAN.SmokeRequirementOutcome.SMOKE_PASSED
        assert diag.passed is True
        assert diag.blocking_job is PLAN.ReleaseJob.NONE
        assert diag.actual_status is PLAN.JobResult.SUCCESS
        assert diag.verification_ran is True
        assert diag.verification_execution is PLAN.VerificationExecution.RAN_AND_PASSED

        rendered = diag.render()
        assert "passed" in rendered.lower()
        assert "artifact verification ran: yes" in rendered.lower()

    def test_cli_require_smoke_exit_codes_and_step_summary(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys
    ) -> None:
        plan = _plan()
        summary_file = tmp_path / "summary.md"
        monkeypatch.setenv("PLAN_JSON", plan.to_json())
        monkeypatch.setenv("GITHUB_SERVER_URL", "https://github.com")
        monkeypatch.setenv("GITHUB_REPOSITORY", "forge-ci/soldr")
        monkeypatch.setenv("GITHUB_RUN_ID", "52012345678")
        monkeypatch.setenv("GITHUB_RUN_ATTEMPT", "1")
        monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary_file))
        monkeypatch.setenv("GITHUB_ACTIONS", "true")

        # Failed PyPI -> exit 1 with structured error annotation and summary.
        monkeypatch.setenv(
            "NEEDS_JSON",
            json.dumps(
                {
                    "prepare": {"result": "success"},
                    "pre_publish_gate": {
                        "result": "success",
                        "outputs": {"pre_publish_ok": "true"},
                    },
                    "publish": {"result": "success"},
                    "verify_github_release": {"result": "success"},
                    "publish-pypi": {"result": "failure"},
                    "smoke-published-dylint": {"result": "skipped"},
                    "publish-npm": {"result": "skipped"},
                }
            ),
        )
        rc_fail = PLAN.main(["require-smoke"])
        assert rc_fail == 1
        captured = capsys.readouterr()
        combined = captured.out + captured.err
        assert "publish-pypi" in combined
        assert "::error::" in combined
        assert (
            "https://github.com/forge-ci/soldr/actions/runs/52012345678/attempts/1"
            in combined
        )
        assert "publish-pypi" in summary_file.read_text(encoding="utf-8")

        # Good smoke -> exit 0.
        monkeypatch.setenv(
            "NEEDS_JSON",
            json.dumps(
                {
                    "prepare": {"result": "success"},
                    "pre_publish_gate": {
                        "result": "success",
                        "outputs": {"pre_publish_ok": "true"},
                    },
                    "publish": {"result": "success"},
                    "verify_github_release": {"result": "success"},
                    "publish-pypi": {"result": "success"},
                    "smoke-published-dylint": {"result": "success"},
                    "publish-npm": {"result": "success"},
                }
            ),
        )
        rc_ok = PLAN.main(["require-smoke"])
        assert rc_ok == 0
        ok_out = capsys.readouterr().out
        assert "artifact verification ran: yes" in ok_out.lower()

    def test_auto_release_require_smoke_uses_release_plan_not_bare_exit_1(self) -> None:
        workflow_text = (
            REPO_ROOT / ".github" / "workflows" / "auto-release.yml"
        ).read_text(encoding="utf-8")
        section = workflow_text.split("\n  release-completeness:\n", 1)[1].split(
            "\n  # ---------- Two-stage typed release gates", 1
        )[0]
        assert "run: exit 1" not in section
        assert "python3 .github/scripts/release_plan.py require-smoke" in section
        assert ".github/scripts/release_plan.py" in section
        assert "- publish-pypi" in section
        assert "NEEDS_JSON: ${{ toJSON(needs) }}" in section
        assert "PLAN_JSON: ${{ needs.prepare.outputs.plan }}" in section
        # Checkout must precede the require-smoke step so release_plan.py exists.
        assert section.index("actions/checkout@") < section.index(
            "Require published Dylint smoke"
        )

    @pytest.mark.parametrize(
        ("failing_job", "expected_job"),
        [
            ("publish", PLAN.ReleaseJob.PUBLISH),
            ("verify_github_release", PLAN.ReleaseJob.VERIFY_GITHUB_RELEASE),
        ],
    )
    def test_upstream_github_publish_or_verify_failure_is_named_as_blocker(
        self, failing_job: str, expected_job
    ) -> None:
        plan = _plan()
        statuses = {
            "prepare": "success",
            "pre_publish_gate": "success",
            "publish": "success",
            "verify_github_release": "success",
            "publish-pypi": "skipped",
            "smoke-published-dylint": "skipped",
            "publish-npm": "skipped",
        }
        statuses[failing_job] = "failure"
        if failing_job == "publish":
            statuses["verify_github_release"] = "skipped"
        inp = self._post_publish_inputs(plan, statuses)
        diag = PLAN.diagnose_published_dylint_smoke(
            inp, run_context=self._run_context()
        )
        assert diag.outcome is PLAN.SmokeRequirementOutcome.UPSTREAM_PUBLISH_FAILED
        assert diag.blocking_job is expected_job
        assert diag.verification_ran is False
        assert failing_job in diag.render()

    def test_cancelled_smoke_reports_cancelled_and_incomplete_verification(
        self,
    ) -> None:
        plan = _plan()
        inp = self._post_publish_inputs(
            plan,
            {
                "prepare": "success",
                "pre_publish_gate": "success",
                "publish": "success",
                "verify_github_release": "success",
                "publish-pypi": "success",
                "smoke-published-dylint": "cancelled",
                "publish-npm": "skipped",
            },
        )
        diag = PLAN.diagnose_published_dylint_smoke(
            inp, run_context=self._run_context()
        )
        assert diag.outcome is PLAN.SmokeRequirementOutcome.SMOKE_CANCELLED
        assert diag.passed is False
        assert diag.blocking_job is PLAN.ReleaseJob.SMOKE_PUBLISHED_DYLINT
        assert diag.actual_status is PLAN.JobResult.CANCELLED
        assert diag.verification_ran is False
        assert "cancelled" in diag.render().lower()

    def test_cli_gate_after_pypi_prints_denial_explanation(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys
    ) -> None:
        plan = _plan()
        out_file = tmp_path / "gate.out"
        monkeypatch.setenv("PLAN_JSON", plan.to_json())
        monkeypatch.setenv("GITHUB_SERVER_URL", "https://github.com")
        monkeypatch.setenv("GITHUB_REPOSITORY", "forge-ci/soldr")
        monkeypatch.setenv("GITHUB_RUN_ID", "52077777777")
        monkeypatch.setenv("GITHUB_RUN_ATTEMPT", "1")
        monkeypatch.setenv(
            "NEEDS_JSON",
            json.dumps(
                {
                    "prepare": {"result": "success"},
                    "full_ci_gate": {"result": "success"},
                    "pre_publish_gate": {
                        "result": "success",
                        "outputs": {"pre_publish_ok": "true"},
                    },
                    "publish": {"result": "success"},
                    "verify_github_release": {"result": "success"},
                    "publish-pypi": {"result": "failure"},
                }
            ),
        )
        assert (
            PLAN.main(
                ["gate", "--stage", "after-pypi", "--github-output", str(out_file)]
            )
            == 0
        )
        out = capsys.readouterr().out
        assert "allow_smoke_dylint=false" in out
        assert "Blocking job: publish-pypi" in out
        assert "Actual status: failure" in out
        assert "Artifact verification ran: no" in out
        assert (
            "https://github.com/forge-ci/soldr/actions/runs/52077777777/attempts/1"
            in out
        )


class TestGen043gTypedReleaseFields:
    """GEN-043g (soldr#5798): typed ReleasePlan fields replace raw downstream
    `github.event_name` / `inputs.*` decision expressions in `auto-release.yml`."""

    def test_npm_recovery_sets_typed_refs_and_guards_dispatch_event(self) -> None:
        dispatch_plan = _plan(
            npm_release_ref=" v0.9.70 ",
            commit_sha="a" * 40,
            event="workflow_dispatch",
        )
        assert dispatch_plan.is_npm_recovery is True
        assert dispatch_plan.npm_release_ref == "v0.9.70"
        assert dispatch_plan.npm_checkout_ref == "refs/tags/v0.9.70"
        assert dispatch_plan.use_explicit_npm_release_ref is True
        assert dispatch_plan.run_promotion_gate is False
        assert dispatch_plan.run_pypi_preflight is False

        other_event_plan = _plan(
            npm_release_ref="v0.9.70",
            commit_sha="a" * 40,
            event="push",
        )
        assert other_event_plan.is_npm_recovery is True
        assert other_event_plan.npm_release_ref == "v0.9.70"
        assert other_event_plan.npm_checkout_ref == "refs/tags/v0.9.70"
        assert other_event_plan.use_explicit_npm_release_ref is False

    def test_normal_and_promote_plans_emit_typed_checkout_and_gate_flags(self) -> None:
        normal = _plan(
            dry_run=False,
            should_publish_pypi=True,
            promote_run_id="",
            commit_sha="b" * 40,
        )
        assert normal.npm_release_ref == ""
        assert normal.npm_checkout_ref == "b" * 40
        assert normal.use_explicit_npm_release_ref is False
        assert normal.run_promotion_gate is False
        assert normal.run_pypi_preflight is True

        dry = _plan(
            dry_run=True,
            should_publish_pypi=True,
            promote_run_id="987654",
            commit_sha="c" * 40,
        )
        assert dry.promote_run_id == "987654"
        assert dry.run_promotion_gate is True
        assert dry.run_pypi_preflight is False
        assert dry.npm_checkout_ref == "c" * 40

    def test_cli_plan_emits_npm_recovery_and_commit_sha_fields(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        out_recovery = tmp_path / "recovery.out"
        monkeypatch.setenv("GITHUB_EVENT_NAME", "workflow_dispatch")
        assert (
            PLAN.main(
                [
                    "plan",
                    "--npm-release-ref",
                    "v0.9.70",
                    "--commit-sha",
                    "d" * 40,
                    "--github-output",
                    str(out_recovery),
                ]
            )
            == 0
        )
        kv = dict(
            line.split("=", 1)
            for line in out_recovery.read_text(encoding="utf-8").splitlines()
        )
        payload = json.loads(kv["plan"])
        assert payload["is_npm_recovery"] is True
        assert payload["npm_release_ref"] == "v0.9.70"
        assert payload["npm_checkout_ref"] == "refs/tags/v0.9.70"
        assert payload["use_explicit_npm_release_ref"] is True
        assert payload["run_promotion_gate"] is False

        out_non_dispatch = tmp_path / "non_dispatch.out"
        assert (
            PLAN.main(
                [
                    "plan",
                    "--npm-release-ref",
                    "v0.9.70",
                    "--event-name",
                    "push",
                    "--github-output",
                    str(out_non_dispatch),
                ]
            )
            == 0
        )
        kv2 = dict(
            line.split("=", 1)
            for line in out_non_dispatch.read_text(encoding="utf-8").splitlines()
        )
        payload2 = json.loads(kv2["plan"])
        assert payload2["use_explicit_npm_release_ref"] is False

"""Unit tests for `ci/push_pipeline_guard.py` and `./push` wiring (soldr#5415)."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import sys
from collections.abc import Mapping, Sequence
from pathlib import Path
from types import ModuleType

import pytest

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT / "ci") not in sys.path:
    sys.path.insert(0, str(ROOT / "ci"))

import pipeline_health as ph  # noqa: E402  # pylint: disable=wrong-import-position
import push_pipeline_guard as ppg  # noqa: E402  # pylint: disable=wrong-import-position

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position


def _load_push() -> ModuleType:
    loader = importlib.machinery.SourceFileLoader(
        "soldr_push_guard_test", str(ROOT / "push")
    )
    spec = importlib.util.spec_from_loader("soldr_push_guard_test", loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


def _runs_payload(
    run_id: int,
    conclusion: str,
    *,
    title: str = "CI",
    url: str = "",
) -> str:
    return json.dumps(
        {
            "workflow_runs": [
                {
                    "id": run_id,
                    "name": title,
                    "event": "push",
                    "head_branch": "main",
                    "head_sha": "b" * 40,
                    "status": "completed",
                    "conclusion": conclusion,
                    "display_title": title,
                    "html_url": url
                    or f"https://github.com/forge-ci/soldr/actions/runs/{run_id}",
                    "created_at": "2026-12-26T18:00:00Z",
                }
            ]
        }
    )


def _runner_for(main_conclusion: str, release_conclusion: str) -> ph.CommandRunner:
    def _run(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(
                0,
                _runs_payload(
                    101,
                    main_conclusion,
                    title="CI",
                    url="https://github.com/forge-ci/soldr/actions/runs/101",
                ),
                "",
            )
        if "auto-release.yml/runs" in joined:
            return ph.CommandOutput(
                0,
                _runs_payload(
                    202,
                    release_conclusion,
                    title="Release bbbb",
                    url="https://github.com/forge-ci/soldr/actions/runs/202",
                ),
                "",
            )
        return ph.CommandOutput(0, '{"workflow_runs": []}', "")

    return _run


def test_green_pipeline_allows_push() -> None:
    decision = ppg.evaluate_push_guard(
        branch="feat/my-feature",
        runner=_runner_for("success", "success"),
    )
    assert decision.outcome is ppg.GuardOutcome.ALLOW_GREEN
    assert decision.exit_code == 0
    assert decision.message == ""


def test_red_main_ci_blocks_with_exit_2() -> None:
    decision = ppg.evaluate_push_guard(
        branch="feat/my-feature",
        runner=_runner_for("failure", "success"),
    )
    assert decision.outcome is ppg.GuardOutcome.BLOCK_RED_PIPELINE
    assert decision.exit_code == 2
    assert "STOP-THE-LINE" in decision.message
    assert "https://github.com/forge-ci/soldr/actions/runs/101" in decision.message
    assert "ci/pipeline_health.py" in decision.message
    assert "--pipeline-fix" in decision.message


def test_red_auto_release_blocks_with_exit_2() -> None:
    decision = ppg.evaluate_push_guard(
        branch="feat/my-feature",
        runner=_runner_for("success", "failure"),
    )
    assert decision.outcome is ppg.GuardOutcome.BLOCK_RED_PIPELINE
    assert decision.exit_code == 2
    assert "https://github.com/forge-ci/soldr/actions/runs/202" in decision.message


def test_pipeline_fix_flag_overrides_red_pipeline() -> None:
    calls: list[list[str]] = []

    def _never_called(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        calls.append(list(args))
        return ph.CommandOutput(0, "{}", "")

    decision = ppg.evaluate_push_guard(
        pipeline_fix=True,
        branch="feat/my-feature",
        runner=_never_called,
    )
    assert decision.outcome is ppg.GuardOutcome.ALLOW_OVERRIDE
    assert decision.override is ppg.OverrideKind.PIPELINE_FIX_FLAG
    assert decision.exit_code == 0
    assert calls == []


def test_env_override_and_fix_branches_allow_red_pipeline() -> None:
    env_dec = ppg.evaluate_push_guard(
        allow_red_env=True,
        branch="feat/my-feature",
        runner=_runner_for("failure", "failure"),
    )
    assert env_dec.outcome is ppg.GuardOutcome.ALLOW_OVERRIDE
    assert env_dec.override is ppg.OverrideKind.ENV_OVERRIDE
    assert env_dec.exit_code == 0

    for branch in ("fix/ci-janitor", "fix/release-signing", "fix/pipeline-flake"):
        dec = ppg.evaluate_push_guard(
            branch=branch,
            runner=_runner_for("failure", "failure"),
        )
        assert dec.outcome is ppg.GuardOutcome.ALLOW_OVERRIDE
        assert dec.override is ppg.OverrideKind.FIX_BRANCH
        assert dec.exit_code == 0


@pytest.mark.parametrize(
    ("argv", "remote_gate"),
    [
        (["--dry-run"], False),
        (["--prove-only"], False),
        (["--help"], False),
        ([], True),
    ],
)
def test_skip_flags_and_remote_gate_bypass_probe(
    argv: list[str], remote_gate: bool
) -> None:
    calls: list[list[str]] = []

    def _never(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        calls.append(list(args))
        return ph.CommandOutput(0, "{}", "")

    decision = ppg.evaluate_push_guard(
        argv=argv,
        remote_gate_active=remote_gate,
        branch="feat/my-feature",
        runner=_never,
    )
    assert decision.outcome is ppg.GuardOutcome.SKIPPED
    assert decision.exit_code == 0
    assert calls == []


def test_timeout_fails_open_with_warning(
    capsys: pytest.CaptureFixture[str],
) -> None:
    def _timeout(_args: Sequence[str], _timeout_s: float) -> ph.CommandOutput:
        return ph.CommandOutput(124, "", "command timed out after 5.0s")

    decision = ppg.evaluate_push_guard(branch="feat/x", runner=_timeout)
    assert decision.outcome is ppg.GuardOutcome.ALLOW_FAIL_OPEN
    assert decision.verdict is ph.PipelineVerdict.DEGRADED
    assert decision.exit_code == 0
    assert "DEGRADED, not green" in decision.message
    assert decision.next_action is ph.NextAction.VERIFY_UNAVAILABLE_EVIDENCE
    assert "ci/pipeline_health.py" in decision.remediation

    code = ppg.main(["--branch", "feat/x"], runner=_timeout, env=_env.child_env({}))
    assert code == 0
    err = capsys.readouterr().err
    assert "warning" in err
    assert "fail-open" in err
    assert "DEGRADED, not green" in err
    assert "ci/pipeline_health.py" in err


def _runs_payload_status(
    run_id: int,
    *,
    status: str,
    conclusion: str,
    title: str = "CI",
    url: str = "",
) -> str:
    return json.dumps(
        {
            "workflow_runs": [
                {
                    "id": run_id,
                    "name": title,
                    "event": "push",
                    "head_branch": "main",
                    "head_sha": "b" * 40,
                    "status": status,
                    "conclusion": conclusion,
                    "display_title": title,
                    "html_url": url
                    or f"https://github.com/forge-ci/soldr/actions/runs/{run_id}",
                    "created_at": "2026-12-26T18:00:00Z",
                }
            ]
        }
    )


def test_load_guard_env_parses_boundary_once() -> None:
    default_cfg = ppg.load_guard_env({})
    assert default_cfg == ppg.GuardEnvConfig(
        allow_red_main=False, remote_gate_active=False
    )
    enabled_cfg = ppg.load_guard_env(
        {"SOLDR_PUSH_ALLOW_RED_MAIN": "yes", "SOLDR_REMOTE_GATE": "1"}
    )
    assert enabled_cfg == ppg.GuardEnvConfig(
        allow_red_main=True, remote_gate_active=True
    )


def test_red_main_plus_release_timeout_still_blocks_and_preserves_url(
    capsys: pytest.CaptureFixture[str],
) -> None:
    def _runner(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(
                0,
                _runs_payload(
                    501,
                    "failure",
                    title="CI",
                    url="https://github.com/forge-ci/soldr/actions/runs/501",
                ),
                "",
            )
        return ph.CommandOutput(124, "", "command timed out after 5.0s")

    decision = ppg.evaluate_push_guard(branch="feat/my-feature", runner=_runner)
    assert decision.outcome is ppg.GuardOutcome.BLOCK_RED_PIPELINE
    assert decision.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    assert decision.exit_code == 2
    assert decision.failing_urls == (
        "https://github.com/forge-ci/soldr/actions/runs/501",
    )
    assert decision.next_action is ph.NextAction.TRIAGE_RED_PIPELINE
    assert "https://github.com/forge-ci/soldr/actions/runs/501" in decision.remediation

    code = ppg.main(
        ["--branch", "feat/my-feature"], runner=_runner, env=_env.child_env({})
    )
    assert code == 2
    err = capsys.readouterr().err
    assert "STOP-THE-LINE" in err
    assert "https://github.com/forge-ci/soldr/actions/runs/501" in err
    assert "timed out" in err
    assert "ci/pipeline_health.py" in err
    assert "--pipeline-fix" in err


def test_red_release_plus_main_timeout_still_blocks_and_preserves_url() -> None:
    def _runner(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(124, "", "command timed out after 5.0s")
        return ph.CommandOutput(
            0,
            _runs_payload(
                502,
                "failure",
                title="Release bbbb",
                url="https://github.com/forge-ci/soldr/actions/runs/502",
            ),
            "",
        )

    decision = ppg.evaluate_push_guard(branch="feat/my-feature", runner=_runner)
    assert decision.outcome is ppg.GuardOutcome.BLOCK_RED_PIPELINE
    assert decision.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    assert decision.exit_code == 2
    assert decision.failing_urls == (
        "https://github.com/forge-ci/soldr/actions/runs/502",
    )
    assert "https://github.com/forge-ci/soldr/actions/runs/502" in decision.message


def test_malformed_json_warns_fail_open_degraded_never_green(
    capsys: pytest.CaptureFixture[str],
) -> None:
    def _runner(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(0, "{broken json", "")
        return ph.CommandOutput(0, _runs_payload(202, "success", title="Release"), "")

    decision = ppg.evaluate_push_guard(branch="feat/my-feature", runner=_runner)
    assert decision.outcome is ppg.GuardOutcome.ALLOW_FAIL_OPEN
    assert decision.verdict is ph.PipelineVerdict.DEGRADED
    assert decision.exit_code == 0
    assert "DEGRADED, not green" in decision.message
    assert "malformed" in decision.message
    assert decision.next_action is ph.NextAction.VERIFY_UNAVAILABLE_EVIDENCE
    assert "ci/pipeline_health.py" in decision.remediation

    code = ppg.main(
        ["--branch", "feat/my-feature"], runner=_runner, env=_env.child_env({})
    )
    assert code == 0
    err = capsys.readouterr().err
    assert "warning" in err
    assert "fail-open" in err
    assert "DEGRADED, not green" in err


def test_only_active_main_runs_warns_degraded_never_green(
    capsys: pytest.CaptureFixture[str],
) -> None:
    def _runner(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(
                0,
                _runs_payload_status(601, status="in_progress", conclusion=""),
                "",
            )
        return ph.CommandOutput(0, _runs_payload(602, "success", title="Release"), "")

    decision = ppg.evaluate_push_guard(branch="feat/my-feature", runner=_runner)
    assert decision.outcome is ppg.GuardOutcome.ALLOW_DEGRADED
    assert decision.verdict is ph.PipelineVerdict.DEGRADED
    assert decision.exit_code == 0
    assert "DEGRADED, not green" in decision.message
    assert "pending" in decision.message
    assert "in_progress" in decision.message
    assert decision.next_action is ph.NextAction.WAIT_OR_VERIFY_PENDING
    assert "ci/pipeline_health.py" in decision.remediation

    code = ppg.main(
        ["--branch", "feat/my-feature"], runner=_runner, env=_env.child_env({})
    )
    assert code == 0
    err = capsys.readouterr().err
    assert "DEGRADED, not green" in err
    assert "pending" in err
    assert "ci/pipeline_health.py" in err


def test_only_dry_run_releases_warns_degraded_never_green(
    capsys: pytest.CaptureFixture[str],
) -> None:
    def _runner(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(0, _runs_payload(701, "success", title="CI"), "")
        return ph.CommandOutput(
            0,
            _runs_payload(702, "success", title="Release dry run deadbeef"),
            "",
        )

    decision = ppg.evaluate_push_guard(branch="feat/my-feature", runner=_runner)
    assert decision.outcome is ppg.GuardOutcome.ALLOW_DEGRADED
    assert decision.verdict is ph.PipelineVerdict.DEGRADED
    assert decision.exit_code == 0
    assert "DEGRADED, not green" in decision.message
    assert "dry-run" in decision.message
    assert decision.next_action is ph.NextAction.VERIFY_MISSING_APPLICABLE_RUN
    assert "ci/pipeline_health.py" in decision.remediation

    code = ppg.main(
        ["--branch", "feat/my-feature"], runner=_runner, env=_env.child_env({})
    )
    assert code == 0
    err = capsys.readouterr().err
    assert "DEGRADED, not green" in err
    assert "dry-run" in err


def test_push_consumer_blocks_red_main_plus_release_timeout_and_warns_on_degraded(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    push = _load_push()
    repo_root = tmp_path / "soldr"
    repo_root.mkdir()
    (repo_root / "ci.toml").write_text(
        'schema = 3\nlinter = "forge-ci/ci.yml@4b7318325743973337eef638a954287c232c246e"\n',
        encoding="utf-8",
    )

    def _red_main_timeout_release(
        args: Sequence[str], _timeout: float
    ) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(
                0,
                _runs_payload(
                    901,
                    "failure",
                    url="https://github.com/forge-ci/soldr/actions/runs/901",
                ),
                "",
            )
        return ph.CommandOutput(124, "", "command timed out after 5.0s")

    execed: list[list[str]] = []

    def _fake_exec(cmd: list[str], _child_env: Mapping[str, str]) -> int:
        execed.append(cmd)
        return 0

    blocked_code = push.main(
        ["--no-pr"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda _cmd: 0,
        exec_prooft=_fake_exec,
        pipeline_guard=lambda raw_argv, root, environ: ppg.main(
            [
                "--repo-root",
                str(root),
                "--branch",
                "feat/my-feature",
                *(["--pipeline-fix"] if "--pipeline-fix" in raw_argv else []),
            ],
            runner=_red_main_timeout_release,
            env=_env.child_env(environ),
        ),
    )
    assert blocked_code == 2
    assert execed == []
    red_err = capsys.readouterr().err
    assert "STOP-THE-LINE" in red_err
    assert "https://github.com/forge-ci/soldr/actions/runs/901" in red_err
    assert "timed out" in red_err

    def _dry_run_only(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(0, _runs_payload(902, "success"), "")
        return ph.CommandOutput(
            0, _runs_payload(903, "success", title="Release dry run abcdef"), ""
        )

    degraded_code = push.main(
        ["--no-pr"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda _cmd: 0,
        exec_prooft=_fake_exec,
        pipeline_guard=lambda raw_argv, root, environ: ppg.main(
            ["--repo-root", str(root), "--branch", "feat/my-feature"],
            runner=_dry_run_only,
            env=_env.child_env(environ),
        ),
    )
    assert degraded_code == 0
    assert len(execed) == 1
    degraded_err = capsys.readouterr().err
    assert "DEGRADED, not green" in degraded_err
    assert "dry-run" in degraded_err


def test_push_strips_pipeline_fix_and_aborts_when_guard_blocks(
    tmp_path: Path,
) -> None:
    push = _load_push()
    repo_root = tmp_path / "soldr"
    repo_root.mkdir()
    (repo_root / "ci.toml").write_text(
        'schema = 3\nlinter = "forge-ci/ci.yml@4b7318325743973337eef638a954287c232c246e"\n',
        encoding="utf-8",
    )

    execed: list[list[str]] = []

    def _fake_exec(cmd: list[str], _child_env: Mapping[str, str]) -> int:
        execed.append(cmd)
        return 0

    # Guard returns exit 2 -> push aborts before remote offload or prooft handoff.
    blocked_code = push.main(
        ["--no-pr"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda _cmd: 0,
        exec_prooft=_fake_exec,
        pipeline_guard=lambda _argv, _root, _environ: 2,
    )
    assert blocked_code == 2
    assert execed == []

    # Guard allows with --pipeline-fix -> flag is stripped before prooft handoff.
    allowed_code = push.main(
        ["--pipeline-fix", "--no-pr"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda _cmd: 0,
        exec_prooft=_fake_exec,
        pipeline_guard=lambda argv, _root, _environ: (
            0 if "--pipeline-fix" in argv else 2
        ),
    )
    assert allowed_code == 0
    assert len(execed) == 1
    assert "--pipeline-fix" not in execed[0]
    assert "--no-pr" in execed[0]

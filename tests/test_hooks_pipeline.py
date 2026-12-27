"""Unit tests for `.claude/hooks/tool_guard.py` admin-merge guard & `pipeline_banner.py` (soldr#5416)."""

from __future__ import annotations

import json
import sys
from collections.abc import Sequence
from pathlib import Path

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
for _entry in (ROOT / "ci", ROOT / ".claude" / "hooks"):
    if str(_entry) not in sys.path:
        sys.path.insert(0, str(_entry))

import pipeline_health as ph  # noqa: E402  # pylint: disable=wrong-import-position


def _guard():
    return load_script_module(
        ROOT / ".claude" / "hooks" / "tool_guard.py", "tool_guard_pipeline_test"
    )


def _banner():
    return load_script_module(
        ROOT / ".claude" / "hooks" / "pipeline_banner.py", "pipeline_banner_test"
    )


@pytest.mark.parametrize(
    "command",
    [
        "gh pr merge 123 --admin",
        "gh pr merge --admin 123 --squash --delete-branch",
        "gh pr merge --squash --admin --delete-branch",
        "gh pr merge 123 --squash --admin=true",
        "gh --repo forge-ci/soldr pr merge 123 --admin",
        "gh -R forge-ci/soldr pr merge --admin 123",
        "git status && gh pr merge 123 --admin",
        "FOO=bar gh pr merge 123 --admin",
        "SOLDR_ALLOW_ADMIN_MERGE=0 gh pr merge 123 --admin",
        "SOLDR_ALLOW_ADMIN_MERGE=false gh pr merge 123 --admin",
    ],
)
def test_tool_guard_blocks_gh_pr_merge_admin_in_all_orderings(
    command: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv("SOLDR_ALLOW_ADMIN_MERGE", raising=False)
    result = _guard().check_command(command)
    assert result is not None, f"expected deny for {command!r}"
    tool, reason = result
    assert tool == "gh pr merge --admin"
    assert "SOLDR_ALLOW_ADMIN_MERGE=1" in reason


def test_tool_guard_allows_normal_merge_and_explicit_break_glass(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv("SOLDR_ALLOW_ADMIN_MERGE", raising=False)
    guard = _guard()
    assert (
        guard.check_command("gh pr merge 123 --auto --squash --delete-branch") is None
    )
    assert guard.check_command("gh pr merge 123 --admin=false --squash") is None
    assert (
        guard.check_command(
            "SOLDR_ALLOW_ADMIN_MERGE=1 gh pr merge 123 --admin --squash"
        )
        is None
    )

    monkeypatch.setenv("SOLDR_ALLOW_ADMIN_MERGE", "1")
    assert guard.check_command("gh pr merge 123 --admin --squash") is None


def test_tool_guard_blocks_pr_ready_and_auto_merge_when_red_cache_is_fresh(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv("SOLDR_PUSH_ALLOW_RED_MAIN", raising=False)
    guard = _guard()
    banner = _banner()
    cache = tmp_path / "status.json"
    banner.write_cache(
        cache,
        banner.BannerCacheRecord(
            repo="forge-ci/soldr",
            verdict=ph.PipelineVerdict.RED_STOP_THE_LINE,
            summary="main CI run #101 is red",
            failing_urls=("https://github.com/forge-ci/soldr/actions/runs/101",),
            checked_at_epoch=1000.0,
        ),
    )

    # Fresh cache (age 60s <= 300s) blocks ready and auto-merge.
    ready_res = guard.check_command(
        "gh pr ready 5420", pipeline_cache_path=cache, now_epoch=1060.0
    )
    assert ready_res is not None
    assert ready_res[0] == "gh pr ready"
    assert "STOP-THE-LINE" in ready_res[1]

    auto_res = guard.check_command(
        "gh pr merge 5420 --auto --squash",
        pipeline_cache_path=cache,
        now_epoch=1060.0,
    )
    assert auto_res is not None
    assert auto_res[0] == "gh pr merge --auto"

    # Inline override allows pipeline-fix PRs.
    assert (
        guard.check_command(
            "SOLDR_PUSH_ALLOW_RED_MAIN=1 gh pr ready 5420",
            pipeline_cache_path=cache,
            now_epoch=1060.0,
        )
        is None
    )

    # Stale cache (age 400s > 300s) fails open.
    assert (
        guard.check_command(
            "gh pr ready 5420", pipeline_cache_path=cache, now_epoch=1400.0
        )
        is None
    )


def _runs_json(run_id: int, conclusion: str, title: str) -> str:
    return json.dumps(
        {
            "workflow_runs": [
                {
                    "id": run_id,
                    "name": title,
                    "event": "push",
                    "head_branch": "main",
                    "head_sha": "c" * 40,
                    "status": "completed",
                    "conclusion": conclusion,
                    "display_title": title,
                    "html_url": f"https://github.com/forge-ci/soldr/actions/runs/{run_id}",
                    "created_at": "2026-12-26T18:00:00Z",
                }
            ]
        }
    )


def test_pipeline_banner_renders_green_and_uses_5_min_cache(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    banner = _banner()
    calls: list[list[str]] = []

    def _runner(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        calls.append(list(args))
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(0, _runs_json(10, "success", "CI"), "")
        return ph.CommandOutput(0, _runs_json(20, "success", "Release cccc"), "")

    cache = tmp_path / "status.json"
    rc1 = banner.main([], runner=_runner, epoch_clock=lambda: 2000.0, cache_path=cache)
    out1 = capsys.readouterr().out
    assert rc1 == 0
    assert "PIPELINE STATUS: GREEN" in out1
    assert len(calls) == 2

    # Second call within 300s must serve from cache without invoking gh.
    rc2 = banner.main([], runner=_runner, epoch_clock=lambda: 2100.0, cache_path=cache)
    out2 = capsys.readouterr().out
    assert rc2 == 0
    assert "PIPELINE STATUS: GREEN" in out2
    assert len(calls) == 2


def test_pipeline_banner_renders_red_stop_the_line(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    banner = _banner()

    def _runner(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(0, _runs_json(77, "failure", "CI"), "")
        return ph.CommandOutput(0, _runs_json(88, "success", "Release cccc"), "")

    cache = tmp_path / "status.json"
    rc = banner.main([], runner=_runner, epoch_clock=lambda: 3000.0, cache_path=cache)
    out = capsys.readouterr().out
    assert rc == 0
    assert "PIPELINE ALERT [STOP-THE-LINE]" in out
    assert "https://github.com/forge-ci/soldr/actions/runs/77" in out
    assert "soldr-pipeline-triage" in out


def test_pipeline_banner_preserves_red_main_when_release_times_out(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    banner = _banner()

    def _runner(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        if "ci.yml/runs" in joined:
            return ph.CommandOutput(0, _runs_json(177, "failure", "CI"), "")
        return ph.CommandOutput(124, "", "command timed out after 3.0s")

    cache = tmp_path / "status.json"
    rc = banner.main([], runner=_runner, epoch_clock=lambda: 3500.0, cache_path=cache)
    out = capsys.readouterr().out
    assert rc == 0
    assert "PIPELINE ALERT [STOP-THE-LINE]" in out
    assert "https://github.com/forge-ci/soldr/actions/runs/177" in out
    assert cache.exists()


def test_pipeline_banner_fails_open_silently_on_timeout(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    banner = _banner()

    def _timeout(_args: Sequence[str], _timeout_s: float) -> ph.CommandOutput:
        return ph.CommandOutput(124, "", "command timed out after 3.0s")

    cache = tmp_path / "status.json"
    rc = banner.main([], runner=_timeout, epoch_clock=lambda: 4000.0, cache_path=cache)
    captured = capsys.readouterr()
    assert rc == 0
    assert captured.out == ""
    assert captured.err == ""
    assert not cache.exists()


def test_claude_and_codex_hooks_wire_session_start_pipeline_banner() -> None:
    claude = json.loads(
        (ROOT / ".claude" / "settings.json").read_text(encoding="utf-8")
    )
    codex = json.loads((ROOT / ".codex" / "hooks.json").read_text(encoding="utf-8"))
    assert "pipeline_banner.py" in json.dumps(claude["hooks"]["SessionStart"])
    assert "pipeline_banner.py" in json.dumps(codex["hooks"]["SessionStart"])

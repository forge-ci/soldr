"""soldr#3047 owner policy: cache size is advisory, warn-only.

Over budget means prune to budget (bounded per run), warn, exit 0. No size,
ownership or manifest condition exits non-zero.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from pathlib import Path
from unittest.mock import AsyncMock

import pytest
from test_cache_budget import (
    aged,
    budget_with,
    entry,
    family,
    guard,
    run_mode,
    write_listing,
    write_manifest,
)

from soldr import _env


@pytest.fixture(autouse=True)
def _isolate_runner_env(monkeypatch: pytest.MonkeyPatch) -> None:
    """Keep hosted-budget advisory tests deterministic on Forge Dell runners."""
    for key in _env.snapshot():
        if key.startswith("FORGE_") or key in {
            "RUNNER_ENVIRONMENT",
            "RUNNER_NAME",
            "RUNNER_LABELS",
            "OBS_RUNNER_STATE",
        }:
            monkeypatch.delenv(key, raising=False)


def fake_live_gh(listing: list[dict], calls: list[list[str]]):
    def fake(args: list[str]) -> str:
        calls.append(args)
        if args[:2] == ["cache", "list"]:
            return json.dumps(listing)
        if args[:2] == ["cache", "delete"]:
            return ""
        raise guard.subprocess.CalledProcessError(1, ["gh", *args], "not faked")

    return fake


@dataclass(frozen=True)
class LiveFixture:
    manifest: Path
    listing: list[dict]


def lru_over_budget(tmp_path: Path) -> LiveFixture:
    spec = {**family("zu-", 100), "evict": "lru"}
    manifest = write_manifest(tmp_path, budget_with(fam=spec))
    listing = [
        {**aged("zu-old", 60, created="2026-01-01T00:00:00Z"), "id": 1},
        {**aged("zu-mid", 60, created="2026-01-02T00:00:00Z"), "id": 2},
        {**aged("zu-new", 30, created="2026-01-03T00:00:00Z"), "id": 3},
    ]
    return LiveFixture(manifest, listing)


@pytest.mark.parametrize("event", ["push", "schedule", "workflow_dispatch", ""])
def test_over_budget_on_main_prunes_to_budget_warns_and_exits_zero(
    tmp_path, monkeypatch, capsys, event
) -> None:
    summary = tmp_path / "summary.md"
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    fixture = lru_over_budget(tmp_path)
    manifest, listing = fixture.manifest, fixture.listing
    calls: list[list[str]] = []
    monkeypatch.setattr(
        guard, "run_gh", AsyncMock(side_effect=fake_live_gh(listing, calls))
    )
    code = guard.main(
        [
            "--manifest",
            str(manifest),
            "--require-live",
            "--prune-over-budget",
            "--event-name",
            event,
            "--ref",
            "refs/heads/main",
        ]
    )
    out = capsys.readouterr().out
    assert code == 0, out
    deletes = [c[2] for c in calls if c[:2] == ["cache", "delete"]]
    assert deletes == ["1"], out  # oldest only: 90 bytes left fits 100
    assert "::warning title=Actions cache budget::" in out
    assert "pruned 1" in summary.read_text(encoding="utf-8")


def test_prune_over_budget_is_bounded_per_run(tmp_path, monkeypatch, capsys) -> None:
    spec = {**family("zu-", 10), "evict": "lru"}
    manifest = write_manifest(tmp_path, budget_with(fam=spec))
    listing = [
        {**aged(f"zu-{i}", 10, created=f"2026-01-0{i}T00:00:00Z"), "id": i}
        for i in range(1, 6)
    ]
    calls: list[list[str]] = []
    monkeypatch.setattr(
        guard, "run_gh", AsyncMock(side_effect=fake_live_gh(listing, calls))
    )
    code = guard.main(
        ["--manifest", str(manifest), "--prune-over-budget", "--max-deletes", "2"]
    )
    out = capsys.readouterr().out
    assert code == 0, out
    assert [c[2] for c in calls if c[:2] == ["cache", "delete"]] == ["1", "2"]
    assert "still over budget" in out


def test_read_only_mode_warns_and_never_deletes(tmp_path, monkeypatch, capsys) -> None:
    fixture = lru_over_budget(tmp_path)
    manifest, listing = fixture.manifest, fixture.listing
    calls: list[list[str]] = []
    monkeypatch.setattr(
        guard, "run_gh", AsyncMock(side_effect=fake_live_gh(listing, calls))
    )
    code = guard.main(
        [
            "--manifest",
            str(manifest),
            "--event-name",
            "pull_request",
            "--ref",
            "refs/pull/7/merge",
        ]
    )
    out = capsys.readouterr().out
    assert code == 0, out
    assert not [c for c in calls if c[:2] == ["cache", "delete"]]
    assert "::warning" in out


def test_no_size_or_ownership_condition_exits_nonzero(tmp_path) -> None:
    manifest = write_manifest(
        tmp_path,
        {
            "total_max_bytes": 10,
            "fail_total_bytes": 10,
            "families": {"f": family("a-", 5)},
        },
    )
    listing = write_listing(
        tmp_path,
        [entry("a-1", 50), entry("unowned-x", 50, ref="refs/pull/7/merge")],
    )
    for extra in ([], ["--event-name", "pull_request", "--ref", "refs/pull/7/merge"]):
        assert run_mode(manifest, listing, *extra) == 0


def test_an_uncomposable_manifest_warns_and_exits_zero(tmp_path, capsys) -> None:
    manifest = tmp_path / "cache-ownership.json"
    manifest.write_text("{not json", encoding="utf-8")
    listing = write_listing(tmp_path, [entry("a-1", 1)])
    assert run_mode(manifest, listing) == 0
    assert "::warning" in capsys.readouterr().out

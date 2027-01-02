"""soldr#4632: the soldr-on-soldr sibling benchmark reports and gates hit rates."""

from __future__ import annotations

import os
import sys
from pathlib import Path
from typing import Any

import pytest
from conftest import load_script_module

from soldr import _env
from soldr._env import EnvKey
from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
bench = load_script_module(REPO_ROOT / "bench" / "parent_cache_bench.py")
hit_counts = load_script_module(REPO_ROOT / "bench" / "hit_counts.py")


def _result(hits: int | None, missed: list[str]) -> Any:
    counts = hit_counts.SampleCounts(
        hits,
        None if hits is None else len(missed),
        tuple(hit_counts.MissCount(name, 1) for name in missed),
    )
    return bench.BuildResult(label="B", seconds=5.6, counts=counts)


def _floors(*specs: str) -> Any:
    return bench.parse_hit_floors(list(specs))


def test_parse_hit_floors() -> None:
    floors = bench.parse_hit_floors(["in-tree=0.95", "external=0", "in-tree=0.9"])
    assert [(f.layout, f.fraction) for f in floors] == [
        ("external", 0.0),
        ("in-tree", 0.9),
    ]
    for bad in ("in-tree", "outside=0.5", "in-tree=1.5"):
        with pytest.raises(ValueError):
            bench.parse_hit_floors([bad])


def test_hit_rate() -> None:
    assert bench.BuildResult("B", 1.0, None).hit_rate is None
    assert _result(None, []).hit_rate is None
    assert _result(3, ["a"]).hit_rate == pytest.approx(0.75)


def test_floor_passes_and_fails_naming_missed_crates() -> None:
    siblings = {
        "in-tree": _result(833, []),
        "external": _result(800, ["serde_core", "serde", "soldr_cli"]),
    }
    assert bench.check_hit_floors(siblings, _floors("in-tree=0.95")) == []
    errors = bench.check_hit_floors(siblings, _floors("in-tree=0.95", "external=0.999"))
    assert len(errors) == 1
    assert errors[0].startswith("external: hit rate 99.6% (800 HIT, 3 MISS)")
    assert "serde_core, serde, soldr_cli" in errors[0]


def test_floor_without_a_summary_or_layout_fails() -> None:
    errors = bench.check_hit_floors(
        {"in-tree": _result(None, [])}, _floors("in-tree=0.5")
    )
    assert errors and "no `soldr: cache" in errors[0]
    errors = bench.check_hit_floors({}, _floors("external=0.5"))
    assert errors == ["external: hit floor set but the layout was not built"]


def test_sibling_json_shape() -> None:
    row = bench.sibling_json("external", _result(31, ["serde"]))
    assert row == {
        "layout": "external",
        "wall_seconds": 5.6,
        "hits": 31,
        "misses": 1,
        "missed_crates": ["serde"],
        "hit_rate": pytest.approx(31 / 32),
    }


def test_external_layout_sets_an_outside_target_dir(tmp_path: Path) -> None:
    external = bench._sibling_target_dir("external", tmp_path)
    assert external == str(tmp_path / "target-b-external")
    # None removes an inherited CARGO_TARGET_DIR so B uses <worktree>/target.
    assert bench._sibling_target_dir("in-tree", tmp_path) is None


RUNNER_CACHE_VARS = {
    EnvKey.ZCCACHE_CACHE_DIR: "/opt/forge-cache/zccache",
    EnvKey.SOLDR_CACHE_DIR: "/opt/forge-cache/soldr",
    EnvKey.SOLDR_FORGE_NODE_CACHE_DIR: "/opt/forge-cache/zccache",
    EnvKey.FORGE_NODE_CACHE: "1",
    EnvKey.ZCCACHE_SHARED_DIR: "/opt/forge-cache/zccache-shared",
}


def _run_bench(tmp_path: Path, fake_soldr: str, *args: str) -> Any:
    """Run the real script on a small git repo with a fake ``soldr``."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    fake = bin_dir / "soldr"
    fake.write_text("#!/usr/bin/env bash\n" + fake_soldr, encoding="utf-8")
    fake.chmod(0o755)
    repo = tmp_path / "repo"
    repo.mkdir()
    env = _env.child_env(
        values={
            **RUNNER_CACHE_VARS,
            EnvKey.HOME: str(tmp_path / "home"),
            EnvKey.PATH: f"{bin_dir}{os.pathsep}{_env.require(EnvKey.PATH)}",
        },
        remove=[EnvKey.GITHUB_OUTPUT, EnvKey.GITHUB_STEP_SUMMARY],
    )
    identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"]
    for git_args in (
        ["init", "-q"],
        [*identity, "commit", "-q", "--allow-empty", "-m", "init"],
    ):
        run_captured(["git", *git_args], cwd=repo, env=env, check=True)
    # One pipe for both streams, as in the Actions log.
    script = REPO_ROOT / "bench" / "parent_cache_bench.py"
    return run_captured(
        ["bash", "-c", 'exec "$@" 2>&1', "_", sys.executable, str(script), *args],
        cwd=repo,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )


posix_only = pytest.mark.skipif(sys.platform == "win32", reason="needs a POSIX bash")


@posix_only
def test_figures_precede_the_failed_gate(tmp_path: Path) -> None:
    result = _run_bench(
        tmp_path,
        "echo 'soldr: cache 1 HIT, 3 MISS (25% hit rate, saved 0.0s)'\n",
        "--threshold",
        "1000",
    )
    assert result.returncode == 1, result.stdout
    figures = result.stdout.index("Speedup ratio (C / B):")
    assert figures < result.stdout.index("FAIL: parent-cache speedup"), result.stdout


@posix_only
def test_nightly_shape_prints_its_speedup_before_the_hit_floor_fails(
    tmp_path: Path,
) -> None:
    result = _run_bench(
        tmp_path,
        "echo 'soldr: cache 1 HIT, 3 MISS (25% hit rate, saved 0.0s)'\n",
        "--no-control",
        "--hit-floor",
        "in-tree=0.95",
    )
    assert result.returncode == 1, result.stdout
    failure = result.stdout.index("FAIL: in-tree: hit rate 25.0%")
    assert result.stdout.index("Speedup over cold (A / B, in-tree):") < failure
    assert result.stdout.index("1 / 3") < failure


@posix_only
def test_figures_survive_a_failed_stage(tmp_path: Path) -> None:
    # A and B build; the control stage (remap off) fails.
    result = _run_bench(
        tmp_path,
        "echo 'soldr: cache 1 HIT, 3 MISS (25% hit rate, saved 0.0s)'\n"
        '[[ "${SOLDR_PATH_REMAP:-}" == off ]] && exit 7\nexit 0\n',
    )
    assert result.returncode == 1, result.stdout
    assert "| A: worktree A populate (cold)" in result.stdout, result.stdout
    assert "| B: sibling worktree, in-tree target dir" in result.stdout
    assert result.stdout.index("| A: worktree A") < result.stdout.index(
        "command failed (rc=7)"
    )


@posix_only
def test_builds_never_see_the_runner_cache(tmp_path: Path) -> None:
    names = " ".join(key.value for key in RUNNER_CACHE_VARS)
    result = _run_bench(
        tmp_path,
        f'for name in {names}; do echo "saw $name=${{!name-}}"; done\n',
        "--no-control",
    )
    assert "saw SOLDR_CACHE_DIR=" in result.stdout, result.stdout
    assert "/opt/forge-cache" not in result.stdout, result.stdout


def test_the_nightly_schedule_picks_its_own_shape() -> None:
    args = bench.parse_args(
        ["--schedule", "0 9 * * *", "--layouts", "in-tree", "--skip-control", ""]
    )
    assert (args.layouts, args.hit_floor, args.no_control) == (
        "in-tree,external",
        ["in-tree=0.95"],
        True,
    )


@pytest.mark.parametrize(("raw", "skipped"), [("true", True), ("false", False)])
def test_a_dispatch_keeps_its_inputs(raw: str, skipped: bool) -> None:
    args = bench.parse_args(
        [
            "--schedule=",
            "--layouts=external",
            "--hit-floors=external=0.5",
            f"--skip-control={raw}",
        ]
    )
    assert (args.layouts, args.hit_floor, args.no_control) == (
        "external",
        ["external=0.5"],
        skipped,
    )

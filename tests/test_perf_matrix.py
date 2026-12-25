import os
import shutil
import sys
from pathlib import Path

import pytest

from soldr import _env
from soldr._env import EnvKey
from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
SCENARIOS = sorted((REPO_ROOT / "perf" / "scenarios").glob("*/run.sh"))

# What a Forge runner exports, plus the other variables that select a store.
RUNNER_CACHE_VARS = {
    "ZCCACHE_CACHE_DIR": "/opt/forge-cache/zccache",
    "SOLDR_CACHE_DIR": "/opt/forge-cache/soldr",
    "SOLDR_FORGE_NODE_CACHE_DIR": "/opt/forge-cache/zccache",
    "FORGE_NODE_CACHE": "1",
    "ZCCACHE_SHARED_DIR": "/opt/forge-cache/zccache-shared",
    "ZCCACHE_SESSION_ID": "runner-session",
    "SOLDR_ZCCACHE_PRIVATE": "1",
}


def test_routine_main_push_does_not_launch_expensive_perf_workflows() -> None:
    matrix = (REPO_ROOT / ".github" / "workflows" / "perf-matrix.yml").read_text()
    stats = (REPO_ROOT / ".github" / "workflows" / "benchmark-stats.yml").read_text()
    matrix_push = matrix.split("  push:\n", 1)[1].split("  schedule:\n", 1)[0]
    assert "      - main\n" not in matrix_push
    assert "  schedule:\n" in matrix
    assert "  push:\n" not in stats.split("  schedule:\n", 1)[0]
    assert "  schedule:\n" in stats


def test_perf_matrix_fails_zero_hit_miss_stats() -> None:
    workflow = (REPO_ROOT / ".github" / "workflows" / "perf-matrix.yml").read_text()

    assert "hits_key_for()" in workflow
    assert "misses_key_for()" in workflow
    assert "hits + misses <= 0" in workflow
    assert "BAD-STATS" in workflow
    assert "zccache stats were not captured" in workflow


def test_perf_matrix_keeps_only_exact_source_binary_cache() -> None:
    workflow = (REPO_ROOT / ".github" / "workflows" / "perf-matrix.yml").read_text()

    restore = workflow.index(
        "uses: actions/cache/restore@", workflow.index("Restore cached soldr binary")
    )
    build = workflow.index("Build soldr (release)")
    save = workflow.index("Save cached soldr binary")
    assert restore < build < save
    assert (
        "uses: actions/cache/save@"
        in workflow[save : workflow.index("Stage binary", save)]
    )
    expected_inputs = "'crates/**', 'Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', '.cargo/config.toml'"
    assert workflow.count(expected_inputs) == 2
    assert "Swatinem/rust-cache" not in workflow
    assert "perf-registry-soldr-" not in workflow
    assert "v0-rust-perf-build-soldr-" not in workflow
    assert "Restore cargo intermediates" not in workflow


def test_perf_scenarios_read_stats_from_cache_report() -> None:
    for rel in [
        "perf/scenarios/cold-tar-untar-warm/run.sh",
        "perf/scenarios/worktree-share/run.sh",
        "perf/scenarios/touch-no-change/run.sh",
    ]:
        script = (REPO_ROOT / rel).read_text()
        assert "measure::write_cache_report" in script
        assert "measure::cache_report_stat" in script
        assert "measure::session_end_json" not in script


@pytest.mark.skipif(
    shutil.which("bash") is None or sys.platform == "win32",
    reason="needs a POSIX bash",
)
@pytest.mark.parametrize("script", SCENARIOS, ids=lambda path: path.parent.name)
def test_scenarios_never_expose_the_runner_cache_to_soldr(
    script: Path, tmp_path: Path
) -> None:
    """soldr#5220: a "cold" build must not reach the runner's warm store."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    log = tmp_path / "calls.log"
    names = " ".join(RUNNER_CACHE_VARS)
    # Record what each invocation inherits; fail the first build so the
    # scenario stops there instead of measuring a fake.
    fake = bin_dir / "soldr"
    fake.write_text(
        "#!/usr/bin/env bash\n"
        f'for name in {names}; do echo "$1 $2 $name=${{!name-}}" >> "{log}"; done\n'
        '[[ "$1 $2" == "cargo build" ]] && exit 42\n'
        'echo \'{"packages":[],"workspace_members":[],"resolve":{"root":"x"}}\'\n',
        encoding="utf-8",
    )
    fake.chmod(0o755)
    fixture = tmp_path / "work" / "fixture"
    fixture.mkdir(parents=True)
    (fixture / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")

    env = _env.snapshot()
    env.update(RUNNER_CACHE_VARS)
    env["PATH"] = f"{bin_dir}{os.pathsep}{_env.require(EnvKey.PATH)}"
    result = run_captured(
        ["bash", str(script), str(fixture)],
        capture_output=True,
        text=True,
        check=False,
        env=_env.child_env(env),
    )

    assert result.returncode == 42, result.stderr
    calls = log.read_text(encoding="utf-8").splitlines()
    assert any(call.startswith("cargo build ") for call in calls), calls
    leaked = [
        call
        for call in calls
        for name, value in RUNNER_CACHE_VARS.items()
        if call.endswith(f" {name}={value}")
    ]
    assert not leaked, leaked
    cold_root = f"SOLDR_CACHE_DIR={tmp_path / 'work'}/cache-"
    assert any(f"cargo build {cold_root}" in call for call in calls), calls

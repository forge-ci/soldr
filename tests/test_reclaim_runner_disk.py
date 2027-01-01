"""Unit tests for ci/reclaim_runner_disk.py."""

import importlib.util
import os
import shutil
import sys
from pathlib import Path
from unittest import mock

import pytest

_REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402
    AsyncBinaryHostClient,
    AsyncCommandOutcome,
    CleanupState,
    PartialOutputStatus,
    PipeDrainState,
    TerminationReason,
)

from soldr import _env  # noqa: E402
from soldr._env import EnvKey  # noqa: E402

_PATH = Path(__file__).resolve().parents[1] / "ci" / "reclaim_runner_disk.py"
_SPEC = importlib.util.spec_from_file_location("reclaim_runner_disk", _PATH)
assert _SPEC and _SPEC.loader
reclaim = importlib.util.module_from_spec(_SPEC)
sys.modules["reclaim_runner_disk"] = reclaim
_SPEC.loader.exec_module(reclaim)


def test_refuses_off_github_hosted(tmp_path):
    removed: list[str] = []
    with mock.patch.dict(reclaim.os.environ, {"GITHUB_ACTIONS": ""}, clear=True):
        code = reclaim.main(["--volume", str(tmp_path)], remove=removed.append)
    assert code == 2
    assert removed == []


def test_free_gib_reports_disk_usage_in_gib(tmp_path):
    # Every other test fakes free_gib, so this is the only check of its unit.
    # 0.5 GiB absorbs writes by other processes. A byte or MiB mix-up is far
    # outside it; GB for GiB (about 7%) is caught once the disk has ~7 GiB free.
    expected = shutil.disk_usage(tmp_path).free / reclaim.GIB
    assert reclaim.free_gib(tmp_path) == pytest.approx(expected, abs=0.5)


def test_refuses_self_hosted():
    env = {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "self-hosted"}
    assert not reclaim.is_github_hosted_linux(env)


def _run(tmp_path, free_after_gib):
    # Keep PATH: main() runs `du`, and a cleared environment falls back to
    # os.defpath (/bin:/usr/bin), which has no du on non-FHS hosts (NixOS).
    env = {
        "GITHUB_ACTIONS": "true",
        "RUNNER_ENVIRONMENT": "github-hosted",
        "PATH": _env.get(EnvKey.PATH, os.defpath),
    }

    async def fake_transport(_plan):
        return AsyncCommandOutcome(
            reason=TerminationReason.COMPLETED,
            returncode=0,
            stdout=b"1.0G\t/usr/share\n",
            stderr=b"",
            partial=PartialOutputStatus(
                stdout=PipeDrainState.COMPLETE,
                stderr=PipeDrainState.COMPLETE,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=0.01,
        )

    # Deletion is a recording fake: no test may remove real directories.
    removed: list[str] = []
    with mock.patch.dict(reclaim.os.environ, env, clear=True):
        code = reclaim.main(
            ["--volume", str(tmp_path), "--require-gib", "20"],
            platform="linux",
            disk_free_gib=lambda _path: free_after_gib,
            remove=removed.append,
            make_client=lambda: AsyncBinaryHostClient(transport=fake_transport),
        )
    return code, removed


def test_removes_every_listed_dir_and_passes(tmp_path):
    code, removed = _run(tmp_path, 40)
    assert code == 0
    assert removed == list(reclaim.RECLAIM_DIRS)


def test_fails_loudly_below_floor(tmp_path, capsys):
    code, _ = _run(tmp_path, 3.55)
    assert code == 1
    assert "FATAL" in capsys.readouterr().err


def test_never_removes_lane_toolchains():
    for keep in ("rust", "cargo", "uv", "powershell", "python"):
        assert not any(keep in d.lower() for d in reclaim.RECLAIM_DIRS)


def test_all_disk_reclaim_steps_require_a_hosted_linux_runner():
    import yaml

    workflows = _PATH.parents[1] / ".github" / "workflows"
    for path in sorted(workflows.glob("*.y*ml")):
        source = path.read_text(encoding="utf-8")
        if "ci/reclaim_runner_disk.py" not in source:
            continue
        for job_name, job in yaml.safe_load(source)["jobs"].items():
            for step in job.get("steps", []):
                if "ci/reclaim_runner_disk.py" in step.get("run", ""):
                    assert step.get("if") == (
                        "runner.os == 'Linux' && runner.environment == 'github-hosted'"
                    ), (path.name, job_name)


def test_archive_shards_reclaim_before_download_and_keep_disk_guards():
    import yaml

    root = Path(__file__).resolve().parents[1]
    workflow = yaml.safe_load(
        (root / ".github/workflows/_ci-target-run.yml").read_text()
    )
    steps = workflow["jobs"]["target-run"]["steps"]
    reclaim_index = next(
        i
        for i, step in enumerate(steps)
        if "ci/reclaim_runner_disk.py" in step.get("run", "")
    )
    download_index = next(
        i
        for i, step in enumerate(steps)
        if step.get("uses", "").startswith("actions/download-artifact@")
    )
    assert reclaim_index < download_index
    assert steps[reclaim_index]["if"] == (
        "runner.os == 'Linux' && runner.environment == 'github-hosted'"
    )
    assert "--require-gib 20" in steps[reclaim_index]["run"]
    replay = next(
        step["run"]
        for step in steps
        if step.get("name") == "Run owned pre-built native tests"
    )
    assert "--reserve-gib 10" in replay
    assert "--archive-multiple 12" in replay
    assert "--min-free-gib 10" in replay

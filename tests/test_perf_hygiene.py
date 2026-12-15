"""Tests for benchmark hygiene helpers (soldr#4641) and BuildKit cache-mount
fixture (soldr#4640)."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

from soldr._process import run_captured

ROOT = Path(__file__).resolve().parents[1]


def _bash(script: str) -> subprocess.CompletedProcess[str]:
    return run_captured(
        ["bash", "-euo", "pipefail", "-c", script],
        cwd=ROOT,
        capture_stdout=True,
        capture_stderr=True,
        text=True,
        check=False,
    )


def test_perf_hygiene_helpers_record_runner_fs_hash_and_median_mad(
    tmp_path: Path,
) -> None:
    meta_proc = _bash(
        f'source perf/lib/common.sh && measure::runner_metadata_json "{tmp_path}"'
    )
    assert meta_proc.returncode == 0, meta_proc.stderr
    meta = json.loads(meta_proc.stdout)
    assert meta["runner"]
    assert meta["filesystem"]
    assert isinstance(meta["cpus"], int) and meta["cpus"] >= 1

    fresh = tmp_path / "fresh-target"
    assert (
        _bash(
            f'source perf/lib/common.sh && measure::assert_clean_target_dir "{fresh}"'
        ).returncode
        == 0
    )
    fresh.mkdir()
    assert (
        _bash(
            f'source perf/lib/common.sh && measure::assert_clean_target_dir "{fresh}"'
        ).returncode
        != 0
    )

    bin_a = tmp_path / "cold.bin"
    bin_b = tmp_path / "warm.bin"
    bin_c = tmp_path / "bad.bin"
    bin_a.write_bytes(b"ELF-payload-1")
    bin_b.write_bytes(b"ELF-payload-1")
    bin_c.write_bytes(b"ELF-payload-2")
    assert (
        _bash(
            f'source perf/lib/common.sh && measure::assert_binary_hash_equal "{bin_a}" "{bin_b}"'
        ).returncode
        == 0
    )
    assert (
        _bash(
            f'source perf/lib/common.sh && measure::assert_binary_hash_equal "{bin_a}" "{bin_c}"'
        ).returncode
        != 0
    )

    stats_proc = _bash(
        "source perf/lib/common.sh && measure::median_and_mad_ms 100 105 110 112 200"
    )
    assert stats_proc.returncode == 0, stats_proc.stderr
    stats = json.loads(stats_proc.stdout)
    assert stats == {"n": 5, "median_ms": 110.0, "mad_ms": 5.0}


def test_buildkit_cache_mount_dockerfile_enforces_locked_sharing_and_daemon_stop() -> (
    None
):
    dockerfile = (ROOT / "docker" / "buildkit-cache-mount" / "Dockerfile").read_text(
        encoding="utf-8"
    )
    assert "mount=type=cache" in dockerfile
    assert "sharing=locked" in dockerfile
    assert "soldr daemon stop" in dockerfile
    assert "soldr broker remove" in dockerfile

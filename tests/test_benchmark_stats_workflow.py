"""Regression guards for .github/workflows/benchmark-stats.yml (soldr#5399)."""

from __future__ import annotations

import re
from pathlib import Path

import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "benchmark-stats.yml"


def test_benchmark_stats_installs_pinned_sha256_verified_sccache_tarball() -> None:
    """soldr#5399: do not pin an Ubuntu-release-specific apt sccache package.

    The forge runner fleet runs Ubuntu 26.04 (resolute), where Ubuntu 24.04's
    `sccache=0.7.7-2ubuntu0.1` deb does not exist. Install a pinned static
    x86_64-unknown-linux-musl tarball from mozilla/sccache with SHA-256
    verification instead.
    """
    raw = WORKFLOW.read_text(encoding="utf-8")
    assert not re.search(r"sccache=[^\s]*ubuntu", raw), (
        "benchmark-stats.yml must not pin an Ubuntu-versioned apt sccache package"
    )
    assert not re.search(r"apt-get\s+install[^\n]*sccache", raw), (
        "benchmark-stats.yml must not install sccache via apt-get"
    )

    data = yaml.safe_load(raw)
    steps = data["jobs"]["benchmark"]["steps"]
    sccache_steps = [
        step for step in steps if "sccache" in str(step.get("name", "")).lower()
    ]
    assert len(sccache_steps) == 1, (
        f"expected one sccache install step: {sccache_steps}"
    )
    run_body = str(sccache_steps[0].get("run", ""))

    assert "https://github.com/mozilla/sccache/releases/download/" in run_body
    assert re.search(r"\bv\d+\.\d+\.\d+\b", run_body), (
        "sccache install step must pin a release version tag"
    )
    assert "x86_64-unknown-linux-musl.tar.gz" in run_body
    assert re.search(r"\b[0-9a-f]{64}\b", run_body), (
        "sccache install step must pin a 64-hex SHA-256 checksum"
    )
    assert "download_large_asset.sh" in run_body
    assert "--sha256" in run_body
    assert "curl " not in run_body
    assert "GITHUB_PATH" in run_body
    assert "sccache --version" in run_body

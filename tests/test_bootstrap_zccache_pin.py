"""Guard the host CI bootstrap against zccache version drift (soldr#3458)."""

from __future__ import annotations

import json
import re
import sys
import tomllib
from pathlib import Path

import pytest

# Use regular-file capture without an installed Python dependency.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
# pylint: disable-next=wrong-import-position
from soldr._process import (  # noqa: E402 -- source-relative bootstrap precedes this import
    run_captured,
)

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github/workflows/_build-and-test.yml"
MANIFEST = REPO_ROOT / "Cargo.toml"
VERSION_CHECK = REPO_ROOT / ".github/scripts/check_bootstrap_zccache.py"
SETUP_VERSION = re.compile(r"(?m)^          version: (\d+\.\d+\.\d+)$")


def zccache_requirement(manifest: str) -> str:
    return tomllib.loads(manifest)["workspace"]["dependencies"]["zccache"]["version"]


def test_ci_bootstrap_requires_an_explicit_release_without_pending_bypass() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert "bootstrap-zccache-pending:" not in workflow
    setup_step = workflow.split("- name: Setup pinned soldr toolchain", 1)[1]
    setup_step = setup_step.split("\n      - name:", 1)[0]
    assert SETUP_VERSION.search(setup_step)
    assert (
        "soldr status --json | python3 .github/scripts/check_bootstrap_zccache.py Cargo.toml"
        in workflow
    )


def test_pinned_release_embeds_the_workspace_zccache_when_tag_is_present() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    setup_step = workflow.split("- name: Setup pinned soldr toolchain", 1)[1]
    version = SETUP_VERSION.search(setup_step.split("\n      - name:", 1)[0])
    assert version
    tag = f"v{version[1]}"
    release = run_captured(
        ["git", "show", f"{tag}:Cargo.toml"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if release.returncode:
        pytest.skip(
            f"release tag {tag} is unavailable; the workflow verifies the installed binary"
        )
    assert zccache_requirement(release.stdout) == zccache_requirement(
        MANIFEST.read_text(encoding="utf-8")
    )


@pytest.mark.parametrize(
    ("embedded_version", "backend", "exit_code"),
    [
        ("1.15.12", "in-process", 1),
        ("1.15.25", "managed", 1),
        ("1.15.25", "in-process", 0),
    ],
)
def test_runtime_check_uses_the_installed_backend(
    tmp_path: Path, embedded_version: str, backend: str, exit_code: int
) -> None:
    manifest = tmp_path / "Cargo.toml"
    manifest.write_text(
        '[workspace.dependencies]\nzccache = { version = "=1.15.25" }\n',
        encoding="utf-8",
    )
    result = run_captured(
        [sys.executable, str(VERSION_CHECK), str(manifest)],
        input=json.dumps(
            {
                "managed_zccache_version": embedded_version,
                "zccache": {"binary_source": backend},
            }
        ),
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == exit_code, result.stderr

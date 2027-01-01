from __future__ import annotations

import sys
from pathlib import Path

import pytest
from conftest import load_script_module

from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
MODULE_PATH = REPO_ROOT / "src" / "soldr" / "setup_soldr_exporter.py"
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "setup_soldr_exporter"


def _load_module():
    return load_script_module(MODULE_PATH, "setup_soldr_exporter")


def test_export_bundle_creates_expected_public_repo_layout(tmp_path: Path) -> None:
    module = _load_module()
    destination = tmp_path / "setup-soldr"

    module.export_setup_soldr_bundle(REPO_ROOT, destination)

    assert sorted(
        path.relative_to(destination).as_posix()
        for path in destination.rglob("*")
        if path.is_file()
    ) == [
        ".github/actions/setup-soldr/_bootstrap_manifest.py",
        ".github/actions/setup-soldr/_bootstrap_tools.py",
        ".github/actions/setup-soldr/_network.py",
        ".github/actions/setup-soldr/ensure_rust_toolchain.py",
        ".github/actions/setup-soldr/ensure_soldr.py",
        ".github/actions/setup-soldr/install_tool_shims.py",
        ".github/actions/setup-soldr/resolve_setup.py",
        ".github/actions/setup-soldr/s3-save/action.yml",
        ".github/actions/setup-soldr/s3_cache.py",
        ".github/actions/setup-soldr/verify_soldr.py",
        ".github/actions/setup-soldr/zccache_contract.py",
        "LICENSE",
        "README.md",
        "action.yml",
        "contracts/zccache-runtime.v1.json",
        "src/soldr/__init__.py",
        "src/soldr/_async_process.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
    ]

    assert destination.joinpath("action.yml").read_text(
        encoding="utf-8"
    ) == FIXTURE_DIR.joinpath("expected_action.yml").read_text(encoding="utf-8")
    assert destination.joinpath("README.md").read_text(
        encoding="utf-8"
    ) == FIXTURE_DIR.joinpath("expected_README.md").read_text(encoding="utf-8")


def test_export_bundle_imports_cleanly_standalone_without_ci_tools(
    tmp_path: Path,
) -> None:
    """Exported standalone bundle must import cleanly with ONLY destination on sys.path."""
    module = _load_module()
    destination = tmp_path / "setup-soldr"
    module.export_setup_soldr_bundle(REPO_ROOT, destination)

    probe_code = f"""
import sys
from pathlib import Path

dest = Path({str(destination)!r})
sys.path = [str(dest / "src"), str(dest / ".github" / "actions" / "setup-soldr"), *sys.path]

import soldr._async_process
import _bootstrap_manifest
import _bootstrap_tools
import ensure_soldr
import install_tool_shims
import verify_soldr
import ensure_rust_toolchain
import s3_cache
import resolve_setup
import _network

for mod in (
    soldr._async_process,
    _bootstrap_manifest,
    _bootstrap_tools,
    ensure_soldr,
    install_tool_shims,
    verify_soldr,
    ensure_rust_toolchain,
    s3_cache,
    resolve_setup,
    _network,
):
    mod_file = Path(mod.__file__).resolve()
    assert mod_file.is_relative_to(dest.resolve()), f"{{mod.__name__}} loaded from {{mod_file}}"

plan = _bootstrap_manifest.BootstrapManifest().render(
    _bootstrap_manifest.SoldrVersionRequest()
)
assert plan.argv == ("soldr", "version", "--json")
assert "ci" not in sys.modules
assert "_tools" not in sys.modules
"""
    result = run_captured(
        [sys.executable, "-I", "-c", probe_code],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        check=False,
        timeout=30,
    )
    assert result.returncode == 0, f"{result.stdout}\n{result.stderr}"


def test_export_bundle_excludes_internal_repo_override_input(tmp_path: Path) -> None:
    module = _load_module()
    destination = tmp_path / "setup-soldr"

    module.export_setup_soldr_bundle(REPO_ROOT, destination)

    action_yaml = destination.joinpath("action.yml").read_text(encoding="utf-8")
    assert "repo:" not in action_yaml
    assert "INPUT_REPO" not in action_yaml
    assert (
        "Not part of the intended public setup-soldr@v0 beta contract"
        not in action_yaml
    )


def test_export_bundle_refuses_repo_root_as_destination() -> None:
    module = _load_module()

    with pytest.raises(
        ValueError, match="Destination must not be the source repository root"
    ):
        module.export_setup_soldr_bundle(REPO_ROOT, REPO_ROOT)

"""Tests for .github/scripts/build_release_sdist.py and PyPI sdist release wiring (soldr#4202)."""

from __future__ import annotations

import io
import subprocess
import tarfile
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Sequence

from conftest import load_script_module

ROOT = Path(__file__).resolve().parent.parent
SDIST = load_script_module(
    ROOT / ".github" / "scripts" / "build_release_sdist.py", "build_release_sdist"
)


@dataclass(frozen=True)
class ArchiveFile:
    rel_path: str
    content: bytes


def _write_tar_gz(dest: Path, root_prefix: str, files: Sequence[ArchiveFile]) -> Path:
    with tarfile.open(dest, "w:gz") as tar:
        for entry in files:
            info = tarfile.TarInfo(name=f"{root_prefix}/{entry.rel_path}")
            info.size = len(entry.content)
            tar.addfile(info, io.BytesIO(entry.content))
    return dest


def _minimal_valid_files(repo_root: Path = ROOT) -> list[ArchiveFile]:
    entries = [ArchiveFile(rel, b"x") for rel in SDIST.REQUIRED_STATIC_FILES]
    for rel in SDIST.required_manifest_paths(repo_root):
        entries.append(ArchiveFile(rel, b'[package]\nname = "x"\n'))
    return entries


def test_inspect_sdist_accepts_complete_compact_archive(tmp_path: Path) -> None:
    archive = _write_tar_gz(
        tmp_path / "soldr-0.9.65.tar.gz", "soldr-0.9.65", _minimal_valid_files()
    )
    result = SDIST.inspect_sdist(archive, expected_version="v0.9.65", repo_root=ROOT)
    assert result.failures == (), result.failures
    assert result.size_bytes <= SDIST.MAX_SDIST_BYTES


def test_inspect_sdist_fails_over_size_budget(tmp_path: Path) -> None:
    archive = _write_tar_gz(
        tmp_path / "soldr-0.9.65.tar.gz", "soldr-0.9.65", _minimal_valid_files()
    )
    result = SDIST.inspect_sdist(
        archive, expected_version="0.9.65", repo_root=ROOT, max_bytes=10
    )
    assert any("20 MiB" in f for f in result.failures), result.failures


def test_inspect_sdist_rejects_missing_patch_manifest_and_forbidden_bloat(
    tmp_path: Path,
) -> None:
    files = [
        entry
        for entry in _minimal_valid_files()
        if entry.rel_path != "_vender/kernal-api/Cargo.toml"
    ]
    files.append(ArchiveFile("target/debug/soldr", b"huge"))
    files.append(ArchiveFile("tests/fixtures/blob.bin", b"fixture"))
    archive = _write_tar_gz(tmp_path / "soldr-0.9.65.tar.gz", "soldr-0.9.65", files)
    result = SDIST.inspect_sdist(archive, expected_version="0.9.65", repo_root=ROOT)
    assert any("_vender/kernal-api/Cargo.toml" in f for f in result.failures)
    assert any("target/debug/soldr" in f for f in result.failures)
    assert any("tests/fixtures/blob.bin" in f for f in result.failures)


def test_pyproject_maturin_include_covers_every_workspace_patch_path() -> None:
    pyproject = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))
    maturin = pyproject["tool"]["maturin"]
    includes = [
        entry["path"] if isinstance(entry, dict) else str(entry)
        for entry in maturin.get("include", [])
    ]
    assert ".cargo/config.toml" in includes
    assert "rust-toolchain.toml" in includes
    cargo = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    for spec in cargo.get("patch", {}).get("crates-io", {}).values():
        path = spec["path"].rstrip("/")
        assert any(
            inc.startswith(path) or path.startswith(inc.rstrip("/*"))
            for inc in includes
        ), (
            f"Cargo.toml [patch.crates-io] path {path!r} missing from pyproject.toml include"
        )


def test_smoke_sdist_runs_clean_venv_install_and_version_check(tmp_path: Path) -> None:
    archive = tmp_path / "soldr-0.9.65.tar.gz"
    archive.write_bytes(b"tar")
    seen: list[list[str]] = []

    def fake_run(args: Sequence[str]) -> subprocess.CompletedProcess:
        cmd = list(args)
        seen.append(cmd)
        if cmd[:2] == ["uv", "venv"]:
            venv = Path(cmd[2])
            bin_dir = venv / "bin"
            bin_dir.mkdir(parents=True, exist_ok=True)
            (bin_dir / "python").write_text("", encoding="utf-8")
            (bin_dir / "soldr").write_text("", encoding="utf-8")
            return subprocess.CompletedProcess(cmd, 0, "", "")
        if cmd[:3] == ["uv", "pip", "install"]:
            assert "--no-binary" in cmd and "soldr" in cmd
            return subprocess.CompletedProcess(cmd, 0, "Installed soldr", "")
        if cmd[-1] == "--version":
            return subprocess.CompletedProcess(cmd, 0, "soldr 0.9.65\n", "")
        raise AssertionError(f"unexpected command: {cmd}")

    assert SDIST.smoke_sdist(archive, expected_version="v0.9.65", run=fake_run) == []
    assert len(seen) == 3

    def bad_version_run(args: Sequence[str]) -> subprocess.CompletedProcess:
        res = fake_run(args)
        if list(args)[-1] == "--version":
            return subprocess.CompletedProcess(list(args), 0, "soldr 0.0.1\n", "")
        return res

    failures = SDIST.smoke_sdist(
        archive, expected_version="0.9.65", run=bad_version_run
    )
    assert any("expected version '0.9.65'" in f for f in failures)


def test_release_workflow_and_docs_wire_sdist_end_to_end() -> None:
    workflow = (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    assert "  build_sdist:" in workflow
    assert "build_release_sdist.py build" in workflow
    assert "build_release_sdist.py smoke" in workflow
    assert "name: pypi-sdist-soldr" in workflow
    publish_pypi = workflow[workflow.index("  publish-pypi:") :]
    assert "- build_sdist" in publish_pypi
    assert publish_pypi.index("pypi-sdist-soldr") < publish_pypi.index(
        "pypi_preflight.py"
    )

    release_doc = (ROOT / "RELEASE.md").read_text(encoding="utf-8")
    assert "soldr-X.Y.Z.tar.gz" in release_doc
    assert "quota" in release_doc.lower()
    assert "source fallback" in release_doc.lower()

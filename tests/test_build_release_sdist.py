"""Tests for .github/scripts/build_release_sdist.py and PyPI sdist release wiring (soldr#4202)."""

from __future__ import annotations

import io
import re
import subprocess
import tarfile
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Sequence

import yaml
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
    paths_to_cover: list[str] = []
    for spec in cargo.get("patch", {}).get("crates-io", {}).values():
        paths_to_cover.append(spec["path"].rstrip("/"))
    for spec in cargo.get("workspace", {}).get("dependencies", {}).values():
        if isinstance(spec, dict) and isinstance(spec.get("path"), str):
            paths_to_cover.append(spec["path"].rstrip("/"))
    for ws_root in SDIST.nested_workspace_roots(ROOT):
        paths_to_cover.append(ws_root)
    assert "_vender/zccache/Cargo.toml" in SDIST.required_manifest_paths(ROOT)
    for path in paths_to_cover:
        assert any(
            inc == path or inc.startswith(path) or path.startswith(inc.rstrip("/*"))
            for inc in includes
        ), (
            f"Cargo.toml local/nested-workspace path {path!r} missing from pyproject.toml include"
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
            assert "--no-binary" not in cmd
            assert str(archive) in cmd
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
    workflow_text = (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    workflow = yaml.safe_load(workflow_text)
    jobs = workflow["jobs"]
    assert "build_sdist" in jobs
    sdist_runs = "\n".join(
        step.get("run", "")
        for step in jobs["build_sdist"].get("steps", [])
        if isinstance(step, dict)
    )
    assert "build_release_sdist.py build" in sdist_runs
    assert "build_release_sdist.py smoke --dist dist" in sdist_runs
    assert "name: pypi-sdist-soldr" in workflow_text

    # No release workflow step may interpolate a v-prefixed version directly
    # into a PEP 440 `.tar.gz` or `.whl` filename.
    bad_pep440 = re.compile(
        r"soldr-\$\{\{\s*needs\.prepare\.outputs\.version\s*\}\}\.(?:tar\.gz|whl)"
    )
    assert not bad_pep440.search(workflow_text), (
        "auto-release.yml interpolates v-prefixed version directly into a PEP 440 filename"
    )

    # Two-stage typed release gate (soldr#5404): pre_publish_gate requires
    # build_sdist success (or explicit promote_run_id skip) and gates both
    # publish and post_verify_gate -> publish-pypi.
    assert "build_sdist" in jobs["pre_publish_gate"].get("needs", [])
    assert "pre_publish_gate" in jobs["publish"].get("needs", [])
    assert (
        jobs["publish"]["if"]
        == "${{ always() && !cancelled() && needs.pre_publish_gate.result == 'success' && fromJSON(needs.pre_publish_gate.outputs.plan).allow_publish_github }}"
    )
    assert "pre_publish_gate" in jobs["post_verify_gate"].get("needs", [])
    assert "post_verify_gate" in jobs["publish-pypi"].get("needs", [])
    assert (
        jobs["publish-pypi"]["if"]
        == "${{ always() && !cancelled() && needs.post_verify_gate.result == 'success' && fromJSON(needs.post_verify_gate.outputs.plan).allow_publish_pypi }}"
    )

    publish_pypi = workflow_text[workflow_text.index("  publish-pypi:") :]
    assert publish_pypi.index("pypi-sdist-soldr") < publish_pypi.index(
        "pypi_preflight.py"
    )

    # Self-dogfooding guard: if pyproject.toml requires its own package name
    # in [build-system].requires, smoke must never pass `--no-binary <name>`.
    pyproject = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))
    project_name = pyproject["project"]["name"]
    build_reqs = pyproject.get("build-system", {}).get("requires", [])
    if any(
        re.match(rf"^{re.escape(project_name)}(?:[^A-Za-z0-9_-]|$)", r)
        for r in build_reqs
    ):
        script_text = (
            ROOT / ".github" / "scripts" / "build_release_sdist.py"
        ).read_text(encoding="utf-8")
        assert '"--no-binary"' not in script_text

    release_doc = (ROOT / "RELEASE.md").read_text(encoding="utf-8")
    assert "soldr-X.Y.Z.tar.gz" in release_doc
    assert "quota" in release_doc.lower()
    assert "source fallback" in release_doc.lower()


def test_release_builds_never_start_from_an_older_soldr() -> None:
    """v0.9.71's release failed twice because 0.9.70 could not parse Cargo.toml."""
    jobs = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
            encoding="utf-8"
        )
    )["jobs"]

    build = [step.get("name", "") for step in jobs["build"]["steps"]]
    assert build.index("Install pinned Soldr and prepare target environment") < (
        build.index("Install native musl build tools")
    ), "the musl loader makes setup-soldr pick a musl soldr, which dev builds lack"

    sdist = jobs["build_sdist"]
    assert "build" in sdist["needs"]
    steps = {step.get("name", ""): step for step in sdist["steps"]}
    backend = steps["Download the built wheel as the PEP 517 backend"]["with"]
    assert backend["name"] == "pypi-soldr-x86_64-unknown-linux-gnu"
    smoke = steps["Smoke source install from sdist in a clean venv"]
    assert smoke["env"]["UV_FIND_LINKS"].endswith("/" + backend["path"])


def test_sdist_smoke_step_builds_in_its_own_soldr_root() -> None:
    """soldr#4757: the smoke builds with soldr from PyPI, a fresh machine's one.

    On the self-hosted runners setup-soldr may run another soldr whose daemon
    owns the job's shared root; two protocol generations cannot share a root.
    """
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
            encoding="utf-8"
        )
    )
    (step,) = [
        step
        for step in workflow["jobs"]["build_sdist"]["steps"]
        if "build_release_sdist.py smoke" in step.get("run", "")
    ]
    env = step.get("env", {})
    root = env.get("SOLDR_CACHE_DIR", "")
    assert root.startswith("${{ runner.temp }}/"), env
    assert env.get("ZCCACHE_CACHE_DIR") == f"{root}/cache/zccache", env


def test_offline_sdist_metadata_preserves_paths_and_uses_soldr(tmp_path: Path) -> None:
    manifest = tmp_path / "path with spaces" / "Cargo.toml"
    plan = SDIST.AsyncSoldrManifest().render(
        SDIST.SoldrCargoRequest(SDIST.SoldrSdistMetadata(manifest))
    )
    assert plan.argv == (
        "soldr",
        "cargo",
        "metadata",
        "--offline",
        "--no-deps",
        "--format-version",
        "1",
        "--manifest-path",
        str(manifest),
    )

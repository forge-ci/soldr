"""Regression tests for `python -I` (isolated mode) imports across CI scripts.

Python's `-I` flag strips both the current working directory and the script's
own directory from `sys.path`. Scripts under `ci/` and `.github/scripts/` that
import `_tools` or sibling helpers must explicitly bootstrap their required
directories onto `sys.path` before importing them.

Additionally, `gh-runner/scripts/remote_gate_verify.py` stages only
`.github/scripts/verify_owner_attestation.py`, `src/soldr/{__init__,_env,_env_keys,_process}.py`,
and (optionally) `ci/rust_attestation.py` in a temporary directory without
`ci/_tools/` or `src/soldr/_async_process.py`, and executes it under
`python -I`. `.github/scripts/verify_owner_attestation.py` must bootstrap
`ci/_tools` strictly from the trusted `<base>` Git tree without touching the
untrusted PR working tree.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import shutil
import sys
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
_SRC = REPO_ROOT / "src"
if str(_SRC) not in sys.path:
    sys.path.insert(0, str(_SRC))

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)


def _production_ci_scripts() -> list[Path]:
    scripts: list[Path] = []
    for rel_dir in ("ci", ".github/scripts"):
        directory = REPO_ROOT / rel_dir
        if not directory.is_dir():
            continue
        for path in sorted(directory.glob("*.py")):
            if path.name == "__init__.py" or path.name.startswith("test_"):
                continue
            scripts.append(path)
    return scripts


@dataclass(frozen=True)
class _ImportProbeResult:
    rel_path: str
    returncode: int
    stderr: str


def _probe_import_isolated(script: Path) -> _ImportProbeResult:
    rel = script.relative_to(REPO_ROOT).as_posix()
    probe_code = (
        "import importlib.util, sys; "
        f"spec = importlib.util.spec_from_file_location('_iso_probe', {str(script.resolve())!r}); "
        "assert spec is not None and spec.loader is not None; "
        "mod = importlib.util.module_from_spec(spec); "
        "sys.modules['_iso_probe'] = mod; "
        "spec.loader.exec_module(mod)"
    )
    result = run_captured(
        [sys.executable, "-I", "-c", probe_code],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=30,
    )
    return _ImportProbeResult(
        rel_path=rel,
        returncode=result.returncode,
        stderr=result.stderr,
    )


def test_all_ci_and_github_scripts_import_under_python_isolated_mode() -> None:
    """Every production script under `ci/` and `.github/scripts/` must import
    cleanly under `python -I` with zero `ModuleNotFoundError` / `ImportError`."""
    scripts = _production_ci_scripts()
    assert len(scripts) >= 100, f"expected >= 100 CI scripts, found {len(scripts)}"

    with ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(_probe_import_isolated, scripts))

    failures = [
        f"{item.rel_path} (rc={item.returncode}): "
        f"{item.stderr.strip().splitlines()[-1] if item.stderr.strip() else '<no stderr>'}"
        for item in results
        if item.returncode != 0
    ]
    assert not failures, (
        "Scripts failed to import under `python -I` isolated mode:\n"
        + "\n".join(failures)
    )


@pytest.mark.parametrize(
    ("rel_script", "extra_args"),
    [
        (".github/scripts/verify_owner_attestation.py", ("--help",)),
        ("ci/local_gate.py", ("--help",)),
        ("ci/smoke_local.py", ("--help",)),
        (".github/scripts/release_detect.py", ("--help",)),
        (".github/scripts/ci_path_policy.py", ("--help",)),
        (".github/scripts/forge_artifact_transfer.py", ("purge-prefix", "--help")),
        (".github/scripts/check_dylint_driver_assets.py", ("--help",)),
        (".github/scripts/download_catalogued_asset.py", ("--help",)),
        (".github/scripts/fetch_release_support_binaries.py", ("--help",)),
        (".github/scripts/install_catalogued_tools.py", ("--help",)),
        (".github/scripts/package_release_archive.py", ("--help",)),
        (".github/scripts/prepare_release_wheel.py", ("--help",)),
        (".github/scripts/release_manifest.py", ("--help",)),
        (".github/scripts/smoke_musl_binary.py", ("--help",)),
        (".github/scripts/smoke_musllinux_wheel.py", ("--help",)),
        (".github/scripts/smoke_release_wheel.py", ("--help",)),
        (".github/scripts/stage_release_binaries.py", ("--help",)),
        (".github/scripts/verify_release_bundle.py", ("--help",)),
    ],
)
def test_cli_help_under_python_isolated_mode(
    tmp_path: Path,
    rel_script: str,
    extra_args: tuple[str, ...],
) -> None:
    """Direct `python -I <script> --help` from an unrelated cwd must succeed."""
    script = REPO_ROOT / rel_script
    result = run_captured(
        [sys.executable, "-I", str(script), *extra_args],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, f"{rel_script}: {result.stdout}\n{result.stderr}"
    assert "ModuleNotFoundError" not in result.stderr


def test_verify_owner_attestation_minimal_staging_help_without_tools_or_ci_lint(
    tmp_path: Path,
) -> None:
    """Offline: staging only `verify_owner_attestation.py` and `src/soldr` core
    adapters (no `ci/_tools`, no `src/soldr/_async_process.py`, no `ci_lint`)
    must never raise ModuleNotFoundError under `python -I`."""
    staged = tmp_path / "staged"
    for rel in (
        ".github/scripts/verify_owner_attestation.py",
        "src/soldr/__init__.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
        "src/soldr/_process.py",
    ):
        dest = staged / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO_ROOT / rel, dest)

    result = run_captured(
        [
            sys.executable,
            "-I",
            str(staged / ".github/scripts/verify_owner_attestation.py"),
            "--help",
        ],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "ModuleNotFoundError" not in result.stderr


@pytest.mark.parametrize("stage_rust_attestation", [True, False])
def test_verify_owner_attestation_under_remote_gate_minimal_staging(
    tmp_path: Path,
    stage_rust_attestation: bool,
) -> None:
    """Reproduce live `gh-runner/scripts/remote_gate_verify.py` staging:
    ONLY `verify_owner_attestation.py`, `src/soldr/{__init__,_env,_env_keys,_process}.py`,
    and optionally `ci/rust_attestation.py` are staged (NO `ci/_tools/`,
    NO `src/soldr/_async_process.py`).

    Under `python -I` with `ci_lint` installed, the verifier must bootstrap
    `ci/_tools` and `src/soldr/_async_process.py` strictly from the trusted
    `<base>` Git tree, never execute poisoned PR worktree copies, and verify
    the attested PR head cleanly.
    """
    attestations = pytest.importorskip("ci_lint.attestations")

    # Stage the exact minimal remote_gate_verify.py subset (explicitly NO ci/_tools
    # and NO src/soldr/_async_process.py).
    staged = tmp_path / "staged"
    staged_files = [
        ".github/scripts/verify_owner_attestation.py",
        "src/soldr/__init__.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
        "src/soldr/_process.py",
    ]
    if stage_rust_attestation:
        staged_files.append("ci/rust_attestation.py")
    for rel in staged_files:
        dest = staged / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO_ROOT / rel, dest)

    repo = tmp_path / "repo"
    repo.mkdir()

    def git(*args: str) -> str:
        res = run_captured(["git", *args], cwd=repo, capture_output=True, text=True)
        assert res.returncode == 0, res.stderr
        return res.stdout.strip()

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("config", "commit.gpgsign", "false")

    target = "x86_64-unknown-linux-gnu"
    (repo / "Cargo.toml").write_text(
        f'[workspace.metadata.soldr]\ntargets = ["{target}"]\n',
        encoding="utf-8",
    )
    shutil.copy2(REPO_ROOT / "local-gate.toml", repo / "local-gate.toml")
    shutil.copytree(REPO_ROOT / "ci" / "_tools", repo / "ci" / "_tools")
    shutil.copy2(
        REPO_ROOT / "ci" / "rust_attestation.py",
        repo / "ci" / "rust_attestation.py",
    )
    (repo / "src" / "soldr").mkdir(parents=True)
    shutil.copy2(
        REPO_ROOT / "src" / "soldr" / "_async_process.py",
        repo / "src" / "soldr" / "_async_process.py",
    )
    shutil.copy2(
        REPO_ROOT / "src" / "soldr" / "_async_pipeline.py",
        repo / "src" / "soldr" / "_async_pipeline.py",
    )
    (repo / "docs").mkdir()
    (repo / "docs" / "guide.md").write_text("base\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "Trusted base with ci/_tools")
    base = git("rev-parse", "HEAD")
    git("update-ref", "refs/remotes/origin/main", base)

    # Docs-only PR commit, then poison PR worktree copies of ci/_tools and
    # ci/rust_attestation.py to prove the isolated verifier never reads CWD.
    (repo / "docs" / "guide.md").write_text("updated\n", encoding="utf-8")
    git("add", "docs/guide.md")
    git("commit", "-qm", "Docs change")
    head_tree = git("rev-parse", "HEAD^{tree}")
    head_trailers = [
        attestations.make(
            gate,
            tree=head_tree,
            parents=(base,),
            lane=lane,
            key="",
            via="run",
            secs=0,
        ).trailer()
        for gate, lane in (
            ("general/all/lint-policy", "rust"),
            ("rust/all/unchanged", "rust"),
            ("python/all/unchanged", "py-static"),
        )
    ]
    git("commit", "--amend", "-qm", "Docs change\n\n" + "\n".join(head_trailers))
    head = git("rev-parse", "HEAD")

    (repo / "ci" / "_tools" / "__init__.py").write_text(
        "raise RuntimeError('PR worktree _tools must never execute')\n",
        encoding="utf-8",
    )
    (repo / "ci" / "rust_attestation.py").write_text(
        "raise RuntimeError('PR worktree rust_attestation must never execute')\n",
        encoding="utf-8",
    )

    output = tmp_path / "output"
    summary = tmp_path / "summary"
    ci_lint_root = str(Path(attestations.__file__).resolve().parents[1])
    verifier_path = str(staged / ".github/scripts/verify_owner_attestation.py")
    result = run_captured(
        [
            sys.executable,
            "-I",
            "-c",
            (
                "import runpy, sys; "
                f"sys.path.insert(0, {ci_lint_root!r}); "
                f"runpy.run_path({verifier_path!r}, run_name='__main__')"
            ),
        ],
        cwd=repo,
        env=_env.child_env(
            values={
                EnvKey.BASE_SHA: base,
                EnvKey.HEAD_SHA: head,
                EnvKey.GITHUB_OUTPUT: str(output),
                EnvKey.GITHUB_STEP_SUMMARY: str(summary),
            }
        ),
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "ModuleNotFoundError" not in result.stderr
    assert "must never execute" not in result.stderr
    out_map = dict(
        line.split("=", 1)
        for line in output.read_text(encoding="utf-8").splitlines()
        if "=" in line
    )
    assert out_map["verified"] == "true"


def test_verify_owner_attestation_defers_network_imports_for_writer_rss() -> None:
    """soldr#5798: importing `verify_owner_attestation.py` must not eagerly load
    `urllib.request` or `ssl` so writer-PR verification stays lean inside
    forge-quick's 256 MiB cgroup ceiling."""
    script = REPO_ROOT / ".github" / "scripts" / "verify_owner_attestation.py"
    probe = (
        "import importlib.util, sys; "
        f"spec = importlib.util.spec_from_file_location('_voa_rss', {str(script.resolve())!r}); "
        "assert spec is not None and spec.loader is not None; "
        "mod = importlib.util.module_from_spec(spec); "
        "sys.modules['_voa_rss'] = mod; "
        "spec.loader.exec_module(mod); "
        "loaded = [m for m in ('urllib.request', 'ssl', 'http.client') if m in sys.modules]; "
        "assert not loaded, f'eager network imports loaded: {loaded}'"
    )
    result = run_captured(
        [sys.executable, "-I", "-c", probe],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr

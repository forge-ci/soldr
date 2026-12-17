"""Regression tests for basedpyright dot-dir coverage (soldr#5131).

When `[tool.basedpyright]` omits `exclude`, basedpyright auto-adds `**/.*`,
which overrides `include` and even explicit CLI paths under `.github/` and
`.claude/` (`No source files found`, exit 0).
"""

from __future__ import annotations

import shutil
import tomllib
from pathlib import Path

from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
DOT_DIR_TARGETS = (
    ".github/scripts/forge_env.py",
    ".github/actions/setup-soldr/resolve_setup.py",
)


def _basedpyright_cmd(*extra: str) -> list[str]:
    if shutil.which("uv") is not None:
        return [
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "--with",
            "basedpyright==1.40.0",
            "basedpyright",
            *extra,
        ]
    return ["basedpyright", *extra]


def test_pyproject_basedpyright_config_excludes_without_dot_wildcard() -> None:
    pyproject = tomllib.loads(
        (REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8")
    )
    cfg = pyproject["tool"]["basedpyright"]
    exclude = cfg.get("exclude")
    assert isinstance(exclude, list) and exclude, (
        "[tool.basedpyright] must declare an explicit `exclude` list so "
        "basedpyright does not auto-exclude `**/.*` (soldr#5131)"
    )
    assert "**/.*" not in exclude
    assert "bench" in cfg.get("include", [])
    dev_deps = pyproject["dependency-groups"]["dev"]
    assert "basedpyright==1.40.0" in dev_deps


def test_basedpyright_verbose_analyzes_dot_dir_files() -> None:
    """RED -> GREEN: basedpyright --verbose must analyze `.github/` sources."""
    result = run_captured(
        _basedpyright_cmd("--baselinemode", "discard", "--verbose", *DOT_DIR_TARGETS),
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    combined = f"{result.stdout or ''}\n{result.stderr or ''}"
    assert "No source files found" not in combined, combined
    assert "Auto-excluding **/.*" not in combined, combined
    assert f"Found {len(DOT_DIR_TARGETS)} source files" in combined, combined
    assert result.returncode == 0, combined


def test_soldr_env_import_succeeds_in_ci_pre_sparse_checkout(tmp_path: Path) -> None:
    """`ci-pre.yml` sparse-checks out only __init__/_env/_env_keys/_process.py."""
    pkg = tmp_path / "src" / "soldr"
    pkg.mkdir(parents=True)
    for name in ("__init__.py", "_env.py", "_env_keys.py", "_process.py"):
        shutil.copy2(REPO_ROOT / "src" / "soldr" / name, pkg / name)
    result = run_captured(
        [
            "python3",
            "-c",
            (
                "import sys; "
                f"sys.path.insert(0, {str(tmp_path / 'src')!r}); "
                "from soldr import _env; "
                "from soldr._env import EnvKey; "
                "assert EnvKey.CI.value == 'CI'"
            ),
        ],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, f"{result.stdout}\n{result.stderr}"

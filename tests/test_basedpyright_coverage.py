"""Regression tests for basedpyright dot-dir coverage (soldr#5131).

When `[tool.basedpyright]` omits `exclude`, basedpyright auto-adds `**/.*`,
which overrides `include` and even explicit CLI paths under `.github/` and
`.claude/` (`No source files found`, exit 0).
"""

from __future__ import annotations

import io
import json
import re
import shutil
import tokenize
import tomllib
from pathlib import Path

from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
DOT_DIR_TARGETS = (
    ".github/scripts/forge_env.py",
    ".github/actions/setup-soldr/resolve_setup.py",
)
# Production modules promoted to `# pyright: strict` in forge-ci/soldr#5552.
PROMOTED_STRICT_MODULES = (
    "ci/cook_rematerialization/assert_warm.py",
    "ci/make_universal2.py",
    "ci/run_cargo_orchestration_telemetry_matrix.py",
    "ci/smoke_local.py",
    "ci/smoke_release_artifacts.py",
    ".github/scripts/_script_loader.py",
    ".github/scripts/assert_free_space.py",
    ".github/scripts/assert_native_gnu_prepare.py",
    ".github/scripts/check_glibc_ceilings.py",
    ".github/scripts/check_nextest_bare_cargo.py",
    ".github/scripts/check_run_block_comments.py",
    ".github/scripts/check_warm_rebuild.py",
    ".github/scripts/ci_artifact_archive.py",
    ".github/scripts/configure_dylint_cargo_shim.py",
    ".github/scripts/cook_dylint_tests_tree.py",
    ".github/scripts/env_access_ratchet.py",
    ".github/scripts/env_flag_boundary.py",
    ".github/scripts/forge_mounts.py",
    ".github/scripts/glibc_container_smoke.py",
    ".github/scripts/index_build_logs.py",
    ".github/scripts/install_ci_cargo_guard.py",
    ".github/scripts/loc_ceiling.py",
    ".github/scripts/loc_ratchet.py",
    ".github/scripts/no_protocol_v3.py",
    ".github/scripts/package_release_archive.py",
    ".github/scripts/platform_api_parity.py",
    ".github/scripts/platform_cfg_boundary_ratchet.py",
    ".github/scripts/prepare_release_target.py",
    ".github/scripts/provision_macos_objcopy.py",
    ".github/scripts/report_free_space.py",
    ".github/scripts/run_target_command.py",
    ".github/scripts/run_with_ts.py",
    ".github/scripts/rustup_home_from_toolchain_binary.py",
    ".github/scripts/select_extract_volume.py",
    ".github/scripts/smoke_musl_binary.py",
    ".github/scripts/smoke_musllinux_wheel.py",
    ".github/scripts/smoke_release_wheel.py",
    ".github/scripts/target_run_add_target.py",
    ".github/scripts/ts_step.py",
    ".github/scripts/verify_ci_job_timeouts.py",
    ".github/scripts/verify_glibc_baseline.py",
    ".github/scripts/verify_macos_min_version.py",
    ".github/scripts/verify_release_bundle.py",
    ".github/scripts/verify_static_link.py",
    ".github/scripts/verify_wheel_glibc.py",
    ".github/scripts/verify_workflow_paths.py",
    ".github/scripts/wheel_bin_script_verify.py",
    ".github/scripts/wheel_filename_lints.py",
)
_PYRIGHT_STRICT_COMMENT_RE = re.compile(r"^#\s*pyright:\s*strict(?:\b|,)")


PYRIGHTER_WHEEL_URL = "https://github.com/forge-ci/pyrighter/releases/download/v0.3.0/pyrighter-0.3.0-py3-none-any.whl"


def _basedpyright_cmd(*extra: str) -> list[str]:
    if shutil.which("uv") is not None:
        return [
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "--with",
            PYRIGHTER_WHEEL_URL,
            "pyrighter",
            *extra,
        ]
    return ["pyrighter", *extra]


def test_pyproject_basedpyright_config_excludes_without_dot_wildcard() -> None:
    pyproject = tomllib.loads(
        (REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8")
    )
    cfg = pyproject["tool"]["pyrighter"]
    exclude = cfg.get("exclude")
    assert isinstance(exclude, list) and exclude, (
        "[tool.pyrighter] must declare an explicit `exclude` list"
    )
    assert "**/.*" not in exclude
    assert "bench" in cfg.get("include", [])
    dev_deps = pyproject["dependency-groups"]["dev"]
    assert any(dep.startswith("pyrighter") for dep in dev_deps)


def test_basedpyright_verbose_analyzes_dot_dir_files() -> None:
    """RED -> GREEN: pyrighter --verbose must analyze `.github/` sources."""
    baseline_mode = (
        "lock" if (REPO_ROOT / ".pyrighter" / "baseline.json").is_file() else "discard"
    )
    result = run_captured(
        _basedpyright_cmd(
            "--baselinemode", baseline_mode, "--verbose", *DOT_DIR_TARGETS
        ),
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    combined = f"{result.stdout or ''}\n{result.stderr or ''}"
    assert "No source files found" not in combined, combined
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


def _has_pyright_strict_directive(source: str) -> bool:
    for tok in tokenize.generate_tokens(io.StringIO(source).readline):
        if tok.type == tokenize.COMMENT and tok.start[1] == 0:
            if _PYRIGHT_STRICT_COMMENT_RE.match(tok.string):
                return True
    return False


def test_promoted_strict_modules_carry_pyright_strict_directive() -> None:
    """Every module promoted in #5552 must carry `# pyright: strict`."""
    missing_files = [
        rel for rel in PROMOTED_STRICT_MODULES if not (REPO_ROOT / rel).is_file()
    ]
    assert not missing_files, f"missing promoted modules: {missing_files}"

    missing_directive = [
        rel
        for rel in PROMOTED_STRICT_MODULES
        if not _has_pyright_strict_directive(
            (REPO_ROOT / rel).read_text(encoding="utf-8")
        )
    ]
    assert not missing_directive, (
        "promoted modules missing `# pyright: strict` directive (soldr#5552): "
        f"{missing_directive}"
    )


def test_promoted_strict_modules_pass_basedpyright_zero_errors_and_warnings() -> None:
    """Promoted strict modules must pass pyrighter --threads 8 with 0 errors/warnings."""
    baseline_mode = (
        "lock" if (REPO_ROOT / ".pyrighter" / "baseline.json").is_file() else "discard"
    )
    result = run_captured(
        _basedpyright_cmd(
            "--baselinemode",
            baseline_mode,
            "--threads",
            "8",
            "--outputjson",
            *PROMOTED_STRICT_MODULES,
        ),
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, f"{result.stdout}\n{result.stderr}"
    payload = json.loads(result.stdout or "")
    summary = payload["summary"]
    assert summary["filesAnalyzed"] == len(PROMOTED_STRICT_MODULES), payload
    assert summary["errorCount"] == 0, payload
    assert summary["warningCount"] == 0, payload


def _extract_with_deps(argv: list[str] | tuple[str, ...]) -> list[str]:
    deps: list[str] = []
    idx = 0
    while idx < len(argv):
        if argv[idx] == "--with" and idx + 1 < len(argv):
            dep = argv[idx + 1]
            if not dep.startswith(
                (
                    "basedpyright==",
                    "pyrighter",
                    "https://github.com/forge-ci/pyrighter/",
                )
            ):
                deps.append(dep)
            idx += 2
        else:
            idx += 1
    return deps


def test_basedpyright_with_deps_lockstep_across_pyproject_local_gate_and_attest_steps() -> (
    None
):
    """Prevent drift between `soldr lint python`, `ci/local_gate.py`, and `lint_attest_steps.rs` (soldr#5629)."""
    pyproject = tomllib.loads(
        (REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8")
    )
    pyproject_with = (
        pyproject.get("tool", {})
        .get("soldr", {})
        .get("lint", {})
        .get("pyrighter", {})
        .get("with")
    )
    assert isinstance(pyproject_with, list) and pyproject_with, (
        "[tool.soldr.lint.pyrighter].with must declare pyrighter --with deps"
    )

    import sys

    sys.path.insert(0, str(REPO_ROOT / "ci"))
    import local_gate

    bp_entries = [
        argv
        for name, argv in local_gate.PYTHON_LINT_CHECKS
        if name == "Python types (pyrighter)"
    ]
    assert len(bp_entries) == 1
    local_gate_with = _extract_with_deps(bp_entries[0])
    assert pyproject_with == local_gate_with, (
        f"pyproject.toml [tool.soldr.lint.pyrighter].with ({pyproject_with}) "
        f"must match ci/local_gate.py pyrighter --with deps ({local_gate_with})"
    )

    attest_src = (
        REPO_ROOT / "crates" / "soldr-cli" / "src" / "lint_attest_steps.rs"
    ).read_text(encoding="utf-8")
    match = re.search(
        r"let\s+pyrighter_pkgs\s*=\s*\[(?P<body>.*?)\];",
        attest_src,
        re.DOTALL,
    )
    assert match is not None, "could not find pyrighter_pkgs in lint_attest_steps.rs"
    pkg_re = re.compile(
        r'PackageReq::MinVersion\s*\{\s*name:\s*"([^"]+)",\s*min:\s*"([^"]+)",?\s*\}'
        r'|PackageReq::Bare\("([^"]+)"\)'
    )
    attest_with: list[str] = []
    for pkg_match in pkg_re.finditer(match.group("body")):
        min_name, min_ver, bare = pkg_match.groups()
        if min_name is not None and min_ver is not None:
            attest_with.append(f"{min_name}>={min_ver}")
        elif bare is not None:
            attest_with.append(bare)
    assert pyproject_with == attest_with, (
        f"pyproject.toml [tool.soldr.lint.basedpyright].with ({pyproject_with}) "
        f"must match lint_attest_steps.rs basedpyright_pkgs ({attest_with})"
    )

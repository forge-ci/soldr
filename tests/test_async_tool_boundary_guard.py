"""RED -> GREEN tests for `.github/scripts/async_tool_boundary_guard.py` (#5548, #5659).

Verifies:
1. Synthetic raw `git` and `gh` subprocess calls (direct literals, single-hop
   local variables, `args=` kwargs, `create_subprocess_exec`, path-prefixed
   binaries) FAIL RED under the AST ban.
2. Bidirectional zero-slack ratchet rejects both exceeded (>0) and stale
   (>actual) baseline entries.
3. Only `ci/_tools/*_manifest.py` is exempt from raw `git`/`gh` literal bans.
4. `ci/_tools/async_github.py` and `ci/_tools/async_github_manifest.py` are
   discovered and audited against all `#5548` async boundary rules.
5. The live repository passes 0/0 GREEN.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
_SCRIPTS = ROOT / ".github" / "scripts"
if str(_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS))

import async_tool_boundary_guard as guard  # noqa: E402  # pylint: disable=wrong-import-position


def test_live_repository_passes_zero_zero_raw_git_gh_and_audits_async_github() -> None:
    migrated_rels = {
        path.relative_to(ROOT).as_posix() for path in guard.migrated_async_files(ROOT)
    }
    assert "ci/_tools/async_github.py" in migrated_rels
    assert "ci/_tools/async_github_manifest.py" in migrated_rels
    assert "ci/_tools/async_git.py" in migrated_rels
    assert "ci/_tools/async_git_manifest.py" in migrated_rels
    assert ".github/actions/setup-soldr/_bootstrap_manifest.py" in migrated_rels
    assert ".github/actions/setup-soldr/_bootstrap_tools.py" in migrated_rels
    assert "src/soldr/_soldr_manifest.py" in migrated_rels
    assert "src/soldr/_soldr_client.py" in migrated_rels
    assert ".github/actions/setup-soldr" in guard.RAW_TOOL_SCAN_DIRS
    assert guard.RAW_GIT_BASELINE == {}
    assert guard.RAW_GH_BASELINE == {}
    assert guard.check_tree(ROOT) == []


def test_sealed_raw_subprocess_rule_fails_red_then_passes_green(
    tmp_path: Path,
) -> None:
    setup_dir = tmp_path / ".github" / "actions" / "setup-soldr"
    pkg_dir = tmp_path / "src" / "soldr"
    setup_dir.mkdir(parents=True)
    pkg_dir.mkdir(parents=True)

    (setup_dir / "ensure_soldr.py").write_text(
        'import subprocess\nsubprocess.run(["tar", "-xf", "a.tar"], check=True)\n',
        encoding="utf-8",
    )
    (pkg_dir / "__init__.py").write_text(
        'import subprocess\nsubprocess.Popen(["soldr", "gc", "hold-build-lease"])\n',
        encoding="utf-8",
    )
    (pkg_dir / "_bundle_bins.py").write_text(
        "from ._process import run_captured\n"
        "def run_it(fn=run_captured):\n"
        '    return fn(["soldr", "build"])\n',
        encoding="utf-8",
    )

    red = guard.check_sealed_raw_subprocess_tree(tmp_path)
    assert any("ensure_soldr.py" in v and "subprocess.run" in v for v in red), red
    assert any("src/soldr/__init__.py" in v and "subprocess.Popen" in v for v in red), (
        red
    )
    assert any("src/soldr/_bundle_bins.py" in v and "run_captured" in v for v in red), (
        red
    )

    # Replacing all raw subprocesses with clean async client calls turns GREEN.
    (setup_dir / "ensure_soldr.py").write_text(
        "# clean async caller\n", encoding="utf-8"
    )
    (pkg_dir / "__init__.py").write_text("# clean async caller\n", encoding="utf-8")
    (pkg_dir / "_bundle_bins.py").write_text("# clean async caller\n", encoding="utf-8")
    assert guard.check_sealed_raw_subprocess_tree(tmp_path) == []


def test_raw_git_and_gh_subprocess_fixtures_fail_red() -> None:
    raw_git_direct = """
import subprocess
def probe() -> None:
    subprocess.run(["git", "status"], check=True)
"""
    findings_git = guard.scan_raw_git_gh_source("ci/example.py", raw_git_direct)
    assert len(findings_git) == 1
    assert findings_git[0].tool is guard.RawToolKind.GIT
    assert findings_git[0].callee == "subprocess.run"

    raw_gh_captured = """
from soldr._process import run_captured
def probe() -> None:
    run_captured(["gh", "api", "repos/forge-ci/soldr/actions/runs"])
"""
    findings_gh = guard.scan_raw_git_gh_source(
        ".github/scripts/example.py", raw_gh_captured
    )
    assert len(findings_gh) == 1
    assert findings_gh[0].tool is guard.RawToolKind.GH
    assert findings_gh[0].callee == "run_captured"

    raw_local_var_and_async_exec = """
import asyncio
import subprocess

async def bad() -> None:
    cmd = ["/usr/bin/git", "rev-parse", "HEAD"]
    subprocess.check_output(cmd)
    await asyncio.create_subprocess_exec("gh", "release", "view", "v1.0.0")
"""
    findings_multi = guard.scan_raw_git_gh_source(
        "ci/local_var_example.py", raw_local_var_and_async_exec
    )
    assert {item.tool for item in findings_multi} == {
        guard.RawToolKind.GIT,
        guard.RawToolKind.GH,
    }


def test_only_manifest_modules_are_exempt_and_clients_are_not() -> None:
    snippet = 'import subprocess\nsubprocess.run(["git", "status"])\n'
    assert guard.scan_raw_git_gh_source("ci/_tools/git_manifest.py", snippet) == []
    assert (
        guard.scan_raw_git_gh_source("ci/_tools/async_github_manifest.py", snippet)
        == []
    )
    assert len(guard.scan_raw_git_gh_source("ci/_tools/git.py", snippet)) == 1
    assert len(guard.scan_raw_git_gh_source("ci/_tools/async_github.py", snippet)) == 1
    assert guard.is_production_scan_path("ci/workspace_test.py") is True
    assert guard.is_production_scan_path(".github/scripts/test_demo.py") is False


def test_synthetic_tree_red_to_green_and_bidirectional_ratchet(tmp_path: Path) -> None:
    bad_dir = tmp_path / "ci"
    bad_dir.mkdir()
    bad_file = bad_dir / "bad_script.py"
    bad_file.write_text(
        'import subprocess\nsubprocess.run(["git", "status"])\n'
        'run_captured(["gh", "api", "repos/a/b"])\n',
        encoding="utf-8",
    )
    red_violations = guard.check_raw_git_gh_tree(tmp_path)
    assert any("raw `git`" in v for v in red_violations)
    assert any("raw `gh`" in v for v in red_violations)

    # Bidirectional zero-slack check: stale non-zero baseline also fails RED.
    bad_file.write_text("# clean file using typed ci/_tools\n", encoding="utf-8")
    assert guard.check_raw_git_gh_tree(tmp_path) == []
    stale_violations = guard.check_raw_git_gh_tree(
        tmp_path, git_baseline={"ci/bad_script.py": 1}
    )
    assert any("stale baseline entry" in v for v in stale_violations)


def test_async_github_boundary_rejects_sync_methods_and_blocking_resolve() -> None:
    bad_async_gh = """
class AsyncGitHubReadClient:
    def view_release(self) -> str:
        return "nope"
"""
    violations = guard.audit_python_async_source(
        "ci/_tools/async_github.py", bad_async_gh
    )
    assert any("pyright: strict" in v for v in violations)
    assert any("AsyncGitHubReadClient.view_release" in v for v in violations)

    bad_manifest = """
# pyright: strict
from pathlib import Path
def render(p: Path) -> Path:
    return p.resolve()
"""
    manifest_violations = guard.audit_python_async_source(
        "ci/_tools/async_github_manifest.py", bad_manifest
    )
    assert any(".resolve()" in v for v in manifest_violations)

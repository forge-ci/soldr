"""Repo-wide CI guard banning ZCCACHE_DISABLE everywhere (forge-ci/soldr#5769).

ZCCACHE_DISABLE=1 bypassed both the embedded compile cache and daemon admission
control, hiding root-cause bugs and overloading shared hosts. Per the #5756 /
#5769 operator directive, `soldr` hard-rejects truthy `ZCCACHE_DISABLE`, every
recommendation and workflow/script/skill usage is removed, and only the tiny
allowlist below (CLI rejection logic, negative guard tests, env-key registry,
and ban documentation) may mention `ZCCACHE_DISABLE`.
"""

from __future__ import annotations

import re
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]

SCAN_DIRS: tuple[str, ...] = (
    ".github/workflows",
    ".github/scripts",
    "ci",
    ".claude",
    "docs",
    "crates",
)

SCAN_FILES: tuple[str, ...] = (
    "action.yml",
    "lint",
)

VENDORED_WORKFLOW_DIRS: tuple[str, ...] = (
    "_vender/zccache/.github",
    "_vender/zccache/ci/docker",
)

SKIP_DIR_NAMES: frozenset[str] = frozenset(
    {
        ".git",
        "target",
        "__pycache__",
        ".pytest_cache",
        "node_modules",
        "_vender",
    }
)

# Exact, shrink-only allowlist of files under SCAN_DIRS permitted to contain
# the literal `ZCCACHE_DISABLE` (enforcement, negative guards, env registry,
# or ban/historical notes — never a recommendation or active bypass).
ALLOWED_ZCCACHE_DISABLE_FILES: frozenset[str] = frozenset(
    {
        # Claude shell hook blocking ZCCACHE_DISABLE + its unit tests.
        ".claude/hooks/tool_guard.py",
        ".claude/hooks/test_tool_guard.py",
        # Historical docstring referencing the soldr#2740 env-flag parser bug
        # (`ZCCACHE_DISABLE=off`, not `=1`).
        ".github/scripts/env_flag_boundary.py",
        # CLI hard-rejection & child-env scrubbing + unit tests.
        "crates/soldr-cli/src/cargo_front_door/environment_and_cleanup.rs",
        "crates/soldr-cli/src/cargo_front_door/cargo_abort_log_tests.rs",
        "crates/soldr-cli/src/cargo_front_door/timeout_tests.rs",
        "crates/soldr-cli/src/multicall.rs",
        "crates/soldr-cli/src/soldr_main.rs",
        # Negative diagnostic guards asserting ZCCACHE_DISABLE is never advised.
        "crates/soldr-cli-diagnostics/src/compile_diagnostics.rs",
        "crates/soldr-cli/src/session_transport/failure.rs",
        "crates/soldr-daemon/src/daemon/wait_heartbeat.rs",
        # Daemon spawn env filter proving ZCCACHE_DISABLE is never forwarded.
        "crates/soldr-daemon/src/daemon/lifecycle/README.md",
        "crates/soldr-daemon/src/daemon/lifecycle/spawn_env.rs",
        "crates/soldr-daemon/src/daemon/lifecycle/spawn_env_tests.rs",
        # Integration tests asserting CLI rejection / env scrubbing.
        "crates/soldr-cli/tests/cargo_front_door/cli_cargo_basic.rs",
        "crates/soldr-cli/tests/cargo_front_door/cli_dylint_wrapper.rs",
        "crates/soldr-cli/tests/common/mod.rs",
        # Typed EnvKey registry + historical env-flag docstring.
        "crates/soldr-core/src/core/env_flag.rs",
        "crates/soldr-core/src/core/env_keys.rs",
        "docs/env.json",
        # Docs explicitly recording the ban (required by env_registry_guard)
        # and historical soldr#2740 parser bug postmortem.
        "docs/API.md",
        "docs/knowledge/zero-stringly-values.md",
    }
)

ASSIGNMENT_ONE_RE = re.compile(
    r"""ZCCACHE_DISABLE\s*(?:=\s*["']?1["']?|:\s*["']?1["']?)"""
)


def _iter_repo_files(root: Path) -> list[Path]:
    files: list[Path] = []
    if not root.exists():
        return files
    for path in sorted(root.rglob("*")):
        if not path.is_file():
            continue
        if any(part in SKIP_DIR_NAMES for part in path.relative_to(REPO_ROOT).parts):
            continue
        files.append(path)
    return files


def _read_text(path: Path) -> str | None:
    try:
        return path.read_text(encoding="utf-8")
    except UnicodeDecodeError:
        return None


def _iter_scan_targets() -> list[Path]:
    paths: list[Path] = []
    for rel_dir in SCAN_DIRS:
        paths.extend(_iter_repo_files(REPO_ROOT / rel_dir))
    for rel_file in SCAN_FILES:
        candidate = REPO_ROOT / rel_file
        if candidate.is_file():
            paths.append(candidate)
    return paths


def test_no_zccache_disable_outside_allowlist() -> None:
    violations: list[str] = []
    for path in _iter_scan_targets():
        rel = path.relative_to(REPO_ROOT).as_posix()
        if rel in ALLOWED_ZCCACHE_DISABLE_FILES:
            continue
        text = _read_text(path)
        if text is None or "ZCCACHE_DISABLE" not in text:
            continue
        for line_no, line in enumerate(text.splitlines(), 1):
            if "ZCCACHE_DISABLE" in line:
                violations.append(f"{rel}:{line_no}: {line.strip()}")

    assert not violations, (
        "ZCCACHE_DISABLE is banned across workflows, scripts, skills, docs, "
        "and non-guard sources (forge-ci/soldr#5769, #5834). Found unexpected "
        "occurrences:\n" + "\n".join(violations)
    )


def test_no_zccache_disable_equals_one_in_workflows_scripts_skills_docs() -> None:
    violations: list[str] = []
    paths: list[Path] = []
    for rel_dir in (
        ".github/workflows",
        ".github/scripts",
        "ci",
        ".claude/skills",
        "docs",
    ):
        paths.extend(_iter_repo_files(REPO_ROOT / rel_dir))
    for rel_file in SCAN_FILES:
        candidate = REPO_ROOT / rel_file
        if candidate.is_file():
            paths.append(candidate)
    for path in paths:
        rel = path.relative_to(REPO_ROOT).as_posix()
        text = _read_text(path)
        if text is None:
            continue
        for line_no, line in enumerate(text.splitlines(), 1):
            if ASSIGNMENT_ONE_RE.search(line):
                violations.append(f"{rel}:{line_no}: {line.strip()}")

    assert not violations, (
        "ZCCACHE_DISABLE=1 must never appear in workflows, scripts, action.yml, "
        "lint, skills, or docs (forge-ci/soldr#5769, #5834):\n" + "\n".join(violations)
    )


def test_no_zccache_disable_equals_one_in_vendored_workflows_and_gate_scripts() -> None:
    violations: list[str] = []
    for rel_dir in VENDORED_WORKFLOW_DIRS:
        root = REPO_ROOT / rel_dir
        if not root.exists():
            continue
        for path in sorted(root.rglob("*")):
            if not path.is_file():
                continue
            rel = path.relative_to(REPO_ROOT).as_posix()
            text = _read_text(path)
            if text is None:
                continue
            for line_no, line in enumerate(text.splitlines(), 1):
                if line.lstrip().startswith("#"):
                    continue
                if ASSIGNMENT_ONE_RE.search(line):
                    violations.append(f"{rel}:{line_no}: {line.strip()}")

    assert not violations, (
        "ZCCACHE_DISABLE=1 must not appear in vendored workflows or gate scripts "
        "(ADV-7-01, forge-ci/soldr#5834):\n" + "\n".join(violations)
    )


def test_vendored_unavailable_hint_does_not_recommend_zccache_disable() -> None:
    unavailable = (
        REPO_ROOT
        / "_vender/zccache/crates/zccache-cli-core/src/cli/commands/wrap/unavailable.rs"
    )
    text = unavailable.read_text(encoding="utf-8")
    assert "ZCCACHE_DISABLE=1" not in text, (
        f"{unavailable.relative_to(REPO_ROOT)} must not recommend ZCCACHE_DISABLE=1"
    )


def test_allowlist_entries_exist_and_stay_minimal() -> None:
    stale: list[str] = []
    for rel in sorted(ALLOWED_ZCCACHE_DISABLE_FILES):
        path = REPO_ROOT / rel
        if not path.is_file():
            stale.append(f"{rel} (missing)")
            continue
        text = _read_text(path)
        if text is None or "ZCCACHE_DISABLE" not in text:
            stale.append(f"{rel} (no longer contains ZCCACHE_DISABLE)")
    assert not stale, (
        "Shrink ALLOWED_ZCCACHE_DISABLE_FILES in tests/test_ban_zccache_disable.py "
        "to remove stale entries:\n" + "\n".join(stale)
    )

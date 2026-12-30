#!/usr/bin/env python3
"""Zero-slack YAML & shell indirect-launch and raw-tool guard (soldr#5521, soldr#5719).

Fast (<1s), stdlib-only structural guard enforcing five rules across
``.github/workflows/*.yml``, ``.github/actions/*/action.yml``, ``action.yml``,
and ``.github/scripts/*.sh``:

- ``WSH-001`` (zero tolerance, baseline 0): indirect shell/interpreter launchers
  (``python -c``, ``python3 -c``, ``sh -c``, ``bash -c``, ``eval``) in host
  workflow ``run:`` blocks, composite actions, and ``.github/scripts/*.sh``.
- ``WSH-002`` (zero tolerance, baseline 0): unverified raw ``curl`` / ``wget``
  in host workflow ``run:`` steps (route through ``download_large_asset.sh``,
  ``download_catalogued_asset.py``, or ``fetch_catalogued_nextest.py``).
- ``WSH-003`` (zero tolerance, baseline 0): unresolved dynamic or
  variable-indirected executable launches (e.g. ``tool=curl; "$tool" ...``)
  outside documented adapter/passthrough boundaries.
- ``WSH-004`` (exact bidirectional zero-slack ratchet): raw ``gh`` invocations
  in host workflow ``run:`` steps (pinned strictly to the 2 documented
  no-checkout ``gh run cancel`` sentinels in ``ci.yml``).
- ``WSH-005`` (exact bidirectional zero-slack ratchet): raw ``git`` invocations
  in host workflow ``run:`` steps, composite actions (outside
  ``.github/actions/windows-long-paths/action.yml``), and
  ``.github/scripts/*.sh`` (pinned strictly to verified remaining
  bootstrap/packaging sites, 0 slack).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import shlex
import sys
from collections import Counter
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, assert_never

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"workflow_shell_tool_guard.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

_SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = _SCRIPTS_DIR.parents[1]
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))  # pyright: ignore[reportSysPathMutation]

from _script_loader import load_script_module  # noqa: E402
from _yaml_shell_scan import (  # noqa: E402  # pylint: disable=wrong-import-position
    NumberedLine,
    ShellHit,
    ToolFamily,
    YamlRunBlock,
    YamlRunSurface,
    extract_yaml_run_blocks,
    join_continuations,
    scan_shell_lines,
    scan_shell_source,
    scan_yaml_source,
    surface_wire,
    tool_family_wire,
)

WINDOWS_LONG_PATHS_OWNER = ".github/actions/windows-long-paths/action.yml"
DOWNLOAD_ADAPTER_SCRIPT = ".github/scripts/download_large_asset.sh"
PASSTHROUGH_SHELL_SCRIPTS: frozenset[str] = frozenset(
    {
        ".github/scripts/cargo_via_soldr_rustup.sh",
        ".github/scripts/nextest_wrapper.sh",
        ".github/scripts/run_with_ts.sh",
    }
)

# Exact bidirectional zero-slack baselines (updated with migrations; never add slack).
RAW_GH_BASELINE: dict[str, int] = {
    ".github/workflows/ci.yml": 2,
}

# Verified remaining bootstrap/packaging git sites (bidirectional zero-slack).
RAW_GIT_BASELINE: dict[str, int] = {
    ".github/actions/cache-delta-experiment/action.yml": 1,
    ".github/workflows/_bootstrap-e2e.yml": 1,
    ".github/workflows/_ci-cross-build-linux.yml": 1,
    ".github/workflows/_ci-target-run.yml": 3,
    ".github/workflows/auto-release.yml": 1,
    ".github/workflows/cross-compile-all-targets.yml": 2,
}

_CONFIG_SUBSTR = "config"
_LONGPATHS_SUBSTR = "longpaths"


class GuardRule(Enum):
    """Stable guard rule IDs for YAML & shell command boundary checks."""

    WSH_001 = "WSH-001"
    WSH_002 = "WSH-002"
    WSH_003 = "WSH-003"
    WSH_004 = "WSH-004"
    WSH_005 = "WSH-005"


# stringly: edge
def rule_wire(rule: GuardRule) -> str:
    return rule.value


@dataclass(frozen=True)
class ReplacementAdvice:
    """Actionable replacement and rationale for a guard violation."""

    replacement: str
    rationale: str


@dataclass(frozen=True)
class GuardViolation:
    """One actionable policy finding emitted by ``workflow_shell_tool_guard.py``."""

    path: str
    line: int
    rule: GuardRule
    family: ToolFamily
    operation: str
    replacement: str
    rationale: str

    def format_line(self) -> str:
        return (
            f"{self.path}:{self.line} [{rule_wire(self.rule)}] {self.operation} "
            f"-> use {self.replacement} ({self.rationale})"
        )


@dataclass(frozen=True)
class RatchetVerdict:
    """Bidirectional zero-slack ratchet outcome."""

    exceeded: tuple[str, ...]
    stale: tuple[str, ...]


def _replacement_for(hit: ShellHit) -> ReplacementAdvice:
    match hit.family:
        case ToolFamily.PYTHON_C | ToolFamily.SHELL_C | ToolFamily.EVAL:
            return ReplacementAdvice(
                "a typed, unit-tested Python module under .github/scripts/ or ci/",
                "inline code strings and eval bypass static typing, ruff, and auditability",
            )
        case ToolFamily.CURL | ToolFamily.WGET:
            return ReplacementAdvice(
                ".github/scripts/download_large_asset.sh, download_catalogued_asset.py, "
                "or fetch_catalogued_nextest.py",
                "unverified curl/wget bypasses SHA-256 verification and stall/resume policy",
            )
        case ToolFamily.GH:
            return ReplacementAdvice(
                "ci._tools.AsyncGitHubReadClient / AsyncGitHubMutationClient",
                "typed async GitHub client enforces pagination, redaction, and deadlines",
            )
        case ToolFamily.GIT:
            if _CONFIG_SUBSTR in hit.operation and _LONGPATHS_SUBSTR in hit.operation:
                return ReplacementAdvice(
                    "uses: ./.github/actions/windows-long-paths",
                    "shared composite action owns post-checkout Windows long-paths setup",
                )
            return ReplacementAdvice(
                "ci._tools.AsyncGitClient (or ./.github/actions/windows-long-paths)",
                "typed async Git client enforces sealed argv manifests and clean auth",
            )
        case ToolFamily.DYNAMIC_UNRESOLVED:
            return ReplacementAdvice(
                "an explicit typed adapter or fixed executable path",
                "dynamic variable-indirected executables cannot be audited statically",
            )
        case _:
            assert_never(hit.family)


def _is_exempt_hit(hit: ShellHit) -> bool:
    if hit.surface is YamlRunSurface.WITH_RUN:
        return True
    if hit.path == WINDOWS_LONG_PATHS_OWNER and hit.family is ToolFamily.GIT:
        return True
    if hit.path == DOWNLOAD_ADAPTER_SCRIPT and hit.family is ToolFamily.CURL:
        return True
    return (
        hit.path in PASSTHROUGH_SHELL_SCRIPTS
        and hit.family is ToolFamily.DYNAMIC_UNRESOLVED
    )


def _rule_for_hit(hit: ShellHit) -> GuardRule:
    if hit.indirect:
        return GuardRule.WSH_003
    match hit.family:
        case ToolFamily.PYTHON_C | ToolFamily.SHELL_C | ToolFamily.EVAL:
            return GuardRule.WSH_001
        case ToolFamily.CURL | ToolFamily.WGET:
            return GuardRule.WSH_002
        case ToolFamily.DYNAMIC_UNRESOLVED:
            return GuardRule.WSH_003
        case ToolFamily.GH:
            return GuardRule.WSH_004
        case ToolFamily.GIT:
            return GuardRule.WSH_005
        case _:
            assert_never(hit.family)


def evaluate_hits(hits: Sequence[ShellHit]) -> tuple[GuardViolation, ...]:
    """Convert raw ``ShellHit`` records into policy violations (excluding allowed fixtures/owners)."""
    violations: list[GuardViolation] = []
    for hit in hits:
        if _is_exempt_hit(hit):
            continue
        advice = _replacement_for(hit)
        violations.append(
            GuardViolation(
                path=hit.path,
                line=hit.line,
                rule=_rule_for_hit(hit),
                family=hit.family,
                operation=hit.operation,
                replacement=advice.replacement,
                rationale=advice.rationale,
            )
        )
    return tuple(
        sorted(
            violations, key=lambda v: (v.path, v.line, rule_wire(v.rule), v.operation)
        )
    )


def scan_repository(root: Path = REPO_ROOT) -> tuple[GuardViolation, ...]:
    """Scan all workflow YAML, composite actions, and ``.github/scripts/*.sh``."""
    all_hits: list[ShellHit] = []
    workflows_dir = root / ".github" / "workflows"
    if workflows_dir.is_dir():
        for path in sorted(workflows_dir.glob("*.yml")):
            rel = path.relative_to(root).as_posix()
            all_hits.extend(scan_yaml_source(rel, path.read_text(encoding="utf-8")))

    actions_dir = root / ".github" / "actions"
    if actions_dir.is_dir():
        for path in sorted(actions_dir.rglob("action.yml")):
            rel = path.relative_to(root).as_posix()
            all_hits.extend(scan_yaml_source(rel, path.read_text(encoding="utf-8")))

    root_action = root / "action.yml"
    if root_action.is_file():
        all_hits.extend(
            scan_yaml_source("action.yml", root_action.read_text(encoding="utf-8"))
        )

    scripts_dir = root / ".github" / "scripts"
    if scripts_dir.is_dir():
        for path in sorted(scripts_dir.glob("*.sh")):
            rel = path.relative_to(root).as_posix()
            all_hits.extend(scan_shell_source(rel, path.read_text(encoding="utf-8")))

    return evaluate_hits(all_hits)


def evaluate_bidirectional_ratchet(
    label: str,
    actual: Counter[str],
    baseline: dict[str, int],
) -> RatchetVerdict:
    """Enforce exact bidirectional zero-slack counts (fail on growth AND stale ceilings)."""
    exceeded: list[str] = []
    stale: list[str] = []
    for path in sorted(set(actual) | set(baseline)):
        count = actual.get(path, 0)
        allowed = baseline.get(path, 0)
        if count > allowed:
            exceeded.append(
                f"{label}: {path} has {count} violation(s) (baseline {allowed})"
            )
        elif count < allowed:
            stale.append(
                f"{label}: {path} dropped to {count} "
                f"(stale baseline {allowed} — tighten to {count})"
            )
    return RatchetVerdict(exceeded=tuple(exceeded), stale=tuple(stale))


def _append_ratchet_failures(
    failures: list[str],
    label: str,
    rule: GuardRule,
    violations: Sequence[GuardViolation],
    baseline: dict[str, int],
) -> None:
    counts: Counter[str] = Counter(v.path for v in violations if v.rule is rule)
    verdict = evaluate_bidirectional_ratchet(label, counts, baseline)
    failures.extend(verdict.exceeded)
    failures.extend(verdict.stale)
    if verdict.exceeded:
        for item in violations:
            if item.rule is rule and counts[item.path] > baseline.get(item.path, 0):
                failures.append(f"  detail: {item.format_line()}")


SHELL_OUTPUT_COMMANDS = frozenset({"echo", "printf"})
REPLAY_SUBCOMMAND = "replay-nextest"
REPLAY_COLORS = {
    "CARGO_TERM_COLOR": "always",
    "FORCE_COLOR": "1",
    "CLICOLOR_FORCE": "1",
    "PY_COLORS": "1",
}


def replay_color_failures(path: str, lines: Sequence[NumberedLine]) -> list[str]:
    """Check the actual execution command, ignoring list probes, echoes and comments."""
    failures: list[str] = []
    for line in join_continuations(lines):
        if REPLAY_SUBCOMMAND not in line.text:
            continue
        try:
            argv = shlex.split(line.text.lstrip().removeprefix("("))
        except ValueError as exc:
            failures.append(f"{path}:{line.lineno} cannot parse replay command ({exc})")
            continue
        if REPLAY_SUBCOMMAND not in argv or not any(
            argv[i : i + 3] == ["--", "nextest", "run"] for i in range(len(argv))
        ):
            continue
        env: dict[str, str] = {}
        command = ""
        for arg in argv:
            key, sep, value = arg.partition("=")
            if not sep:
                command = arg
                break
            env[key] = value
        if command in SHELL_OUTPUT_COMMANDS:
            continue
        for key, value in REPLAY_COLORS.items():
            if env.get(key) != value:
                failures.append(
                    f"{path}:{line.lineno} [native-test-color] prefix the nextest replay with {key}={value}"
                )
    return failures


def check_replay_colors(root: Path) -> list[str]:
    failures: list[str] = []
    for path in sorted((root / ".github/workflows").glob("*.y*ml")):
        source = path.read_text(encoding="utf-8")
        if REPLAY_SUBCOMMAND not in source:
            continue
        for block in extract_yaml_run_blocks(source):
            failures.extend(
                replay_color_failures(path.relative_to(root).as_posix(), block.lines)
            )
    # Recovery boots a single generated guest script, outside the host environment.
    if root.resolve() == REPO_ROOT:
        recovery = load_script_module(root / "ci/macos_recovery_run.py")
        guest: str = recovery.build_guest_script()
        failures.extend(
            replay_color_failures(
                "ci/macos_recovery_run.py (guest script)",
                tuple(
                    NumberedLine(i, line)
                    for i, line in enumerate(guest.splitlines(), 1)
                ),
            )
        )
    return failures


def check_repository(
    root: Path = REPO_ROOT,
    *,
    gh_baseline: dict[str, int] | None = None,
    git_baseline: dict[str, int] | None = None,
) -> tuple[str, ...]:
    """Check shell launch policy and color propagation for native test replays."""
    violations = scan_repository(root)
    zero_rules = frozenset({GuardRule.WSH_001, GuardRule.WSH_002, GuardRule.WSH_003})
    failures: list[str] = [
        item.format_line() for item in violations if item.rule in zero_rules
    ]
    _append_ratchet_failures(
        failures,
        "WSH-004 raw gh",
        GuardRule.WSH_004,
        violations,
        RAW_GH_BASELINE if gh_baseline is None else gh_baseline,
    )
    _append_ratchet_failures(
        failures,
        "WSH-005 raw git",
        GuardRule.WSH_005,
        violations,
        RAW_GIT_BASELINE if git_baseline is None else git_baseline,
    )
    failures.extend(check_replay_colors(root))
    return tuple(failures)


class _CliArgs(NamedTuple):
    root: Path
    report: bool


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(root=raw.root, report=raw.report)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=REPO_ROOT)
    parser.add_argument(
        "--report",
        action="store_true",
        help="Print every detected WSH-001..WSH-005 site and per-file counts.",
    )
    args = parse_cli_args(parser, argv)

    violations = scan_repository(args.root)
    if args.report:
        for item in violations:
            print(item.format_line())
        counts_by_rule: Counter[str] = Counter(rule_wire(v.rule) for v in violations)
        print(f"Summary by rule: {dict(sorted(counts_by_rule.items()))}")
        git_by_file: Counter[str] = Counter(
            v.path for v in violations if v.rule is GuardRule.WSH_005
        )
        print(f"WSH-005 raw git by file: {dict(sorted(git_by_file.items()))}")
        for failure in check_replay_colors(args.root):
            print(failure)
        return 0

    failures = check_repository(args.root)
    if failures:
        print("workflow-shell-tool-guard: FAILED", file=sys.stderr)
        for line in failures:
            print(f"  - {line}", file=sys.stderr)
        return 1

    gh_total = sum(RAW_GH_BASELINE.values())
    git_total = sum(RAW_GIT_BASELINE.values())
    print(
        f"workflow-shell-tool-guard: ok "
        f"(native-test-color=0, WSH-001/002/003=0/0/0, WSH-004 gh={gh_total}, WSH-005 git={git_total})"
    )
    return 0


__all__ = [
    "DOWNLOAD_ADAPTER_SCRIPT",
    "PASSTHROUGH_SHELL_SCRIPTS",
    "RAW_GH_BASELINE",
    "RAW_GIT_BASELINE",
    "REPO_ROOT",
    "WINDOWS_LONG_PATHS_OWNER",
    "GuardRule",
    "GuardViolation",
    "NumberedLine",
    "RatchetVerdict",
    "ReplacementAdvice",
    "ShellHit",
    "ToolFamily",
    "YamlRunBlock",
    "YamlRunSurface",
    "check_repository",
    "evaluate_bidirectional_ratchet",
    "evaluate_hits",
    "extract_yaml_run_blocks",
    "main",
    "rule_wire",
    "scan_repository",
    "scan_shell_lines",
    "scan_shell_source",
    "scan_yaml_source",
    "surface_wire",
    "tool_family_wire",
]

if __name__ == "__main__":
    raise SystemExit(main())

"""Split hosted lint without changing the set of checks a receipt covers."""

from __future__ import annotations

import argparse
import os
from enum import Enum
from typing import NamedTuple


class LintPart(Enum):
    BOTH = "both"
    PYTHON = "python"
    RUST = "rust"

    def includes(self, *, rust: bool) -> bool:
        return self is LintPart.BOTH or (self is LintPart.RUST) == rust


def add_lint_parts(parser: argparse.ArgumentParser) -> None:
    group = parser.add_mutually_exclusive_group()
    for part in (LintPart.PYTHON, LintPart.RUST):
        group.add_argument(
            f"--just-{lane_wire(part)}",
            action="store_const",
            const=part,
            dest="lint_part",
            default=LintPart.BOTH,
            help=f"Run the {lane_wire(part)} part of the hosted lint gate",
        )


class Lane(Enum):
    """GATE-007 cacheable local-gate lanes."""

    PY_STATIC = "py-static"
    GUARDS = "guards"
    RUST = "rust"
    CROSS = "cross"
    WINE = "wine"
    WINVM = "winvm"
    TESTS = "tests"
    PYTHON_TESTS = "python-tests"


class CompileProof(Enum):
    REQUIRED = "true"
    DEFERRED = "false"


class LaneSelector(Enum):
    """CLI `--lane` selection (either an individual lane or an alias)."""

    ALL = "all"
    LINT = "lint"
    PY_POLICY = "py-policy"
    PYTHON_PACKAGE = "python-package"
    ATTEST_GUARDS = "attest-guards"


class GitHubEvent(Enum):
    """Relevant GitHub Actions event categories for diff-ratchet selection."""

    NONE = ""
    PULL_REQUEST = "pull_request"
    MERGE_GROUP = "merge_group"
    OTHER = "other"


def parse_github_event(raw: str) -> GitHubEvent:
    stripped = raw.strip()
    if not stripped:
        return GitHubEvent.NONE
    if stripped == "pull_request":
        return GitHubEvent.PULL_REQUEST
    if stripped == "merge_group":
        return GitHubEvent.MERGE_GROUP
    return GitHubEvent.OTHER


# stringly: edge
def lane_wire(lane: Lane | LaneSelector | LintPart) -> str:
    return lane.value


def parse_lane_selector(raw: str) -> Lane | LaneSelector:
    for sel in LaneSelector:
        if lane_wire(sel) == raw:
            return sel
    for lane in Lane:
        if lane_wire(lane) == raw:
            return lane
    raise ValueError(f"unknown lane: {raw!r}")


# GATE-007 lanes (zackees/ci.yml#177), split along input boundaries so each
# can be cached on its own: Python linters read only Python; guards scan the
# whole repository; rust runs CI/dependency policy and compiles the workspace;
# tests runs the suite in a private soldr root.
LANES: tuple[Lane, ...] = tuple(Lane)


class RustLintScope(Enum):
    UNSET = ""
    SKIP_NO_RUST = "skip_no_rust"
    HOST_ONLY = "host_only"
    FULL_CROSS = "full_cross"

    def to_wire(self) -> str:
        return self.value


class _CliArgs(NamedTuple):
    lane: Lane | LaneSelector
    list: bool
    prune: bool
    jobs: int
    base_ref: str | None
    compile_proof: CompileProof
    rust_lint_scope: RustLintScope
    lint_part: LintPart


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        lane=parse_lane_selector(raw.lane),
        list=raw.list,
        prune=raw.prune,
        jobs=raw.jobs,
        base_ref=raw.base_ref,
        compile_proof=raw.compile_proof,
        rust_lint_scope=RustLintScope(raw.rust_lint_scope),
        lint_part=raw.lint_part,
    )


def gate_parser(description: str | None) -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=description, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    add_lint_parts(parser)
    lane_choices = (
        lane_wire(LaneSelector.ALL),
        lane_wire(LaneSelector.LINT),
        lane_wire(LaneSelector.PY_POLICY),
        lane_wire(LaneSelector.PYTHON_PACKAGE),
        lane_wire(LaneSelector.ATTEST_GUARDS),
        *(lane_wire(lane) for lane in LANES),
    )
    parser.add_argument(
        "--lane",
        choices=lane_choices,
        default=lane_wire(LaneSelector.ALL),
        help="one GATE-007 lane, or `lint` (= the remote Lint job: py-static + guards)",
    )
    parser.add_argument("--list", action="store_true", help="print the checks and exit")
    parser.add_argument(
        "--prune",
        action="store_true",
        help="prune idle/old local-gate sandboxes under ~/.cache/soldr-local-gate and exit",
    )
    parser.add_argument("--jobs", type=int, default=min(8, os.cpu_count() or 2))
    parser.add_argument(
        "--base-ref",
        default=None,
        help="git base ref or commit SHA for merge-base ratchets",
    )
    parser.add_argument(
        "--compile-proof",
        type=CompileProof,
        default=CompileProof.REQUIRED,
        help="Use the trusted planner decision shared with hosted driver setup",
    )
    parser.add_argument(
        "--rust-lint-scope",
        default=RustLintScope.UNSET.to_wire(),
        choices=tuple(scope.to_wire() for scope in RustLintScope),
        help="typed Rust lint scope from CiPlan (forwarded to ci/push_rust_lint.py)",
    )
    return parser

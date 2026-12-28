#!/usr/bin/env python3
"""Tree-level raw process-spawn guard (soldr#2442 slice 4).

The broker-fronted design's containment story depends on knowing every place
soldr creates a child process: the broker is the sole daemon placer, the cargo
front door owns the single sanctioned broker spawn, and everything else is a
tool child (cargo, rustup, installers) that must stay inside its documented
module. The `ban_raw_process_creation` dylint enforces the strict rule inside
`crates/soldr-daemon` (spawns only via `running_process::spawn`); this guard
extends *visibility* to every production crate: a new raw `.spawn()` call site
anywhere under `crates/*/src` fails Lint by name until it is either routed
through an existing sanctioned module or added to the allowlist below with a
justification — the same reviewed-decision property as running-process's own
`ci/spawn_path_guard.py`.

Counting is per file rather than per line so refactors inside an allowlisted
module do not churn the manifest; adding a spawn to a *new* file, or growing a
file's count, is exactly the event that needs review.

The same guard reserves detached sweep launches and systemd scopes for
their owning launchers, along with the persistent daemon launch API. These
source checks catch direct references and imports of the named APIs.

Test-only code is out of scope: `*_tests.rs` siblings, `tests/` directories,
and dylint `ui/` fixtures are skipped.
"""

from __future__ import annotations

import re
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
CRATES = REPO_ROOT / "crates"

# `.spawn()` with empty parens is the process-spawn signature:
# `std::process::Command::spawn` and tokio's process spawn take no
# arguments, while `thread::spawn(closure)` / `tokio::spawn(future)` do.
SPAWN = re.compile(r"\.spawn\(\)")
DETACHED_SPAWN = re.compile(r"\bspawn_detached\b")
DAEMON_SPAWN = re.compile(r"\bspawn_daemon(?:_\w+)?\b")
DAEMON_COMMAND = re.compile(r"\bdaemon_command\b")
SYSTEMD_RUN = re.compile(r'"(?:[^"\n]*/)?systemd-run"')
DETACHED_SWEEP = "crates/soldr-cli/src/gc/auto.rs"
SYSTEMD_DAEMON_SCOPE = "crates/soldr-platform/src/platform_linux/process/spawn.rs"
DAEMON_LAUNCHERS = frozenset(
    f"crates/soldr-cli/src/{name}.rs"
    for name in ("broker_launcher", "broker_spawn", "pair_cmd", "tailnet_cmd")
)
PLATFORM_SPAWN_MODULES = frozenset(
    f"crates/soldr-platform/src/{platform}/process/spawn.rs"
    for platform in ("platform", "platform_linux", "platform_macos", "platform_win")
)
BROKER_LAUNCHER = "crates/soldr-cli/src/broker_launcher.rs"
LIFETIME_RULES = (
    (
        DETACHED_SPAWN,
        PLATFORM_SPAWN_MODULES | {DETACHED_SWEEP},
        "the coalesced auto-GC sweeper",
    ),
    (DAEMON_SPAWN, DAEMON_LAUNCHERS, "the broker, desktop, and tailnet launchers"),
    (
        DAEMON_COMMAND,
        PLATFORM_SPAWN_MODULES | {BROKER_LAUNCHER},
        "the broker launcher",
    ),
    (SYSTEMD_RUN, {SYSTEMD_DAEMON_SCOPE}, "the shared daemon scope"),
)


@dataclass(frozen=True)
class AllowedSpawns:
    """One allowlist entry: repo-relative path (forward slashes), expected count,
    and the justification for the raw spawn(s)."""

    path: str
    count: int
    justification: str


@dataclass(frozen=True)
class SpawnCount:
    """The raw `.spawn()` count found in one production source file."""

    path: str
    count: int


# Growing a count or adding a file is a reviewed decision (soldr#2442
# slice 4); shrinking is always allowed and should update the entry.
ALLOWLIST: tuple[AllowedSpawns, ...] = (
    # Note: the sanctioned front-door broker spawn (broker_spawn.rs) and
    # every soldr-daemon child go through running_process::spawn* and are
    # deliberately NOT in this list — the guard exists so raw spawns cannot
    # appear beside them.
    AllowedSpawns(
        "crates/soldr-cli/src/cargo_front_door/debug_trace.rs",
        2,
        "the front door's single spawn choke point (soldr#2546 "
        "spawn_traced, enabled + disabled arms): every cargo child in "
        "output_capture / history_and_timeout routes through it",
    ),
    AllowedSpawns(
        "crates/soldr-cli/src/fetch_overlap.rs",
        1,
        "soldr#1543 dependency prefetch (cargo fetch), sequenced after "
        "toolchain provisioning by soldr#2618",
    ),
    AllowedSpawns(
        "crates/soldr-cli/src/lint_cmd.rs",
        1,
        "parallel lint-deps children (soldr re-exec per dependency tool)",
    ),
    AllowedSpawns(
        "crates/soldr-cli/src/lint_steps.rs",
        1,
        "soldr lint extra repo commands and porcelain step children "
        "(soldr#3958); waits go through wait::wait_for",
    ),
    AllowedSpawns(
        "crates/soldr-cli/src/ci_test/execute.rs",
        1,
        "prescribed ci-test DAG children; every command is a frozen soldr "
        "re-exec and sibling process trees are cancelled on failure",
    ),
    AllowedSpawns(
        "crates/soldr-nextest-wrapper/src/main.rs",
        1,
        "the Nextest wrapper's one test child (soldr#3453); it must own "
        "the child's pipes, session and death signal",
    ),
    AllowedSpawns(
        "crates/soldr-nextest-wrapper/src/dump.rs",
        1,
        "gdb thread dump of a timed-out test (soldr#3453), bounded by "
        "wait-timeout to 12 seconds",
    ),
    AllowedSpawns(
        "crates/soldr-cli/src/dylint_driver.rs",
        1,
        "dylint driver bootstrap through the managed nightly toolchain "
        "(moved out of dylint_toolchain.rs by the soldr#2945 line-ceiling "
        "split; same single version-probe child, unchanged)",
    ),
    AllowedSpawns(
        "crates/soldr-cli/src/gc/holding_process.rs",
        1,
        "gc probe child that holds a target/ handle to test liveness",
    ),
    AllowedSpawns(
        "crates/soldr-core/src/core/installer_watchdog.rs",
        1,
        "watchdog-supervised installer children (rustup/toolchain installs)",
    ),
    AllowedSpawns(
        "crates/soldr-core/src/core/mod.rs",
        1,
        "detached self-relocation helper",
    ),
    AllowedSpawns(
        "crates/soldr-ui/src/process.rs",
        1,
        "soldr-ui bounded live CLI child command (35s timeout + kill_on_drop + pipe drain)",
    ),
    AllowedSpawns(
        "crates/soldr-platform/src/platform/wait.rs",
        4,
        "the timeout-only output_for/status_for facade (soldr#3836), the "
        "terminal-stdin foreground spawn of output_for_observed_with_stdin "
        "(soldr#4994), and spawn_owned_async for managed async tool transport "
        "(soldr#5548)",
    ),
    AllowedSpawns(
        "crates/soldr-cache/src/cache_lib/build_active.rs",
        1,
        "build-activity lease keeper child",
    ),
    AllowedSpawns(
        "crates/soldr-platform/src/platform_linux/process/spawn.rs",
        2,
        "the platform boundary's own spawn primitive (linux) plus the "
        "soldr#3098 fork-window test seam, both under the shared spawn guard",
    ),
    AllowedSpawns(
        "crates/soldr-platform/src/platform_macos/process/spawn.rs",
        2,
        "the platform boundary's own spawn primitive (macos) plus the "
        "soldr#3098 fork-window test seam, both under the shared spawn guard",
    ),
    AllowedSpawns(
        "crates/soldr-platform/src/platform_win/process/spawn.rs",
        2,
        "the platform boundary's own spawn primitive (windows) plus the "
        "soldr#3098 fork-window test seam, both under the shared spawn guard",
    ),
    AllowedSpawns(
        "crates/soldr-platform/src/platform_linux/process/terminate.rs",
        1,
        "process-group terminator helper child (linux)",
    ),
    AllowedSpawns(
        "crates/soldr-daemon/src/daemon/server_runtime.rs",
        1,
        "false positive: tokio-console subscriber Builder::spawn(), not a "
        "process (the dylint enforces the real rule in this crate)",
    ),
)


# stringly: edge
def _has_test_or_ui_segment(parts: list[str]) -> bool:
    return "tests" in parts or "ui" in parts


def is_production_source(path: Path) -> bool:
    rel = path.relative_to(REPO_ROOT).as_posix()
    if "/src/" not in f"/{rel}":
        return False
    if rel.endswith("_tests.rs") or rel.endswith("/tests.rs"):
        return False
    parts = rel.split("/")
    return not _has_test_or_ui_segment(parts)


def spawn_counts() -> list[SpawnCount]:
    counts: list[SpawnCount] = []
    for path in sorted(CRATES.glob("*/src/**/*.rs")):
        if not is_production_source(path):
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        count = sum(1 for _ in SPAWN.finditer(text))
        if count:
            counts.append(SpawnCount(path.relative_to(REPO_ROOT).as_posix(), count))
    return counts


def violations(counts: list[SpawnCount]) -> list[str]:
    problems = []
    allowed = {entry.path: entry for entry in ALLOWLIST}
    found = {entry.path: entry.count for entry in counts}
    for entry in sorted(counts, key=lambda c: c.path):
        expected = allowed.get(entry.path)
        if expected is None:
            problems.append(
                f"{entry.path}: {entry.count} raw .spawn() call(s) in a file with no "
                "allowlist entry — route through a sanctioned module or add "
                "a justified entry (soldr#2442 slice 4)"
            )
        elif entry.count > expected.count:
            problems.append(
                f"{entry.path}: raw .spawn() count grew {expected.count} -> "
                f"{entry.count} — a new spawn site needs review (soldr#2442 slice 4)"
            )
    for rule in sorted(ALLOWLIST, key=lambda r: r.path):
        actual = found.get(rule.path, 0)
        if actual < rule.count:
            problems.append(
                f"{rule.path}: allowlist expects {rule.count} spawn(s) but found "
                f"{actual} — shrink/remove the entry so it cannot mask a "
                "future addition"
            )
    return problems


def lifetime_violations() -> list[str]:
    problems = []
    for path in sorted(CRATES.glob("*/src/**/*.rs")):
        if not is_production_source(path):
            continue
        rel = path.relative_to(REPO_ROOT).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        for pattern, allowed, owner in LIFETIME_RULES:
            if rel in allowed:
                continue
            for match in pattern.finditer(text):
                line_number = text.count("\n", 0, match.start()) + 1
                launch = match.group().strip('"')
                problems.append(
                    f"{rel}:{line_number}: {launch} is reserved for "
                    f"{owner}; use an owned command helper"
                )
    return problems


def main() -> int:
    counts = spawn_counts()
    problems = violations(counts) + lifetime_violations()
    if problems:
        print("spawn-path guard failed:", file=sys.stderr)
        for problem in problems:
            print(f"  - {problem}", file=sys.stderr)
        return 1
    total = sum(entry.count for entry in counts)
    print(
        f"spawn-path guard passed: {total} raw spawn site(s) across "
        f"{len(counts)} allowlisted file(s)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

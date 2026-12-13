#!/usr/bin/env python3
"""CI-surface toolchain-install guard (soldr#4847, ban 2).

soldr#4832 traced corrupted toolchains to installs that ran outside soldr's
per-home lock. Inside the crates that is the job of
`guards::no_rustup_bypass_lint`; this guard covers what the crates cannot
see: workflows, Dockerfiles and shell scripts under `.github/`, `ci/`,
`docker/` and `examples/`.

A line counts when it

- uses a Rust-install action (`dtolnay/rust-toolchain`, ...),
- fetches the rustup installer (`sh.rustup.rs`, `rustup-init`), or
- runs a bare `rustup` install verb (`toolchain install`, `default`,
  `target add`, `component add`) that is not `soldr rustup ...` or a quoted
  soldr driver variable (`"$SOLDR" rustup ...`).

Every file with such a line needs an allowlist entry carrying the expected
count and the reason it cannot go through `soldr toolchain ensure` /
`soldr rustup` -- in practice: soldr does not exist yet at that point, or the
lane deliberately tests without it. A new file, or a higher count, fails by
name. A lower count or a file that no longer matches fails too, so the list
cannot go stale.

Counting is per file so edits inside an allowlisted file do not churn the
list. Comment lines are ignored. `_vender/` is out of scope.
"""

from __future__ import annotations

import re
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCAN_ROOTS = (".github", "ci", "docker", "examples")
EXCLUDED_PARTS = frozenset({"_vender", "node_modules", "target"})

INSTALL = re.compile(
    r"uses:\s*(?:dtolnay/rust-toolchain|actions-rs/toolchain"
    r"|actions-rust-lang/setup-rust-toolchain)\b"
    r"|sh\.rustup\.rs"
    r"|\brustup-init\b"
    r"|(?<!soldr )(?<!\" )(?<![\w.-])rustup\s+"
    r"(?:toolchain\s+install|default|target\s+add|component\s+add)\b"
)


@dataclass(frozen=True)
class InstallCount:
    """One scanned file that installs a toolchain: repo-relative path, line count."""

    path: str
    count: int


@dataclass(frozen=True)
class Allowed:
    """One allowlist entry: repo-relative path, expected line count, reason."""

    path: str
    count: int
    justification: str


BOOTSTRAP_IMAGE = "image build: installs rustup before any soldr exists in the image"
NO_SOLDR_LANE = "runs in an image with no soldr; the lane builds without it"
PERF_BOOTSTRAP = (
    "perf lane bootstrap, already marked `ci-lint: allow RUST-001 bootstrap`"
)

FROM_SOURCE = "builds soldr from source before any soldr exists in the job"
NOT_MIGRATED = "replaceable, not migrated yet (soldr#4846 remaining row)"

ALLOWLIST: tuple[Allowed, ...] = (
    Allowed(".github/workflows/baseline-zero-deps.yml", 1, FROM_SOURCE),
    Allowed(".github/workflows/parent-cache-bench.yml", 1, FROM_SOURCE),
    Allowed(
        ".github/workflows/build-all-from-linux.yml",
        1,
        "driver is the previous released soldr; toolchain, target and "
        "components must land in one fresh install (#2703)",
    ),
    Allowed(".github/workflows/benchmark-stats.yml", 1, PERF_BOOTSTRAP),
    Allowed(".github/workflows/perf-cold-warm.yml", 3, PERF_BOOTSTRAP),
    Allowed(".github/workflows/perf-matrix.yml", 2, PERF_BOOTSTRAP),
    Allowed("ci/act-runner/Dockerfile", 3, BOOTSTRAP_IMAGE),
    Allowed("ci/docker-aarch64-musl-cross/Dockerfile", 1, BOOTSTRAP_IMAGE),
    Allowed("ci/docker-aarch64-windows-msvc-cross/Dockerfile", 2, BOOTSTRAP_IMAGE),
    Allowed("ci/docker-darwin-cross/Dockerfile", 2, BOOTSTRAP_IMAGE),
    Allowed("ci/docker-selfhost-cross/Dockerfile", 2, BOOTSTRAP_IMAGE),
    Allowed("ci/docker-aarch64-musl-cross/build.sh", 3, NO_SOLDR_LANE),
    Allowed("ci/docker-aarch64-windows-msvc-cross/build.sh", 3, NOT_MIGRATED),
    Allowed("ci/docker/profile/run_profile.sh", 2, NOT_MIGRATED),
    Allowed("docker/cook-shared-cache/Dockerfile", 2, NOT_MIGRATED),
    Allowed(
        "examples/docker-cross-win/Dockerfile",
        1,
        "example image on the upstream rust base image; no soldr at that layer",
    ),
)


def is_scanned(path: Path) -> bool:
    """Workflows, shell scripts and Dockerfiles outside vendored trees."""
    if EXCLUDED_PARTS.intersection(path.parts):
        return False
    name = path.name
    return (
        path.suffix in {".yml", ".yaml", ".sh"}
        or name.startswith("Dockerfile")
        or name.endswith(".Dockerfile")
    )


def count_installs(text: str) -> int:
    """Lines of `text` that install a toolchain outside soldr."""
    return sum(
        1
        for line in text.splitlines()
        if not line.lstrip().startswith("#") and INSTALL.search(line)
    )


def install_counts(root: Path = REPO_ROOT) -> tuple[InstallCount, ...]:
    """Files with any matching line, sorted by repo-relative path."""
    counts: list[InstallCount] = []
    for scan_root in SCAN_ROOTS:
        base = root / scan_root
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*")):
            if not path.is_file() or not is_scanned(path.relative_to(root)):
                continue
            try:
                found = count_installs(path.read_text(encoding="utf-8"))
            except UnicodeDecodeError:
                continue
            if found:
                counts.append(InstallCount(path.relative_to(root).as_posix(), found))
    return tuple(sorted(counts, key=lambda item: item.path))


def violations(
    counts: tuple[InstallCount, ...], allowlist: tuple[Allowed, ...] = ALLOWLIST
) -> list[str]:
    """Human-readable problems; empty when the tree matches the allowlist."""
    allowed = {entry.path: entry for entry in allowlist}
    found_paths = {item.path for item in counts}
    problems = []
    for path, found in sorted((item.path, item.count) for item in counts):
        entry = allowed.get(path)
        if entry is None:
            problems.append(
                f"{path}: {found} toolchain install line(s) outside soldr. Use "
                "`soldr toolchain ensure` / `soldr rustup ...`, or add an "
                "allowlist entry with the reason soldr cannot do it here."
            )
        elif found != entry.count:
            problems.append(
                f"{path}: {found} toolchain install line(s), allowlist says "
                f"{entry.count}. Review the change and update the entry."
            )
    for path in sorted(set(allowed) - found_paths):
        problems.append(
            f"{path}: allowlisted but no longer installs a toolchain; drop the entry."
        )
    return problems


def main() -> int:
    problems = violations(install_counts())
    if problems:
        print("toolchain-install guard (soldr#4847):", file=sys.stderr)
        for problem in problems:
            print(f"  {problem}", file=sys.stderr)
        return 1
    print(f"toolchain-install guard: {len(ALLOWLIST)} reviewed file(s), no others.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

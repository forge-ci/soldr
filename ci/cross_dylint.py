"""Per-target Dylint for the local gate's `cross` lane (soldr#3787).

Per-target Dylint is ~90% of the `cross` lane and is redundant for most
diffs: `.github/scripts/platform_cfg_boundary_ratchet.py` (Lint lane) bans
host-platform selection outside `crates/soldr-platform/`, so a `.rs` change in
any other workspace crate compiles identically for every target and the host
Dylint in the `rust` lane already covers it. Cross Clippy is NOT skipped; it
is what catches a target-agnostic edit calling a target-gated API.

Usage: `python ci/cross_dylint.py <target-triple>`. It skips only on proof
(same shape as `ci/wine_lane.py`, soldr#3704) and otherwise runs the exact
command the gate ran before the skip existed.
"""

# pyright: strict

from __future__ import annotations

import asyncio
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
# pylint: disable-next=wrong-import-position
from _tools import (  # noqa: E402 -- script-relative import precedes this
    AsyncSoldrClient,
    AsyncSoldrManifest,
    AsyncSoldrOptions,
    SoldrLintCrossRequest,
    StdioMode,
)
from crate_graph import (  # noqa: E402 -- script-relative import precedes this
    changed_paths,
    parse_crate_path_member,
    workspace_crates,
)

# Files whose content can differ per target: target-specific dependency
# tables, and build scripts branching on CARGO_CFG_TARGET_*.
TARGET_SENSITIVE_FILES = ("Cargo.toml", "build.rs")
PLATFORM_CRATE = "soldr-platform"
# Paths no Rust compile reads: workflows and their scripts, docs, the Python
# test suite (crate fixtures live inside each crate), root Markdown and the
# ci-lint pin. A change there cannot alter any target's Dylint result, so it
# neither blocks a skip nor forces a run. Repo-root `src/` is NOT here: it is
# include_str!'d into soldr-cli (wheel_bundle.rs).
NON_COMPILE_PREFIXES = (".github/", "docs/", "tests/")
NON_COMPILE_ROOT_FILES = ("ci.toml",)


def _non_compile(path: str) -> bool:
    if path.startswith("tests/fixtures/"):
        return False
    if path.startswith(NON_COMPILE_PREFIXES):
        return True
    return "/" not in path and (path.endswith(".md") or path in NON_COMPILE_ROOT_FILES)


def reaches_rust_compile(changed: list[str] | None) -> bool:
    """False only on proof that no changed path is read by any Rust compile."""
    if not changed:
        return True
    return not all(_non_compile(path) for path in changed)


def skip_reason(root: Path, changed: list[str] | None) -> str | None:
    """A logged reason to skip, or None to run (the default)."""
    if not changed:
        return None
    try:
        crates = {c.name for c in workspace_crates(root)}
    except (OSError, ValueError, tomllib.TOMLDecodeError):
        return None
    touched: set[str] = set()
    for path in changed:
        if _non_compile(path):
            continue
        crate_name = parse_crate_path_member(path, crates)
        if crate_name is None:
            return None
        if (
            crate_name == PLATFORM_CRATE
            or path.rsplit("/", 1)[-1] in TARGET_SENSITIVE_FILES
        ):
            return None
        touched.add(crate_name)
    if not touched:
        return (
            "cross dylint: SKIPPED (soldr#3787) -- no change reaches a Rust compile "
            "(workflows, docs, Python tests or the ci-lint pin only)"
        )
    return (
        f"cross dylint: SKIPPED (soldr#3787) -- changes touch only {sorted(touched)}; "
        "the platform-cfg boundary keeps them target-independent, "
        "so host dylint (rust lane) covers them"
    )


# `[workspace.metadata.soldr.lint].dylint_targets` names -> Cargo selectors.
# The same key and spellings `soldr lint` reads (cargo_metadata_soldr.rs).
DYLINT_TARGET_FLAGS = {
    "lib": "--lib",
    "bins": "--bins",
    "tests": "--tests",
    "examples": "--examples",
    "benches": "--benches",
    "all-targets": "--all-targets",
}


def dylint_target_flags(root: Path = ROOT) -> tuple[str, ...]:
    """Cargo target selectors for a workspace Dylint run (soldr#4776).

    Read from `[workspace.metadata.soldr.lint].dylint_targets`, so every
    Dylint entry point checks the same targets; `--all-targets` when unset.
    """
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    lint = manifest.get("workspace", {}).get("metadata", {}).get("soldr", {})
    names = lint.get("lint", {}).get("dylint_targets")
    if not names:
        return ("--all-targets",)
    unknown = [name for name in names if name not in DYLINT_TARGET_FLAGS]
    if unknown:
        raise ValueError(f"unknown dylint_targets entries: {unknown}")
    return tuple(DYLINT_TARGET_FLAGS[name] for name in names)


def _dylint_request(target: str) -> SoldrLintCrossRequest:
    return SoldrLintCrossRequest(target, dylint_target_flags())


def command(target: str) -> list[str]:
    return list(AsyncSoldrManifest().render(_dylint_request(target)).argv)


async def _main_async(argv: list[str]) -> int:
    if len(argv) != 2:
        print("usage: cross_dylint.py <target-triple>", file=sys.stderr)
        return 2
    target = argv[1]
    reason = skip_reason(ROOT, await changed_paths(ROOT))
    if reason is not None:
        print(f"{reason} [{target}]", flush=True)
        return 0
    # Inherit stdout/stderr: no pipe capture (zackees/ci.yml PY-003).
    res = await AsyncSoldrClient(AsyncSoldrOptions(cwd=ROOT)).execute(
        _dylint_request(target),
        cwd=ROOT,
        stdio_mode=StdioMode.INHERIT,
        check=False,
    )
    return res.returncode


def main(argv: list[str]) -> int:
    return asyncio.run(_main_async(argv))


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))

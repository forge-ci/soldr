#!/usr/bin/env python3
"""Fast (<2.5s) local preflight guards executed by `./push` before remote offload (soldr#5463).

Runs the ultra-fast static guards in parallel on every `./push`:
- `.github/scripts/env_access_ratchet.py`
- `.github/scripts/network_access_lint.py`
- `.github/scripts/dynamic_attribute_lint.py`
- `.github/scripts/platform_cfg_boundary_ratchet.py`
- `.github/scripts/check_base_sha_script_compat.py --base-ref <remote>/<base>`
- `.github/scripts/loc_ratchet.py --base-ref <remote>/<base>`

Also runs `.github/scripts/test_target_run_ownership.py` path-scoped ONLY when
the branch diff (or working tree) touches `crates/**/tests/**` or
`ci/target-run-ownership.json` (never unconditional full PyZest).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import re
import sys
import tempfile
import time
from collections.abc import Callable, Mapping, Sequence
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

_ROOT = Path(__file__).resolve().parents[1]
for _p in (_ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    DiffHead,
    Revision,
)

from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

PY_RUN = ("uv", "run", "--no-project", "--python", "3.13")
OWNERSHIP_TEST_REL = ".github/scripts/test_target_run_ownership.py"
OWNERSHIP_MANIFEST_REL = "ci/target-run-ownership.json"
_COMMIT_SHA_RE = re.compile(r"^[0-9a-fA-F]{40}$")


def format_base_ref(remote: str, base: str) -> str:
    """Resolve `base` into a Git revision without mangling full SHAs or qualified refs."""
    cleaned = base.strip()
    if (
        _COMMIT_SHA_RE.fullmatch(cleaned)
        or cleaned.startswith("refs/")
        or cleaned.startswith(f"{remote}/")
    ):
        return cleaned
    return f"{remote}/{cleaned}"


@dataclass(frozen=True)
class PreflightGuard:
    """One fast local preflight guard invocation."""

    name: str
    script_rel: str
    argv: tuple[str, ...]


@dataclass(frozen=True)
class PreflightOutcome:
    """Captured result of one fast preflight guard."""

    guard: PreflightGuard
    returncode: int
    seconds: float
    output: str


async def changed_paths_async(
    root: Path,
    base: str,
    remote: str,
    git: Callable[..., str | None] | None = None,
) -> tuple[str, ...] | None:
    """Return changed repo-relative paths vs `<base_ref>...HEAD` + working tree."""
    base_ref = format_base_ref(remote, base)
    if git is not None:
        diff = git(root, "diff", "--name-only", f"{base_ref}...HEAD")
        if diff is None:
            return None
        status = git(root, "status", "--porcelain") or ""
        paths: list[str] = [line.strip() for line in diff.splitlines() if line.strip()]
        for line in status.splitlines():
            if len(line) > 3:
                paths.append(line[3:].strip())
        return tuple(sorted(set(paths)))
    client = AsyncGitClient(root)
    try:
        diff_items = await client.diff_paths(
            Revision(base_ref),
            DiffHead(),
            triple_dot=True,
            nul_terminated=True,
            no_renames=False,
        )
    except (AsyncGitError, ValueError):
        return None
    try:
        status_items = await client.status_porcelain_paths()
    except AsyncGitError:
        status_items = ()
    return tuple(sorted(set(diff_items) | set(status_items)))


def changed_paths(
    root: Path,
    base: str,
    remote: str,
    git: Callable[..., str | None] | None = None,
) -> tuple[str, ...] | None:
    return asyncio.run(changed_paths_async(root, base, remote, git=git))


# stringly: edge
def touches_target_run_ownership_inputs(paths: Sequence[str] | None) -> bool:
    """True when any changed path touches `crates/**/tests/**` or `ci/target-run-ownership.json`."""
    if paths is None:
        return False
    for raw in paths:
        norm = raw.replace("\\", "/").removeprefix("./")
        if norm == OWNERSHIP_MANIFEST_REL:
            return True
        parts = PurePosixPath(norm).parts
        if len(parts) >= 3 and parts[0] == "crates" and "tests" in parts[1:]:
            return True
    return False


def build_fast_guards(
    root: Path,
    base: str,
    remote: str,
    *,
    include_ownership: bool = False,
) -> tuple[PreflightGuard, ...]:
    """Return the fast local preflight guards present in `root`."""
    base_ref = format_base_ref(remote, base)
    candidates: list[PreflightGuard] = [
        PreflightGuard(
            name="env_access_ratchet",
            script_rel=".github/scripts/env_access_ratchet.py",
            argv=(*PY_RUN, "python", ".github/scripts/env_access_ratchet.py"),
        ),
        PreflightGuard(
            name="network_access_lint",
            script_rel=".github/scripts/network_access_lint.py",
            argv=(*PY_RUN, "python", ".github/scripts/network_access_lint.py"),
        ),
        PreflightGuard(
            name="dynamic_attribute_lint",
            script_rel=".github/scripts/dynamic_attribute_lint.py",
            argv=(
                *PY_RUN,
                "python",
                ".github/scripts/dynamic_attribute_lint.py",
                "--base-ref",
                base_ref,
            ),
        ),
        PreflightGuard(
            name="platform_cfg_boundary_ratchet",
            script_rel=".github/scripts/platform_cfg_boundary_ratchet.py",
            argv=(
                *PY_RUN,
                "python",
                ".github/scripts/platform_cfg_boundary_ratchet.py",
            ),
        ),
        PreflightGuard(
            name="check_base_sha_script_compat",
            script_rel=".github/scripts/check_base_sha_script_compat.py",
            argv=(
                *PY_RUN,
                "python",
                ".github/scripts/check_base_sha_script_compat.py",
                "--base-ref",
                base_ref,
            ),
        ),
        PreflightGuard(
            name="loc_ratchet",
            script_rel=".github/scripts/loc_ratchet.py",
            argv=(
                *PY_RUN,
                "python",
                ".github/scripts/loc_ratchet.py",
                "--base-ref",
                base_ref,
            ),
        ),
    ]
    if include_ownership:
        candidates.append(
            PreflightGuard(
                name="test_target_run_ownership",
                script_rel=OWNERSHIP_TEST_REL,
                argv=(
                    *PY_RUN,
                    "--with",
                    "pyzest==0.2.3",
                    "python",
                    "-m",
                    "pyzest",
                    "-q",
                    OWNERSHIP_TEST_REL,
                ),
            )
        )
    return tuple(guard for guard in candidates if (root / guard.script_rel).is_file())


def _run_one_captured(guard: PreflightGuard, root: Path) -> PreflightOutcome:
    t0 = time.monotonic()
    with tempfile.TemporaryFile() as out:
        proc = run_captured(
            list(guard.argv),
            cwd=root,
            stdout=out,
            stderr=out,
            check=False,
        )
        out.seek(0)
        text = out.read().decode("utf-8", errors="replace")
    return PreflightOutcome(
        guard=guard,
        returncode=proc.returncode,
        seconds=time.monotonic() - t0,
        output=text,
    )


# stringly: edge
def _is_remote_gate_recursion(environ: Mapping[str, str]) -> bool:
    return environ.get("SOLDR_REMOTE_GATE") == "1"


def run_fast_guard_preflight(
    root: Path,
    base: str,
    remote: str,
    environ: Mapping[str, str],
    *,
    runner: Callable[[list[str]], int] | None = None,
    git: Callable[..., str | None] | None = None,
) -> int:
    """Execute `<2.5s` fast static guards in parallel before remote offload."""
    if _is_remote_gate_recursion(environ):
        return 0
    paths = changed_paths(root, base, remote, git=git)
    include_ownership = touches_target_run_ownership_inputs(paths)
    guards = build_fast_guards(root, base, remote, include_ownership=include_ownership)
    if not guards:
        return 0

    if runner is not None:
        for guard in guards:
            code = runner(list(guard.argv))
            if code != 0:
                print(
                    f"push: local fast guard `{guard.name}` failed (exit {code}); "
                    "nothing was offloaded or pushed.",
                    file=sys.stderr,
                )
                return code
        return 0

    outcomes: list[PreflightOutcome] = []
    with ThreadPoolExecutor(max_workers=len(guards)) as pool:
        futures = {
            pool.submit(_run_one_captured, guard, root): guard for guard in guards
        }
        for future in as_completed(futures):
            outcomes.append(future.result())

    failed = [o for o in outcomes if o.returncode != 0]
    if failed:
        for item in sorted(failed, key=lambda o: o.guard.name):
            print(
                f"push: local fast guard `{item.guard.name}` failed "
                f"(exit {item.returncode}, {item.seconds:.2f}s):",
                file=sys.stderr,
            )
            if item.output.strip():
                print(item.output.rstrip(), file=sys.stderr)
        print(
            "push: local fast guard preflight failed; nothing was offloaded or pushed.",
            file=sys.stderr,
        )
        return failed[0].returncode
    return 0

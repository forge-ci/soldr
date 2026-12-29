#!/usr/bin/env python3
"""Classify path-scoped PR and merge_group diffs for canonical CI (soldr#5440)."""

# pyright: strict

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import cast

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"ci_path_policy.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

# Dependency-free typed Git client also works when invoked by absolute path.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    DiffFilter,
    DiffHead,
    DiffRevision,
    GitClient,
    GitError,
    GitOptions,
    OptionalLocks,
    Revision,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


class PathEventKind(Enum):
    PULL_REQUEST = "pull_request"
    MERGE_GROUP = "merge_group"
    PUSH = "push"
    OTHER = "other"


ZERO_SHA = "0" * 40


# stringly: edge
def parse_path_event(raw: str) -> PathEventKind:
    cleaned = raw.strip().lower()
    if cleaned == PathEventKind.PULL_REQUEST.value:
        return PathEventKind.PULL_REQUEST
    if cleaned == PathEventKind.MERGE_GROUP.value:
        return PathEventKind.MERGE_GROUP
    if cleaned == PathEventKind.PUSH.value:
        return PathEventKind.PUSH
    return PathEventKind.OTHER


# Exact paths read at compile time (include_str!/include_bytes!) or runtime by
# Rust workspace builds and crates/soldr-cli/tests/guards/. Changes here MUST
# always keep rust_changed=true.
RUST_COUPLED_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "docs/env.json",
        "ci/local_gate.py",
        "ci/audit-policy-cases.json",
        "ci/canonical-targets.json",
        "ci/target-run-ownership.json",
        "src/soldr/_bundle_bins.py",
        "src/soldr/_process.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
    }
)

# Prefixes containing Rust code, build/workflow/action wiring, or fixtures
# read by Rust unit/integration/guard tests. Changes here ALWAYS keep
# rust_changed=true (even for .md files such as crate benchmark fixtures).
RUST_COUPLED_PREFIXES: tuple[str, ...] = (
    "crates/",
    "dylints/",
    "_vender/",
    "contracts/",
    ".cargo/",
    ".github/workflows/",
    ".github/actions/",
    "ci/fixtures/",
    "tests/fixtures/",
)

# Explicit non-Rust allowlist (fail-closed: anything outside this set keeps
# rust_changed=true).
NON_RUST_PREFIXES: tuple[str, ...] = (
    ".claude/",
    ".codex/",
    ".agents/",
    ".github/scripts/",
    "tests/",
)
NON_RUST_TOP_LEVEL_CI_SUFFIXES: frozenset[str] = frozenset(
    {".py", ".json", ".txt", ".toml"}
)
NON_RUST_ROOT_FILES: frozenset[str] = frozenset(
    {"push", "lint", "test", ".coderabbit.yaml"}
)

# Prefixes whose edits require compiling and testing `soldr-ui` and the `ui`
# feature on `soldr-cli` (soldr#5475).
UI_COUPLED_PREFIXES: tuple[str, ...] = (
    "crates/soldr-ui/",
    "_vender/kernal-api/",
)

# Exact paths that wire `soldr-ui` into `soldr-cli`, alter workspace/lockfile
# feature graphs, or change the Rust toolchain (soldr#5475). Stored lowercase
# because `is_ui_coupled_path` compares against `normalized(path).lower()`.
UI_COUPLED_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "cargo.toml",
        "cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        ".cargo/config",
        "crates/soldr-cli/cargo.toml",
        "crates/soldr-cli/build.rs",
        "crates/soldr-cli/src/ui_cmd.rs",
        "crates/soldr-cli/src/binaries.rs",
        "crates/soldr-cli/src/binaries_shims.rs",
        "crates/soldr-cli/src/binaries_tests.rs",
        "crates/soldr-cli/src/multicall.rs",
        "crates/soldr-cli/src/cli_args.rs",
        "crates/soldr-cli/src/cli_args_tests.rs",
        "crates/soldr-cli/src/reentrancy_guard_tests.rs",
    }
)


# Exact paths that legitimately invalidate third-party zccache keys or
# compiler/codegen toolchain identity (soldr#5748). Stored lowercase because
# `is_cache_invalidation_path` compares against `normalized(path).lower()`.
CACHE_INVALIDATION_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "cargo.lock",
        "cargo.toml",
        "rust-toolchain.toml",
        "crates/soldr-fetch/src/fetch/forge-pins.json",
        ".cargo/config.toml",
        ".cargo/config",
    }
)
DYLINT_CACHE_INVALIDATION_FILENAMES: frozenset[str] = frozenset(
    {
        "cargo.lock",
        "rust-toolchain.toml",
    }
)


def normalized(path: str) -> str:
    path = str(PurePosixPath(path.replace("\\", "/")))
    return path[2:] if path.startswith("./") else path


def is_docs_only_path(path: str) -> bool:
    norm = normalized(path).lower()
    if (
        not norm
        or norm in RUST_COUPLED_EXACT_PATHS
        or norm.startswith(RUST_COUPLED_PREFIXES)
    ):
        return False
    name = PurePosixPath(norm).name
    return (
        norm.endswith(".md")
        or norm.startswith("docs/")
        or norm.startswith(".github/issue_template/")
        or norm.startswith(".github/pull_request_template")
        or name.startswith("license")
    )


def is_non_rust_only_path(path: str) -> bool:
    """Return True iff *path* cannot affect any Rust build or Rust test."""

    norm = normalized(path).lower()
    if (
        not norm
        or norm in RUST_COUPLED_EXACT_PATHS
        or norm.startswith(RUST_COUPLED_PREFIXES)
    ):
        return False
    if is_docs_only_path(norm):
        return True
    if norm.startswith(NON_RUST_PREFIXES):
        return True
    if norm.startswith("src/soldr/") and norm.endswith(".py"):
        return True
    pure = PurePosixPath(norm)
    if (
        pure.parent == PurePosixPath("ci")
        and pure.suffix in NON_RUST_TOP_LEVEL_CI_SUFFIXES
    ):
        return True
    return norm in NON_RUST_ROOT_FILES


# Paths that cannot affect any Rust compile/Clippy/Dylint pass (mirrors
# ci/cross_dylint.py; `tests/fixtures/` is excluded because Rust tests read it).
NON_RUST_COMPILE_PREFIXES: tuple[str, ...] = (
    ".github/",
    "docs/",
    "tests/",
    ".claude/",
    ".codex/",
    ".agents/",
)
NON_RUST_COMPILE_ROOT_FILES: frozenset[str] = frozenset({"ci.toml"})
TARGET_SENSITIVE_FILENAMES: frozenset[str] = frozenset({"cargo.toml", "build.rs"})


def is_non_rust_compile_path(path: str) -> bool:
    """Return True iff *path* cannot reach any Rust compile pass."""
    norm_lower = normalized(path).lower()
    if not norm_lower or norm_lower.startswith("tests/fixtures/"):
        return False
    if norm_lower.startswith(NON_RUST_COMPILE_PREFIXES):
        return True
    return "/" not in norm_lower and (
        norm_lower.endswith(".md") or norm_lower in NON_RUST_COMPILE_ROOT_FILES
    )


def is_target_independent_crate_path(path: str) -> bool:
    """Return True iff *path* lives in a non-platform crate without target-sensitive manifests."""
    norm_lower = normalized(path).lower()
    if not norm_lower.startswith("crates/") or norm_lower.startswith(
        "crates/soldr-platform/"
    ):
        return False
    parts = norm_lower.split("/")
    if len(parts) < 3:
        return False
    return parts[-1] not in TARGET_SENSITIVE_FILENAMES


def is_ui_coupled_path(path: str) -> bool:
    """Return True iff *path* can affect `soldr-ui` or `soldr-cli`'s `ui` feature."""

    norm = normalized(path).lower()
    if not norm:
        return True
    return norm in UI_COUPLED_EXACT_PATHS or norm.startswith(UI_COUPLED_PREFIXES)


def is_cache_invalidation_path(path: str) -> bool:
    """Return True iff *path* legitimately invalidates warm third-party zccache keys (soldr#5748).

    True ONLY for root `Cargo.lock`, `dylints/**/Cargo.lock`, root `Cargo.toml`,
    root `rust-toolchain.toml`, `dylints/**/rust-toolchain.toml`,
    `crates/soldr-fetch/src/fetch/forge-pins.json`, and `.cargo/config.toml` /
    `.cargo/config`.
    """

    norm = normalized(path).lower()
    if not norm:
        return False
    if norm in CACHE_INVALIDATION_EXACT_PATHS:
        return True
    return (
        norm.startswith("dylints/")
        and PurePosixPath(norm).name in DYLINT_CACHE_INVALIDATION_FILENAMES
    )


@dataclass(frozen=True)
class PathSelection:
    """Job-level selections, emitted as ``name=value`` output lines."""

    docs_only: bool
    rust_changed: bool = True
    ui_changed: bool = True
    cache_invalidation_expected: bool = False

    def output_lines(self) -> tuple[str, ...]:
        return (
            f"docs_only={str(self.docs_only).lower()}",
            f"rust_changed={str(self.rust_changed).lower()}",
            f"ui_changed={str(self.ui_changed).lower()}",
            f"cache_invalidation_expected={str(self.cache_invalidation_expected).lower()}",
        )


@dataclass(frozen=True)
class PullRequestRange:
    base_sha: str
    head_sha: str


def select(event_name: str, changed_paths: list[str] | None) -> PathSelection:
    """Return the selections for job-level GitHub expressions."""

    event_kind = parse_path_event(event_name)
    if event_kind is PathEventKind.OTHER or not changed_paths:
        return PathSelection(
            docs_only=False,
            rust_changed=True,
            ui_changed=True,
            cache_invalidation_expected=False,
        )
    cache_invalidation_expected = any(
        is_cache_invalidation_path(path) for path in changed_paths
    )
    if event_kind is PathEventKind.PUSH:
        return PathSelection(
            docs_only=False,
            rust_changed=True,
            ui_changed=True,
            cache_invalidation_expected=cache_invalidation_expected,
        )
    docs_only = all(is_docs_only_path(path) for path in changed_paths)
    rust_changed = not all(is_non_rust_only_path(path) for path in changed_paths)
    ui_changed = any(is_ui_coupled_path(path) for path in changed_paths)
    return PathSelection(
        docs_only=docs_only,
        rust_changed=rust_changed,
        ui_changed=ui_changed,
        cache_invalidation_expected=cache_invalidation_expected,
    )


def _nonempty_sha(value: object) -> str | None:
    if not isinstance(value, str):
        return None
    cleaned = value.strip()
    return cleaned or None


def _non_zero_sha(value: object) -> str | None:
    sha = _nonempty_sha(value)
    if sha is None or sha == ZERO_SHA:
        return None
    return sha


@dataclass(frozen=True)
class EventShas:
    """Typed commit SHAs parsed eagerly once from a GitHub webhook payload."""

    pr_base: str | None = None
    pr_head: str | None = None
    merge_group_base: str | None = None
    merge_group_head: str | None = None
    push_before: str | None = None
    push_after: str | None = None


def _read_nested_sha(parent: object, outer_key: str, inner_key: str) -> str | None:
    if not isinstance(parent, Mapping):
        return None
    outer = cast(Mapping[str, object], parent).get(outer_key)
    if not isinstance(outer, Mapping):
        return None
    return _non_zero_sha(cast(Mapping[str, object], outer).get(inner_key))


def parse_event_shas(event_text: str) -> EventShas:
    """Parse all relevant base/head/before/after commit SHAs once at the edge."""
    if not event_text:
        return EventShas()
    try:
        parsed: object = json.loads(event_text)
    except ValueError:
        return EventShas()
    if not isinstance(parsed, Mapping):
        return EventShas()
    event_map = cast(Mapping[str, object], parsed)
    pr_raw = event_map.get("pull_request")
    return EventShas(
        pr_base=_read_nested_sha(pr_raw, "base", "sha"),
        pr_head=_read_nested_sha(pr_raw, "head", "sha"),
        merge_group_base=_read_nested_sha(event_map, "merge_group", "base_sha"),
        merge_group_head=_read_nested_sha(event_map, "merge_group", "head_sha"),
        push_before=_non_zero_sha(event_map.get("before")),
        push_after=_non_zero_sha(event_map.get("after")),
    )


def parse_pull_request_base_sha(event_text: str) -> str | None:
    """Read `pull_request.base.sha` from a webhook payload, or None."""
    return parse_event_shas(event_text).pr_base


def parse_pull_request_head_sha(event_text: str) -> str | None:
    """Read `pull_request.head.sha` from a webhook payload, or None."""
    return parse_event_shas(event_text).pr_head


def parse_merge_group_base_sha(event_text: str) -> str | None:
    """Read `merge_group.base_sha` from a webhook payload, or None."""
    return parse_event_shas(event_text).merge_group_base


def parse_merge_group_head_sha(event_text: str) -> str | None:
    """Read `merge_group.head_sha` from a webhook payload, or None."""
    return parse_event_shas(event_text).merge_group_head


def parse_push_before_sha(event_text: str) -> str | None:
    """Read `before` from a `push` payload, ignoring all-zeros SHAs."""
    return parse_event_shas(event_text).push_before


def parse_push_after_sha(event_text: str) -> str | None:
    """Read `after` from a `push` payload, ignoring all-zeros SHAs."""
    return parse_event_shas(event_text).push_after


def resolve_head_parent_sha() -> str:
    """Resolve `HEAD^` to a full commit SHA, or empty string if unavailable."""
    try:
        return _git_client().rev_parse(Revision("HEAD^")).strip()
    except (GitError, ValueError, OSError, subprocess.CalledProcessError):
        return ""


# stringly: edge
def resolve_diff_base_sha(event_name: str, event_text: str) -> str:
    """Resolve the authoritative diff base SHA once across all CI events (GEN-043g).

    Order: `pull_request.base.sha` | `merge_group.base_sha` | `push.before`
    (excluding all-zeros) | `HEAD^`.
    """
    cleaned = event_name.strip().lower()
    if cleaned == "pull_request":
        if pr_base := parse_pull_request_base_sha(event_text):
            return pr_base
    elif cleaned == "merge_group":
        if mg_base := parse_merge_group_base_sha(event_text):
            return mg_base
    elif cleaned == "push":
        if push_before := parse_push_before_sha(event_text):
            return push_before
    return resolve_head_parent_sha()


def parse_pull_request_range(event_text: str) -> PullRequestRange | None:
    """Read the base/head SHAs from a pull_request webhook payload."""

    if not event_text:
        return None
    try:
        parsed: object = json.loads(event_text)
    except ValueError:
        return None
    if not isinstance(parsed, dict):
        return None
    pr = cast(dict[str, object], parsed).get("pull_request")
    if not isinstance(pr, dict):
        return None
    pr_map = cast(dict[str, object], pr)
    base, head = pr_map.get("base"), pr_map.get("head")
    if not isinstance(base, dict) or not isinstance(head, dict):
        return None
    base_sha = _nonempty_sha(cast(dict[str, object], base).get("sha"))
    head_sha = _nonempty_sha(cast(dict[str, object], head).get("sha"))
    if base_sha is None or head_sha is None:
        return None
    return PullRequestRange(base_sha=base_sha, head_sha=head_sha)


def parse_merge_group_range(event_text: str) -> PullRequestRange | None:
    """Read the base_sha/head_sha from a merge_group webhook payload."""

    if not event_text:
        return None
    try:
        parsed: object = json.loads(event_text)
    except ValueError:
        return None
    if not isinstance(parsed, dict):
        return None
    group = cast(dict[str, object], parsed).get("merge_group")
    if not isinstance(group, dict):
        return None
    group_map = cast(dict[str, object], group)
    base_sha = _nonempty_sha(group_map.get("base_sha"))
    head_sha = _nonempty_sha(group_map.get("head_sha"))
    if base_sha is None or head_sha is None:
        return None
    return PullRequestRange(base_sha=base_sha, head_sha=head_sha)


def parse_push_range(event_text: str) -> PullRequestRange | None:
    """Read the before/after SHAs from a push webhook payload."""

    if not event_text:
        return None
    try:
        parsed: object = json.loads(event_text)
    except ValueError:
        return None
    if not isinstance(parsed, dict):
        return None
    payload = cast(dict[str, object], parsed)
    base_sha = _nonempty_sha(payload.get("before"))
    head_sha = _nonempty_sha(payload.get("after"))
    if base_sha is None or head_sha is None or set(base_sha) == {"0"}:
        return None
    return PullRequestRange(base_sha=base_sha, head_sha=head_sha)


def parse_diff_range(event_name: str, event_text: str) -> PullRequestRange | None:
    """Read the base/head SHAs for a pull_request, merge_group, or push payload."""

    event_kind = parse_path_event(event_name)
    if event_kind is PathEventKind.PULL_REQUEST:
        return parse_pull_request_range(event_text)
    if event_kind is PathEventKind.MERGE_GROUP:
        return parse_merge_group_range(event_text)
    if event_kind is PathEventKind.PUSH:
        return parse_push_range(event_text)
    return None


def _git_client() -> GitClient:
    return GitClient(Path.cwd(), GitOptions(locks=OptionalLocks.GIT_DEFAULT))


def pull_request_paths(
    pull_request: PullRequestRange | None, *, triple_dot: bool = True
) -> list[str] | None:
    if pull_request is None:
        return None
    try:
        return list(
            _git_client().diff_paths(
                Revision(pull_request.base_sha),
                DiffRevision(Revision(pull_request.head_sha)),
                triple_dot=triple_dot,
                nul_terminated=False,
                no_renames=False,
                diff_filter=DiffFilter.ALL_CHANGES,
            )
        )
    except (GitError, ValueError, OSError, subprocess.CalledProcessError):
        return None


def changed_paths_for_event(event_name: str, event_text: str) -> list[str] | None:
    """Resolve changed paths for path-scoped events; None fails closed."""

    event_kind = parse_path_event(event_name)
    if event_kind is PathEventKind.OTHER:
        return None
    diff_range = parse_diff_range(event_name, event_text)
    if diff_range is not None:
        paths = pull_request_paths(
            diff_range, triple_dot=(event_kind is not PathEventKind.PUSH)
        )
        if paths is not None:
            return paths
    if event_kind in (PathEventKind.MERGE_GROUP, PathEventKind.PUSH):
        # Fallback when base_sha/before is absent or unreachable on a
        # merge/push commit: diff against first parent; fail closed if git fails.
        try:
            return list(
                _git_client().diff_paths(
                    Revision("HEAD^1"),
                    DiffHead(),
                    triple_dot=False,
                    nul_terminated=False,
                    no_renames=False,
                    diff_filter=DiffFilter.ALL_CHANGES,
                )
            )
        except (GitError, ValueError, OSError, subprocess.CalledProcessError):
            return None
    return None


def changed_paths_for_push(
    event_text: str, *, diff_base_sha: str = ""
) -> list[str] | None:
    """Resolve changed paths for a `push` event against `diff_base_sha`..`HEAD`."""
    base = diff_base_sha.strip() or resolve_diff_base_sha("push", event_text)
    if not base or base == ZERO_SHA:
        return None
    try:
        return list(
            _git_client().diff_paths(
                Revision(base),
                DiffHead(),
                triple_dot=False,
                nul_terminated=False,
                no_renames=False,
                diff_filter=DiffFilter.ALL_CHANGES,
            )
        )
    except (GitError, ValueError, OSError, subprocess.CalledProcessError):
        return None


# stringly: edge
def changed_paths_for_diff(
    event_name: str, event_text: str, *, diff_base_sha: str = ""
) -> list[str] | None:
    """Resolve changed paths across `pull_request`, `merge_group`, and `push` (GEN-043g).

    Returns `None` when the diff cannot be determined (callers fail closed).
    """
    cleaned = event_name.strip().lower()
    if cleaned in ("pull_request", "merge_group"):
        return changed_paths_for_event(event_name, event_text)
    if cleaned == "push":
        return changed_paths_for_push(event_text, diff_base_sha=diff_base_sha)
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", default=_env.get(EnvKey.GITHUB_EVENT_NAME, ""))
    parser.add_argument("--event-path", default=_env.get(EnvKey.GITHUB_EVENT_PATH, ""))
    parser.add_argument("--github-output", default=_env.get(EnvKey.GITHUB_OUTPUT, ""))
    args = parser.parse_args()
    event_text = (
        Path(args.event_path).read_text(encoding="utf-8")
        if args.event_path and Path(args.event_path).is_file()
        else ""
    )
    outputs = select(
        args.event_name, changed_paths_for_event(args.event_name, event_text)
    )
    if not args.github_output:
        raise SystemExit("--github-output (or GITHUB_OUTPUT) is required")
    with Path(args.github_output).open("a", encoding="utf-8") as destination:
        for line in outputs.output_lines():
            destination.write(f"{line}\n")
    print("CI path selection: " + ", ".join(outputs.output_lines()))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

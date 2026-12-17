"""Clippy and Dylint for the native host and every declared workspace target."""

from __future__ import annotations

import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from collections.abc import Callable, Iterator, Mapping
from concurrent.futures import Future, ThreadPoolExecutor, as_completed
from dataclasses import dataclass, replace
from pathlib import Path

from crate_graph import changed_paths
from cross_dylint import dylint_target_flags, reaches_rust_compile, skip_reason
from local_gate import run_captured

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

ROOT = Path(__file__).resolve().parent.parent


@dataclass(frozen=True, order=True)
class SoldrVersion:
    major: int
    minor: int
    patch: int


# Target-scoped batch Clippy preparation shipped in soldr 0.9.67 (soldr#4577).
MIN_BATCH_PREP_VERSION = SoldrVersion(0, 9, 67)
_SOLDR_VERSION_RE = re.compile(r"\bsoldr\s+(\d+)\.(\d+)\.(\d+)(?![0-9])")

# Paths that implement or govern target-scoped batch preparation and lint
# dispatch. When a branch touches none of these and the installed `soldr`
# meets MIN_BATCH_PREP_VERSION, push_rust_lint reuses the installed `soldr`
# and ambient shared ~/.soldr cache instead of building ci-bootstrap (soldr#5022).
_SOURCE_SOLDR_PATH_PREFIXES = (
    "crates/soldr-cli-build/",
    "crates/soldr-cli/src/blessed_build/",
    "crates/soldr-cli/src/cargo_front_door/",
    "crates/soldr-cli/src/target_lifecycle/",
)
_SOURCE_SOLDR_EXACT_PATHS = frozenset(
    {
        "crates/soldr-cli/src/blessed_build.rs",
        "crates/soldr-cli/src/blessed_build_crt.rs",
        "crates/soldr-cli/src/blessed_build_xwin.rs",
        "crates/soldr-cli/src/cli_dispatch.rs",
        "crates/soldr-cli/src/lint_attest.rs",
        "crates/soldr-cli/src/lint_attest_plan.rs",
        "crates/soldr-cli/src/lint_cmd.rs",
        "crates/soldr-cli/src/lint_steps.rs",
        "crates/soldr-cli/src/lint_steps_parallel.rs",
        "crates/soldr-cli/src/prepare_cmd.rs",
        "crates/soldr-cli/src/prepare_github_env.rs",
        "crates/soldr-cli/src/soldr_main_commands.rs",
        "crates/soldr-cli/src/soldr_main_dispatch.rs",
        "crates/soldr-cli/src/soldr_main_external.rs",
        "crates/soldr-cli/src/target_alias.rs",
        "crates/soldr-cli/src/target_lifecycle.rs",
        "crates/soldr-core/src/cargo_args.rs",
        "crates/soldr-core/src/core/env_family.rs",
        "crates/soldr-core/src/core/env_keys.rs",
    }
)


@dataclass(frozen=True)
class RustLintCheck:
    tool: str
    target: str
    command: tuple[str, ...]
    batch_targets: tuple[str, ...] = ()


@dataclass(frozen=True)
class SelectedChecks:
    checks: tuple[RustLintCheck, ...]
    skip_reason: str | None
    skipped_count: int


@dataclass(frozen=True)
class CheckEnvOverrides:
    cargo_target_dir: str | None
    cargo_build_jobs: str | None


@dataclass(frozen=True)
class RustLintResult:
    check: RustLintCheck
    returncode: int
    elapsed_secs: float
    output: str


LINUX_BATCHABLE = frozenset(
    {
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
    }
)
ALL_TARGETS_SCOPE = ("--workspace", "--all-targets")
LIB_BINS_SCOPE = ("--workspace", "--lib", "--bins")
PLATFORM_SCOPE = ("-p", "soldr-platform", "--lib")
PLATFORM_AND_KERNAL_API_SCOPE = ("-p", "soldr-platform", "-p", "kernal-api", "--lib")

# soldr#4779: the orthogonal ./push Clippy matrix. Every crate outside
# soldr-platform is cfg-free (platform_cfg_boundary_ratchet.py), so the full
# workspace is linted on one target per ABI axis and the remaining targets
# lint only soldr-platform, whose public API is arch-invariant within each OS
# family (platform_api_parity.py). aarch64-unknown-linux-musl covers both the
# `c_char = u8` arch and the musl libc ABI in one full-workspace pass. A target
# missing from this table falls back to the full sweep, and
# SOLDR_PUSH_RUST_LINT_FULL=1 restores the full 9-target sweep.
ORTHOGONAL_CLIPPY_SCOPE: dict[str, tuple[str, ...]] = {
    "x86_64-unknown-linux-gnu": ALL_TARGETS_SCOPE,
    "x86_64-pc-windows-msvc": ALL_TARGETS_SCOPE,
    "aarch64-unknown-linux-musl": LIB_BINS_SCOPE,
    "aarch64-apple-darwin": LIB_BINS_SCOPE,
    "x86_64-pc-windows-gnu": LIB_BINS_SCOPE,
    "aarch64-unknown-linux-gnu": PLATFORM_SCOPE,
    "x86_64-unknown-linux-musl": PLATFORM_SCOPE,
    "x86_64-apple-darwin": PLATFORM_SCOPE,
    "aarch64-pc-windows-msvc": PLATFORM_SCOPE,
}


def full_sweep_requested() -> bool:
    return _env.get(EnvKey.SOLDR_PUSH_RUST_LINT_FULL, "").strip().lower() in {
        "1",
        "true",
        "yes",
    }


def clippy_scope(
    target: str, host: str, full: bool, changed: list[str] | None
) -> tuple[str, ...]:
    if full or target == host:
        return ALL_TARGETS_SCOPE
    scope = ORTHOGONAL_CLIPPY_SCOPE.get(target, ALL_TARGETS_SCOPE)
    if scope == PLATFORM_SCOPE and (
        changed is None
        or any(path.startswith("_vender/kernal-api/") for path in changed)
    ):
        # kernal-api carries its own target_arch/target_env cfgs; emit one
        # `--lib` because Cargo rejects repeated `--lib` flags (soldr#5118).
        return PLATFORM_AND_KERNAL_API_SCOPE
    return scope


def dylint_scope(
    target: str,
    host: str,
    full: bool,
    changed: list[str] | None,
    workspace_scope: tuple[str, ...] | None = None,
) -> tuple[str, ...]:
    """Mirror ORTHOGONAL_CLIPPY_SCOPE for secondary-arch cross-target Dylint
    (soldr#5122): primary ABI targets lint the workspace (`--lib --bins`),
    while secondary architectures lint only `soldr-platform` (plus `kernal-api`
    when it changes or the diff is unknown)."""
    ws_scope = (
        workspace_scope
        if workspace_scope is not None
        else ("--workspace", *dylint_target_flags())
    )
    if full or target == host:
        return ws_scope
    scope = ORTHOGONAL_CLIPPY_SCOPE.get(target)
    if scope == PLATFORM_SCOPE:
        if changed is None or any(
            path.startswith("_vender/kernal-api/") for path in changed
        ):
            return PLATFORM_AND_KERNAL_API_SCOPE
        return PLATFORM_SCOPE
    return ws_scope


def _clippy_commands(
    host: str,
    cross: tuple[str, ...],
    linux: tuple[str, ...],
    *,
    full: bool,
    changed: list[str] | None,
) -> Iterator[RustLintCheck]:
    deny_warnings = ("--", "-D", "warnings")
    clippy = ("soldr", "cargo", "clippy")
    yield RustLintCheck("clippy", host, (*clippy, *ALL_TARGETS_SCOPE, *deny_warnings))
    # Linux targets batch only with targets that share their Clippy scope.
    groups: dict[tuple[str, ...], list[str]] = {}
    for target in linux:
        groups.setdefault(clippy_scope(target, host, full, changed), []).append(target)
    batched: set[str] = set()
    for scope, members in groups.items():
        if len(members) > 1:
            # Start the shared DAG alongside the host and scalar checks.
            batch_flags = tuple(arg for t in members for arg in ("--target", t))
            name = (
                "linux-batch"
                if scope == ALL_TARGETS_SCOPE
                else "linux-batch-"
                + ("platform" if scope[:2] == PLATFORM_SCOPE[:2] else "lib-bins")
            )
            yield RustLintCheck(
                "clippy",
                name,
                (*clippy, *scope, *batch_flags, *deny_warnings),
                tuple(members),
            )
            batched.update(members)
    for target in cross:
        if target not in batched:
            scope = clippy_scope(target, host, full, changed)
            yield RustLintCheck(
                "clippy",
                target,
                (*clippy, *scope, "--target", target, *deny_warnings),
            )


def _dylint_commands(
    host: str,
    cross: tuple[str, ...],
    linux: tuple[str, ...],
    *,
    full: bool,
    changed: list[str] | None,
) -> Iterator[RustLintCheck]:
    dylint_prefix = ("soldr", "cargo", "dylint", "--all", "--")
    dylint_workspace_scope = ("--workspace", *dylint_target_flags())
    yield RustLintCheck("dylint", host, (*dylint_prefix, *dylint_workspace_scope))
    # soldr#4779, #5122: Linux cross-target Dylint batches by scope so shared
    # proc-macros and build scripts compile once per scope group.
    dylint_groups: dict[tuple[str, ...], list[str]] = {}
    for target in linux:
        dylint_groups.setdefault(
            dylint_scope(target, host, full, changed, dylint_workspace_scope), []
        ).append(target)
    dylint_batched: set[str] = set()
    for scope, members in dylint_groups.items():
        if len(members) > 1:
            batch_flags = tuple(
                arg for target in members for arg in ("--target", target)
            )
            name = (
                "linux-batch"
                if scope == dylint_workspace_scope
                else "linux-batch-platform"
            )
            yield RustLintCheck(
                "dylint",
                name,
                (*dylint_prefix, *scope, *batch_flags),
                tuple(members),
            )
            dylint_batched.update(members)
    for target in cross:
        if target not in dylint_batched:
            scope = dylint_scope(target, host, full, changed, dylint_workspace_scope)
            yield RustLintCheck(
                "dylint",
                target,
                (*dylint_prefix, *scope, "--target", target),
            )


def rust_lint_commands(
    targets: list[str],
    host: str,
    *,
    full: bool = True,
    changed: list[str] | None = None,
) -> Iterator[RustLintCheck]:
    cross = tuple(dict.fromkeys(target for target in targets if target != host))
    # The other SDKs use per-architecture process globals and PATH shims.
    linux = tuple(
        target
        for target in cross
        if host.endswith(("-unknown-linux-gnu", "-unknown-linux-musl"))
        and target in LINUX_BATCHABLE
    )
    yield from _clippy_commands(host, cross, linux, full=full, changed=changed)
    yield from _dylint_commands(host, cross, linux, full=full, changed=changed)


def check_cost_rank(check: RustLintCheck, host: str) -> int:
    """Lower runs earlier: the longest checks must not start last (soldr#4779).

    Before, every Clippy check queued ahead of every Dylint check, so the
    host Dylint (one of the two longest passes) began only after the cheap
    `-p soldr-platform` Clippy passes had taken the workers.
    """
    if check.target == host:
        return 0  # host --all-targets Clippy and the host Dylint
    if check.tool == "clippy" and "--all-targets" in check.command:
        return 1  # e.g. x86_64-pc-windows-msvc, full workspace + tests
    if check.tool == "dylint" and "--workspace" in check.command:
        return 2  # full-workspace cross-target Dylint passes
    if "--workspace" in check.command:
        return 3  # --lib --bins full-workspace Clippy passes
    return 4  # -p soldr-platform passes (Clippy and Dylint)


def longest_first(
    checks: tuple[RustLintCheck, ...], host: str
) -> tuple[RustLintCheck, ...]:
    return tuple(sorted(checks, key=lambda check: check_cost_rank(check, host)))


def select_checks(
    targets: list[str],
    host: str,
    root: Path,
    changed: list[str] | None,
) -> SelectedChecks:
    """Filter redundant cross-target Dylint passes on proof (soldr#3787, #4519).

    Host Clippy, all cross-target Clippy passes, and host Dylint always run.
    """
    checks = tuple(
        rust_lint_commands(targets, host, full=full_sweep_requested(), changed=changed)
    )
    checks = longest_first(checks, host)
    if _env.get(EnvKey.SOLDR_PUSH_RUST_LINT_NO_SKIP, "").strip() in {
        "1",
        "true",
        "yes",
    }:
        return SelectedChecks(checks=checks, skip_reason=None, skipped_count=0)
    if not reaches_rust_compile(changed):
        return SelectedChecks(
            checks=(),
            skip_reason=(
                "rust lint: SKIPPED (soldr#4570) -- no change reaches a Rust compile "
                "(workflows, docs, Python tests or the ci-lint pin only)"
            ),
            skipped_count=len(checks),
        )
    reason = skip_reason(root, changed)
    if reason is None:
        return SelectedChecks(checks=checks, skip_reason=None, skipped_count=0)
    selected: list[RustLintCheck] = []
    skipped = 0
    for check in checks:
        if check.tool == "dylint" and check.target != host:
            skipped += 1
            continue
        selected.append(check)
    return SelectedChecks(
        checks=tuple(selected),
        skip_reason=reason,
        skipped_count=skipped,
    )


def _available_memory_bytes() -> int | None:
    """Read Linux MemAvailable when available so `resolve_parallelism` applies
    the same 4 GiB-per-worker floor as `lint_steps_parallel.rs` (soldr#4778)."""
    meminfo = Path("/proc/meminfo")
    if not meminfo.is_file():
        return None
    for line in meminfo.read_text(encoding="utf-8", errors="ignore").splitlines():
        if line.startswith("MemAvailable:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                return int(parts[1]) * 1024
    return None


def resolve_parallelism(check_count: int) -> int:
    if check_count <= 1:
        return max(check_count, 1)
    raw = _env.get(EnvKey.SOLDR_LINT_PARALLELISM, "").strip()
    if raw.isdigit() and int(raw) > 0:
        return min(int(raw), check_count)
    cpus = os.cpu_count() or 4
    if cpus < 4:
        return 1
    # soldr#4778: drop the static `min(6, (cpus + 1) // 3)` cap; match
    # `lint_steps_parallel::compute_lint_parallelism` by bounding only on
    # available memory (4 GiB/worker) while daemon IPC admission governs CPU.
    available = _available_memory_bytes()
    mem_cap = max(1, available // (4 * 1024**3)) if available is not None else 2
    return max(1, min(check_count, mem_cap))


def check_env_overrides(
    check: RustLintCheck,
    host: str,
    base_target_dir: Path,
    workers: int,
    has_explicit_build_jobs: bool,
) -> CheckEnvOverrides:
    """Compute disjoint CARGO_TARGET_DIR without slicing CARGO_BUILD_JOBS
    (soldr#4778: soldr-daemon IPC admission governs compiler concurrency)."""
    _ = (workers, has_explicit_build_jobs)
    target_dir = (
        str(base_target_dir / "lint-targets" / f"{check.tool}-{check.target}")
        if check.target != host
        else None
    )
    return CheckEnvOverrides(
        cargo_target_dir=target_dir,
        cargo_build_jobs=None,
    )


_GIB = 1024**3
_ESTIMATED_CROSS_TARGET_DIR_BYTES = 1 * _GIB
_WORKSPACE_DISK_HEADROOM_BYTES = 2 * _GIB
_CI_MAX_CROSS_TARGETS = 2
_DEFAULT_MAX_CROSS_TARGETS = 3
_TRUTHY_VALUES = frozenset({"1", "true", "yes", "on"})
_FALSY_VALUES = frozenset({"0", "false", "no", "off"})


def _is_ci_env(env: Mapping[str, str] | None = None) -> bool:
    raw = (
        (env.get(EnvKey.CI.value, "") if env is not None else _env.get(EnvKey.CI, ""))
        .strip()
        .lower()
    )
    return raw in _TRUTHY_VALUES


def prune_lint_targets_enabled(env: Mapping[str, str] | None = None) -> bool:
    """True when completed `target/lint-targets/<tool>-<target>` dirs should be
    deleted immediately on check exit (soldr#5122).

    Defaults ON when `CI=true` so CI runners stay bounded; defaults OFF locally
    to preserve warm incremental cross-target dirs. Always overridable via
    `SOLDR_LINT_PRUNE_TARGETS=0|1`.
    """
    raw = (
        (
            env.get(EnvKey.SOLDR_LINT_PRUNE_TARGETS.value, "")
            if env is not None
            else _env.get(EnvKey.SOLDR_LINT_PRUNE_TARGETS, "")
        )
        .strip()
        .lower()
    )
    if raw in _TRUTHY_VALUES:
        return True
    if raw in _FALSY_VALUES:
        return False
    return _is_ci_env(env)


def _available_disk_bytes(path: Path) -> int | None:
    probe = path
    while not probe.exists():
        parent = probe.parent
        if parent == probe:
            return None
        probe = parent
    try:
        return shutil.disk_usage(probe).free
    except OSError:
        return None


def compute_cross_target_concurrency(
    *,
    workers: int,
    available_disk_bytes: int | None,
    is_ci: bool,
    explicit: int | None,
) -> int:
    """Bound simultaneous disjoint `target/lint-targets/*` directories
    (soldr#5122) so tmpfs/disk usage stays bounded while host checks run freely."""
    workers = max(1, workers)
    if explicit is not None and explicit > 0:
        return max(1, min(explicit, workers))
    policy_cap = _CI_MAX_CROSS_TARGETS if is_ci else _DEFAULT_MAX_CROSS_TARGETS
    if available_disk_bytes is None:
        disk_cap = policy_cap
    else:
        usable = max(0, available_disk_bytes - _WORKSPACE_DISK_HEADROOM_BYTES)
        disk_cap = max(1, usable // _ESTIMATED_CROSS_TARGET_DIR_BYTES)
    return max(1, min(workers, policy_cap, disk_cap))


def resolve_cross_target_concurrency(
    workers: int,
    base_target_dir: Path,
    env: Mapping[str, str] | None = None,
) -> int:
    raw = (
        env.get(EnvKey.SOLDR_LINT_MAX_CROSS_TARGETS.value, "")
        if env is not None
        else _env.get(EnvKey.SOLDR_LINT_MAX_CROSS_TARGETS, "")
    ).strip()
    explicit = int(raw) if raw.isdigit() and int(raw) > 0 else None
    return compute_cross_target_concurrency(
        workers=workers,
        available_disk_bytes=_available_disk_bytes(base_target_dir),
        is_ci=_is_ci_env(env),
        explicit=explicit,
    )


def _prune_ephemeral_target_dir(
    base_target_dir: Path,
    target_dir: Path,
    print_lock: threading.Lock,
) -> None:
    lint_targets_root = base_target_dir / "lint-targets"
    if target_dir.parent != lint_targets_root:
        return
    try:
        shutil.rmtree(target_dir)
    except FileNotFoundError:
        return
    except OSError as exc:
        with print_lock:
            print(
                f"push_rust_lint: warning: failed to prune {target_dir}: {exc}",
                flush=True,
            )


def _execute_check(
    check: RustLintCheck,
    overrides: CheckEnvOverrides,
    base_env: dict[str, str],
    cancel: threading.Event,
    print_lock: threading.Lock,
) -> RustLintResult:
    with print_lock:
        print(f"{check.tool} {check.target}: starting", flush=True)
    start = time.monotonic()
    env = dict(base_env)
    if overrides.cargo_target_dir is not None:
        env["CARGO_TARGET_DIR"] = overrides.cargo_target_dir
    if overrides.cargo_build_jobs is not None:
        env["CARGO_BUILD_JOBS"] = overrides.cargo_build_jobs
    # File-backed capture avoids pipe deadlocks (zackees/ci.yml PY-003).
    with tempfile.TemporaryFile() as out:
        status = subprocess.run(
            check.command,
            env=_env.child_env(env),
            stdout=out,
            stderr=subprocess.STDOUT,
            check=False,
        ).returncode
        out.seek(0)
        text = out.read().decode("utf-8", errors="replace")
    elapsed = time.monotonic() - start
    if status:
        cancel.set()
    with print_lock:
        if status and check.batch_targets:
            print(
                f"{check.tool.capitalize()} unproven: {', '.join(check.batch_targets)}",
                flush=True,
            )
        if status and text:
            sys.stdout.write(text)
            if not text.endswith("\n"):
                sys.stdout.write("\n")
        print(
            f"{check.tool} {check.target}: exit {status} in {elapsed:.2f}s",
            flush=True,
        )
    return RustLintResult(check, status, elapsed, text)


def _run_one(
    check: RustLintCheck,
    host: str,
    base_target_dir: Path,
    workers: int,
    base_env: dict[str, str],
    cancel: threading.Event,
    print_lock: threading.Lock,
    cross_target_sem: threading.BoundedSemaphore | None = None,
) -> RustLintResult:
    if cancel.is_set():
        return RustLintResult(check, 0, 0.0, "")
    overrides = check_env_overrides(
        check,
        host,
        base_target_dir,
        workers,
        bool(base_env.get("CARGO_BUILD_JOBS")),
    )
    ephemeral_dir = (
        Path(overrides.cargo_target_dir)
        if overrides.cargo_target_dir is not None
        else None
    )
    prune_targets = ephemeral_dir is not None and prune_lint_targets_enabled(base_env)
    acquired_sem = False
    if ephemeral_dir is not None and cross_target_sem is not None:
        cross_target_sem.acquire()
        acquired_sem = True
    try:
        if cancel.is_set():
            return RustLintResult(check, 0, 0.0, "")
        return _execute_check(check, overrides, base_env, cancel, print_lock)
    finally:
        # soldr#5122: delete ephemeral target/lint-targets/<tool>-<target>
        # BEFORE releasing the cross-target slot so peak dirs stay <= cap.
        if prune_targets and ephemeral_dir is not None:
            _prune_ephemeral_target_dir(base_target_dir, ephemeral_dir, print_lock)
        if acquired_sem and cross_target_sem is not None:
            cross_target_sem.release()


_PREPARE_SOLDR_BIN = "soldr"


def _prepare_target(target: str, print_lock: threading.Lock) -> int:
    try:
        result = run_captured([_PREPARE_SOLDR_BIN, "prepare", "--target", target])
        status, output = result.returncode, result.output
    except OSError as error:
        status, output = 1, str(error)
    if status:
        with print_lock:
            print(f"SDK preparation failed for {target}:\n{output}", flush=True)
    return status


@dataclass(frozen=True)
class _PendingCheck:
    check: RustLintCheck
    deps: tuple[str, ...]


@dataclass(frozen=True)
class _DrainResult:
    pending: list[_PendingCheck]
    first_failure: int


def _check_prep_deps(check: RustLintCheck, host: str) -> tuple[str, ...]:
    return tuple(t for t in (check.batch_targets or (check.target,)) if t != host)


def _drain_ready_checks(
    pending: list[_PendingCheck],
    prep_status: dict[str, int],
    cancel: threading.Event,
    print_lock: threading.Lock,
    submit_fn: Callable[[RustLintCheck], Future[RustLintResult]],
    running: list[Future[RustLintResult]],
) -> _DrainResult:
    still_pending: list[_PendingCheck] = []
    first_failure = 0
    for item in pending:
        if not all(dep in prep_status for dep in item.deps):
            still_pending.append(item)
            continue
        failed_status = next(
            (prep_status[dep] for dep in item.deps if prep_status[dep]), 0
        )
        if failed_status:
            first_failure = first_failure or failed_status
            with print_lock:
                print(
                    f"{item.check.tool} {item.check.target}: SDK preparation failed",
                    flush=True,
                )
        elif not cancel.is_set():
            running.append(submit_fn(item.check))
    return _DrainResult(still_pending, first_failure)


def _run_checks(checks: tuple[RustLintCheck, ...], host: str) -> int:
    workers = resolve_parallelism(len(checks))
    base_target_raw = _env.get(EnvKey.CARGO_TARGET_DIR, "").strip()
    base_target_dir = (
        Path(base_target_raw) if base_target_raw else Path.cwd() / "target"
    )
    base_env = _env.snapshot()
    max_cross_targets = resolve_cross_target_concurrency(
        workers, base_target_dir, base_env
    )
    prune_targets = prune_lint_targets_enabled(base_env)
    cross_target_sem = threading.BoundedSemaphore(max_cross_targets)
    cancel = threading.Event()
    print_lock = threading.Lock()
    offline = base_env.get("CARGO_NET_OFFLINE", "").strip().lower() in {
        "1",
        "true",
        "yes",
        "on",
    }
    prep_targets: list[str] = list(
        dict.fromkeys(
            target for check in checks for target in _check_prep_deps(check, host)
        )
    )
    print(
        f"push_rust_lint: running {len(checks)} check(s) with concurrency={workers}, "
        f"max_cross_targets={max_cross_targets}, prune_targets={prune_targets}",
        flush=True,
    )
    first_failure = 0
    with (
        ThreadPoolExecutor(max_workers=max(1, len(prep_targets))) as prep_pool,
        ThreadPoolExecutor(max_workers=workers) as check_pool,
    ):

        def submit(check: RustLintCheck) -> Future[RustLintResult]:
            return check_pool.submit(
                _run_one,
                check,
                host,
                base_target_dir,
                workers,
                base_env,
                cancel,
                print_lock,
                cross_target_sem,
            )

        if offline or not prep_targets:
            running = [submit(check) for check in checks]
        else:
            all_items = [
                _PendingCheck(check, _check_prep_deps(check, host)) for check in checks
            ]
            running = [submit(item.check) for item in all_items if not item.deps]
            pending = [item for item in all_items if item.deps]
            prep_status: dict[str, int] = {}
            preparations = {
                prep_pool.submit(_prepare_target, target, print_lock): target
                for target in prep_targets
            }
            for future in as_completed(preparations):
                prep_status[preparations[future]] = future.result()
                drained = _drain_ready_checks(
                    pending, prep_status, cancel, print_lock, submit, running
                )
                pending = drained.pending
                first_failure = first_failure or drained.first_failure
        for check_future in as_completed(running):
            result = check_future.result()
            first_failure = first_failure or result.returncode
    return first_failure


def parse_soldr_version(output: str) -> SoldrVersion | None:
    """Extract the (major, minor, patch) version from `soldr --version` output."""
    match = _SOLDR_VERSION_RE.search(output)
    if match is None:
        return None
    return SoldrVersion(int(match.group(1)), int(match.group(2)), int(match.group(3)))


def installed_soldr_supports_batch_prep() -> bool:
    """True when the installed `soldr` supports target-scoped batch Clippy prep."""
    try:
        result = run_captured(["soldr", "--version"])
    except OSError:
        return False
    if result.returncode != 0:
        return False
    version = parse_soldr_version(result.output)
    return version is not None and version >= MIN_BATCH_PREP_VERSION


def changes_require_source_soldr(changed: list[str] | None) -> bool:
    """True unless the diff proves no batch-prep/lint-dispatch code changed."""
    if changed is None:
        return True
    for path in changed:
        normalized = path.replace("\\", "/")
        if normalized in _SOURCE_SOLDR_EXACT_PATHS or normalized.startswith(
            _SOURCE_SOLDR_PATH_PREFIXES
        ):
            return True
    return False


def needs_source_soldr(
    checks: tuple[RustLintCheck, ...],
    changed: list[str] | None,
) -> bool:
    """Whether lint checks must bootstrap a source-built `soldr` binary."""
    if not any(check.batch_targets for check in checks):
        return False
    if not installed_soldr_supports_batch_prep():
        return True
    return changes_require_source_soldr(changed)


def _git_common_dir(repo_root: Path) -> Path | None:
    """Resolve the canonical git common-dir shared across linked worktrees."""
    argv = [
        "git",
        "-c",
        "safe.directory=*",
        "--no-optional-locks",
        "rev-parse",
        "--git-common-dir",
    ]
    try:
        with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
            proc = subprocess.run(
                argv,
                cwd=repo_root,
                stdin=subprocess.DEVNULL,
                stdout=out,
                stderr=err,
                check=False,
            )
            if proc.returncode != 0:
                return None
            out.seek(0)
            raw = out.read().decode("utf-8", errors="replace").strip()
    except OSError:
        return None
    if not raw:
        return None
    candidate = Path(raw)
    if not candidate.is_absolute():
        candidate = repo_root / candidate
    resolved = candidate.resolve()
    return resolved if resolved.is_dir() else None


def _bootstrap_cache_base(env: Mapping[str, str]) -> Path:
    xdg = env.get("XDG_CACHE_HOME", "").strip()
    if xdg:
        return Path(xdg)
    if sys.platform == "win32":
        local_app_data = env.get("LOCALAPPDATA", "").strip()
        if local_app_data:
            return Path(local_app_data)
    home = env.get("HOME", "").strip()
    if home:
        return Path(home) / ".cache"
    return Path.home() / ".cache"


def isolated_cache_root(
    env: Mapping[str, str],
    base_target_dir: Path,
    repo_root: Path = ROOT,
) -> Path | None:
    """Shared bootstrap SOLDR_CACHE_DIR for source-built soldr, or None if caller set one.

    Keyed by the git common-dir so sibling linked worktrees share one zccache
    store and daemon while still staying isolated from ~/.soldr (soldr#4757,
    soldr#5022).
    """
    if env.get("SOLDR_CACHE_DIR", "").strip():
        return None
    common_dir = _git_common_dir(repo_root)
    if common_dir is not None:
        key = os.path.normcase(str(common_dir)).encode("utf-8")
        digest = hashlib.sha256(key).hexdigest()[:16]
        return _bootstrap_cache_base(env) / "soldr-lint-bootstrap" / digest
    return base_target_dir / "lint-targets" / "soldr-root"


def _source_soldr(host: str, target_dir: Path) -> Path:
    # A published Soldr may predate target-scoped preparation for batches.
    subprocess.run(
        [
            "soldr",
            "cargo",
            "build",
            "--locked",
            "-p",
            "soldr-cli",
            "--bin",
            "soldr",
            "--profile",
            "ci-bootstrap",
            "--target",
            host,
            "--target-dir",
            str(target_dir),
        ],
        check=True,
    )
    return target_dir / host / "ci-bootstrap" / "soldr"


def _run_serial(checks: tuple[RustLintCheck, ...]) -> int:
    for check in checks:
        print(f"{check.tool} {check.target}: starting", flush=True)
        start = time.monotonic()
        status = subprocess.run(check.command, check=False).returncode
        print(
            f"{check.tool} {check.target}: exit {status} in {time.monotonic() - start:.2f}s",
            flush=True,
        )
        if status:
            if check.batch_targets:
                print(
                    f"{check.tool.capitalize()} unproven: {', '.join(check.batch_targets)}",
                    flush=True,
                )
            return status
    return 0


def hosted_source_soldr() -> bool:
    return any(
        _env.get(key) == "true"
        for key in (EnvKey.SOLDR_HOSTED_LINT_ATTESTATION, EnvKey.SOLDR_SIGNED_MAIN_LINT)
    )


def run_rust_lint() -> int:
    manifest = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
    targets = manifest["workspace"]["metadata"]["soldr"]["targets"]
    host_info = run_captured(["soldr", "rustc", "-vV"])
    if host_info.returncode:
        raise ValueError(host_info.output.strip())
    host = next(
        (
            line[6:]
            for line in host_info.output.splitlines()
            if line.startswith("host: ")
        ),
        "",
    )
    if not host:
        raise ValueError("Soldr rustc did not report a host target")
    changed = changed_paths(ROOT)
    plan = select_checks(targets, host, ROOT, changed)
    if plan.skip_reason is not None and plan.skipped_count:
        print(
            f"{plan.skip_reason} [skipped {plan.skipped_count} check(s)]",
            flush=True,
        )
    if not plan.checks:
        return 0
    checks = plan.checks
    base_target_dir = Path(
        _env.get(EnvKey.CARGO_TARGET_DIR, "").strip() or "target"
    ).resolve()
    global _PREPARE_SOLDR_BIN
    _PREPARE_SOLDR_BIN = "soldr"
    # Hosted lint already built and handed off to the checkout executable.
    # A second build profile would introduce another daemon image on the same
    # job cache root, which has a single owner across daemon generations.
    if not hosted_source_soldr() and needs_source_soldr(checks, changed):
        source = _source_soldr(host, base_target_dir / "lint-targets" / "bootstrap")
        soldr_bin = str(source)
        _PREPARE_SOLDR_BIN = soldr_bin
        # soldr#4757 / soldr#5022: the source-built soldr must never claim the
        # user's ~/.soldr (one daemon owns a root at a time; a different build
        # there locks out installed soldr builds mid-build). Share one
        # common-dir-keyed bootstrap root across sibling worktrees unless the
        # caller chose SOLDR_CACHE_DIR, and never stop the ambient daemon/broker.
        isolated = isolated_cache_root(_env.snapshot(), base_target_dir, ROOT)
        if isolated is not None:
            isolated.mkdir(parents=True, exist_ok=True)
            _env.set_value(EnvKey.SOLDR_CACHE_DIR, str(isolated))
        checks = tuple(
            replace(check, command=(soldr_bin, *check.command[1:])) for check in checks
        )
    return _run_checks(checks, host)


if __name__ == "__main__":
    raise SystemExit(run_rust_lint())

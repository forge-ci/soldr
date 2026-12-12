"""Clippy and Dylint for the native host and every declared workspace target."""

from __future__ import annotations

import os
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
from cross_dylint import reaches_rust_compile, skip_reason
from local_gate import run_captured

ROOT = Path(__file__).resolve().parent.parent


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
KERNAL_API_SCOPE = ("-p", "kernal-api", "--lib")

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
    return os.environ.get("SOLDR_PUSH_RUST_LINT_FULL", "").strip().lower() in {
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
        # kernal-api carries its own target_arch/target_env cfgs.
        return (*PLATFORM_SCOPE, *KERNAL_API_SCOPE)
    return scope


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
    deny_warnings = ("--", "-D", "warnings")
    clippy = ("soldr", "cargo", "clippy")
    yield RustLintCheck("clippy", host, (*clippy, *ALL_TARGETS_SCOPE, *deny_warnings))
    # Linux targets batch only with targets that share their Clippy scope.
    groups: dict[tuple[str, ...], list[str]] = {}
    for target in linux:
        groups.setdefault(clippy_scope(target, host, full, changed), []).append(target)
    batched = set()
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
    dylint = ("soldr", "cargo", "dylint", "--all", "--", *ALL_TARGETS_SCOPE)
    yield RustLintCheck("dylint", host, dylint)
    if len(linux) > 1:
        # soldr#4779: Dylint forwards every `--target` to one `cargo check`,
        # so the Linux cross targets share host proc-macros and build scripts.
        batch_flags = tuple(arg for target in linux for arg in ("--target", target))
        yield RustLintCheck("dylint", "linux-batch", (*dylint, *batch_flags), linux)
    for target in cross:
        if len(linux) <= 1 or target not in linux:
            yield RustLintCheck("dylint", target, (*dylint, "--target", target))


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
    if check.tool == "dylint":
        return 2
    if "--workspace" in check.command:
        return 3  # --lib --bins full-workspace passes
    return 4  # -p soldr-platform passes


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
    if os.environ.get("SOLDR_PUSH_RUST_LINT_NO_SKIP", "").strip() in {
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


def resolve_parallelism(check_count: int) -> int:
    if check_count <= 1:
        return max(check_count, 1)
    raw = os.environ.get("SOLDR_LINT_PARALLELISM", "").strip()
    if raw.isdigit() and int(raw) > 0:
        return min(int(raw), check_count)
    cpus = os.cpu_count() or 4
    if cpus < 4:
        return 1
    return min(check_count, max(2, min(6, (cpus + 1) // 3)))


def check_env_overrides(
    check: RustLintCheck,
    host: str,
    base_target_dir: Path,
    workers: int,
    has_explicit_build_jobs: bool,
) -> CheckEnvOverrides:
    """Compute disjoint CARGO_TARGET_DIR and per-step CARGO_BUILD_JOBS."""
    target_dir = (
        str(base_target_dir / "lint-targets" / f"{check.tool}-{check.target}")
        if check.target != host
        else None
    )
    build_jobs: str | None = None
    if workers > 1 and not has_explicit_build_jobs:
        cpus = os.cpu_count() or 4
        per_step_jobs = max(2, min(cpus, (cpus * 3 // 2) // workers))
        build_jobs = str(per_step_jobs)
    return CheckEnvOverrides(
        cargo_target_dir=target_dir,
        cargo_build_jobs=build_jobs,
    )


def _run_one(
    check: RustLintCheck,
    host: str,
    base_target_dir: Path,
    workers: int,
    base_env: dict[str, str],
    cancel: threading.Event,
    print_lock: threading.Lock,
) -> RustLintResult:
    if cancel.is_set():
        return RustLintResult(check, 0, 0.0, "")
    with print_lock:
        print(f"{check.tool} {check.target}: starting", flush=True)
    start = time.monotonic()
    overrides = check_env_overrides(
        check,
        host,
        base_target_dir,
        workers,
        bool(base_env.get("CARGO_BUILD_JOBS")),
    )
    env = dict(base_env)
    if overrides.cargo_target_dir is not None:
        env["CARGO_TARGET_DIR"] = overrides.cargo_target_dir
    if overrides.cargo_build_jobs is not None:
        env["CARGO_BUILD_JOBS"] = overrides.cargo_build_jobs
    # File-backed capture avoids pipe deadlocks (zackees/ci.yml PY-003).
    with tempfile.TemporaryFile() as out:
        status = subprocess.run(
            check.command,
            env=env,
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
    base_target_raw = os.environ.get("CARGO_TARGET_DIR", "").strip()
    base_target_dir = (
        Path(base_target_raw) if base_target_raw else Path.cwd() / "target"
    )
    base_env = dict(os.environ)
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
        f"push_rust_lint: running {len(checks)} check(s) with concurrency={workers}",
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


def isolated_cache_root(env: Mapping[str, str], base_target_dir: Path) -> Path | None:
    """Private SOLDR_CACHE_DIR for a source-built soldr, or None if caller set one."""
    if env.get("SOLDR_CACHE_DIR", "").strip():
        return None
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
    plan = select_checks(targets, host, ROOT, changed_paths(ROOT))
    if plan.skip_reason is not None and plan.skipped_count:
        print(
            f"{plan.skip_reason} [skipped {plan.skipped_count} check(s)]",
            flush=True,
        )
    if not plan.checks:
        return 0
    checks = plan.checks
    base_target_dir = Path(
        os.environ.get("CARGO_TARGET_DIR", "").strip() or "target"
    ).resolve()
    global _PREPARE_SOLDR_BIN
    _PREPARE_SOLDR_BIN = "soldr"
    if any(check.batch_targets for check in checks):
        source = _source_soldr(host, base_target_dir / "lint-targets" / "bootstrap")
        soldr_bin = str(source)
        _PREPARE_SOLDR_BIN = soldr_bin
        # soldr#4757: the source-built soldr must never claim the user's
        # ~/.soldr (one daemon owns a root at a time; a 0.9.67 build there
        # locks out every installed 0.9.66 build on the host mid-build). Give
        # it a private root under the target dir unless the caller chose one,
        # and never shut down or remove the ambient daemon/broker.
        isolated = isolated_cache_root(os.environ, base_target_dir)
        if isolated is not None:
            isolated.mkdir(parents=True, exist_ok=True)
            os.environ["SOLDR_CACHE_DIR"] = str(isolated)
        checks = tuple(
            replace(check, command=(soldr_bin, *check.command[1:])) for check in checks
        )
    return _run_checks(checks, host)


if __name__ == "__main__":
    raise SystemExit(run_rust_lint())

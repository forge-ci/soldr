#!/usr/bin/env python3
"""Run soldr's workspace tests after handing the cache route to source Soldr.

The published Soldr bootstrap exists only to compile the checkout.  Source
integration tests execute ``target/debug/soldr`` and must not inherit the
bootstrap daemon route: their wire protocol may legitimately differ.

Two environments run this plan:

* ``--host`` -- the local gate's ``tests`` lane (owner directive 2026-10-16:
  no bosn). Each test is isolated by the nextest run-wrapper, which gives it
  a private ``HOME`` / ``SOLDR_CACHE_DIR`` / XDG root (soldr#3516,
  ``crates/soldr-nextest-wrapper/src/isolate.rs``). This driver isolates
  *itself* for a different reason: its plan runs ``cache shutdown``,
  ``broker remove`` and a source-built ``daemon start``, which on the
  caller's own root would stop their live broker and hand their ``~/.soldr``
  to a source daemon. So it moves ``HOME``, ``XDG_CONFIG_HOME``,
  ``XDG_RUNTIME_DIR``, ``TMPDIR`` and ``SOLDR_CACHE_DIR`` into a private root
  under ``~/.cache/soldr-local-gate/<worktree hash>`` first, and refuses to
  start when that root would be the caller's real home.
* default -- the legacy container layout (``/repo``, ``/target``,
  ``/opt/soldr-bootstrap``), whose image already isolates the driver.
"""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tomllib
from collections.abc import Awaitable
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Mapping, MutableMapping, Protocol

sys.path.insert(0, str(Path(__file__).resolve().parent))
# pylint: disable-next=wrong-import-position
from _tools import (  # noqa: E402 -- script-relative import precedes this
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    OptionalLocks,
)

# pylint: disable-next=wrong-import-position
from crate_graph import (  # noqa: E402 -- script-relative import precedes this
    changed_paths,
    reverse_dependency_closure,
    workspace_crates,
)

# pylint: disable-next=wrong-import-position
from local_gate_gc import (  # noqa: E402 -- script-relative import precedes this
    SandboxLock,
    acquire_sandbox_lock,
    default_cache_root,
    format_prune_summary,
    policy_from_env,
    prune_local_gate_cache,
)

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


@dataclass(frozen=True)
class EnvVar:
    name: str
    value: str


@dataclass(frozen=True)
class Step:
    argv: list[str]
    env: tuple[EnvVar, ...]
    # Variables removed from the inherited environment (none by default:
    # soldr#4210 preserves caller/host CARGO_BUILD_JOBS and SOLDR_JOBS bounds).
    unset: tuple[str, ...] = ()
    # Prefixes removed likewise: the image's dev-loop CARGO_PROFILE_*
    # overrides (release at opt-level 0, incremental) make a build differ
    # from CI's -- a Dylint library built that way lost its `dylint_version`
    # export (zackees/ci.yml#172).
    unset_prefixes: tuple[str, ...] = ()


@dataclass(frozen=True)
class WorkspaceTestPlan:
    """The handoff, by phase rather than by position (soldr#3454).

    ``main`` runs ``setup`` unconditionally, then ``source_start`` and
    ``validation`` under a guard that always runs ``teardown``. Naming the
    phases keeps an added step from silently shifting which one is guarded.
    """

    setup: tuple[Step, ...]
    source_start: Step
    validation: Step
    teardown: tuple[Step, ...]
    # Run only on demand: the nextest command that re-checks the tests a
    # validation run lost to its time budget, one at a time (see
    # ``run_validation``). Appended with ``-E <filterset>``.
    timeout_rerun: Step

    @property
    def steps(self) -> list[Step]:
        return [*self.setup, self.source_start, self.validation, *self.teardown]


# soldr#3731: soldr-cli's guard tests read the whole workspace tree, so a
# change to any crate can reach them; it is always selected.
ALWAYS_SELECTED = ("soldr-cli",)
# Paths inside a crate that are test infrastructure or a dependency edge
# rather than crate source: a change to one runs the full suite.
CRATE_FULL_RUN_PARTS = ("tests", "Cargo.toml")


@dataclass(frozen=True)
class Selection:
    """The packages to test, or None for the whole workspace, and why."""

    packages: tuple[str, ...] | None
    reason: str


def select_packages(root: Path, changed: list[str] | None) -> Selection:
    """Narrow the suite to the reverse-dependency closure of the changed
    crates only on proof (soldr#3731); anything uncertain runs it all.

    A crate's test binaries are built from it and its path-dependency
    closure, against an unchanged Cargo.lock. If every changed path is crate
    source, a crate outside the changed crates' reverse closure builds the
    same test binaries as on the base, so its tests cannot change outcome.
    """
    full = "tests lane: FULL workspace"
    if not changed:
        return Selection(None, f"{full} -- change set unknown or empty")
    try:
        crates = {c.name for c in workspace_crates(root)}
    except (OSError, ValueError, tomllib.TOMLDecodeError) as error:
        return Selection(None, f"{full} -- crate graph unreadable ({error})")
    touched: set[str] = set()
    for path in changed:
        parts = path.split("/")
        if (
            len(parts) < 3
            or parts[0] != "crates"
            or parts[1] not in crates
            or parts[2] in CRATE_FULL_RUN_PARTS
        ):
            return Selection(None, f"{full} -- {path} is not crate source")
        touched.add(parts[1])
    selected = reverse_dependency_closure(root, tuple(sorted(touched)))
    packages = tuple(sorted(selected | set(ALWAYS_SELECTED)))
    skipped = sorted(crates - set(packages))
    return Selection(
        packages,
        f"tests lane: SELECTED {list(packages)} (soldr#3731) -- changes touch only "
        f"{sorted(touched)}; skipped {skipped}, outside their reverse-dependency "
        "closure",
    )


def container_path(path: Path) -> str:
    """Render a Linux container path even when the contract test runs on Windows."""
    return path.as_posix()


def workspace_test_plan(
    *,
    target: Path,
    bootstrap: Path,
    packages: tuple[str, ...] | None = None,
    fail_fast: bool = False,
) -> WorkspaceTestPlan:
    """Return the ordered bootstrap-to-source validation handoff.

    ``packages`` narrows both test stages (soldr#3731); None is --workspace.
    """
    scope = " ".join(f"-p {p}" for p in packages) if packages else "--workspace"
    nextest_failure_mode = "--fail-fast" if fail_fast else "--no-fail-fast"
    built = target / "debug"
    # The source route runs from a snapshot of the built image, never from
    # target/debug itself: nextest's integration-test build relinks
    # target/debug/soldr (and its soldr-daemon sibling) in place mid-run. A
    # teardown through the relinked binary computed a different daemon route,
    # so it never stopped the daemon it started; that orphan kept its store's
    # writer lock, the next run's daemon could not adopt the store, and every
    # gate after a soldr source change built the test profile at 0 hits.
    source = target / "gate-source" / "soldr"
    source_text = container_path(source)
    snapshot = (
        f'mkdir -p "{container_path(source.parent)}"'
        f' && cp -f "{container_path(built / "soldr")}" "{source_text}"'
        f' && if [ -f "{container_path(built / "soldr-daemon")}" ]; then'
        f' cp -f "{container_path(built / "soldr-daemon")}"'
        f' "{container_path(source.parent / "soldr-daemon")}"; fi'
    )
    wrapper_text = container_path(target / "debug" / "soldr-nextest-wrapper")
    base_env = (EnvVar("CARGO_TARGET_DIR", container_path(target)),)
    # soldr#4210: never discard the host's explicit CARGO_BUILD_JOBS / SOLDR_JOBS
    # bound. Only scrub CARGO_PROFILE_* overrides, which affect CI parity
    # (zackees/ci.yml#172).
    source_unset: tuple[str, ...] = ()
    source_unset_prefixes = ("CARGO_PROFILE_",)
    return WorkspaceTestPlan(
        setup=(
            Step(
                [
                    container_path(bootstrap),
                    "cargo",
                    "build",
                    "-p",
                    "soldr-cli",
                    "--bin",
                    "soldr",
                    "-p",
                    "soldr-nextest-wrapper",
                    "--bin",
                    "soldr-nextest-wrapper",
                ],
                base_env,
            ),
            Step(["sh", "-c", snapshot], ()),
            # soldr#3454: the black-box suites of the Nextest run-wrapper (the
            # only implementation is the native binary built above). The env
            # var is always set here, so the suites really run instead of
            # skipping for want of a binary. Needs no daemon.
            Step(
                [
                    "uv",
                    "run",
                    "--no-project",
                    "--python",
                    "3.13",
                    "--with",
                    "pyzest==0.2.3",
                    "python",
                    "-m",
                    "pyzest",
                    "-q",
                    "tests/test_nextest_timeout_wrapper.py",
                    "tests/test_nextest_memory_guard.py",
                ],
                (EnvVar("SOLDR_NEXTEST_WRAPPER_UNDER_TEST", wrapper_text),),
            ),
            Step(
                [
                    container_path(bootstrap),
                    "cache",
                    "shutdown",
                    "--shutdown-timeout-seconds",
                    "30",
                ],
                (),
            ),
            Step([container_path(bootstrap), "broker", "remove"], ()),
        ),
        # Preserve any host CARGO_BUILD_JOBS / SOLDR_JOBS bound (soldr#4210)
        # while still scrubbing dev-loop CARGO_PROFILE_* overrides.
        source_start=Step(
            [source_text, "daemon", "start"],
            (),
            unset=source_unset,
            unset_prefixes=source_unset_prefixes,
        ),
        # zackees/ci.yml#168/#172: exactly the *test* stage of the frozen DAG
        # CI's build-linux-x64 lane runs (`soldr ci-test --explain-plan`:
        # `nextest`; no doctests, soldr#5300). Its lint stages -- rustfmt,
        # Clippy, Dylint, dependency policy -- are host-safe and run on the
        # host in the local gate's `rust` lane (`soldr lint rust`, `soldr
        # lint deps`); only the tests start soldr daemons, so only they need
        # isolation.
        # nextest, not a bare `cargo test --workspace`: libtest's shared
        # process let one panicking test poison a crate-wide env lock and fail
        # six unrelated tests, which nextest's process-per-test model cannot.
        validation=Step(
            [
                "sh",
                "-c",
                f'"{source_text}" cargo nextest run {nextest_failure_mode} {scope} --lib --tests',
            ],
            base_env,
            unset=source_unset,
            unset_prefixes=source_unset_prefixes,
        ),
        timeout_rerun=Step(
            [
                source_text,
                *("cargo", "nextest", "run", "--no-fail-fast", *scope.split()),
                *("--lib", "--tests", "--test-threads", "1"),
            ],
            base_env,
            unset=source_unset,
            unset_prefixes=source_unset_prefixes,
        ),
        teardown=(
            Step(
                [source_text, "cache", "shutdown", "--shutdown-timeout-seconds", "30"],
                (),
            ),
            Step([source_text, "broker", "remove"], ()),
        ),
    )


class ProcessLauncher(Protocol):
    """The call shape of `subprocess.run` as `run_step` uses it."""

    def __call__(
        self,
        argv: list[str],
        /,
        *,
        cwd: Path,
        env: Mapping[str, str],
        check: bool,
    ) -> object: ...


def run_step(
    step: Step,
    *,
    repo: Path,
    transcript: list[str] | None = None,
    launch: ProcessLauncher = subprocess.run,
) -> None:
    """Run one step, streaming its output; with ``transcript``, also keep it.

    ``launch`` is the process launcher for the untranscribed route; tests pass
    a typed fake to observe the child environment.
    """
    env = _env.snapshot()
    for name in step.unset:
        env.pop(name, None)
    for name in [n for n in env if n.startswith(step.unset_prefixes)]:
        env.pop(name)
    env.update((var.name, var.value) for var in step.env)
    if transcript is None:
        launch(step.argv, cwd=repo, env=_env.child_env(env), check=True)
        return
    # Tee, never swallow: every line still reaches the lane log as it arrives.
    with subprocess.Popen(
        step.argv,
        cwd=repo,
        env=_env.child_env(env),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
    ) as proc:
        assert proc.stdout is not None
        for line in proc.stdout:
            sys.stdout.write(line)
            transcript.append(line)
    if proc.returncode != 0:
        raise subprocess.CalledProcessError(proc.returncode, step.argv)


ANSI = re.compile(r"\x1b\[[0-9;]*m")
TIMEOUT_LINE = re.compile(r"\bTIMEOUT \[[^\]]*\] (?:\([^)]*\) )?(\S+) (\S+)\s*$")
SUMMARY_LINE = re.compile(r"\bSummary \[[^\]]*\] (.*)$")


@dataclass(frozen=True)
class TimedOutTest:
    """One test nextest stopped at its time budget."""

    binary_id: str
    name: str


def timed_out_only(lines: list[str]) -> list[TimedOutTest]:
    """The tests a nextest run lost only to its time budget, in order.

    Empty unless nextest's summary reports timeouts and nothing else wrong:
    any failed, crashed or leaky test, or no summary at all (the build
    failed first), keeps the run red.
    """
    summary = ""
    tests: list[TimedOutTest] = []
    for raw in lines:
        line = ANSI.sub("", raw)
        if found := SUMMARY_LINE.search(line):
            summary = found.group(1)
        elif found := TIMEOUT_LINE.search(line):
            test = TimedOutTest(found.group(1), found.group(2))
            if test not in tests:
                tests.append(test)
    bad = ("failed", "leak", "signal", "crash", "abort", "exec fail")
    if "timed out" not in summary or any(word in summary for word in bad):
        return []
    return tests


def rerun_filter(tests: list[TimedOutTest]) -> str:
    return " | ".join(f"(binary_id(={t.binary_id}) & test(={t.name}))" for t in tests)


class StepRunner(Protocol):
    """The call shape `run_step` is driven through; tests pass a typed fake."""

    def __call__(
        self, step: Step, *, repo: Path, transcript: list[str] | None = None
    ) -> None: ...


class PlanFactory(Protocol):
    """The call shape of `workspace_test_plan`; tests pass a typed fake."""

    def __call__(
        self,
        *,
        target: Path,
        bootstrap: Path,
        packages: tuple[str, ...] | None = None,
        fail_fast: bool = False,
    ) -> WorkspaceTestPlan: ...


@dataclass(frozen=True)
class WorkspaceSeams:
    """Collaborators of the workspace lane; the real ones unless a test passes fakes."""

    plan: PlanFactory = workspace_test_plan
    run: StepRunner = run_step
    timed_out: Callable[[list[str]], list[TimedOutTest]] = timed_out_only


REAL_WORKSPACE_SEAMS = WorkspaceSeams()


def run_validation(
    plan: WorkspaceTestPlan,
    *,
    repo: Path,
    fail_fast: bool = False,
    seams: WorkspaceSeams = REAL_WORKSPACE_SEAMS,
) -> None:
    """Run the validation step; re-check, alone, tests that only timed out.

    A loaded shared host starves fixture-compiling integration tests past
    their nextest budget, a different handful each run (soldr's CLAUDE.md:
    "rerun the failed job before blaming the PR"). When the summary shows
    timeouts and no failure, each timed-out test runs again with one test
    thread and the full budget. The lane passes only if every one of them
    passes; the banners name them so the rerun is never silent. A failed,
    crashed or leaky test is never rerun.
    """
    transcript: list[str] = []
    try:
        seams.run(plan.validation, repo=repo, transcript=transcript)
        return
    except subprocess.CalledProcessError:
        if fail_fast:
            # A stopped run can leave tests unexecuted even if a timeout rerun passes.
            raise
        tests = seams.timed_out(transcript)
        if not tests:
            raise
    names = ", ".join(f"{t.binary_id} {t.name}" for t in tests)
    print(
        f"tests lane: {len(tests)} test(s) only TIMED OUT under host load;"
        f" re-checking them one at a time: {names}",
        flush=True,
    )
    rerun = plan.timeout_rerun
    seams.run(
        Step(
            [*rerun.argv, "-E", rerun_filter(tests)],
            rerun.env,
            rerun.unset,
            rerun.unset_prefixes,
        ),
        repo=repo,
    )
    print(
        f"tests lane: TIMEOUT RERUN PASSED for {len(tests)} test(s): {names}",
        flush=True,
    )


def cleanup(
    steps: list[Step],
    *,
    repo: Path,
    preserve_primary: bool,
    seams: WorkspaceSeams = REAL_WORKSPACE_SEAMS,
) -> None:
    """Run all source-route cleanup steps without hiding a test failure."""
    failures: list[subprocess.CalledProcessError | OSError] = []
    for step in steps:
        try:
            seams.run(step, repo=repo)
        except (subprocess.CalledProcessError, OSError) as error:
            failures.append(error)
            print(f"cleanup failed: {' '.join(step.argv)}", file=sys.stderr)
    if failures and not preserve_primary:
        raise failures[0]


class IsolationError(RuntimeError):
    """The host run cannot prove it is isolated, so it does not start."""


@dataclass(frozen=True)
class HostLayout:
    home: Path
    target: Path
    tmp: Path
    runtime: Path


def host_layout(git_dir: Path, cache_home: Path) -> HostLayout:
    """A private root per worktree (keyed by its git dir), kept between runs
    so the target dir and the private soldr cache stay warm. It lives under
    the user cache dir, never inside a checkout: fixtures create their
    "pin-free" cwd under TMPDIR, and a TMPDIR below the repository would put
    its rust-toolchain.toml above every one of them. TMPDIR is not under the
    user's home either: fixtures walk up from their temp dirs looking for a
    repo-local ``.cargo``/``.rustup``, and a TMPDIR below ``$HOME`` finds the
    caller's real ones (as on a CI runner, TMPDIR is under /tmp). The runtime
    dir holds the broker socket, so it is short and under /tmp (sun_path)."""
    tag = hashlib.sha256(str(git_dir.resolve()).encode()).hexdigest()[:10]
    root = cache_home / "soldr-local-gate" / tag
    return HostLayout(
        home=root / "home",
        target=root / "target",
        tmp=Path(f"/tmp/soldr-gate-{os.getuid()}-{tag}-tmp"),
        runtime=Path(f"/tmp/soldr-gate-{os.getuid()}-{tag}"),
    )


def pinned_ancestor(path: Path) -> Path | None:
    """The first rust-toolchain(.toml) at or above ``path``, if any."""
    for parent in (path, *path.parents):
        for name in ("rust-toolchain.toml", "rust-toolchain"):
            if (parent / name).is_file():
                return parent / name
    return None


@dataclass(frozen=True)
class HostRun:
    target: Path
    bootstrap: Path
    lock: SandboxLock | None = None


def load_aware_test_threads(cpus: int, load1: float) -> int:
    """Nextest's test concurrency for a host that other work is also using.

    Nextest defaults to one test per CPU and assumes the CPUs are free. On a
    shared host (several agents' gates and builds) the one-minute load was
    80-170 on 16 CPUs, and fixture-compiling integration tests then missed
    their 120 s nextest budget in every run -- a different handful each time,
    none related to the change under test. Scale the CPU count by the share
    the host can give us (``cpus / load``), never below 2 and never above
    ``cpus``. An idle host keeps the full default.
    """
    cpus = max(1, cpus)
    share = cpus / max(float(cpus), load1)
    return max(2, min(cpus, int(cpus * share)))


def _caller_config_max_parallel_compiles(
    caller: Mapping[str, str], real_home: Path
) -> int | None:
    """Read ``[jobs].max_parallel_compiles`` from the caller's soldr config.toml.

    In ``--host`` mode ``SOLDR_CACHE_DIR`` moves to a private root, which would
    otherwise hide the host operator's ``[jobs]`` cap (soldr#4210).
    """
    caller_root = caller.get("SOLDR_CACHE_DIR", "").strip()
    config_root = Path(caller_root) if caller_root else real_home / ".soldr"
    config_path = config_root / "config.toml"
    if not config_path.is_file():
        return None
    try:
        parsed = tomllib.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError):
        return None
    jobs = parsed.get("jobs")
    if not isinstance(jobs, dict):
        return None
    limit = jobs.get("max_parallel_compiles")
    if isinstance(limit, int) and not isinstance(limit, bool) and limit > 0:
        return limit
    return None


def host_environment(
    layout: HostLayout,
    caller: Mapping[str, str],
    real_home: Path,
    out: MutableMapping[str, str],
) -> None:
    """Fill ``out`` with the child environment: private identity roots, the
    caller's toolchain and uv caches (read-mostly, outside soldr's state).
    ``out`` is untouched when the layout fails a check."""
    if layout.home.resolve() == real_home.resolve():
        raise IsolationError(f"private HOME {layout.home} is the caller's home")
    env = _env.child_env(
        caller,
        remove=(EnvKey.CI, EnvKey.SOLDR_TEST_ISOLATED, EnvKey.SOLDR_RUSTC_WRAPPER),
        values={
            EnvKey.HOME: str(layout.home),
            EnvKey.XDG_CONFIG_HOME: str(layout.home / ".config"),
            EnvKey.XDG_RUNTIME_DIR: str(layout.runtime),
            EnvKey.TMPDIR: str(layout.tmp),
            EnvKey.SOLDR_CACHE_DIR: str(layout.home / ".soldr" / "bootstrap"),
            EnvKey.CARGO_HOME: caller.get(
                EnvKey.CARGO_HOME.value, str(real_home / ".cargo")
            ),
            EnvKey.RUSTUP_HOME: caller.get(EnvKey.RUSTUP_HOME.value)
            or str(real_home / ".rustup"),
            EnvKey.UV_CACHE_DIR: caller.get(EnvKey.UV_CACHE_DIR.value)
            or str(real_home / ".cache" / "uv"),
            EnvKey.UV_PYTHON_INSTALL_DIR: caller.get(EnvKey.UV_PYTHON_INSTALL_DIR.value)
            or str(real_home / ".local" / "share" / "uv" / "python"),
        },
    )
    # soldr#4210: carry the caller's config.toml [jobs].max_parallel_compiles
    # into the private root as SOLDR_JOBS when SOLDR_JOBS is unset so moving
    # SOLDR_CACHE_DIR never drops the host's admission ceiling.
    if not env.get("SOLDR_JOBS", "").strip():
        config_limit = _caller_config_max_parallel_compiles(caller, real_home)
        if config_limit is not None:
            # soldr-lint-ci: allow managed-build-defaults -- mirror explicit host config into the private root (#4210)
            env["SOLDR_JOBS"] = str(config_limit)  # ci-lint: allow GEN-012 caller cap
    # An explicit NEXTEST_TEST_THREADS (the caller's) stays authoritative.
    if "NEXTEST_TEST_THREADS" not in env:
        env["NEXTEST_TEST_THREADS"] = str(
            load_aware_test_threads(os.cpu_count() or 1, os.getloadavg()[0])
        )
    # CI parity, not isolation (each test is isolated by the nextest
    # wrapper): an agent session's variables change what the code under test
    # does (IN_CLUD turns a Dylint warning into an error), and no CI runner
    # has them.
    for name in [k for k in env if k == "IN_CLUD" or k.startswith("CLUD_")]:
        del env[name]
    env.pop("BASH_ENV", None)
    # The caller's soldr shim and pinned-bin dirs (~/.soldr/<ver>/shims,
    # ~/.soldr/bin) re-enter the caller's soldr, which dials the caller's
    # broker: a fixture resolving `rustc` there reaches the caller's state.
    # The nextest wrapper strips its own caller's root the same way, but by
    # then HOME is already the private one, so the real root goes here. The
    # bootstrap was resolved before this, by absolute path.
    caller_root = real_home / ".soldr"
    env["PATH"] = os.pathsep.join(
        entry
        for entry in caller.get("PATH", "").split(os.pathsep)
        if entry and not Path(entry).is_relative_to(caller_root)
    )
    gitconfig = real_home / ".gitconfig"
    if "GIT_CONFIG_GLOBAL" not in env and gitconfig.is_file():
        env["GIT_CONFIG_GLOBAL"] = str(gitconfig)
    soldr_root = real_home / ".soldr"
    for name in ("HOME", "SOLDR_CACHE_DIR", "XDG_CONFIG_HOME", "TMPDIR"):
        value = Path(env[name]).resolve()
        if value == real_home.resolve() or value.is_relative_to(soldr_root):
            raise IsolationError(f"{name}={value} reaches the caller's soldr state")
    out.clear()
    out.update(env)


async def absolute_git_dir_async(repo: Path) -> Path:
    """``git rev-parse --absolute-git-dir`` via typed ``AsyncGitClient``."""
    try:
        return await AsyncGitClient(
            repo, AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT)
        ).absolute_git_dir()
    except AsyncGitError as exc:
        raise subprocess.CalledProcessError(
            exc.returncode or 1, ["rev-parse", "--absolute-git-dir"], stderr=exc.detail
        ) from exc


def absolute_git_dir(repo: Path) -> Path:
    return asyncio.run(absolute_git_dir_async(repo))


async def prepare_host_async(
    repo: Path,
    *,
    git_dir: Callable[[Path], Awaitable[Path]] | None = None,
) -> HostRun:
    """Isolate this process's environment for the driver's own steps.

    `git_dir` is read at call time; CI passes none and gets the real `git rev-parse`.
    """
    caller = _env.snapshot()
    bootstrap = shutil.which("soldr", path=caller.get("PATH"))
    if bootstrap is None:
        raise IsolationError("no `soldr` on PATH to bootstrap the checkout")
    cache_home = Path(caller.get("XDG_CACHE_HOME") or Path.home() / ".cache")
    git_dir_of = absolute_git_dir_async if git_dir is None else git_dir
    layout = host_layout(await git_dir_of(repo), cache_home)
    pin = pinned_ancestor(layout.tmp)
    if pin is not None:
        raise IsolationError(f"private TMPDIR {layout.tmp} sits below {pin}")
    env = _env.EnvMap()
    host_environment(layout, caller, Path.home(), env)
    for path in (layout.home, layout.target, layout.tmp):
        path.mkdir(parents=True, exist_ok=True)
    layout.runtime.mkdir(mode=0o700, exist_ok=True)
    os.chmod(layout.runtime, 0o700)
    sandbox_root = layout.home.parent
    lock = acquire_sandbox_lock(sandbox_root)
    summary = prune_local_gate_cache(
        sandbox_root.parent,
        current_sandbox=sandbox_root,
        policy=policy_from_env(caller),
    )
    if summary_line := format_prune_summary(summary):
        print(summary_line, flush=True)
    _env.install_snapshot(env)
    print(
        f"tests lane: host run, private HOME={layout.home}, "
        f"XDG_RUNTIME_DIR={layout.runtime}; each test gets its own root from the nextest wrapper",
        flush=True,
    )
    cargo_home_source = "explicit" if "CARGO_HOME" in caller else "host"
    print(
        f"tests lane: cargo home: {env['CARGO_HOME']} (source: {cargo_home_source})",
        flush=True,
    )
    return HostRun(layout.target, Path(bootstrap).resolve(), lock=lock)


def prepare_host(
    repo: Path,
    *,
    git_dir: Callable[[Path], Awaitable[Path]] | None = None,
) -> HostRun:
    return asyncio.run(prepare_host_async(repo, git_dir=git_dir))


def _prune_cache_cli() -> int:
    summary = prune_local_gate_cache(
        default_cache_root(_env.snapshot()),
        policy=policy_from_env(_env.snapshot()),
    )
    if line := format_prune_summary(summary, always=True):
        print(line, flush=True)
    return 0


def _run_workspace_plan(
    plan: WorkspaceTestPlan,
    *,
    repo: Path,
    fail_fast: bool,
    seams: WorkspaceSeams = REAL_WORKSPACE_SEAMS,
) -> None:
    resolved_repo = repo.resolve()
    for step in plan.setup:
        seams.run(step, repo=resolved_repo)
    try:
        seams.run(plan.source_start, repo=resolved_repo)
        run_validation(plan, repo=resolved_repo, fail_fast=fail_fast, seams=seams)
    except BaseException:
        cleanup(
            list(plan.teardown),
            repo=resolved_repo,
            preserve_primary=True,
            seams=seams,
        )
        raise
    cleanup(
        list(plan.teardown),
        repo=resolved_repo,
        preserve_primary=False,
        seams=seams,
    )


async def _main_async(
    argv: list[str] | None = None, *, seams: WorkspaceSeams = REAL_WORKSPACE_SEAMS
) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path("/repo"))
    parser.add_argument("--target", type=Path, default=Path("/target"))
    parser.add_argument(
        "--bootstrap", type=Path, default=Path("/opt/soldr-bootstrap/bin/soldr")
    )
    parser.add_argument(
        "--host",
        action="store_true",
        help="run on this host from the current checkout, in a private soldr root",
    )
    parser.add_argument(
        "--prune",
        action="store_true",
        help="prune idle/old local-gate sandboxes under ~/.cache/soldr-local-gate and exit",
    )
    parser.add_argument(
        "--fail-fast",
        action="store_true",
        default=_env.get(EnvKey.SOLDR_LOCAL_TEST_FAIL_FAST) == "1",
        help="stop scheduling tests after the first failure (SOLDR_LOCAL_TEST_FAIL_FAST=1)",
    )
    args = parser.parse_args(argv)
    if args.prune:
        return _prune_cache_cli()
    host_lock: SandboxLock | None = None
    if args.host:
        args.repo = Path.cwd()
        try:
            run = await prepare_host_async(args.repo)
            args.target, args.bootstrap, host_lock = (
                run.target,
                run.bootstrap,
                run.lock,
            )
        except IsolationError as error:
            print(f"tests lane: REFUSED -- {error}", file=sys.stderr, flush=True)
            return 2
    try:
        # zackees/ci.yml#196: echo the gate's nonce from the tree this run tests,
        # so the gate can prove it tested the worktree that invoked it.
        nonce = args.repo / ".gate-nonce"
        seen = (
            nonce.read_text(encoding="utf-8").strip() if nonce.is_file() else "(none)"
        )
        print(f"gate-nonce: {seen}", flush=True)

        selection = select_packages(args.repo, await changed_paths(args.repo))
        print(selection.reason, flush=True)
        plan = seams.plan(
            target=args.target,
            bootstrap=args.bootstrap,
            packages=selection.packages,
            fail_fast=args.fail_fast,
        )
        _run_workspace_plan(plan, repo=args.repo, fail_fast=args.fail_fast, seams=seams)
    finally:
        if host_lock is not None:
            host_lock.close()
    return 0


def main(
    argv: list[str] | None = None, *, seams: WorkspaceSeams = REAL_WORKSPACE_SEAMS
) -> int:
    return asyncio.run(_main_async(argv, seams=seams))


if __name__ == "__main__":
    raise SystemExit(main())

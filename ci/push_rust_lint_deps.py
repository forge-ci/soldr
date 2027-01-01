"""Typed collaborators of `ci/push_rust_lint.py`: Protocols and `RustLintDeps` only.

This module has no behaviour and no runtime imports from the project. The data
types the Protocols mention stay in `ci/push_rust_lint_checks.py`
(`RustLintCheck`) and `ci/push_rust_lint.py` (`SelectedChecks`, `RustLintScope`,
`RustLintResult`), because both files are attested Rust inputs named in five
attestation lists. Moving them here would let a later change to lint scope pass
as "Rust unchanged". The imports below are type-only, so there is no runtime
cycle.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import subprocess
import threading
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import IO, TYPE_CHECKING, Protocol

if TYPE_CHECKING:
    from crate_graph import BaseRefConfig
    from push_rust_lint import RustLintResult, RustLintScope, SelectedChecks
    from push_rust_lint_checks import RustLintCheck


class SourceSoldr(Protocol):
    """`_source_soldr`: build the checkout's soldr for `host` into `target_dir`."""

    async def __call__(self, host: str, target_dir: Path, /) -> Path: ...


class ChangedPaths(Protocol):
    """`crate_graph.changed_paths`: paths changed since the merge base, or None."""

    async def __call__(
        self, root: Path, /, *, config: BaseRefConfig | None = None
    ) -> list[str] | None: ...


class SelectChecks(Protocol):
    """`select_checks`: the checks this push must run, after proof-based skips."""

    def __call__(
        self,
        targets: list[str],
        host: str,
        root: Path,
        changed: list[str] | None,
        /,
        *,
        lint_scope: RustLintScope | None = None,
    ) -> SelectedChecks: ...


class CombineChecks(Protocol):
    """`combine_checks`: join each Clippy/Dylint pair that one compile can serve."""

    def __call__(
        self, checks: tuple[RustLintCheck, ...], host: str, root: Path, /
    ) -> tuple[RustLintCheck, ...]: ...


class RunChecks(Protocol):
    """`_run_checks`: run the checks for `host` and return the first failing exit code."""

    def __call__(
        self,
        checks: tuple[RustLintCheck, ...],
        host: str,
        deps: RustLintDeps,
        /,
    ) -> int: ...


class RunOne(Protocol):
    """`_run_one`: run one check, honouring the shared cancel flag and semaphores."""

    def __call__(
        self,
        check: RustLintCheck,
        host: str,
        base_target_dir: Path,
        workers: int,
        base_env: dict[str, str],
        cancel: threading.Event,
        print_lock: threading.Lock,
        cross_target_sem: threading.BoundedSemaphore | None,
        dylint_sem: threading.BoundedSemaphore | None,
        deps: RustLintDeps,
        /,
    ) -> RustLintResult: ...


class DeclaredTargets(Protocol):
    """`_declared_targets`: read `workspace.metadata.soldr.targets` from Cargo.toml."""

    def __call__(self, manifest_path: Path, /) -> list[str]: ...


class HostProbe(Protocol):
    """A host or cgroup reading with no arguments; None when the host does not report it."""

    def __call__(self) -> int | None: ...


class DylintConcurrency(Protocol):
    """`resolve_dylint_concurrency`: cap simultaneous Dylint checks."""

    def __call__(
        self, *, workers: int, cpus: int, available_memory_bytes: int | None
    ) -> int: ...


class ProcessRun(Protocol):
    """The `subprocess.run` call shape used to execute one lint check."""

    def __call__(
        self,
        command: tuple[str, ...],
        /,
        *,
        env: Mapping[str, str],
        stdout: IO[bytes],
        stderr: int,
        check: bool,
    ) -> subprocess.CompletedProcess[bytes]: ...


@dataclass(frozen=True)
class RustLintDeps:
    """Every collaborator `run_rust_lint` reaches through a name.

    Build the real set with `push_rust_lint.default_deps()`.
    """

    source_soldr: SourceSoldr
    changed_paths: ChangedPaths
    select_checks: SelectChecks
    combine_checks: CombineChecks
    run_checks: RunChecks
    run_one: RunOne
    declared_targets: DeclaredTargets
    cpu_count: HostProbe
    available_memory_bytes: HostProbe
    cgroup_cpu_quota_cpus: HostProbe
    resolve_dylint_concurrency: DylintConcurrency
    process_run: ProcessRun

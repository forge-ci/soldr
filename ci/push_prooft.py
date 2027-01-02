"""Read back Prooft lint evidence before publishing the exact attested commit."""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import importlib
import inspect
import json
import re
import subprocess
import sys
import time
from collections.abc import Callable, Collection, Iterable, Mapping, Sequence
from dataclasses import dataclass, replace
from enum import Enum
from pathlib import Path
from typing import Any, NamedTuple, Protocol, cast

_ROOT = Path(__file__).resolve().parents[1]
for _p in (_ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncProoftClient,
    AsyncProoftError,
    ProoftCommandResult,
    ProoftCommitSha,
    ProoftGateName,
    ProoftLaneCommand,
    ProoftLaneName,
    ProoftVerifyIdentity,
    Revision,
    StdioMode,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import (  # noqa: E402  # pylint: disable=wrong-import-position
    EnvKey,
    EnvMap,
)


def emitted_gates(bundle: object) -> set[str]:
    """Use the OBS Rust emit v1 coverage contract."""
    if not isinstance(bundle, Mapping):
        return set()
    bundle_map = cast(Mapping[str, object], bundle)
    if bundle_map.get("v") != 1:
        return set()
    records = bundle_map.get("attestations")
    if not isinstance(records, list):
        return set()
    gates: set[str] = set()
    for record in cast(list[object], records):
        if isinstance(record, Mapping):
            gate = cast(Mapping[str, object], record).get("gate")
            if isinstance(gate, str):
                gates.add(gate)
    return gates


def emitted_v3_surfaces(bundle: object) -> set[str]:
    """Extract proven command-surface IDs from a v3 `prooft emit` bundle (soldr#5579)."""
    if not isinstance(bundle, Mapping):
        return set()
    bundle_map = cast(Mapping[str, object], bundle)
    if bundle_map.get("v") != 3:
        return set()
    records = bundle_map.get("proofs")
    if not isinstance(records, list):
        return set()
    surfaces: set[str] = set()
    for record in cast(list[object], records):
        if isinstance(record, Mapping):
            surface = cast(Mapping[str, object], record).get("surface")
            if isinstance(surface, str):
                surfaces.add(surface)
    return surfaces


async def has_valid_v3_proof_async(root: Path, base: str, head_sha: str) -> bool:
    """Return True when `head_sha` is validly attested under `Ci-Proof:` v3 dual mode."""
    import proof_v3_pilot

    if not await proof_v3_pilot.policy_has_v3_surfaces(root, rev=base):
        return False
    required_jobs: tuple[str, ...] = (proof_v3_pilot.DEFAULT_LINT_JOB,)
    try:
        attest = importlib.import_module("ci_lint.attestations")
        loaded = attest.load_definition(root, rev=base)
        if (
            loaded is not None
            and loaded.definition is not None
            and loaded.definition.proof_policy is not None
            and proof_v3_pilot.PYTHON_TESTS_JOB in loaded.definition.proof_policy.jobs()
        ):
            required_jobs = (
                proof_v3_pilot.DEFAULT_LINT_JOB,
                proof_v3_pilot.PYTHON_TESTS_JOB,
            )
    except ModuleNotFoundError:
        pass
    verdict = await proof_v3_pilot.verify_commit_dual(
        root, base, head_sha, required_jobs=required_jobs
    )
    return verdict.outcome in (
        proof_v3_pilot.ProofVerificationOutcome.VERIFIED_V3,
        proof_v3_pilot.ProofVerificationOutcome.VERIFIED_EXTERNAL_OIDC,
    )


def has_valid_v3_proof(root: Path, base: str, head_sha: str) -> bool:
    return asyncio.run(has_valid_v3_proof_async(root, base, head_sha))


_ATTESTATION_PREFIX = "Ci-Attestation:"


@dataclass(frozen=True)
class _ParsedAttestationTrailer:
    """Typed header fields parsed from one `Ci-Attestation:` JSON trailer."""

    gate: str
    tree: str | None
    parents: tuple[str, ...] | None


@dataclass(frozen=True)
class PrunedTrailersResult:
    """Result of removing stale `Ci-Attestation:` trailers from a commit message."""

    message: str
    pruned: int


# stringly: edge
def parse_attestation_trailer(line: str) -> _ParsedAttestationTrailer | None:
    """Parse one `Ci-Attestation:` trailer line into typed fields at the JSON edge."""
    raw = line[len(_ATTESTATION_PREFIX) :].strip()
    try:
        parsed: object = json.loads(raw)
    except json.JSONDecodeError:
        return None
    if not isinstance(parsed, Mapping):
        return None
    record = cast(Mapping[str, object], parsed)
    gate = record.get("gate")
    if not isinstance(gate, str) or not gate:
        return None
    raw_tree = record.get("tree")
    tree = raw_tree if isinstance(raw_tree, str) else None
    raw_parents = record.get("parents")
    parents: tuple[str, ...] | None = None
    if isinstance(raw_parents, list):
        parent_list = cast(list[object], raw_parents)
        if all(isinstance(item, str) for item in parent_list):
            parents = tuple(item for item in parent_list if isinstance(item, str))
    return _ParsedAttestationTrailer(gate=gate, tree=tree, parents=parents)


def _is_stale_attestation_trailer(
    line: str,
    *,
    tree: str,
    parents: Sequence[str],
    valid_gates: set[str],
    declared_gates: set[str] | None,
) -> bool:
    trailer = parse_attestation_trailer(line)
    if trailer is None:
        return True
    if trailer.gate in valid_gates:
        return False
    if declared_gates is not None and trailer.gate not in declared_gates:
        return True
    return trailer.tree != tree or trailer.parents != tuple(parents)


def prune_stale_attestation_trailers(
    message: str,
    *,
    tree: str,
    parents: Sequence[str],
    valid_gates: set[str],
    declared_gates: set[str] | None = None,
) -> PrunedTrailersResult:
    """Remove stale, malformed, or retired `Ci-Attestation:` trailers left by amends."""
    kept: list[str] = []
    pruned = 0
    for line in message.splitlines():
        if line.startswith(_ATTESTATION_PREFIX) and _is_stale_attestation_trailer(
            line,
            tree=tree,
            parents=parents,
            valid_gates=valid_gates,
            declared_gates=declared_gates,
        ):
            pruned += 1
            continue
        kept.append(line)
    if pruned == 0:
        return PrunedTrailersResult(message=message, pruned=0)
    return PrunedTrailersResult(message="\n".join(kept).rstrip() + "\n", pruned=pruned)


class _CommitRecord(Protocol):
    """The prooft `Commit` fields the trailer prune reads."""

    @property
    def sha(self) -> str: ...

    @property
    def tree(self) -> str: ...

    @property
    def parents(self) -> tuple[str, ...]: ...

    @property
    def message(self) -> str: ...


class _AmendGit(Protocol):
    def amend_message(self, message: str) -> str: ...


class _PruneRepo(Protocol):
    """The prooft `Repo` members the trailer prune uses."""

    @property
    def git(self) -> _AmendGit: ...

    def commit(self, rev: str = "HEAD") -> _CommitRecord: ...

    def emit(self, rev: str = "HEAD") -> object: ...


class _PrunePolicy(Protocol):
    @property
    def gates(self) -> Collection[str]:
        """The declared gate paths, the keys of `Policy.gates`."""
        ...


class GatePathLike(Protocol):
    @property
    def path(self) -> str: ...


class PythonAttestationRule(Protocol):
    """The members of the pinned `ci_lint.python_attestation` rule the push lanes read."""

    @property
    def PYTHON_LINT_PYRIGHTER(self) -> tuple[GatePathLike, ...]: ...

    @property
    def PYTHON_UNCHANGED(self) -> GatePathLike: ...

    def python_changed(self, repo: Path, base: str, head: str, /) -> bool: ...


@dataclass(frozen=True)
class _LoadedPythonRule:
    PYTHON_LINT_PYRIGHTER: tuple[GatePathLike, ...]
    PYTHON_UNCHANGED: GatePathLike
    python_changed: Callable[[Path, str, str], bool]


def load_python_attestation_rule() -> PythonAttestationRule:
    """Load the pinned `ci_lint.python_attestation` rule module.

    The module arrives as a runtime import, so its members are read once here into a
    typed object. A member that is missing fails here, and is never skipped.
    """
    rule = importlib.import_module("ci_lint.python_attestation")
    return _LoadedPythonRule(
        PYTHON_LINT_PYRIGHTER=rule.PYTHON_LINT_PYRIGHTER,
        PYTHON_UNCHANGED=rule.PYTHON_UNCHANGED,
        python_changed=rule.python_changed,
    )


def _prune_stale_trailers_on_head(repo: _PruneRepo, policy: _PrunePolicy) -> int:
    head = repo.commit()
    valid = emitted_gates(repo.emit(head.sha))
    result = prune_stale_attestation_trailers(
        head.message,
        tree=head.tree,
        parents=head.parents,
        valid_gates=valid,
        declared_gates=set(policy.gates),
    )
    if result.pruned > 0:
        repo.git.amend_message(result.message)
        print(
            f"prooft: pruned {result.pruned} stale Ci-Attestation trailer(s) "
            "from amended commit",
            flush=True,
        )
    return result.pruned


async def emit_v3_proof_after_lanes_async(
    root: Path,
    head_sha: str,
    *,
    rust_unchanged: bool,
    python_changed: bool,
    python_tests_unchanged: bool = True,
    secs: int,
) -> bool:
    """Attach compact `Ci-Proof:` v3 trailer(s) to HEAD after passing lint lanes."""
    import proof_v3_pilot

    if not await proof_v3_pilot.policy_has_v3_surfaces(root):
        return False
    surfaces = proof_v3_pilot.select_surfaces_for_push(
        rust_unchanged=rust_unchanged,
        python_changed=python_changed,
        python_tests_unchanged=python_tests_unchanged,
    )
    await proof_v3_pilot.emit_commit_proofs(
        root,
        surfaces=surfaces,
        secs=secs,
        head=head_sha,
        amend=True,
    )
    return True


def emit_v3_proof_after_lanes(
    root: Path,
    head_sha: str,
    *,
    rust_unchanged: bool,
    python_changed: bool,
    python_tests_unchanged: bool = True,
    secs: int,
) -> bool:
    return asyncio.run(
        emit_v3_proof_after_lanes_async(
            root,
            head_sha,
            rust_unchanged=rust_unchanged,
            python_changed=python_changed,
            python_tests_unchanged=python_tests_unchanged,
            secs=secs,
        )
    )


def sign_ci(output: Path, *, client: AsyncProoftClient | None = None) -> int:
    """Sign and verify the lint job's exact, already-tested CI commit."""
    if not _env.get(EnvKey.ACTIONS_ID_TOKEN_REQUEST_URL) or not _env.get(
        EnvKey.ACTIONS_ID_TOKEN_REQUEST_TOKEN
    ):
        raise RuntimeError("CI signing requires GitHub OIDC credentials")
    prooft = importlib.import_module("prooft")
    repo = prooft.open(".")
    identity = ProoftVerifyIdentity(
        repository=_env.require(EnvKey.GITHUB_REPOSITORY),
        workflow=_env.require(EnvKey.GITHUB_WORKFLOW_REF),
        ref=_env.require(EnvKey.GITHUB_REF),
        head=ProoftCommitSha(_env.require(EnvKey.GITHUB_SHA)),
    )
    active_client = client or AsyncProoftClient()

    async def _verify_all() -> None:
        for lane in ("rust", "py-static"):
            directory = output / lane
            # Hosted lint or verified queue receipts cover both lanes. Exclude
            # local diff-based unchanged markers from the signed predicate.
            gates = set(repo.lane(lane).gates) - {
                "python/all/unchanged",
                "rust/all/unchanged",
            }
            checks = tuple(ProoftGateName(gate) for gate in sorted(gates))
            signing = importlib.import_module("prooft.signing")
            head = repo.commit()
            if head.sha != _env.require(EnvKey.GITHUB_SHA):
                raise ValueError("CI signing requires the exact GITHUB_SHA")
            payload = signing.statement(
                tree=head.tree,
                parents=head.parents,
                predicate={
                    "scope": _env.require(EnvKey.GITHUB_REPOSITORY_ID),
                    "head": head.sha,
                    "lane": lane,
                    "gates": sorted(gates),
                    "key": repo.keys(repo.policy(head.sha), head.sha).get(lane, ""),
                    "at": int(time.time()),
                },
            )
            directory.mkdir(parents=True, exist_ok=True)
            att_path = directory / "attestation.json"
            bundle_path = directory / "attestation.sigstore.json"
            att_path.write_bytes(payload)
            bundle_path.write_bytes(signing.SigstoreSigner().sign(payload))
            await active_client.verify_signed(
                att_path,
                bundle_path,
                identity=identity,
                checks=checks,
            )

    asyncio.run(_verify_all())
    return 0


MAX_EMIT_ERROR_CHARS = 400

_PROOF_BLOB_RE = re.compile(
    r"(?is)"
    r"-----BEGIN [^-]+-----.*?-----END [^-]+-----"
    r"|Ci-(?:Remote-)?Attestation:\s*[^\r\n]*"
    r"|\{[^}\r\n]*(?:\"attestations\"|\"signature\"|\"stamp\"|\"evidence\"|\"parents\"|\"tree\")[^\r\n]*\}?"
)
_SENSITIVE_VALUE_RE = re.compile(
    r"(?i)"
    r"\b(?:gh[pousr]_[A-Za-z0-9_]{10,}|github_pat_[A-Za-z0-9_]{10,})\b"
    r"|\bauthorization\s*[:=]\s*(?:(?:Bearer|Basic|Token)\s+)?['\"]?[^\s,'\";}]{4,}['\"]?"
    r"|\bBearer\s+[A-Za-z0-9._~+/=-]{8,}"
    r"|\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b"
    r"|\b(?:signature|sig|stamp|evidence|token|secret|password|"
    r"cookie|private_key|api_key|access_key|id_token)\s*[:=]\s*['\"]?[^\s,'\";}]{4,}['\"]?"
)


class EmitFailureSource(Enum):
    """Where a `prooft emit` diagnostic came from."""

    STDERR = "stderr"
    STDOUT = "stdout"
    EMPTY = "empty"
    INVALID_JSON = "invalid-json"


@dataclass(frozen=True)
class EmitFailureDiagnostic:
    """Bounded, sanitized diagnostic for a failed `prooft emit` invocation."""

    sha: str
    source: EmitFailureSource
    returncode: int | None
    cause: str
    command: str

    def format_message(self) -> str:
        return (
            f"prooft emit failed for {self.sha[:12]} ({self.cause}); "
            f"inspect with: {self.command}"
        )


def sanitize_emit_output(raw: str, *, max_chars: int = MAX_EMIT_ERROR_CHARS) -> str:
    """Redact proof blobs, signatures, and secrets; collapse and bound text."""
    without_blobs = _PROOF_BLOB_RE.sub("[redacted-proof-blob]", raw)
    cleaned = _SENSITIVE_VALUE_RE.sub("[redacted]", without_blobs)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) > max_chars:
        return collapsed[:max_chars].rstrip() + "... (truncated)"
    return collapsed


def _safe_diagnostic_command(sha: str) -> str:
    return f"prooft verify {sha}"


def diagnose_emit_failure(
    sha: str, emitted: ProoftCommandResult
) -> EmitFailureDiagnostic:
    """Preserve bounded sanitized stderr/stdout or empty-stream details (soldr#5453)."""
    raw_stderr = emitted.stderr.strip()
    raw_stdout = emitted.stdout.strip()
    returncode = emitted.returncode
    command = _safe_diagnostic_command(sha)
    if raw_stderr:
        cause = sanitize_emit_output(raw_stderr)
        return EmitFailureDiagnostic(
            sha=sha,
            source=EmitFailureSource.STDERR,
            returncode=returncode,
            cause=cause,
            command=command,
        )
    if raw_stdout:
        cause = sanitize_emit_output(raw_stdout)
        return EmitFailureDiagnostic(
            sha=sha,
            source=EmitFailureSource.STDOUT,
            returncode=returncode,
            cause=f"stdout: {cause}",
            command=command,
        )
    exit_part = f"exit {returncode}, "
    return EmitFailureDiagnostic(
        sha=sha,
        source=EmitFailureSource.EMPTY,
        returncode=returncode,
        cause=f"{exit_part}empty stdout and stderr",
        command=command,
    )


async def check_emitted(
    root: Path,
    sha: str,
    required: set[str],
    *,
    strict: bool,
    client: AsyncProoftClient | None = None,
) -> bool:
    active_client = client or AsyncProoftClient()
    try:
        emitted = await active_client.emit_raw(
            ProoftCommitSha(sha), cwd=root, deadline_secs=30.0
        )
    except AsyncProoftError as exc:
        raise ValueError(
            EmitFailureDiagnostic(
                sha=sha,
                source=EmitFailureSource.STDERR,
                returncode=exc.returncode,
                cause=sanitize_emit_output(exc.detail),
                command=_safe_diagnostic_command(sha),
            ).format_message()
        ) from exc
    if not emitted.ok:
        raise ValueError(diagnose_emit_failure(sha, emitted).format_message())
    try:
        bundle: object = json.loads(emitted.stdout)
    except json.JSONDecodeError as exc:
        diag = EmitFailureDiagnostic(
            sha=sha,
            source=EmitFailureSource.INVALID_JSON,
            returncode=0,
            cause=f"invalid JSON output ({sanitize_emit_output(exc.msg)})",
            command=_safe_diagnostic_command(sha),
        )
        raise ValueError(diag.format_message()) from exc
    missing = required - emitted_gates(bundle)
    if not missing:
        print(
            f"prooft: verified {len(required)} required gate(s) on {sha[:12]}",
            flush=True,
        )
        return True
    message = (
        f"incomplete Prooft attestation for {sha[:12]}: "
        f"{', '.join(sorted(missing))}; "
        f"inspect with: {_safe_diagnostic_command(sha)}"
    )
    if strict:
        raise ValueError(message)
    print(message, file=sys.stderr)
    return False


class HasValidProof(Protocol):
    """`has_valid_v3_proof_async`: is `head_sha` validly attested under v3 `Ci-Proof:`."""

    async def __call__(self, root: Path, base: str, head_sha: str, /) -> bool: ...


async def read_back_async(
    root: Path,
    sha: str,
    required: set[str],
    *,
    strict: bool,
    base: str | None = None,
    has_valid_proof: HasValidProof = has_valid_v3_proof_async,
) -> bool | None:
    """Check emitted gates (dual v1/v2 `Ci-Attestation:` + v3 `Ci-Proof:`);
    `None` means a required attestation is missing.

    Lanes this run executed must leave a complete attestation: a lane that
    exits 0 yet stamps nothing is a failure, not a warning.
    """
    strict = strict or _env.flag(EnvKey.PUSH_REQUIRE_ATTESTATION)
    try:
        if await check_emitted(root, sha, required, strict=strict):
            return True
    except ValueError as exc:
        if base is not None and await has_valid_proof(root, base, sha):
            print(
                f"prooft: verified compact Ci-Proof v3 on {sha[:12]}",
                flush=True,
            )
            return True
        print(f"prooft: {exc}; nothing was pushed", file=sys.stderr)
        return None
    if base is not None and await has_valid_proof(root, base, sha):
        print(f"prooft: verified compact Ci-Proof v3 on {sha[:12]}", flush=True)
        return True
    return False


def read_back(
    root: Path,
    sha: str,
    required: set[str],
    *,
    strict: bool,
    base: str | None = None,
    has_valid_proof: HasValidProof = has_valid_v3_proof_async,
) -> bool | None:
    return asyncio.run(
        read_back_async(
            root,
            sha,
            required,
            strict=strict,
            base=base,
            has_valid_proof=has_valid_proof,
        )
    )


_COMMIT_SHA_RE = re.compile(r"^[0-9a-fA-F]{40}$")


async def _resolve_base_sha_async(
    root: Path,
    remote: str,
    base_ref: str,
    fetch_fn: Callable[[str, str], Any],
) -> str:
    """Resolve `base_ref` to a commit SHA, skipping network fetch when already a local commit (soldr#5559)."""
    candidate = base_ref.strip()
    if _COMMIT_SHA_RE.fullmatch(candidate):
        try:
            if await AsyncGitClient(root).verify_commit_exists(Revision(candidate)):
                return candidate.lower()
        except (AsyncGitError, ValueError):
            pass
    fetched = fetch_fn(remote, base_ref)
    if inspect.isawaitable(fetched):
        return cast(str, await fetched)
    return cast(str, fetched)


def _resolve_base_sha(  # pyright: ignore[reportUnusedFunction]
    root: Path,
    remote: str,
    base_ref: str,
    fetch_fn: Callable[[str, str], str],
) -> str:
    return asyncio.run(_resolve_base_sha_async(root, remote, base_ref, fetch_fn))


async def run_lanes_async(
    steps: Iterable[Any],
    root: Path,
    *,
    env: EnvMap | None = None,
    client: AsyncProoftClient | None = None,
) -> int:
    """Run each lane through `prooft run`; return the first failing exit code."""
    active_client = client or AsyncProoftClient()
    for step in steps:
        res = await active_client.run_lane(
            ProoftLaneCommand(
                lane=ProoftLaneName(str(step.lane)),
                argv=tuple(str(part) for part in step.argv),
            ),
            cwd=root,
            env=_env.child_env(env),
            stdio_mode=StdioMode.INHERIT,
            check=False,
        )
        code = res.returncode
        if code != 0:
            print(
                f"prooft: lane {step.lane!r} failed (exit {code}); "
                "not pushing an unattested commit",
                file=sys.stderr,
            )
            return code
    return 0


def run_lanes(steps: Iterable[Any], root: Path, *, env: EnvMap | None = None) -> int:
    """Run each lane through `prooft run`; return the first failing exit code."""
    return asyncio.run(run_lanes_async(steps, root, env=_env.child_env(env)))


class ProcessRun(Protocol):
    """The `subprocess.run` call shape used to publish and to run the Rust-unchanged lint."""

    def __call__(
        self,
        command: list[str],
        /,
        *,
        cwd: Path,
        check: bool,
        env: Mapping[str, str] | None = None,
    ) -> subprocess.CompletedProcess[bytes]: ...


async def _execute_required_lanes(
    repo: Any,
    policy: Any,
    runner: Any,
    opts: Any,
    *,
    branch: str,
    remote: str,
    base_name: str,
    rust_unchanged: bool,
    run_process: ProcessRun = subprocess.run,
) -> int:
    child_env = _env.snapshot()
    if child_env.get_key(EnvKey.SOLDR_PUSH_REMOTE) is None:
        child_env.set_key(EnvKey.SOLDR_PUSH_REMOTE, remote)
    if child_env.get_key(EnvKey.SOLDR_PUSH_BASE) is None:
        child_env.set_key(EnvKey.SOLDR_PUSH_BASE, base_name)
    if rust_unchanged:
        return run_process(
            [sys.executable, "ci/push_lint.py"],
            cwd=repo.root,
            env=child_env,
            check=False,
        ).returncode
    lanes = runner.plan(
        policy, replace(opts, push=False), branch=branch, base=base_name
    )
    return await run_lanes_async(lanes, repo.root, env=child_env)


# stringly: edge
def _publish_steps(
    repo: Any,
    runner: Any,
    steps: Iterable[Any],
    head_sha: str,
    branch: str,
    remote: str,
    run_process: ProcessRun = subprocess.run,
) -> None:
    for step in steps:
        if step.stage == "push":
            run_process(
                runner._pinned_push(step.argv, head_sha), cwd=repo.root, check=True
            )
        elif step.stage == "pr":
            print(f"prooft: {runner._pr(repo, step, branch, remote)}", flush=True)


class CliArgs(NamedTuple):
    prove_only: bool
    no_pr: bool
    base: str
    remote: str
    dry_run: bool


def parse_cli(parser: argparse.ArgumentParser, argv: list[str] | None) -> CliArgs:
    raw = parser.parse_args(argv)
    return CliArgs(
        prove_only=raw.prove_only,
        no_pr=raw.no_pr,
        base=raw.base,
        remote=raw.remote,
        dry_run=raw.dry_run,
    )


async def _main_async(argv: list[str], run_process: ProcessRun) -> int:
    from attest_sla import (
        AttestExecutionMode,
        AttestStageTiming,
        AttestTimingSnapshot,
        emit_attest_sla_report,
    )
    from push_lint import fetch_base_async
    from python_test_attestation import (
        PYTHON_PYTEST_GATE,
        PYTHON_PYTEST_UNCHANGED_GATE,
        can_use_python_tests_unchanged,
    )
    from rust_attestation import (
        GENERAL_LINT_POLICY_GATE,
        RUST_UNCHANGED_GATE,
        can_use_rust_unchanged,
    )

    prooft = importlib.import_module("prooft")
    repo_api = importlib.import_module("prooft.repo")
    runner = importlib.import_module("prooft.runner")
    python = load_python_attestation_rule()
    parser = argparse.ArgumentParser(prog="./push", allow_abbrev=False)
    parser.add_argument(
        "--prove-only", action="store_true", help="attest without pushing"
    )
    parser.add_argument(
        "--no-pr", action="store_true", help="push without opening a PR"
    )
    parser.add_argument("--base", default="main")
    parser.add_argument("--remote", default="origin")
    parser.add_argument("--dry-run", action="store_true")
    args = parse_cli(parser, argv)
    repo = prooft.open(".")
    opts = runner.Options(
        base=args.base, remote=args.remote, pr=not args.no_pr, push=not args.prove_only
    )
    if args.dry_run:
        return runner.run(repo, replace(opts, dry_run=True))
    if not repo.git.is_clean():
        raise runner.Refused("commit the working tree before attesting")
    started_total = time.monotonic()
    branch = repo.git.branch()
    policy = repo.policy()
    steps = runner.plan(policy, opts, branch=branch, base=args.base)
    before = repo.commit()
    started_fetch = time.monotonic()
    base = await _resolve_base_sha_async(
        repo.root, args.remote, args.base, fetch_base_async
    )
    fetch_secs = time.monotonic() - started_fetch
    python_changed = bool(python.python_changed(repo.root, base, before.sha))
    python_gates = (
        python.PYTHON_LINT_PYRIGHTER if python_changed else (python.PYTHON_UNCHANGED,)
    )
    rust_unchanged = await can_use_rust_unchanged(
        repo.root, base, before.sha, check_clean=True
    )
    python_tests_unchanged = await can_use_python_tests_unchanged(
        repo.root, base, before.sha, check_clean=True
    )
    required = (
        {RUST_UNCHANGED_GATE, GENERAL_LINT_POLICY_GATE}
        if rust_unchanged
        else {
            gate.path
            for gate in policy.lane_gates("rust")
            if gate.path != RUST_UNCHANGED_GATE
        }
    )
    required.update(gate.path for gate in python_gates)
    required.add(
        PYTHON_PYTEST_UNCHANGED_GATE if python_tests_unchanged else PYTHON_PYTEST_GATE
    )
    ran_lanes = bool(
        required - emitted_gates(repo.emit(before.sha))
    ) and not await has_valid_v3_proof_async(repo.root, base, before.sha)
    lane_secs = 0.0
    if ran_lanes:
        started_lanes = time.monotonic()
        code = await _execute_required_lanes(
            repo,
            policy,
            runner,
            opts,
            branch=branch,
            remote=args.remote,
            base_name=args.base,
            rust_unchanged=rust_unchanged,
            run_process=run_process,
        )
        lane_secs = time.monotonic() - started_lanes
        if code:
            mode = (
                AttestExecutionMode.REMOTE_DELL
                if _env.flag(EnvKey.SOLDR_REMOTE_GATE)
                else AttestExecutionMode.LOCAL_PROOFT
            )
            emit_attest_sla_report(
                AttestTimingSnapshot(
                    mode=mode,
                    total_secs=time.monotonic() - started_total,
                    stages=(
                        AttestStageTiming("fetch_base", fetch_secs),
                        AttestStageTiming("attest_lanes", lane_secs),
                    ),
                    exit_code=code,
                )
            )
            return code
    if ran_lanes:
        await emit_v3_proof_after_lanes_async(
            repo.root,
            repo.commit().sha,
            rust_unchanged=rust_unchanged,
            python_changed=python_changed,
            python_tests_unchanged=python_tests_unchanged,
            secs=int(lane_secs),
        )
        _prune_stale_trailers_on_head(repo, policy)
    head = repo.commit()
    if (
        not repo.git.is_clean()
        or repo.git.branch() != branch
        or not repo_api.same_content(before, head)
    ):
        raise runner.Refused("repository changed during attestation")
    started_readback = time.monotonic()
    complete = await read_back_async(
        repo.root,
        head.sha,
        required,
        strict=ran_lanes or args.prove_only,
        base=base,
    )
    readback_secs = time.monotonic() - started_readback
    if ran_lanes:
        mode = (
            AttestExecutionMode.REMOTE_DELL
            if _env.flag(EnvKey.SOLDR_REMOTE_GATE)
            else AttestExecutionMode.LOCAL_PROOFT
        )
        emit_attest_sla_report(
            AttestTimingSnapshot(
                mode=mode,
                total_secs=time.monotonic() - started_total,
                stages=(
                    AttestStageTiming("fetch_base", fetch_secs),
                    AttestStageTiming("attest_lanes", lane_secs),
                    AttestStageTiming("prooft_readback", readback_secs),
                ),
                exit_code=0 if complete is not None else 1,
            )
        )
    if complete is None:
        return 1
    if complete:
        runner.record_lint(repo, head.tree)
    _publish_steps(repo, runner, steps, head.sha, branch, args.remote, run_process)
    return 0


def main(argv: list[str], *, run_process: ProcessRun = subprocess.run) -> int:
    return asyncio.run(_main_async(argv, run_process))


if __name__ == "__main__":
    try:
        if len(sys.argv) == 3 and sys.argv[1] == "--sign-ci":
            raise SystemExit(sign_ci(Path(sys.argv[2])))
        raise SystemExit(main(sys.argv[1:]))
    except (RuntimeError, ValueError, subprocess.CalledProcessError) as exc:
        print(f"prooft: {exc}", file=sys.stderr)
        raise SystemExit(1) from exc

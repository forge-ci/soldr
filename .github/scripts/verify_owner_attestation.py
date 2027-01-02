"""Check whether the owner's PR head can reuse local lint receipts."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import atexit
import contextlib
import importlib
import importlib.util
import inspect
import json
import re
import shutil
import sys
import tempfile
import time
import tomllib
from collections.abc import Awaitable, Callable, Coroutine, Generator, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import TYPE_CHECKING, Protocol, cast

if TYPE_CHECKING:
    import http.client
    import urllib.request

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci", Path(__file__).resolve().parent):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


class _GitCommitLike(Protocol):
    value: str


class _AsyncGitClientLike(Protocol):
    async def show_text(self, rev: object, path: object) -> str | None: ...

    async def merge_base(self, base: object, head: object) -> _GitCommitLike: ...


class _AsyncGitClientFactory(Protocol):
    def __call__(self, repo: Path, options: object) -> _AsyncGitClientLike: ...

    def for_attestation(self, repo: Path) -> _AsyncGitClientLike: ...


class _AsyncGitOptionsFactory(Protocol):
    def __call__(self, *, locks: object) -> object: ...


class _OptionalLocksLike(Protocol):
    GIT_DEFAULT: object


class _StrWrapperFactory(Protocol):
    def __call__(self, value: str) -> object: ...


class _ToolsModule(Protocol):
    AsyncGitClient: _AsyncGitClientFactory
    AsyncGitError: type[Exception]
    AsyncGitOptions: _AsyncGitOptionsFactory
    OptionalLocks: _OptionalLocksLike
    RepoRelPath: _StrWrapperFactory
    Revision: _StrWrapperFactory


async def _maybe_await(value: object) -> object:
    if inspect.isawaitable(value):
        return await cast(Awaitable[object], value)
    return value


@dataclass(frozen=True)
class _ToolsBootstrapKey:
    repo: Path
    base: str


_BOOTSTRAPPED_TOOLS: set[_ToolsBootstrapKey] = set()


def _ci_lint_git(repo: Path, *args: str) -> str | None:
    """Run a read-only git query via pinned `ci_lint` when minimal isolated
    staging (`remote_gate_verify.py` under `python -I`) omitted `ci/_tools`."""
    try:
        attest = importlib.import_module("ci_lint.attestations")
    except ModuleNotFoundError:
        return None
    git_fn = cast(Callable[..., str | None], attest._git)
    return git_fn(repo, "-c", "safe.directory=*", "--no-optional-locks", *args)


def _is_safe_bootstrap_rel(rel: str) -> bool:
    if not rel or rel.startswith("/") or "\\" in rel:
        return False
    parts = PurePosixPath(rel).parts
    if any(part in ("", ".", "..") for part in parts):
        return False
    if rel in ("src/soldr/_async_process.py", "src/soldr/_async_pipeline.py"):
        return True
    return rel.startswith("ci/_tools/") and rel.endswith(".py")


def _extend_soldr_package_path(extra_soldr_dir: Path) -> None:
    soldr_mod = sys.modules.get("soldr")
    if soldr_mod is None or not extra_soldr_dir.is_dir():
        return
    pkg_path = soldr_mod.__path__
    if isinstance(pkg_path, list):
        extra = str(extra_soldr_dir)
        if extra not in pkg_path:
            pkg_path.append(extra)


def _ensure_trusted_tools(repo: Path, base: str) -> _ToolsModule | None:
    """Import `ci/_tools`, bootstrapping strictly from the trusted `<base>` Git
    tree when isolated staging omitted `ci/_tools` or `src/soldr/_async_process.py`.

    Never reads from the untrusted PR working tree (`Path.cwd()`).
    """
    try:
        return cast(_ToolsModule, importlib.import_module("_tools"))
    except ModuleNotFoundError:
        pass

    cache_key = _ToolsBootstrapKey(repo=repo.resolve(), base=base)
    if cache_key in _BOOTSTRAPPED_TOOLS:
        return None
    _BOOTSTRAPPED_TOOLS.add(cache_key)

    listing = _ci_lint_git(
        repo,
        "ls-tree",
        "-r",
        "--name-only",
        base,
        "--",
        "ci/_tools",
        "src/soldr/_async_process.py",
        "src/soldr/_async_pipeline.py",
    )
    if not listing:
        return None

    rel_paths = [
        line.strip()
        for line in listing.splitlines()
        if _is_safe_bootstrap_rel(line.strip())
    ]
    if not any(rel.startswith("ci/_tools/") for rel in rel_paths):
        return None

    stage_dir = Path(tempfile.mkdtemp(prefix="soldr-owner-tools-"))
    atexit.register(shutil.rmtree, stage_dir, True)
    for rel in rel_paths:
        blob = _ci_lint_git(repo, "show", f"{base}:{rel}")
        if blob is None:
            return None
        dest = stage_dir / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(blob, encoding="utf-8")

    for entry in (stage_dir / "src", stage_dir / "ci"):
        if entry.is_dir() and str(entry) not in sys.path:
            sys.path.insert(0, str(entry))
    _extend_soldr_package_path(stage_dir / "src" / "soldr")
    importlib.invalidate_caches()
    try:
        return cast(_ToolsModule, importlib.import_module("_tools"))
    except ModuleNotFoundError:
        return None


async def _git_show_text(
    repo: Path,
    rev: str,
    rel_path: str,
    *,
    base: str,
    attestation: bool = True,
) -> str | None:
    tools = _ensure_trusted_tools(repo, base)
    if tools is not None:
        client = (
            tools.AsyncGitClient.for_attestation(repo)
            if attestation
            else tools.AsyncGitClient(
                repo, tools.AsyncGitOptions(locks=tools.OptionalLocks.GIT_DEFAULT)
            )
        )
        try:
            return await client.show_text(
                tools.Revision(rev), tools.RepoRelPath(rel_path)
            )
        except (tools.AsyncGitError, ValueError, OSError):
            return None
    return _ci_lint_git(repo, "show", f"{rev}:{rel_path}")


async def _git_merge_base(repo: Path, base: str, head: str) -> str:
    tools = _ensure_trusted_tools(repo, base)
    if tools is not None:
        try:
            return (
                await tools.AsyncGitClient.for_attestation(repo).merge_base(
                    tools.Revision(base), tools.Revision(head)
                )
            ).value
        except (tools.AsyncGitError, ValueError, OSError):
            return ""
    raw = _ci_lint_git(repo, "merge-base", base, head)
    return raw.strip() if raw else ""


STDLIB_PYTHON_FLOOR = (3, 11)
WARNING = "UNATTESTED: running hosted soldr lint"
HOSTED_FALLBACK = "hosted soldr lint (ci.yml:lint -> ci/local_gate.py --lane lint)"
REGENERATE_PROOF_CMD = "./push --prove-only (or ./push)"
MAX_WARNING_GATES = 8
MAX_DETAIL_CHARS = 160

_GATE_FAILURE_RE = re.compile(
    r"^(?P<gate>[a-z]+/[A-Za-z0-9_.-]+/[a-z0-9][a-z0-9-]*):\s*"
    r"(?P<category>[a-z-]+)(?:\s+\((?P<detail>.*)\))?$"
)
_SENSITIVE_RECEIPT_RE = re.compile(
    r"(?is)"
    r"-----BEGIN [^-]+-----.*?-----END [^-]+-----"
    r"|Ci-(?:(?:Remote-)?Attestation|Proof):\s*[^\r\n]*"
    r"|\{[^\r\n]*\}?"
    r"|\b(?:gh[pousr]_[A-Za-z0-9_]{10,}|github_pat_[A-Za-z0-9_]{10,})\b"
    r"|\bauthorization\s*[:=]\s*(?:(?:Bearer|Basic|Token)\s+)?['\"]?[^\s,'\";}]{4,}['\"]?"
    r"|\bBearer\s+[A-Za-z0-9._~+/=-]{8,}"
    r"|\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b"
    r"|\b(?:signature|sig|stamp|evidence|token|secret|password|"
    r"private_key|api_key|access_key|id_token)\s*[:=]\s*['\"]?[^\s,'\";}]{4,}['\"]?"
    r"|\b[0-9a-fA-F]{24,}\b"
)


class RejectionReason(Enum):
    """Classified reason why an owner lint receipt was rejected."""

    MISSING = "missing"
    UNDECLARED = "undeclared"
    UNDECLARED_SURFACE = "undeclared-surface"
    CMD_MISMATCH = "cmd-mismatch"
    BAD_STAMP = "bad-stamp"
    BAD_SIGNATURE = "bad-signature"
    UNTRUSTED_AUTH = "untrusted-auth"
    WRONG_TREE = "wrong-tree"
    WRONG_PARENTS = "wrong-parents"
    WRONG_SCOPE = "wrong-scope"
    DOMAIN_MISMATCH = "domain-mismatch"
    LANE_MISMATCH = "lane-mismatch"
    DUPLICATE = "duplicate"
    STALE = "stale"
    MALFORMED = "malformed"
    EVIL_MERGE = "evil-merge"
    TAMPERED = "tampered"
    ERROR = "error"


@dataclass(frozen=True)
class RejectedReceipt:
    """One rejected receipt or verification error with sanitized details."""

    gate: str
    category: RejectionReason
    detail: str


@dataclass(frozen=True)
class VerificationReport:
    """Structured diagnostic emitted when owner lint verification falls back."""

    head_sha: str
    base_sha: str
    rejected: tuple[RejectedReceipt, ...]
    fallback: str
    regenerate_cmd: str


# stringly: edge
def parse_rejection_reason(raw: str) -> RejectionReason:
    cleaned = raw.strip().lower()
    for member in RejectionReason:
        if member.value == cleaned:
            return member
    return RejectionReason.ERROR


# stringly: edge
def rejection_reason_wire(category: RejectionReason) -> str:
    return category.value


def sanitize_receipt_detail(raw: str, *, max_chars: int = MAX_DETAIL_CHARS) -> str:
    """Strip signatures, stamps, tokens, and raw receipt payloads from details."""
    cleaned = _SENSITIVE_RECEIPT_RE.sub("[redacted]", raw)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) > max_chars:
        return collapsed[:max_chars].rstrip() + "..."
    return collapsed


def parse_failure_entry(raw: str) -> RejectedReceipt:
    """Parse one `verify()` failure string into a typed `RejectedReceipt`."""
    stripped = raw.strip()
    match = _GATE_FAILURE_RE.match(stripped)
    if match is not None:
        return RejectedReceipt(
            gate=match.group("gate"),
            category=parse_rejection_reason(match.group("category")),
            detail=sanitize_receipt_detail(match.group("detail") or ""),
        )
    direct = parse_rejection_reason(stripped)
    if direct is not RejectionReason.ERROR:
        gate_label = (
            "commit-trailer"
            if direct is RejectionReason.MALFORMED
            else "owner-attestation"
        )
        return RejectedReceipt(gate=gate_label, category=direct, detail="")
    if "malformed" in stripped.lower():
        return RejectedReceipt(
            gate="commit-trailer",
            category=RejectionReason.MALFORMED,
            detail=sanitize_receipt_detail(stripped),
        )
    return RejectedReceipt(
        gate="owner-attestation",
        category=RejectionReason.ERROR,
        detail=sanitize_receipt_detail(stripped),
    )


def build_report(
    head_sha: str, base_sha: str, failures: Sequence[str]
) -> VerificationReport:
    return VerificationReport(
        head_sha=head_sha,
        base_sha=base_sha,
        rejected=tuple(parse_failure_entry(item) for item in failures),
        fallback=HOSTED_FALLBACK,
        regenerate_cmd=REGENERATE_PROOF_CMD,
    )


def format_short_reason(
    report: VerificationReport, *, max_gates: int = MAX_WARNING_GATES
) -> str:
    shown = report.rejected[:max_gates]
    entries = ", ".join(
        f"{item.gate} ({rejection_reason_wire(item.category)})" for item in shown
    )
    extra = len(report.rejected) - len(shown)
    if extra > 0:
        entries = f"{entries}, +{extra} more"
    return (
        f"rejected {len(report.rejected)} receipt(s) on {report.head_sha[:12]} "
        f"(base {report.base_sha[:12]}): {entries}"
    )


def format_warning(report: VerificationReport) -> str:
    return (
        f"{WARNING} — {format_short_reason(report)}; "
        f"fallback: {report.fallback}; regenerate: {report.regenerate_cmd}"
    )


def format_step_summary(report: VerificationReport) -> str:
    lines = [
        f"### {WARNING}",
        "",
        f"- **Revision:** `{report.head_sha}` (base `{report.base_sha}`)",
        f"- **Selected fallback:** {report.fallback}",
        f"- **Rejected receipts ({len(report.rejected)}):**",
    ]
    for item in report.rejected:
        reason_text = rejection_reason_wire(item.category)
        if item.detail:
            lines.append(f"  - `{item.gate}`: `{reason_text}` — {item.detail}")
        else:
            lines.append(f"  - `{item.gate}`: `{reason_text}`")
    lines.append(
        f"- **How to regenerate the exact proof:** run `{report.regenerate_cmd}` "
        f"on `{report.head_sha[:12]}` to re-attest and stamp the required lint gates locally."
    )
    return "\n".join(lines) + "\n\n"


class RustAttestationLoadSource(Enum):
    """Where `ci/rust_attestation.py` was loaded from during verification (soldr#5556)."""

    STAGED_CHECKOUT = "staged-checkout"
    TRUSTED_BASE_BLOB = "trusted-base-blob"
    UNAVAILABLE = "unavailable"


class _BaseTrustLike(Protocol):
    @property
    def verified(self) -> bool: ...

    @property
    def ref_name(self) -> str | None: ...


class _RustAttestationModule(Protocol):
    RUST_UNCHANGED_GATE: str

    def can_use_rust_unchanged(
        self,
        repo: Path,
        base: str,
        head: str,
        *,
        rules_rev: str | None = None,
        targets: Sequence[str] | None = None,
        check_clean: bool = False,
    ) -> bool: ...

    def load_rust_lane_rules(
        self, repo: Path, *, rev: str | None = None
    ) -> object | None: ...

    def verify_base_trust(
        self,
        repo: Path,
        base: str,
        targets: Sequence[str],
        *,
        rules: object | None,
        remote: str | None = None,
    ) -> _BaseTrustLike: ...


@dataclass(frozen=True)
class LoadedRustAttestation:
    """Typed outcome of loading trusted `ci/rust_attestation.py`."""

    source: RustAttestationLoadSource
    module: _RustAttestationModule | None = None


def _exec_rust_attestation_file(
    module_name: str, file_path: Path
) -> _RustAttestationModule | None:
    spec = importlib.util.spec_from_file_location(module_name, file_path)
    if spec is None or spec.loader is None:
        return None
    mod = importlib.util.module_from_spec(spec)
    prev_bytecode = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    prev_module = sys.modules.get(module_name)
    sys.modules[module_name] = mod
    try:
        spec.loader.exec_module(mod)
    except (OSError, ImportError, SyntaxError, ValueError):
        if prev_module is None:
            sys.modules.pop(module_name, None)
        else:
            sys.modules[module_name] = prev_module
        return None
    finally:
        sys.dont_write_bytecode = prev_bytecode
    return cast(_RustAttestationModule, mod)


async def load_rust_attestation(
    repo: Path, base: str, *, script_root: Path | None = None
) -> LoadedRustAttestation:
    """Load `ci/rust_attestation.py` strictly from trusted staged/base sources.

    Under `gh-runner/scripts/remote_gate_verify.py` isolated staging, older
    snapshots may stage only `.github/scripts/verify_owner_attestation.py` and
    `src/soldr/{__init__,_env,_env_keys,_process}.py`. Rather than crashing
    with `ModuleNotFoundError`, fall back to the immutable Git blob at
    `<base>:ci/rust_attestation.py`, and degrade fail-closed to full Rust
    gates if unavailable (soldr#5556). Never reads the untrusted PR worktree.
    """
    _ensure_trusted_tools(repo, base)
    root = (
        script_root if script_root is not None else Path(__file__).resolve().parents[2]
    )
    staged = root / "ci" / "rust_attestation.py"
    if staged.is_file():
        loaded = _exec_rust_attestation_file("_soldr_staged_rust_attestation", staged)
        if loaded is not None:
            return LoadedRustAttestation(
                source=RustAttestationLoadSource.STAGED_CHECKOUT,
                module=loaded,
            )
    blob_text = await _git_show_text(repo, base, "ci/rust_attestation.py", base=base)
    if blob_text:
        with tempfile.TemporaryDirectory(prefix="soldr-owner-attest-") as tmpdir:
            blob_path = Path(tmpdir) / "rust_attestation.py"
            blob_path.write_text(blob_text, encoding="utf-8")
            loaded = _exec_rust_attestation_file(
                "_soldr_base_rust_attestation", blob_path
            )
        if loaded is not None:
            return LoadedRustAttestation(
                source=RustAttestationLoadSource.TRUSTED_BASE_BLOB,
                module=loaded,
            )
    return LoadedRustAttestation(source=RustAttestationLoadSource.UNAVAILABLE)


class _PythonTestAttestationModule(Protocol):
    PYTHON_PYTEST_GATE: str
    PYTHON_PYTEST_UNCHANGED_GATE: str

    def can_use_python_tests_unchanged(
        self,
        repo: Path,
        base: str,
        head: str,
        *,
        check_clean: bool = False,
    ) -> bool: ...


@dataclass(frozen=True)
class LoadedPythonTestAttestation:
    """Typed outcome of loading trusted `ci/python_test_attestation.py`."""

    source: RustAttestationLoadSource
    module: _PythonTestAttestationModule | None = None


def _exec_python_test_attestation_file(
    module_name: str, file_path: Path
) -> _PythonTestAttestationModule | None:
    spec = importlib.util.spec_from_file_location(module_name, file_path)
    if spec is None or spec.loader is None:
        return None
    mod = importlib.util.module_from_spec(spec)
    prev_bytecode = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    prev_module = sys.modules.get(module_name)
    sys.modules[module_name] = mod
    try:
        spec.loader.exec_module(mod)
    except (OSError, ImportError, SyntaxError, ValueError):
        if prev_module is None:
            sys.modules.pop(module_name, None)
        else:
            sys.modules[module_name] = prev_module
        return None
    finally:
        sys.dont_write_bytecode = prev_bytecode
    return cast(_PythonTestAttestationModule, mod)


async def load_python_test_attestation(
    repo: Path, base: str, *, script_root: Path | None = None
) -> LoadedPythonTestAttestation:
    """Load `ci/python_test_attestation.py` strictly from trusted staged/base sources."""
    _ensure_trusted_tools(repo, base)
    root = (
        script_root if script_root is not None else Path(__file__).resolve().parents[2]
    )
    staged = root / "ci" / "python_test_attestation.py"
    if staged.is_file():
        loaded = _exec_python_test_attestation_file(
            "_soldr_staged_python_test_attestation", staged
        )
        if loaded is not None:
            return LoadedPythonTestAttestation(
                source=RustAttestationLoadSource.STAGED_CHECKOUT,
                module=loaded,
            )
    blob_text = await _git_show_text(
        repo, base, "ci/python_test_attestation.py", base=base
    )
    if blob_text:
        with tempfile.TemporaryDirectory(prefix="soldr-owner-pytest-") as tmpdir:
            blob_path = Path(tmpdir) / "python_test_attestation.py"
            blob_path.write_text(blob_text, encoding="utf-8")
            loaded = _exec_python_test_attestation_file(
                "_soldr_base_python_test_attestation", blob_path
            )
        if loaded is not None:
            return LoadedPythonTestAttestation(
                source=RustAttestationLoadSource.TRUSTED_BASE_BLOB,
                module=loaded,
            )
    return LoadedPythonTestAttestation(source=RustAttestationLoadSource.UNAVAILABLE)


class _ProofStateLike(Protocol):
    @property
    def value(self) -> str: ...


class _ProofStatusLike(Protocol):
    """`ci_lint.proof_v3.ProofStatus`."""

    @property
    def surface(self) -> str: ...

    @property
    def state(self) -> _ProofStateLike: ...

    @property
    def detail(self) -> str: ...


class _DomainResolutionLike(Protocol):
    """`ci_lint.proof_v3.DomainResolution`."""

    @property
    def domain(self) -> str: ...

    @property
    def satisfied(self) -> bool: ...

    @property
    def detail(self) -> str: ...


class _DagResolutionLike(Protocol):
    """`ci_lint.proof_v3.DagResolution`."""

    @property
    def domains(self) -> Sequence[_DomainResolutionLike]: ...

    @property
    def satisfied_jobs(self) -> Sequence[str]: ...

    @property
    def malformed(self) -> Sequence[str]: ...

    @property
    def errors(self) -> Sequence[_ProofStatusLike]: ...

    @property
    def rejected_reason(self) -> str | None: ...

    @property
    def rejected_detail(self) -> str: ...


class _CiProofLike(Protocol):
    @property
    def surface(self) -> str: ...


class _ParsedTrailerLike(Protocol):
    """`ci_lint.proof_v3.ParsedProofTrailer`."""

    @property
    def proof(self) -> _CiProofLike | None: ...

    @property
    def error(self) -> str | None: ...


class _SurfaceLike(Protocol):
    @property
    def proves_domains(self) -> Sequence[str]: ...


class _ProofPolicyLike(Protocol):
    """`ci_lint.proof_v3.ProofPolicy`."""

    def jobs(self) -> Sequence[str]: ...

    def required_domains_for_job(self, job: str) -> Sequence[str]: ...

    def surface(self, name: str) -> _SurfaceLike | None: ...


class _ExternalCheckLike(Protocol):
    """`ci_lint.proof_v3.ExternalReceiptCheck`."""

    @property
    def ok(self) -> bool: ...

    @property
    def receipt(self) -> object | None: ...

    @property
    def reason(self) -> str: ...

    @property
    def detail(self) -> str: ...


class _AnchorKinds(Protocol):
    LOCAL_ORIGIN_BASE: object


class _BaseAnchorFactory(Protocol):
    def __call__(
        self, *, sha: str, kind: object, verified_at: int, detail: str
    ) -> object: ...


class _ProofV3Module(Protocol):
    """The members of the pinned `ci_lint.proof_v3` module that this script reads."""

    AnchorKind: _AnchorKinds
    BaseAnchor: _BaseAnchorFactory
    compute_domain_digest: Callable[[Path, str, object], str]
    parse_proof_trailers: Callable[[str], Sequence[_ParsedTrailerLike]]
    resolve_proofs: Callable[..., _DagResolutionLike]
    verify_external_pr_receipt_from_api: Callable[..., _ExternalCheckLike]
    git_output: Callable[..., str | None]


def _missing_member_failure(exc: AttributeError) -> str:
    """A trusted module or result lacks a member this script needs: reject."""
    return f"cannot read a proof verification result: {exc}"


async def _resolve_local_base_anchor(
    repo: Path,
    base: str,
    head: str,
    sorted_targets: Sequence[str],
    rust_attest: _RustAttestationModule | None,
    proof_v3: _ProofV3Module,
    *,
    now: float | None,
) -> object | None:
    if rust_attest is None:
        return None
    merge_base = await _git_merge_base(repo, base, head)
    if len(merge_base) != 40:
        return None
    rules = await _maybe_await(rust_attest.load_rust_lane_rules(repo, rev=base))
    if rules is None:
        return None
    trust = cast(
        _BaseTrustLike,
        await _maybe_await(
            rust_attest.verify_base_trust(repo, merge_base, sorted_targets, rules=rules)
        ),
    )
    if not trust.verified:
        return None
    detail = (
        f"protected default branch {trust.ref_name}"
        if trust.ref_name
        else "cryptographic base trailers"
    )
    import time

    return proof_v3.BaseAnchor(
        sha=merge_base,
        kind=proof_v3.AnchorKind.LOCAL_ORIGIN_BASE,
        verified_at=int(time.time() if now is None else now),
        detail=detail,
    )


def _format_v3_dag_failures(dag: _DagResolutionLike) -> list[str]:
    out: list[str] = []
    rejected_detail = sanitize_receipt_detail(str(dag.rejected_detail or ""))
    if dag.rejected_reason is not None:
        out.append(
            f"ci-proof-v3: {dag.rejected_reason} ({rejected_detail})"
            if rejected_detail
            else f"ci-proof-v3: {dag.rejected_reason}"
        )
    for item in dag.malformed:
        out.append(sanitize_receipt_detail(str(item)))
    for status in dag.errors:
        state = str(status.state.value)
        detail = sanitize_receipt_detail(str(status.detail or ""))
        out.append(
            f"proof/{status.surface}/{state}: {state} ({detail})"
            if detail
            else f"proof/{status.surface}/{state}: {state}"
        )
    for dom in dag.domains:
        if not dom.satisfied:
            detail = sanitize_receipt_detail(str(dom.detail or ""))
            out.append(
                f"proof/all/{dom.domain}: missing ({detail})"
                if detail
                else f"proof/all/{dom.domain}: missing"
            )
    return out


class _V3DualState(Enum):
    """Outcome of the `Ci-Proof:` v3 dual verification attempt."""

    NOT_CONFIGURED = "not-configured"
    SATISFIED = "satisfied"
    FAIL_CLOSED = "fail-closed"
    FALLBACK_LEGACY = "fallback-legacy"


@dataclass(frozen=True)
class _V3DualOutcome:
    state: _V3DualState
    failures: tuple[str, ...] = ()


_SHA40_RE = re.compile(r"^[0-9a-fA-F]{40}$")


@dataclass(frozen=True)
class _DomainDigestKey:
    """Scoped cache key for `ci_lint.proof_v3.compute_domain_digest` on immutable 40-hex SHAs."""

    repo: Path
    rev: str
    domain_def: object


@contextlib.contextmanager
def _memoized_domain_digests(proof_v3: _ProofV3Module) -> Generator[None, None, None]:
    """Memoize `proof_v3.compute_domain_digest` on immutable 40-hex commit SHAs
    for the lifetime of a single verification call (restored on exit)."""
    orig_fn = proof_v3.compute_domain_digest
    cache: dict[_DomainDigestKey, str] = {}

    def _cached_compute(repo: Path, rev: str, domain_def: object) -> str:
        if _SHA40_RE.fullmatch(rev) is None:
            return orig_fn(repo, rev, domain_def)
        key = _DomainDigestKey(repo=repo.resolve(), rev=rev, domain_def=domain_def)
        hit = cache.get(key)
        if hit is not None:
            return hit
        digest = orig_fn(repo, rev, domain_def)
        cache[key] = digest
        return digest

    proof_v3.compute_domain_digest = _cached_compute
    try:
        yield
    finally:
        proof_v3.compute_domain_digest = orig_fn


def _required_v3_domains(
    policy: _ProofPolicyLike, *, allow_stamp: bool
) -> tuple[str, ...]:
    """Return the deduplicated domains required by the jobs verified in `ci-mode`."""
    declared_jobs = policy.jobs()
    checked_jobs: list[str] = ["ci.yml:lint"]
    if allow_stamp and "ci.yml:python-tests" in declared_jobs:
        checked_jobs.append("ci.yml:python-tests")
    ordered: list[str] = []
    seen: set[str] = set()
    for job in checked_jobs:
        for dom in policy.required_domains_for_job(job):
            if dom not in seen:
                seen.add(dom)
                ordered.append(dom)
    return tuple(ordered)


def _head_claims_all_required_domains(
    repo: Path,
    head: str,
    policy: _ProofPolicyLike,
    required_domains: Sequence[str],
    proof_v3: _ProofV3Module,
) -> bool:
    """Fast check: True when `head` carries `Ci-Proof:` trailers covering every required domain
    (or any malformed `Ci-Proof:` trailer that will fail closed immediately at depth 0)."""
    if not required_domains:
        return False
    message = proof_v3.git_output(repo, "log", "-1", "--format=%B", head)
    if not message or "Ci-Proof:" not in message:
        return False
    covered: set[str] = set()
    for parsed in proof_v3.parse_proof_trailers(message):
        if parsed.error is not None:
            return True
        if parsed.proof is None:
            continue
        surf_def = policy.surface(parsed.proof.surface)
        if surf_def is not None:
            covered.update(surf_def.proves_domains)
    return all(dom in covered for dom in required_domains)


@dataclass
class _LazyLegacyDeps:
    """Lazily resolved targets and attestation modules shared between v3 anchor & legacy fallback."""

    repo: Path
    base: str
    head: str
    _sorted_targets: tuple[str, ...] | None = None
    _rust_attest_loaded: bool = False
    _rust_attest: _RustAttestationModule | None = None

    async def sorted_targets(self) -> tuple[str, ...]:
        if self._sorted_targets is None:
            self._sorted_targets = await _declared_rust_targets(
                self.repo, self.base, self.head
            )
        return self._sorted_targets

    async def rust_attest(self) -> _RustAttestationModule | None:
        if not self._rust_attest_loaded:
            self._rust_attest = (
                await load_rust_attestation(self.repo, self.base)
            ).module
            self._rust_attest_loaded = True
        return self._rust_attest


def _dag_satisfies_required_jobs(
    dag: _DagResolutionLike, policy: _ProofPolicyLike, *, allow_stamp: bool
) -> bool:
    satisfied_jobs = dag.satisfied_jobs
    declared_jobs = policy.jobs()
    requires_python_tests = allow_stamp and ("ci.yml:python-tests" in declared_jobs)
    return "ci.yml:lint" in satisfied_jobs and (
        not requires_python_tests or "ci.yml:python-tests" in satisfied_jobs
    )


def _dag_is_fail_closed(dag: _DagResolutionLike) -> bool:
    # No defaults: a result without either field must reject, not pass as clean.
    return dag.rejected_reason is not None or bool(dag.malformed)


def _evaluate_v3_dag(
    dag: _DagResolutionLike, policy: _ProofPolicyLike, *, allow_stamp: bool
) -> _V3DualOutcome:
    if _dag_is_fail_closed(dag):
        return _V3DualOutcome(
            _V3DualState.FAIL_CLOSED, tuple(_format_v3_dag_failures(dag))
        )
    if _dag_satisfies_required_jobs(dag, policy, allow_stamp=allow_stamp):
        return _V3DualOutcome(_V3DualState.SATISFIED)
    if not allow_stamp:
        failures = _format_v3_dag_failures(dag) or (
            "proof/all/external: untrusted-auth (forged or missing external OIDC receipt)",
        )
        return _V3DualOutcome(_V3DualState.FAIL_CLOSED, tuple(failures))
    return _V3DualOutcome(_V3DualState.FALLBACK_LEGACY)


# `ci_lint.proof_v3.resolve_proofs`. A caller may pass one; CI never does.
ResolveProofs = Callable[..., _DagResolutionLike]


async def _try_verify_v3_dual(
    repo: Path,
    base: str,
    head: str,
    lazy_deps: _LazyLegacyDeps,
    *,
    allow_stamp: bool,
    expected_scope: str | None,
    base_anchor: object | None,
    external_receipts: Sequence[object],
    now: float | None,
    resolve_proofs: ResolveProofs | None = None,
) -> _V3DualOutcome:
    try:
        proof_v3 = cast(_ProofV3Module, importlib.import_module("ci_lint.proof_v3"))
    except ModuleNotFoundError:
        if not allow_stamp:
            return _V3DualOutcome(
                _V3DualState.FAIL_CLOSED,
                ("proof/all/external: untrusted-auth (ci_lint.proof_v3 unavailable)",),
            )
        return _V3DualOutcome(_V3DualState.NOT_CONFIGURED)
    attest = importlib.import_module("ci_lint.attestations")
    loaded = attest.load_definition(repo, rev=base)
    if (
        loaded is None
        or loaded.findings
        or loaded.definition is None
        or loaded.definition.proof_policy is None
    ):
        if not allow_stamp:
            return _V3DualOutcome(
                _V3DualState.FAIL_CLOSED,
                (
                    "proof/all/external: untrusted-auth (base ci-attestations.yml lacks v3 policy)",
                ),
            )
        return _V3DualOutcome(_V3DualState.NOT_CONFIGURED)
    policy = cast(_ProofPolicyLike, loaded.definition.proof_policy)
    req_domains = _required_v3_domains(policy, allow_stamp=allow_stamp)
    required_domains_arg: tuple[str, ...] | None = req_domains or None

    with _memoized_domain_digests(proof_v3):
        # Fast path: when HEAD already declares Ci-Proof trailers covering every
        # required domain, verify directly at HEAD without resolving origin/main
        # base anchors (skips Cargo.toml/local-gate.toml reads and ancestor checks).
        if (
            base_anchor is None
            and allow_stamp
            and _head_claims_all_required_domains(
                repo, head, policy, req_domains, proof_v3
            )
        ):
            resolve = (
                proof_v3.resolve_proofs if resolve_proofs is None else resolve_proofs
            )
            fast_dag = resolve(
                repo,
                base,
                head,
                policy,
                legacy_definition=loaded.definition,
                required_domains=required_domains_arg,
                allow_stamp=allow_stamp,
                expected_scope=expected_scope,
                base_anchor=None,
                external_receipts=tuple(external_receipts),
                now=now,
            )
            fast_outcome = _evaluate_v3_dag(fast_dag, policy, allow_stamp=allow_stamp)
            if fast_outcome.state in (
                _V3DualState.SATISFIED,
                _V3DualState.FAIL_CLOSED,
            ):
                return fast_outcome

        resolved_anchor = base_anchor
        if resolved_anchor is None and allow_stamp:
            resolved_anchor = await _resolve_local_base_anchor(
                repo,
                base,
                head,
                await lazy_deps.sorted_targets(),
                await lazy_deps.rust_attest(),
                proof_v3,
                now=now,
            )
        resolve = proof_v3.resolve_proofs if resolve_proofs is None else resolve_proofs
        dag = resolve(
            repo,
            base,
            head,
            policy,
            legacy_definition=loaded.definition,
            required_domains=required_domains_arg,
            allow_stamp=allow_stamp,
            expected_scope=expected_scope,
            base_anchor=resolved_anchor,
            external_receipts=tuple(external_receipts),
            now=now,
        )
    return _evaluate_v3_dag(dag, policy, allow_stamp=allow_stamp)


class _GateDefLike(Protocol):
    @property
    def path(self) -> str: ...


class _ClaimWireMap(dict[str, object]):
    """Wire mapping passed to `ci_lint.proof_v3.verify_external_pr_receipt_from_api` (PY-002)."""


@dataclass(frozen=True)
class DomainDigestClaim:
    """One claimed domain digest inside a fork-supplied receipt artifact."""

    domain: str
    digest: str


@dataclass(frozen=True)
class ExternalReceiptClaim:
    """Typed optional fork-supplied receipt metadata validated against API truth."""

    head_sha: str | None = None
    head_tree: str | None = None
    domains: tuple[DomainDigestClaim, ...] | None = None


def _claim_to_wire_payload(
    claimed: ExternalReceiptClaim | None,
) -> _ClaimWireMap | None:
    if claimed is None:
        return None
    payload = _ClaimWireMap()
    if claimed.head_sha is not None:
        payload["head_sha"] = claimed.head_sha
    if claimed.head_tree is not None:
        payload["head_tree"] = claimed.head_tree
    if claimed.domains is not None:
        payload["domains"] = {item.domain: item.digest for item in claimed.domains}
    return payload


def _external_check_failure(check: _ExternalCheckLike) -> str | None:
    """The failure line for an external receipt check, or None when it passed."""
    if check.ok and check.receipt is not None:
        return None
    detail = sanitize_receipt_detail(str(check.detail or ""))
    return (
        f"proof/all/external: {check.reason} ({detail})"
        if detail
        else f"proof/all/external: {check.reason}"
    )


async def verify_external_pr(
    repo: Path,
    slug: str,
    base: str,
    head: str,
    *,
    surface_name: str,
    fetch: object,
    token: str,
    workflow_path: str = ".github/workflows/ci.yml",
    job_name: str = "pr-attest",
    bundle_sha256: str = "",
    claimed: ExternalReceiptClaim | None = None,
    oidc_verifier: object | None = None,
    now: float | None = None,
) -> list[str]:
    """Verify an external-contributor PR via 2-stage OIDC receipt (fail-closed on fork stamps)."""
    try:
        proof_v3 = cast(_ProofV3Module, importlib.import_module("ci_lint.proof_v3"))
        attest = importlib.import_module("ci_lint.attestations")
    except ModuleNotFoundError:
        return ["proof/all/external: untrusted-auth (ci_lint.proof_v3 unavailable)"]
    loaded = attest.load_definition(repo, rev=base)
    if (
        loaded is None
        or loaded.findings
        or loaded.definition is None
        or loaded.definition.proof_policy is None
    ):
        return [
            "proof/all/external: untrusted-auth (base ci-attestations.yml lacks v3 policy)"
        ]
    try:
        with _memoized_domain_digests(proof_v3):
            check = proof_v3.verify_external_pr_receipt_from_api(
                repo,
                slug,
                head,
                surface_name=surface_name,
                policy=loaded.definition.proof_policy,
                fetch=fetch,
                token=token,
                workflow_path=workflow_path,
                job_name=job_name,
                bundle_sha256=bundle_sha256,
                bundle_payload=_claim_to_wire_payload(claimed),
                oidc_verifier=oidc_verifier,
                now=now,
            )
            failure = _external_check_failure(check)
            if failure is not None:
                return [failure]
            return await verify(
                repo,
                base,
                head,
                allow_stamp=False,
                expected_scope=slug,
                external_receipts=(check.receipt,),
                now=now,
            )
    except AttributeError as exc:
        return [_missing_member_failure(exc)]


async def _declared_rust_targets(repo: Path, base: str, head: str) -> tuple[str, ...]:
    targets: set[str] = set()
    for rev in (base, head):
        manifest_text = await _git_show_text(
            repo, rev, "Cargo.toml", base=base, attestation=False
        )
        if manifest_text is None:
            raise ValueError(f"cannot read the Rust lint targets at {rev}")
        declared = tomllib.loads(manifest_text)["workspace"]["metadata"]["soldr"][
            "targets"
        ]
        if not declared:
            raise ValueError(f"no Rust lint targets declared at {rev}")
        targets.update(declared)
    return tuple(sorted(targets))


async def _select_legacy_rust_gates(
    repo: Path,
    base: str,
    head: str,
    sorted_targets: Sequence[str],
    rust_attest: _RustAttestationModule | None,
) -> tuple[_GateDefLike, ...]:
    attest = importlib.import_module("ci_lint.attestations")
    full_rust_gates: tuple[_GateDefLike, ...] = tuple(
        cast(_GateDefLike, attest.GateDef(f"rust/{target}/{check}", "rust"))
        for target in sorted_targets
        for check in ("clippy", "dylint")
    )
    if rust_attest is None or not bool(
        await _maybe_await(
            rust_attest.can_use_rust_unchanged(
                repo,
                base,
                head,
                rules_rev=base,
                targets=sorted_targets,
            )
        )
    ):
        return full_rust_gates
    unchanged_gate = cast(
        _GateDefLike, attest.GateDef(rust_attest.RUST_UNCHANGED_GATE, "rust")
    )
    probe_def = attest.Definition(
        attest.VERSION, (unchanged_gate,), (), "soldr owner lint"
    )
    probe = attest.verify_commit(repo, head, probe_def, max_age_hours={})
    if not probe.malformed and any(
        status.gate == rust_attest.RUST_UNCHANGED_GATE and status.state == attest.VALID
        for status in probe.statuses
    ):
        return (unchanged_gate,)
    return full_rust_gates


async def _select_legacy_python_test_gates(
    repo: Path,
    base: str,
    head: str,
    python_test_attest: _PythonTestAttestationModule | None,
) -> tuple[_GateDefLike, ...]:
    """Select legacy `python/all/pytest` or `python/all/pytest-unchanged` when declared on `base`."""
    attest = importlib.import_module("ci_lint.attestations")
    loaded = attest.load_definition(repo, rev=base)
    if loaded is None or loaded.definition is None:
        return ()
    pytest_gate_name = (
        python_test_attest.PYTHON_PYTEST_GATE
        if python_test_attest is not None
        else "python/all/pytest"
    )
    unchanged_gate_name = (
        python_test_attest.PYTHON_PYTEST_UNCHANGED_GATE
        if python_test_attest is not None
        else "python/all/pytest-unchanged"
    )
    if loaded.definition.gate(pytest_gate_name) is None:
        return ()
    full_gate = cast(_GateDefLike, attest.GateDef(pytest_gate_name, "guards"))
    if python_test_attest is None or not bool(
        await _maybe_await(
            python_test_attest.can_use_python_tests_unchanged(repo, base, head)
        )
    ):
        return (full_gate,)
    unchanged_gate = cast(_GateDefLike, attest.GateDef(unchanged_gate_name, "guards"))
    probe_def = attest.Definition(
        attest.VERSION, (unchanged_gate,), (), "soldr owner python-tests"
    )
    probe = attest.verify_commit(repo, head, probe_def, max_age_hours={})
    if not probe.malformed and any(
        status.gate == unchanged_gate_name and status.state == attest.VALID
        for status in probe.statuses
    ):
        return (unchanged_gate,)
    return (full_gate,)


async def verify(
    repo: Path,
    base: str,
    head: str,
    *,
    allow_stamp: bool = True,
    expected_scope: str | None = None,
    base_anchor: object | None = None,
    external_receipts: Sequence[object] = (),
    now: float | None = None,
    resolve_proofs: ResolveProofs | None = None,
) -> list[str]:
    """Failures for `head`; an empty list means that every required gate is proven.

    A member missing from a pinned module or result is a failure, not a traceback.
    """
    try:
        return await _verify_receipts(
            repo,
            base,
            head,
            allow_stamp=allow_stamp,
            expected_scope=expected_scope,
            base_anchor=base_anchor,
            external_receipts=external_receipts,
            now=now,
            resolve_proofs=resolve_proofs,
        )
    except AttributeError as exc:
        return [_missing_member_failure(exc)]


async def _verify_receipts(
    repo: Path,
    base: str,
    head: str,
    *,
    allow_stamp: bool,
    expected_scope: str | None,
    base_anchor: object | None,
    external_receipts: Sequence[object],
    now: float | None,
    resolve_proofs: ResolveProofs | None = None,
) -> list[str]:
    # soldr#5798: defer legacy `python_attestation` / `python_test_attestation`
    # and `rust_attestation` imports via `_LazyLegacyDeps` until actually needed.
    lazy_deps = _LazyLegacyDeps(repo=repo, base=base, head=head)
    v3_outcome = await _try_verify_v3_dual(
        repo,
        base,
        head,
        lazy_deps,
        allow_stamp=allow_stamp,
        expected_scope=expected_scope,
        base_anchor=base_anchor,
        external_receipts=external_receipts,
        now=now,
        resolve_proofs=resolve_proofs,
    )
    if v3_outcome.state is _V3DualState.SATISFIED:
        return []
    if v3_outcome.state is _V3DualState.FAIL_CLOSED:
        return list(v3_outcome.failures)
    attest = importlib.import_module("ci_lint.attestations")
    python = importlib.import_module("ci_lint.python_attestation")
    python_gates = (
        python.PYTHON_LINT_PYRIGHTER
        if python.python_changed(repo, base, head)
        else (python.PYTHON_UNCHANGED,)
    )
    sorted_targets = await lazy_deps.sorted_targets()
    rust_attest = await lazy_deps.rust_attest()
    python_test_attest = (
        (await load_python_test_attestation(repo, base)).module if allow_stamp else None
    )
    rust_gates = await _select_legacy_rust_gates(
        repo, base, head, sorted_targets, rust_attest
    )
    python_test_gates = (
        await _select_legacy_python_test_gates(repo, base, head, python_test_attest)
        if allow_stamp
        else ()
    )
    gates: tuple[_GateDefLike, ...] = (
        *rust_gates,
        cast(_GateDefLike, attest.GateDef("general/all/lint-policy", "rust")),
        *cast(tuple[_GateDefLike, ...], python_gates),
        *python_test_gates,
    )
    definition = attest.Definition(attest.VERSION, gates, (), "soldr owner lint")
    result = attest.verify_commit(repo, head, definition, max_age_hours={})
    required = {gate.path for gate in gates}
    out: list[str] = [sanitize_receipt_detail(str(item)) for item in result.malformed]
    for status in result.statuses:
        if status.gate in required and status.state != attest.VALID:
            detail = sanitize_receipt_detail(str(status.detail or ""))
            out.append(
                f"{status.gate}: {status.state} ({detail})"
                if detail
                else f"{status.gate}: {status.state}"
            )
    return out


class ContributorTrust(Enum):
    """GATE-008 contributor trust class for PR receipt verification (soldr#5579)."""

    WRITER = "writer"
    EXTERNAL = "external"


_WRITER_PERMISSIONS: frozenset[str] = frozenset({"admin", "maintain", "write"})
_API_FETCH_TIMEOUT_SECS = 20.0
_EXTERNAL_PR_SURFACES: tuple[str, ...] = (
    "soldr-local-gate",
    "soldr-lint-guards",
    "soldr-lint-python",
)


# stringly: edge
def classify_contributor_trust(
    author_permission: str, *, is_fork: bool = False
) -> ContributorTrust:
    """Classify a PR contributor for GATE-008 attestation verification.

    Same-repo writers (`admin`, `maintain`, `write`) may present local `stamp`
    trailers (`allow_stamp=True`). Fork PRs and non-writer contributors
    (`read`, `none`, `unknown`) strictly require verified 2-stage external OIDC
    receipts (`allow_stamp=False`, fail-closed on forged local stamps).
    """
    if is_fork:
        return ContributorTrust.EXTERNAL
    cleaned = author_permission.strip().lower()
    if not cleaned:
        return ContributorTrust.WRITER
    if cleaned in _WRITER_PERMISSIONS:
        return ContributorTrust.WRITER
    return ContributorTrust.EXTERNAL


@dataclass(frozen=True)
class _WireBody:
    """A decoded JSON body of any shape."""

    value: object


def parse_wire_body(raw: bytes) -> _WireBody:
    return _WireBody(cast(object, json.loads(raw.decode("utf-8", "replace"))))


_API_FETCH_ATTEMPTS = 3
_NO_ANSWER_STATUS = 0


class _UrlOpen(Protocol):
    def __call__(
        self, request: urllib.request.Request, /, *, timeout: float
    ) -> http.client.HTTPResponse: ...


def _urlopen(
    request: urllib.request.Request, *, timeout: float
) -> http.client.HTTPResponse:
    import urllib.request as opener

    return opener.urlopen(request, timeout=timeout)


@dataclass(frozen=True)
class ApiNetwork:
    """What `github_api_fetch` depends on. Tests pass their own."""

    urlopen: _UrlOpen = _urlopen
    sleep: Callable[[float], None] = time.sleep
    monotonic: Callable[[], float] = time.monotonic


_API_NETWORK = ApiNetwork()


def github_api_fetch(
    url: str,
    token: str,
    *,
    timeout: float = _API_FETCH_TIMEOUT_SECS,
    network: ApiNetwork = _API_NETWORK,
) -> object:
    """Stdlib GitHub REST GET helper matching `ci_lint.github_api.FetchStatusFn`.

    Returns `(status, body)`. Status 0 means the server gave no usable answer;
    callers accept only 200, so it can never count as proof.

    This has its own small retry because the verifier runs under `python -I`
    from a staged copy that has no `network_client.py` beside it (soldr#6006).
    All attempts together stay within `timeout`.
    """
    import http.client
    import ssl
    import urllib.error
    import urllib.request
    from urllib.parse import urlsplit

    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "Cache-Control": "no-cache",
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(url, headers=headers)
    limit = network.monotonic() + timeout
    answer: object = (_NO_ANSWER_STATUS, _ClaimWireMap())
    for attempt in range(1, _API_FETCH_ATTEMPTS + 1):
        remaining = limit - network.monotonic()
        if remaining <= 0:
            break
        try:
            with network.urlopen(request, timeout=remaining) as response:
                return (int(response.status), parse_wire_body(response.read()).value)
        except urllib.error.HTTPError as error:
            try:
                body: object = parse_wire_body(error.read()).value
            except (OSError, ValueError, http.client.HTTPException):
                body = _ClaimWireMap()
            answer = (int(error.code), body)
            cause = f"HTTP {error.code}"
            again = error.code in (408, 429) or error.code >= 500
        except (OSError, http.client.HTTPException) as error:
            # An `SSLError` has a `reason` too, but it is only a string.
            reason: object = (
                error.reason if isinstance(error, urllib.error.URLError) else error
            )
            answer = (_NO_ANSWER_STATUS, _ClaimWireMap())
            cause = type(reason).__name__
            again = not isinstance(reason, ssl.SSLCertVerificationError)
        except ValueError:
            return (_NO_ANSWER_STATUS, _ClaimWireMap())
        print(
            f"network: GET {urlsplit(url).hostname} failed: {cause} "
            f"attempt={attempt}/{_API_FETCH_ATTEMPTS}",
            file=sys.stderr,
        )
        delay = float(2 ** (attempt - 1))
        if not again or network.monotonic() + delay >= limit:
            break
        if attempt < _API_FETCH_ATTEMPTS:
            network.sleep(delay)
    return answer


@dataclass(frozen=True)
class ContributorVerificationOutcome:
    """Typed outcome of unified GATE-008 writer / external PR verification."""

    trust: ContributorTrust
    verified: bool
    failures: tuple[str, ...]


async def verify_contributor_pr(
    repo: Path,
    base: str,
    head: str,
    *,
    author_permission: str = "",
    is_fork: bool = False,
    repo_slug: str = "",
    token: str = "",
    fetch: object | None = None,
    oidc_verifier: object | None = None,
    now: float | None = None,
) -> ContributorVerificationOutcome:
    """Verify a PR head under unified GATE-008 writer or external-PR OIDC policy.

    - Same-repo writers (`ContributorTrust.WRITER`): `allow_stamp=True`.
    - External / fork contributors (`ContributorTrust.EXTERNAL`): `allow_stamp=False`,
      rejecting forged local stamps fail-closed and accepting only verified
      2-stage `pr-attest` + `workflow_run` OIDC receipts bound to GitHub API
      `head_tree`.
    """
    trust = classify_contributor_trust(author_permission, is_fork=is_fork)
    if trust is ContributorTrust.WRITER:
        failures = await verify(
            repo,
            base,
            head,
            allow_stamp=True,
            expected_scope=repo_slug or None,
            now=now,
        )
        return ContributorVerificationOutcome(
            trust=trust, verified=not failures, failures=tuple(failures)
        )
    api_fetch: object = github_api_fetch if fetch is None else fetch
    if repo_slug and token:
        last_failures: list[str] = []
        for surface_name in _EXTERNAL_PR_SURFACES:
            attempt = await verify_external_pr(
                repo,
                repo_slug,
                base,
                head,
                surface_name=surface_name,
                fetch=api_fetch,
                token=token,
                oidc_verifier=oidc_verifier,
                now=now,
            )
            if not attempt:
                return ContributorVerificationOutcome(
                    trust=trust, verified=True, failures=()
                )
            last_failures = attempt
        return ContributorVerificationOutcome(
            trust=trust, verified=False, failures=tuple(last_failures)
        )
    failures = await verify(
        repo,
        base,
        head,
        allow_stamp=False,
        expected_scope=repo_slug or None,
        now=now,
    )
    return ContributorVerificationOutcome(
        trust=trust, verified=not failures, failures=tuple(failures)
    )


def _emit_failure_diagnostics(
    head_sha: str,
    base_sha: str,
    failures: Sequence[str],
    trust: ContributorTrust,
) -> str:
    report = build_report(head_sha, base_sha, failures)
    reason_out = format_short_reason(report)
    for item in report.rejected:
        reason_text = rejection_reason_wire(item.category)
        detail_part = f" ({item.detail})" if item.detail else ""
        print(f"  {item.gate}: {reason_text}{detail_part}")
    if trust is ContributorTrust.WRITER:
        print(f"::warning::{format_warning(report)}")
        with Path(_env.require(EnvKey.GITHUB_STEP_SUMMARY)).open(
            "a", encoding="utf-8"
        ) as summary:
            summary.write(format_step_summary(report))
    else:
        print(
            f"external-pr attestation pending/rejected ({reason_out}); "
            "sandboxed pr-attest will attest this PR head on ubuntu-24.04"
        )
    return reason_out


def _write_verification_outputs(
    output_path: Path,
    *,
    verified: bool,
    trust: ContributorTrust,
    reason_out: str,
) -> None:
    with output_path.open("a", encoding="utf-8") as output:
        if verified:
            output.write("verified=true\n")
            return
        if trust is ContributorTrust.WRITER:
            output.write("verified=false\n")
        if reason_out:
            output.write(f"reason={reason_out}\n")


# Writer verifier, read at call time. Misuse: a caller that passes a fake which
# returns [] turns every writer PR green, so only tests may pass one.
VerifyWriter = Callable[[Path, str, str], Coroutine[object, object, list[str]]]


def main(
    argv: Sequence[str] | None = None,
    *,
    verify_writer: VerifyWriter | None = None,
) -> int:
    import asyncio

    args = sys.argv[1:] if argv is None else list(argv)
    if len(args) == 1 and args[0] in ("-h", "--help"):
        print((__doc__ or "verify_owner_attestation.py").strip())
        return 0
    if sys.version_info < STDLIB_PYTHON_FLOOR:
        raise SystemExit("owner attestation verification requires Python 3.11+")
    base_sha = _env.require(EnvKey.BASE_SHA)
    head_sha = _env.require(EnvKey.HEAD_SHA)
    author_permission = _env.get(EnvKey.AUTHOR_PERMISSION, "")
    is_fork = _env.flag(EnvKey.FORGE_PR_IS_FORK)
    repo_slug = _env.get(EnvKey.GITHUB_REPOSITORY, "")
    token = _env.get(EnvKey.GITHUB_TOKEN, "")
    trust = classify_contributor_trust(author_permission, is_fork=is_fork)
    try:
        if trust is ContributorTrust.WRITER:
            writer_check = verify if verify_writer is None else verify_writer
            failures = asyncio.run(writer_check(Path.cwd(), base_sha, head_sha))
        else:
            outcome = asyncio.run(
                verify_contributor_pr(
                    Path.cwd(),
                    base_sha,
                    head_sha,
                    author_permission=author_permission,
                    is_fork=is_fork,
                    repo_slug=repo_slug,
                    token=token,
                )
            )
            failures = list(outcome.failures)
    except (KeyError, ValueError) as exc:
        failures = [sanitize_receipt_detail(str(exc))]
    reason_out = ""
    if failures:
        reason_out = _emit_failure_diagnostics(head_sha, base_sha, failures, trust)
    output = Path(_env.require(EnvKey.GITHUB_OUTPUT))
    _write_verification_outputs(
        output, verified=not failures, trust=trust, reason_out=reason_out
    )
    # External OIDC receipts and missing permissions never defer the scan.
    if not failures and author_permission in _WRITER_PERMISSIONS and not is_fork:
        with output.open("a", encoding="utf-8") as out:
            out.write("writer_verified=true\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

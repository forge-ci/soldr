"""Compact `Ci-Proof:` v3 command-surface pilot emitter and dual verifier (soldr#5579).

Provides byte-for-byte parity with `ci_lint.proof_v3` (Phase 2) while keeping
100% backward compatibility with legacy `Ci-Attestation:` v1/v2 trailers:
- Emits single-line `Ci-Proof:` v3 trailers (<= 512 bytes) per executed surface.
- Delegates verification, Git-DAG composition, squash-merged `origin/main` base
  anchors (#5557), and external-contributor OIDC PR receipt checks to
  `ci_lint.proof_v3` when installed, with stdlib-only deterministic emission
  available offline.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import hashlib
import importlib
import json
import os
import platform
import re
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, replace
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import NewType, Protocol, cast

_BOOT_ROOT = Path(__file__).resolve().parents[1]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

import python_test_attestation  # noqa: E402  # pylint: disable=wrong-import-position
import rust_attestation  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandTransport,
    AsyncGitClient,
    AsyncGitError,
    AsyncGitMutationClient,
    AsyncGitOptions,
    CommitId,
    OptionalLocks,
    PathGlob,
    ProbeDeadline,
    RepoRelPath,
    RepositoryTrust,
    Revision,
    default_async_transport,
)

PROOF_TRAILER_KEY = "Ci-Proof"


@dataclass(frozen=True)
class ProofFormat:
    version: int = 3
    digest_hex: int = 32
    stamp_hex: int = 32
    max_compact_trailer_bytes: int = 512


PROOF = ProofFormat()


DEFAULT_REPO_SCOPE = "forge-ci/soldr"
DEFAULT_LINT_JOB = "ci.yml:lint"
PYTHON_TESTS_JOB = "ci.yml:python-tests"

_PROOF_LINE_RE = re.compile(rf"^{PROOF_TRAILER_KEY}:(?P<rest>.*)$", re.MULTILINE)
_INCLUDE_MACRO_RE = re.compile(
    r'\b(?:include_str!|include_bytes!)\s*\(\s*"(?P<target>[^"\\]+)"\s*\)'
)
_LINE_COMMENT_RE = re.compile(r"//[^\n]*")
_BLOCK_COMMENT_RE = re.compile(r"/\*.*?\*/", re.DOTALL)

_OWNER_FIXED_SURFACES: frozenset[str] = frozenset(
    {"ci-attestations.yml", "local-gate.toml"}
)
_MANDATORY_RUST_INPUTS: frozenset[str] = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "rust-toolchain",
        "clippy.toml",
        ".clippy.toml",
        "rustfmt.toml",
        ".rustfmt.toml",
        "dylint.toml",
        "deny.toml",
        "soldr.toml",
        "build.rs",
    }
)
_MANDATORY_RUST_PREFIXES: tuple[str, ...] = (".cargo/", "dylints/", "_vender/")
_MANDATORY_PYTHON_INPUTS = python_test_attestation.MANDATORY_PYTHON_STATIC_FILES
_SOLDR_RUST_EXTRA_INPUTS: tuple[str, ...] = (
    "crates/**",
    "tests/fixtures/**",
    "contracts/soldr-host-contract.v1.json",
    "contracts/cache-runtime-paths.v1.json",
    "src/soldr/_bundle_bins.py",
    "src/soldr/_async_process.py",
    "src/soldr/_soldr_manifest.py",
    "src/soldr/_soldr_client.py",
    "src/soldr/_env.py",
    "src/soldr/_env_keys.py",
    "ci/audit-policy-cases.json",
    "ci/local_gate.py",
    "ci/push_rust_lint.py",
    "ci/push_rust_lint_checks.py",
    "ci/push_rust_lint_combined.py",
    "ci/rust_attestation.py",
)
_SOLDR_RUST_PLATFORM_INPUTS: tuple[str, ...] = (
    "crates/soldr-platform/**",
    "crates/soldr-fetch/src/fetch/*_sysroot.rs",
    "crates/soldr-fetch/src/fetch/*_toolchain*.rs",
    "crates/soldr-cli/src/target_lifecycle/**",
    "Cargo.lock",
    "rust-toolchain.toml",
)
_SOLDR_RUST_UI_INPUTS: tuple[str, ...] = ("crates/soldr-ui/**",)
_SOLDR_WHEEL_PACKAGING_INPUTS: tuple[str, ...] = (
    "pyproject.toml",
    "src/soldr/**",
    "crates/soldr-cli/src/wheel_*.rs",
)


class ProofAuthKind(Enum):
    """Discriminated authentication kind matching `ci_lint.proof_v3.AuthKind`."""

    STAMP = "stamp"
    ED25519 = "ed25519"
    OIDC = "oidc"


class DomainId(Enum):
    """Declared input domains in `soldr`'s `ci-attestations.yml`."""

    RUST_WORKSPACE = "rust_workspace"
    RUST_PLATFORM = "rust_platform"
    RUST_UI = "rust_ui"
    WHEEL_PACKAGING = "wheel_packaging"
    PYTHON_STATIC = "python_static"
    PYTHON_TESTS = "python_tests"
    WORKFLOWS = "workflows"
    DOCS = "docs"
    REPO_ALL = "repo_all"


class SurfaceId(Enum):
    """Declared command surfaces in `soldr`'s `ci-attestations.yml`."""

    SOLDR_LINT_RUST = "soldr-lint-rust"
    SOLDR_LINT_PYTHON = "soldr-lint-python"
    SOLDR_LINT_GUARDS = "soldr-lint-guards"
    SOLDR_PYTHON_TESTS = "soldr-python-tests"
    SOLDR_LOCAL_GATE = "soldr-local-gate"
    SOLDR_CI_TEST = "soldr-ci-test"


class ProofVerificationOutcome(Enum):
    """Typed outcome of dual v3 + legacy attestation verification."""

    VERIFIED_V3 = "verified-v3"
    VERIFIED_LEGACY = "verified-legacy"
    VERIFIED_EXTERNAL_OIDC = "verified-external-oidc"
    UNATTESTED = "unattested"
    REJECTED = "rejected"


class AnchorSourceKind(Enum):
    """How a protected base anchor was established during resolution."""

    NONE = "none"
    OIDC_SIGNED_LINT = "oidc-signed-lint"
    GREEN_MAIN_CI = "green-main-ci"
    LOCAL_ORIGIN_BASE = "local-origin-base"


# stringly: edge
def domain_id_wire(domain: DomainId) -> str:
    return domain.value


# stringly: edge
def surface_id_wire(surface: SurfaceId) -> str:
    return surface.value


# stringly: edge
def auth_kind_wire(kind: ProofAuthKind) -> str:
    return kind.value


# stringly: edge
def parse_auth_kind(raw: object) -> ProofAuthKind | None:
    if not isinstance(raw, str):
        return None
    for member in ProofAuthKind:
        if member.value == raw:
            return member
    return None


# stringly: edge
def parse_surface_id(raw: object) -> SurfaceId | None:
    if not isinstance(raw, str):
        return None
    for member in SurfaceId:
        if member.value == raw:
            return member
    return None


# stringly: edge
def parse_anchor_source_kind(raw: object) -> AnchorSourceKind:
    if not isinstance(raw, str):
        return AnchorSourceKind.NONE
    for member in AnchorSourceKind:
        if member.value == raw:
            return member
    return AnchorSourceKind.NONE


@dataclass(frozen=True)
class SurfaceSpec:
    """Canonical command and proven domains for one declared `soldr` surface."""

    surface: SurfaceId
    cmd: tuple[str, ...]
    domains: tuple[DomainId, ...]
    lint_stage: bool = True

    @property
    def canonical_cmd(self) -> str:
        return " ".join(self.cmd)


SURFACE_SPECS: Mapping[SurfaceId, SurfaceSpec] = {
    SurfaceId.SOLDR_LINT_RUST: SurfaceSpec(
        surface=SurfaceId.SOLDR_LINT_RUST,
        cmd=("soldr", "lint"),
        domains=(DomainId.RUST_WORKSPACE,),
    ),
    SurfaceId.SOLDR_LINT_PYTHON: SurfaceSpec(
        surface=SurfaceId.SOLDR_LINT_PYTHON,
        cmd=("soldr", "lint", "--only", "python"),
        domains=(DomainId.PYTHON_STATIC,),
    ),
    SurfaceId.SOLDR_LINT_GUARDS: SurfaceSpec(
        surface=SurfaceId.SOLDR_LINT_GUARDS,
        cmd=("soldr", "lint", "--only", "guards"),
        domains=(DomainId.REPO_ALL,),
    ),
    SurfaceId.SOLDR_PYTHON_TESTS: SurfaceSpec(
        surface=SurfaceId.SOLDR_PYTHON_TESTS,
        cmd=("uv", "run", "python", "ci/local_gate.py", "--lane", "python-tests"),
        domains=(DomainId.PYTHON_TESTS,),
    ),
    SurfaceId.SOLDR_LOCAL_GATE: SurfaceSpec(
        surface=SurfaceId.SOLDR_LOCAL_GATE,
        cmd=("soldr", "lint", "--check"),
        domains=(
            DomainId.RUST_WORKSPACE,
            DomainId.PYTHON_STATIC,
            DomainId.REPO_ALL,
        ),
    ),
    SurfaceId.SOLDR_CI_TEST: SurfaceSpec(
        surface=SurfaceId.SOLDR_CI_TEST,
        cmd=("soldr", "ci-test"),
        domains=(DomainId.RUST_WORKSPACE,),
        lint_stage=False,
    ),
}


@dataclass(frozen=True)
class DomainDigestRecord:
    """One 32-hex SHA-256 input digest for a declared domain."""

    domain: str
    digest: str


class _WireJsonMap(dict[str, object]):
    """Canonical JSON object map for wire serialization (PY-002)."""


@dataclass(frozen=True)
class ProofAuthRecord:
    """Typed discriminated auth payload for a `Ci-Proof:` v3 trailer."""

    kind: ProofAuthKind
    val: str = ""
    kid: str = ""
    bundle: str = ""

    def to_wire_dict(self) -> _WireJsonMap:
        if self.kind is ProofAuthKind.STAMP:
            return _WireJsonMap({"kind": auth_kind_wire(self.kind), "val": self.val})
        if self.kind is ProofAuthKind.ED25519:
            return _WireJsonMap(
                {
                    "kind": auth_kind_wire(self.kind),
                    "kid": self.kid,
                    "val": self.val,
                }
            )
        return _WireJsonMap({"kind": auth_kind_wire(self.kind), "bundle": self.bundle})


ProofScope = NewType("ProofScope", str)


@dataclass(frozen=True)
class CompactProof:
    """Compact command-surface `Ci-Proof:` v3 record matching `ci_lint.proof_v3.CiProof`."""

    v: int
    surface: str
    cmd: str
    domains: tuple[DomainDigestRecord, ...]
    tree: str
    parents: tuple[str, ...]
    scope: ProofScope
    host: str
    secs: int | None
    at: int
    auth: ProofAuthRecord

    def body_without_auth(self) -> _WireJsonMap:
        domains_obj = _WireJsonMap(
            {
                item.domain: item.digest
                for item in sorted(self.domains, key=lambda d: d.domain)
            }
        )
        return _WireJsonMap(
            {
                "v": self.v,
                "surface": self.surface,
                "cmd": self.cmd,
                "domains": domains_obj,
                "tree": self.tree,
                "parents": list(self.parents),
                "scope": self.scope,
                "host": self.host,
                "secs": self.secs,
                "at": self.at,
            }
        )

    def compute_stamp(self) -> str:
        canonical = json.dumps(
            self.body_without_auth(), sort_keys=True, separators=(",", ":")
        )
        payload = f"ci-proof-v3\n{self.tree}\n{','.join(self.parents)}\n{canonical}"
        return hashlib.sha256(payload.encode("utf-8")).hexdigest()[: PROOF.stamp_hex]

    def stamped(self) -> CompactProof:
        return replace(
            self,
            auth=ProofAuthRecord(kind=ProofAuthKind.STAMP, val=self.compute_stamp()),
        )

    def compact_json(self) -> str:
        body = self.body_without_auth()
        body["auth"] = self.auth.to_wire_dict()
        return json.dumps(body, sort_keys=True, separators=(",", ":"))

    def trailer_line(self) -> str:
        return f"{PROOF_TRAILER_KEY}: {self.compact_json()}"

    def byte_length(self) -> int:
        return len(self.trailer_line().encode("utf-8"))


@dataclass(frozen=True)
class DualEmitResult:
    """Result of emitting compact `Ci-Proof:` v3 trailer(s) on a commit."""

    head_sha: str
    surfaces: tuple[SurfaceId, ...]
    trailers: tuple[str, ...]
    max_trailer_bytes: int
    amended: bool


@dataclass(frozen=True)
class DualVerifyResult:
    """Structured result of dual `Ci-Proof:` v3 + legacy verification."""

    outcome: ProofVerificationOutcome
    satisfied_domains: tuple[str, ...]
    satisfied_jobs: tuple[str, ...]
    failures: tuple[str, ...]
    anchor_kind: AnchorSourceKind = AnchorSourceKind.NONE


@dataclass(frozen=True)
class ExternalReceiptVerification:
    """Typed outcome of verifying an external-PR OIDC receipt."""

    ok: bool
    detail: str
    receipt: object | None = None


@dataclass(frozen=True)
class ExternalReceiptClaim:
    """Typed optional fork-supplied receipt metadata validated against API truth."""

    head_sha: str | None = None
    head_tree: str | None = None
    domains: tuple[DomainDigestRecord, ...] | None = None


@dataclass(frozen=True)
class _TreeBlob:
    filemode: str
    blob_sha: str
    path: str


class _EnumValueLike(Protocol):
    """Read-only view of a `ci_lint.proof_v3` enum member (`.value` is its wire string)."""

    @property
    def value(self) -> str: ...


class _BaseAnchorLike(Protocol):
    """Mirror of `ci_lint.proof_v3.BaseAnchor` (fields: sha, kind, verified_at, detail, domains)."""

    @property
    def kind(self) -> _EnumValueLike: ...


class _DomainResolutionLike(Protocol):
    """Mirror of `ci_lint.proof_v3.DomainResolution`."""

    @property
    def domain(self) -> str: ...

    @property
    def satisfied(self) -> bool: ...

    @property
    def detail(self) -> str: ...


class _ProofStatusLike(Protocol):
    """Mirror of `ci_lint.proof_v3.ProofStatus`."""

    @property
    def surface(self) -> str: ...

    @property
    def state(self) -> _EnumValueLike: ...

    @property
    def detail(self) -> str: ...


class _DagResolutionLike(Protocol):
    """Mirror of `ci_lint.proof_v3.DagResolution` (including its `satisfied_domains` property)."""

    @property
    def rejected_reason(self) -> str | None: ...

    @property
    def rejected_detail(self) -> str: ...

    @property
    def malformed(self) -> tuple[str, ...]: ...

    @property
    def errors(self) -> tuple[_ProofStatusLike, ...]: ...

    @property
    def domains(self) -> tuple[_DomainResolutionLike, ...]: ...

    @property
    def satisfied_domains(self) -> tuple[str, ...]: ...

    @property
    def satisfied_jobs(self) -> tuple[str, ...]: ...


class _ExternalReceiptCheckLike(Protocol):
    """Mirror of `ci_lint.proof_v3.ExternalReceiptCheck`."""

    @property
    def ok(self) -> bool: ...

    @property
    def reason(self) -> str: ...

    @property
    def detail(self) -> str: ...

    @property
    def receipt(self) -> object | None: ...


class _ProofV3Module(Protocol):
    AnchorKind: type[Enum]
    BaseAnchor: Callable[..., _BaseAnchorLike]

    def compute_domain_digest(
        self, repo: Path, rev: str, domain_def: object
    ) -> str: ...

    def resolve_proofs(self, *args: object, **kwargs: object) -> _DagResolutionLike: ...

    def verify_base_anchor_from_api(
        self, *args: object, **kwargs: object
    ) -> _BaseAnchorLike | None: ...

    def verify_external_pr_receipt_from_api(
        self, *args: object, **kwargs: object
    ) -> _ExternalReceiptCheckLike: ...


def host_label() -> str:
    return f"{platform.system().lower()}-{platform.machine().lower()}"


_git_transport: AsyncCommandTransport = default_async_transport


def _attest_git(
    repo: Path,
    *,
    batch: bool = False,
    transport: AsyncCommandTransport | None = None,
) -> AsyncGitClient:
    return AsyncGitClient(
        repo,
        AsyncGitOptions(
            trust=RepositoryTrust.WORKSPACE,
            locks=OptionalLocks.DISABLED,
            deadline=ProbeDeadline.BATCH if batch else ProbeDeadline.REMOTE,
        ),
        transport=transport if transport is not None else _git_transport,
    )


def _attest_git_mut(repo: Path) -> AsyncGitMutationClient:
    return AsyncGitMutationClient(
        repo,
        AsyncGitOptions(
            trust=RepositoryTrust.WORKSPACE,
            locks=OptionalLocks.DISABLED,
            deadline=ProbeDeadline.REMOTE,
        ),
        transport=_git_transport,
    )


def _glob_to_regex(pattern: str) -> re.Pattern[str]:
    """Byte-for-byte mirror of `ci_lint.globs.glob_to_regex`."""
    out: list[str] = []
    i = 0
    n = len(pattern)
    while i < n:
        ch = pattern[i]
        if ch == "*":
            if i + 1 < n and pattern[i + 1] == "*":
                if i + 2 < n and pattern[i + 2] == "/":
                    out.append("(?:.*/)?")
                    i += 3
                else:
                    out.append(".*")
                    i += 2
                continue
            out.append("[^/]*")
            i += 1
            continue
        if ch == "?":
            out.append("[^/]")
        else:
            out.append(re.escape(ch))
        i += 1
    return re.compile("^" + "".join(out) + "$")


def _strip_rust_comments(source: str) -> str:
    def _mask_block(match: re.Match[str]) -> str:
        return "\n" * match.group(0).count("\n")

    return _LINE_COMMENT_RE.sub("", _BLOCK_COMMENT_RE.sub(_mask_block, source))


def _extract_embedded_paths(source_file: str, source_text: str) -> tuple[str, ...]:
    cleaned = _strip_rust_comments(source_text)
    parent = PurePosixPath(source_file).parent.as_posix()
    resolved_paths: list[str] = []
    for match in _INCLUDE_MACRO_RE.finditer(cleaned):
        raw_target = match.group("target").strip()
        if not raw_target:
            continue
        joined = f"{parent}/{raw_target}" if parent != "." else raw_target
        norm = os.path.normpath(joined).replace("\\", "/")
        if not norm.startswith(("..", "/")) and norm != ".":
            resolved_paths.append(norm)
    return tuple(resolved_paths)


async def _ls_tree(repo: Path, rev: str) -> tuple[_TreeBlob, ...]:
    try:
        entries = await _attest_git(repo).ls_tree_recursive(Revision(rev))
    except (AsyncGitError, ValueError):
        return ()
    return tuple(
        _TreeBlob(
            filemode=entry.filemode,
            blob_sha=entry.blob_sha.value,
            path=entry.path,
        )
        for entry in entries
    )


async def _grep_rust_include_entries(
    repo: Path,
    rev: str,
    entries: tuple[_TreeBlob, ...],
    *,
    transport: AsyncCommandTransport | None = None,
) -> tuple[_TreeBlob, ...]:
    rust_by_path = {
        entry.path: entry for entry in entries if entry.path.endswith(".rs")
    }
    if not rust_by_path:
        return ()
    try:
        matched_paths = await _attest_git(
            repo, batch=True, transport=transport
        ).grep_matching_paths(
            "include_str!|include_bytes!",
            Revision(rev),
            PathGlob("*.rs"),
        )
    except (AsyncGitError, ValueError):
        return ()
    matched: list[_TreeBlob] = []
    for rel in matched_paths:
        entry = rust_by_path.get(rel)
        if entry is not None:
            matched.append(entry)
    return tuple(matched)


def _extract_embedded_from_batch(
    raw_out: bytes, matched: tuple[_TreeBlob, ...], tracked: frozenset[str]
) -> frozenset[str]:
    embedded: set[str] = set()
    pos = 0
    for entry in matched:
        nl = raw_out.find(b"\n", pos)
        if nl < 0:
            break
        header = raw_out[pos:nl].decode("ascii", errors="replace").split()
        pos = nl + 1
        if len(header) != 3 or not header[2].isdigit():
            continue
        size = int(header[2])
        blob_bytes = raw_out[pos : pos + size]
        pos += size + 1
        text = blob_bytes.decode("utf-8", errors="replace")
        for target in _extract_embedded_paths(entry.path, text):
            if target in tracked:
                embedded.add(target)
    return frozenset(embedded)


async def _embedded_rust_paths(
    repo: Path,
    rev: str,
    entries: tuple[_TreeBlob, ...],
    *,
    transport: AsyncCommandTransport | None = None,
) -> frozenset[str]:
    matched = await _grep_rust_include_entries(repo, rev, entries, transport=transport)
    if not matched:
        return frozenset()
    try:
        raw_out = await _attest_git(
            repo, batch=True, transport=transport
        ).cat_file_batch(tuple(CommitId(item.blob_sha) for item in matched))
    except (AsyncGitError, ValueError):
        return frozenset()
    tracked = frozenset(entry.path for entry in entries)
    return _extract_embedded_from_batch(raw_out, matched, tracked)


def _matches_any_glob(path: str, patterns: tuple[str, ...]) -> bool:
    return any(
        path == pat or _glob_to_regex(pat).match(path) is not None for pat in patterns
    )


def _matches_rust_workspace(path: str, embedded: frozenset[str]) -> bool:
    posix = PurePosixPath(path)
    if posix.suffix == ".rs" or posix.name in _MANDATORY_RUST_INPUTS:
        return True
    if any(path.startswith(prefix) for prefix in _MANDATORY_RUST_PREFIXES):
        return True
    if path in embedded:
        return True
    return _matches_any_glob(path, _SOLDR_RUST_EXTRA_INPUTS)


def _matches_python_static(path: str) -> bool:
    posix = PurePosixPath(path)
    return (
        posix.suffix in (".py", ".pyi")
        or path in _MANDATORY_PYTHON_INPUTS
        or posix.name in _MANDATORY_PYTHON_INPUTS
    )


def _matches_docs(path: str) -> bool:
    posix = PurePosixPath(path)
    return (
        posix.suffix == ".md"
        or path.startswith("docs/")
        or posix.name.startswith(("README", "LICENSE"))
    )


_CUSTOM_DOMAIN_GLOBS: Mapping[DomainId, tuple[str, ...]] = {
    DomainId.RUST_PLATFORM: _SOLDR_RUST_PLATFORM_INPUTS,
    DomainId.RUST_UI: _SOLDR_RUST_UI_INPUTS,
    DomainId.WHEEL_PACKAGING: _SOLDR_WHEEL_PACKAGING_INPUTS,
}


def _path_in_domain_offline(
    path: str, domain: DomainId, embedded_rust: frozenset[str]
) -> bool:
    if path in _OWNER_FIXED_SURFACES:
        return True
    match domain:
        case DomainId.REPO_ALL:
            return True
        case DomainId.RUST_WORKSPACE:
            return _matches_rust_workspace(path, embedded_rust)
        case DomainId.RUST_PLATFORM | DomainId.RUST_UI | DomainId.WHEEL_PACKAGING:
            return _matches_any_glob(path, _CUSTOM_DOMAIN_GLOBS[domain])
        case DomainId.PYTHON_STATIC:
            return _matches_python_static(path)
        case DomainId.PYTHON_TESTS:
            return python_test_attestation.is_python_test_input(path)
        case DomainId.DOCS:
            return _matches_docs(path)
        case DomainId.WORKFLOWS:
            return path.startswith((".github/workflows/", ".github/actions/"))


def _try_import_proof_v3() -> _ProofV3Module | None:
    try:
        return cast(_ProofV3Module, importlib.import_module("ci_lint.proof_v3"))
    except ModuleNotFoundError:
        return None


def _digest_domain_entries_offline(
    entries: tuple[_TreeBlob, ...], domain: DomainId, embedded: frozenset[str]
) -> str:
    hasher = hashlib.sha256()
    hasher.update(f"ci-proof-domain-v3\n{domain_id_wire(domain)}\n".encode())
    for entry in entries:
        if _path_in_domain_offline(entry.path, domain, embedded):
            hasher.update(f"{entry.filemode} {entry.blob_sha} {entry.path}\n".encode())
    return hasher.hexdigest()[: PROOF.digest_hex]


async def _compute_domain_digest_offline(repo: Path, rev: str, domain: DomainId) -> str:
    entries = await _ls_tree(repo, rev)
    embedded: frozenset[str] = (
        await _embedded_rust_paths(repo, rev, entries)
        if domain is DomainId.RUST_WORKSPACE
        else frozenset()
    )
    return _digest_domain_entries_offline(entries, domain, embedded)


async def compute_domain_digest(
    repo: Path, rev: str, domain: DomainId, *, policy_rev: str | None = None
) -> str:
    """Compute canonical 32-hex SHA-256 digest matching `ci_lint.proof_v3` byte-for-byte."""
    proof_v3 = _try_import_proof_v3()
    if proof_v3 is not None:
        attest = importlib.import_module("ci_lint.attestations")
        loaded = attest.load_definition(repo, rev=policy_rev or rev)
        if (
            loaded is not None
            and loaded.definition is not None
            and loaded.definition.proof_policy is not None
        ):
            dom_def = loaded.definition.proof_policy.domain(domain_id_wire(domain))
            if dom_def is not None:
                return proof_v3.compute_domain_digest(repo, rev, dom_def)
    return await _compute_domain_digest_offline(repo, rev, domain)


DomainDigestInput = Mapping[str, str] | Sequence[DomainDigestRecord]


async def compute_domain_digests(
    repo: Path,
    rev: str,
    *,
    domains: Sequence[DomainId] = tuple(DomainId),
    policy_rev: str | None = None,
) -> tuple[DomainDigestRecord, ...]:
    """Compute canonical 32-hex digests for the requested v3 domains at `rev`."""
    ordered = tuple(sorted(domains, key=domain_id_wire))
    proof_v3 = _try_import_proof_v3()
    if proof_v3 is not None:
        attest = importlib.import_module("ci_lint.attestations")
        loaded = attest.load_definition(repo, rev=policy_rev or rev)
        if (
            loaded is not None
            and loaded.definition is not None
            and loaded.definition.proof_policy is not None
        ):
            policy = loaded.definition.proof_policy
            out: list[DomainDigestRecord] = []
            for dom in ordered:
                name = domain_id_wire(dom)
                dom_def = policy.domain(name)
                digest = (
                    proof_v3.compute_domain_digest(repo, rev, dom_def)
                    if dom_def is not None
                    else await _compute_domain_digest_offline(repo, rev, dom)
                )
                out.append(DomainDigestRecord(domain=name, digest=digest))
            return tuple(out)
    entries = await _ls_tree(repo, rev)
    embedded: frozenset[str] = (
        await _embedded_rust_paths(repo, rev, entries)
        if DomainId.RUST_WORKSPACE in ordered
        else frozenset()
    )
    return tuple(
        DomainDigestRecord(
            domain=domain_id_wire(dom),
            digest=_digest_domain_entries_offline(entries, dom, embedded),
        )
        for dom in ordered
    )


def diff_domains(
    base_digests: DomainDigestInput,
    head_digests: DomainDigestInput,
) -> tuple[str, ...]:
    """Return sorted domain names whose digests differ between base and head.

    Fail-closed: includes modified domains as well as any domain missing on
    either side so proof-gap scheduling never silently drops an unverified domain.
    """
    base_map: Mapping[str, str] = (
        base_digests
        if isinstance(base_digests, Mapping)
        else {item.domain: item.digest for item in base_digests}
    )
    head_map: Mapping[str, str] = (
        head_digests
        if isinstance(head_digests, Mapping)
        else {item.domain: item.digest for item in head_digests}
    )
    all_names = sorted(set(base_map) | set(head_map))
    return tuple(name for name in all_names if base_map.get(name) != head_map.get(name))


async def policy_has_v3_surfaces(repo: Path, *, rev: str | None = None) -> bool:
    """Return True when `ci-attestations.yml` declares v3 `domains:` and `surfaces:`."""
    if rev is None:
        path = repo / "ci-attestations.yml"
        if not path.is_file():
            return False
        text = path.read_text(encoding="utf-8")
    else:
        try:
            shown = await _attest_git(repo).show_text(
                Revision(rev), RepoRelPath("ci-attestations.yml")
            )
        except (AsyncGitError, ValueError):
            shown = None
        if shown is None:
            return False
        text = shown
    return (
        re.search(r"^domains:\s*$", text, re.MULTILINE) is not None
        and re.search(r"^surfaces:\s*$", text, re.MULTILINE) is not None
    )


def select_surfaces_for_push(
    *,
    rust_unchanged: bool,
    python_changed: bool,
    python_tests_unchanged: bool = True,
) -> tuple[SurfaceId, ...]:
    """Choose the minimal compact command-surface proof set for a `./push` run."""
    surfaces: list[SurfaceId]
    if not rust_unchanged:
        surfaces = [SurfaceId.SOLDR_LOCAL_GATE]
    elif python_changed:
        surfaces = [SurfaceId.SOLDR_LINT_PYTHON, SurfaceId.SOLDR_LINT_GUARDS]
    else:
        surfaces = [SurfaceId.SOLDR_LINT_GUARDS]
    if not python_tests_unchanged:
        surfaces.append(SurfaceId.SOLDR_PYTHON_TESTS)
    return tuple(surfaces)


async def build_compact_proof(
    repo: Path,
    rev: str,
    surface: SurfaceId,
    *,
    secs: int | None,
    scope: str = DEFAULT_REPO_SCOPE,
    host: str | None = None,
    at: int | None = None,
    auth: ProofAuthRecord | None = None,
    policy_rev: str | None = None,
) -> CompactProof:
    """Build a canonical stamped `Ci-Proof:` v3 record for `surface` at `rev`."""
    spec = SURFACE_SPECS[surface]
    git = _attest_git(repo)
    try:
        meta = await git.commit_metadata(Revision(rev))
    except (AsyncGitError, ValueError) as exc:
        raise ValueError(f"cannot resolve commit tree for {rev!r}") from exc
    tree = meta.tree.value
    parents = tuple(p.value for p in meta.parents)
    digest_list: list[DomainDigestRecord] = []
    for dom in sorted(spec.domains, key=domain_id_wire):
        digest_list.append(
            DomainDigestRecord(
                domain=domain_id_wire(dom),
                digest=await compute_domain_digest(
                    repo, rev, dom, policy_rev=policy_rev
                ),
            )
        )
    digests = tuple(digest_list)
    record = CompactProof(
        v=PROOF.version,
        surface=surface_id_wire(surface),
        cmd=spec.canonical_cmd,
        domains=digests,
        tree=tree,
        parents=parents,
        scope=ProofScope(scope),
        host=host_label() if host is None else host,
        secs=secs,
        at=int(time.time()) if at is None else at,
        auth=ProofAuthRecord(kind=ProofAuthKind.STAMP) if auth is None else auth,
    )
    return record.stamped() if auth is None else record


def strip_proof_trailers(message: str) -> str:
    """Remove existing `Ci-Proof:` trailer lines while preserving all other trailers."""
    kept = [
        line
        for line in message.splitlines()
        if not line.startswith(f"{PROOF_TRAILER_KEY}:")
    ]
    return "\n".join(kept).rstrip() + "\n"


def has_proof_trailers(message: str) -> bool:
    return _PROOF_LINE_RE.search(message) is not None


def _validate_proof_trailers(trailers: Sequence[str]) -> None:
    for line in trailers:
        if "\n" in line or not line.startswith(f"{PROOF_TRAILER_KEY}: "):
            raise ValueError("Ci-Proof trailer must be a single canonical line")
        encoded_len = len(line.encode("utf-8"))
        if encoded_len > PROOF.max_compact_trailer_bytes:
            raise ValueError(
                f"Ci-Proof trailer exceeds {PROOF.max_compact_trailer_bytes} B ({encoded_len} B)"
            )


async def append_proof_trailers_to_head(repo: Path, trailers: Sequence[str]) -> str:
    """Amend HEAD's commit message with compact `Ci-Proof:` v3 trailer(s) (tree untouched)."""
    git = _attest_git(repo)
    if not trailers:
        try:
            return await git.rev_parse(Revision("HEAD"))
        except AsyncGitError as exc:
            raise ValueError("cannot resolve HEAD") from exc
    _validate_proof_trailers(trailers)
    try:
        before_tree = await git.rev_parse(Revision("HEAD^{tree}"))
        message = await git.commit_message(Revision("HEAD"))
    except AsyncGitError as exc:
        raise ValueError("cannot read HEAD commit message") from exc
    if len(before_tree) != 40:
        raise ValueError("cannot read HEAD commit message")
    base_message = strip_proof_trailers(message).rstrip()
    separator = "\n" if _has_trailing_trailer_block(base_message) else "\n\n"
    updated = base_message + separator + "\n".join(trailers) + "\n"
    try:
        await _attest_git_mut(repo).amend_commit_message(updated)
    except AsyncGitError as exc:
        raise ValueError(f"git commit --amend failed: {exc.detail}") from exc
    try:
        after_tree = await git.rev_parse(Revision("HEAD^{tree}"))
        head_sha = await git.rev_parse(Revision("HEAD"))
    except AsyncGitError as exc:
        raise ValueError("cannot read amended HEAD") from exc
    if after_tree != before_tree:
        raise ValueError("amending Ci-Proof trailer unexpectedly altered HEAD tree")
    return head_sha


def _has_trailing_trailer_block(message: str) -> bool:
    lines = [line for line in message.splitlines() if line.strip()]
    if not lines:
        return False
    return re.match(r"^[A-Za-z][A-Za-z0-9-]+:\s", lines[-1]) is not None


async def emit_commit_proofs(
    repo: Path,
    *,
    surfaces: Sequence[SurfaceId],
    secs: int | None,
    head: str = "HEAD",
    scope: str = DEFAULT_REPO_SCOPE,
    host: str | None = None,
    at: int | None = None,
    amend: bool = True,
    policy_rev: str | None = None,
) -> DualEmitResult:
    """Emit compact single-line `Ci-Proof:` v3 trailer(s) (<= 512 B each)."""
    try:
        resolved_head = (await _attest_git(repo).resolve_commit(Revision(head))).value
    except (AsyncGitError, ValueError) as exc:
        raise ValueError(f"cannot resolve commit {head!r}") from exc
    trailers: list[str] = []
    max_bytes = 0
    for surface in surfaces:
        proof = await build_compact_proof(
            repo,
            resolved_head,
            surface,
            secs=secs,
            scope=scope,
            host=host,
            at=at,
            policy_rev=policy_rev,
        )
        line = proof.trailer_line()
        size = proof.byte_length()
        if size > PROOF.max_compact_trailer_bytes:
            raise ValueError(
                f"surface {surface_id_wire(surface)} trailer is {size} B (> {PROOF.max_compact_trailer_bytes} B)"
            )
        trailers.append(line)
        max_bytes = max(max_bytes, size)
    final_sha = (
        await append_proof_trailers_to_head(repo, trailers) if amend else resolved_head
    )
    return DualEmitResult(
        head_sha=final_sha,
        surfaces=tuple(surfaces),
        trailers=tuple(trailers),
        max_trailer_bytes=max_bytes,
        amended=amend,
    )


async def resolve_base_anchor(
    repo: Path,
    base_sha: str,
    head_sha: str,
    *,
    rules_rev: str | None = None,
    targets: Sequence[str] | None = None,
    remote: str | None = None,
    api_slug: str | None = None,
    api_token: str | None = None,
    api_workflows: tuple[str, ...] = (".github/workflows/ci.yml",),
    fetch: object | None = None,
    oidc_anchor: object | None = None,
    now: float | None = None,
) -> _BaseAnchorLike | None:
    """Resolve a `ci_lint.proof_v3.BaseAnchor` for `merge_base(base_sha, head_sha)`.

    Uses hosted OIDC / GitHub API decisive-run verification when provided;
    otherwise bridges `rust_attestation.verify_base_trust` (#5557 squash-merged
    `origin/main` protected-branch anchor).
    """
    proof_v3 = _try_import_proof_v3()
    if proof_v3 is None:
        return None
    try:
        merge_base = (
            await _attest_git(repo).merge_base(Revision(base_sha), Revision(head_sha))
        ).value
    except (AsyncGitError, ValueError):
        return None
    if oidc_anchor is not None or (
        api_slug is not None and api_token is not None and fetch is not None
    ):
        api_anchor = proof_v3.verify_base_anchor_from_api(
            api_slug or DEFAULT_REPO_SCOPE,
            merge_base,
            api_workflows,
            fetch=fetch,
            token=api_token or "",
            oidc_anchor=oidc_anchor,
            now=now,
        )
        if api_anchor is not None:
            return api_anchor
    rules = await rust_attestation.load_rust_lane_rules(repo, rev=rules_rev or base_sha)
    resolved_targets = (
        tuple(targets)
        if targets is not None
        else await _read_targets(repo, rules_rev or base_sha)
    )
    if rules is None or not resolved_targets:
        return None
    trust = await rust_attestation.verify_base_trust(
        repo,
        merge_base,
        resolved_targets,
        rules=rules,
        remote=remote,
    )
    if not trust.verified:
        return None
    local_kind = proof_v3.AnchorKind["LOCAL_ORIGIN_BASE"]
    detail = (
        f"protected default branch {trust.ref_name}"
        if trust.ref_name
        else "cryptographic base trailers"
    )
    return proof_v3.BaseAnchor(
        sha=merge_base,
        kind=local_kind,
        verified_at=int(time.time() if now is None else now),
        detail=detail,
    )


async def _read_targets(repo: Path, rev: str) -> tuple[str, ...]:
    import tomllib

    try:
        shown = await _attest_git(repo).show_text(
            Revision(rev), RepoRelPath("Cargo.toml")
        )
    except (AsyncGitError, ValueError):
        return ()
    if not shown:
        return ()
    try:
        raw_doc = tomllib.loads(shown)
    except tomllib.TOMLDecodeError:
        return ()
    workspace = cast(Mapping[str, object], raw_doc).get("workspace")
    if not isinstance(workspace, dict):
        return ()
    metadata = cast(Mapping[str, object], workspace).get("metadata")
    if not isinstance(metadata, dict):
        return ()
    soldr_meta = cast(Mapping[str, object], metadata).get("soldr")
    if not isinstance(soldr_meta, dict):
        return ()
    raw_targets = cast(Mapping[str, object], soldr_meta).get("targets")
    if not isinstance(raw_targets, list):
        return ()
    return tuple(
        item
        for item in cast(list[object], raw_targets)
        if isinstance(item, str) and item
    )


def _claim_to_payload(claim: ExternalReceiptClaim | None) -> _WireJsonMap | None:
    if claim is None:
        return None
    payload = _WireJsonMap()
    if claim.head_sha is not None:
        payload["head_sha"] = claim.head_sha
    if claim.head_tree is not None:
        payload["head_tree"] = claim.head_tree
    if claim.domains is not None:
        payload["domains"] = {item.domain: item.digest for item in claim.domains}
    return payload


def verify_external_pr_receipt(
    repo: Path,
    slug: str,
    head_sha: str,
    *,
    base_sha: str,
    surface: SurfaceId,
    fetch: object,
    token: str,
    workflow_path: str = ".github/workflows/ci.yml",
    job_name: str = "pr-attest",
    bundle_sha256: str = "",
    claimed: ExternalReceiptClaim | None = None,
    oidc_verifier: object | None = None,
    max_age_hours: float = 24.0,
    now: float | None = None,
) -> ExternalReceiptVerification:
    """Fail-closed wrapper around `ci_lint.proof_v3.verify_external_pr_receipt_from_api`."""
    proof_v3 = _try_import_proof_v3()
    if proof_v3 is None:
        return ExternalReceiptVerification(
            ok=False,
            detail="ci_lint.proof_v3 is unavailable for external PR receipt verification",
        )
    attest = importlib.import_module("ci_lint.attestations")
    loaded = attest.load_definition(repo, rev=base_sha)
    if (
        loaded is None
        or loaded.findings
        or loaded.definition is None
        or loaded.definition.proof_policy is None
    ):
        return ExternalReceiptVerification(
            ok=False,
            detail="base ci-attestations.yml lacks a valid v3 proof policy",
        )
    check = proof_v3.verify_external_pr_receipt_from_api(
        repo,
        slug,
        head_sha,
        surface_name=surface_id_wire(surface),
        policy=loaded.definition.proof_policy,
        fetch=fetch,
        token=token,
        workflow_path=workflow_path,
        job_name=job_name,
        bundle_sha256=bundle_sha256,
        bundle_payload=_claim_to_payload(claimed),
        oidc_verifier=oidc_verifier,
        max_age_hours=max_age_hours,
        now=now,
    )
    ok = check.ok
    detail = check.detail or check.reason
    receipt = check.receipt
    return ExternalReceiptVerification(ok=ok, detail=detail, receipt=receipt)


def _anchor_source_from_object(anchor: _BaseAnchorLike | None) -> AnchorSourceKind:
    if anchor is None:
        return AnchorSourceKind.NONE
    return parse_anchor_source_kind(anchor.kind.value)


def _format_dag_failures(dag: _DagResolutionLike) -> tuple[str, ...]:
    failures: list[str] = []
    rejected_reason = dag.rejected_reason
    rejected_detail = dag.rejected_detail
    if rejected_reason is not None:
        failures.append(f"ci-proof-v3: {rejected_reason} ({rejected_detail})")
    for item in dag.malformed:
        failures.append(item)
    for status in dag.errors:
        surface = status.surface
        state = status.state.value
        detail = status.detail
        failures.append(
            f"{surface}: {state} ({detail})" if detail else f"{surface}: {state}"
        )
    for dom in dag.domains:
        if not dom.satisfied:
            failures.append(f"domain/{dom.domain}: missing ({dom.detail})")
    return tuple(failures)


async def verify_commit_dual(
    repo: Path,
    base_sha: str,
    head_sha: str,
    *,
    allow_stamp: bool = True,
    expected_scope: str | None = DEFAULT_REPO_SCOPE,
    max_age_hours: float = 24.0,
    now: float | None = None,
    base_anchor: _BaseAnchorLike | None = None,
    external_receipts: Sequence[object] = (),
    targets: Sequence[str] | None = None,
    trust_surfaces: tuple[str, ...] = (),
    required_job: str = DEFAULT_LINT_JOB,
    required_jobs: tuple[str, ...] | None = None,
) -> DualVerifyResult:
    """Verify `head_sha` against base `ci-attestations.yml` using v3 Git-DAG + dual support."""
    proof_v3 = _try_import_proof_v3()
    if proof_v3 is None:
        return DualVerifyResult(
            outcome=ProofVerificationOutcome.UNATTESTED,
            satisfied_domains=(),
            satisfied_jobs=(),
            failures=("ci_lint.proof_v3 unavailable",),
        )
    attest = importlib.import_module("ci_lint.attestations")
    loaded = attest.load_definition(repo, rev=base_sha)
    if (
        loaded is None
        or loaded.findings
        or loaded.definition is None
        or loaded.definition.proof_policy is None
    ):
        return DualVerifyResult(
            outcome=ProofVerificationOutcome.UNATTESTED,
            satisfied_domains=(),
            satisfied_jobs=(),
            failures=("base ci-attestations.yml has no valid v3 proof policy",),
        )
    policy = loaded.definition.proof_policy
    resolved_anchor = base_anchor
    if resolved_anchor is None and allow_stamp:
        resolved_anchor = await resolve_base_anchor(
            repo, base_sha, head_sha, rules_rev=base_sha, targets=targets, now=now
        )
    dag = proof_v3.resolve_proofs(
        repo,
        base_sha,
        head_sha,
        policy,
        legacy_definition=loaded.definition,
        allow_stamp=allow_stamp,
        expected_scope=expected_scope,
        max_age_hours=max_age_hours,
        now=now,
        base_anchor=resolved_anchor,
        external_receipts=tuple(external_receipts),
        trust_surfaces=trust_surfaces,
    )
    anchor_kind = _anchor_source_from_object(resolved_anchor)
    satisfied_domains = dag.satisfied_domains
    satisfied_jobs = dag.satisfied_jobs
    rejected_reason = dag.rejected_reason
    malformed = dag.malformed
    if rejected_reason is not None or malformed:
        return DualVerifyResult(
            outcome=ProofVerificationOutcome.REJECTED,
            satisfied_domains=(),
            satisfied_jobs=(),
            failures=_format_dag_failures(dag),
            anchor_kind=anchor_kind,
        )
    wanted_jobs = required_jobs if required_jobs is not None else (required_job,)
    if all(job in satisfied_jobs for job in wanted_jobs):
        outcome = (
            ProofVerificationOutcome.VERIFIED_EXTERNAL_OIDC
            if (not allow_stamp and external_receipts)
            else ProofVerificationOutcome.VERIFIED_V3
        )
        return DualVerifyResult(
            outcome=outcome,
            satisfied_domains=satisfied_domains,
            satisfied_jobs=satisfied_jobs,
            failures=(),
            anchor_kind=anchor_kind,
        )
    failures = _format_dag_failures(dag)
    has_errors = bool(dag.errors)
    return DualVerifyResult(
        outcome=(
            ProofVerificationOutcome.REJECTED
            if has_errors or not allow_stamp
            else ProofVerificationOutcome.UNATTESTED
        ),
        satisfied_domains=satisfied_domains,
        satisfied_jobs=satisfied_jobs,
        failures=failures,
        anchor_kind=anchor_kind,
    )

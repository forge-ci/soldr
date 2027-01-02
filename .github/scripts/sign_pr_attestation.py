#!/usr/bin/env python3
"""Privileged Stage 2 OIDC signer for external-contributor PR attestations (soldr#5579).

Runs exclusively on `main` (`on: workflow_run` of `.github/workflows/ci.yml`)
with ZERO fork checkout (SEC-002). Two subcommands:

- `plan`: stdlib-only fast gate on `forge-quick` (no `id-token: write`, no `uv`).
  Checks via GitHub API that the completed `CI` `workflow_run` was a
  `pull_request` run of `.github/workflows/ci.yml` whose `pr-attest` job
  concluded `success` and uploaded `pr-attest-receipt-<head_sha>`.
- `sign`: runs only when `plan` emitted `should_sign=true`. Re-verifies the
  `pr-attest` conclusion over GitHub API, derives authoritative `head_tree` and
  `parents` strictly from `GET /repos/{slug}/git/commits/{head_sha}` (never
  trusting fork-produced artifact fields), fetches `head_sha` into the git
  object store via blobless fetch without checking out fork files, recomputes
  live domain digests against `main`'s `ci-attestations.yml` via
  `ci_lint.proof_v3.compute_domain_digest`, fails closed on any tampering or
  mismatch, and signs `Ci-Proof:` v3 OIDC Sigstore DSSE statements via `prooft`.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import hashlib
import importlib
import json
import re
import sys
import time
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, Protocol, cast

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"sign_pr_attestation.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    AsyncGitRemoteClient,
    OptionalLocks,
    ProbeDeadline,
    RefSpec,
    RemoteName,
    RepositoryTrust,
    Revision,
)
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpHeaders,
    HttpRequest,
    NetworkFailure,
    RetryPolicy,
    parse_json_body,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

CI_WORKFLOW_PATH = ".github/workflows/ci.yml"
PR_ATTEST_JOB_NAME = "pr-attest"
RECEIPT_ARTIFACT_PREFIX = "pr-attest-receipt-"
SIGNED_SUMMARY_SCHEMA = 1
_API = "https://api.github.com"
_SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
_HEX32_RE = re.compile(r"^[0-9a-f]{32}$")
_SLUG_RE = re.compile(r"^[\w.-]+/[\w.-]+$")


@dataclass(frozen=True)
class ApiResponse:
    """Single GitHub REST API HTTP response."""

    status: int
    body: object


class _ApiResponseLike(Protocol):
    @property
    def status(self) -> int: ...

    @property
    def body(self) -> object: ...


class ApiFetchFn(Protocol):
    """Callable performing a GitHub REST GET request."""

    def __call__(self, url: str, token: str, /) -> _ApiResponseLike: ...


@dataclass(frozen=True)
class DomainDigest:
    """Single `(domain, digest)` pair in a Ci-Proof v3 surface."""

    domain: str
    digest: str


@dataclass(frozen=True)
class GithubOutputPair:
    """Single `key=value` line written to `$GITHUB_OUTPUT`."""

    key: str
    value: str


class PlanDecisionReason(Enum):
    """Typed reason why Stage 2 signing is scheduled or skipped."""

    READY = "ready"
    NOT_PULL_REQUEST = "not-pull-request"
    WRONG_WORKFLOW = "wrong-workflow"
    INVALID_RUN_METADATA = "invalid-run-metadata"
    API_UNREADABLE = "api-unreadable"
    PR_ATTEST_NOT_SUCCESS = "pr-attest-not-success"
    RECEIPT_ARTIFACT_MISSING = "receipt-artifact-missing"


# stringly: edge
def plan_reason_wire(reason: PlanDecisionReason) -> str:
    return reason.value


@dataclass(frozen=True)
class SignPlan:
    """Output of Stage 2 `plan` gate."""

    should_sign: bool
    reason: PlanDecisionReason
    run_id: int | None = None
    head_sha: str = ""
    artifact_name: str = ""


@dataclass(frozen=True)
class UntrustedArtifactReceipt:
    """Parsed untrusted data from `pr-attest-receipt-<head_sha>.json`."""

    head_sha: str
    surfaces: tuple[str, ...]
    passed: bool
    claimed_head_tree: str | None = None
    claimed_domain_digests: tuple[DomainDigest, ...] = ()


@dataclass(frozen=True)
class ApiCommitTruth:
    """Authoritative commit metadata derived strictly from GitHub API."""

    head_sha: str
    head_tree: str
    parents: tuple[str, ...]


@dataclass(frozen=True)
class SignedSurfaceArtifact:
    """One signed OIDC `Ci-Proof:` v3 surface bundle written to disk."""

    surface: str
    cmd: str
    domains: tuple[DomainDigest, ...]
    statement_path: Path
    bundle_path: Path
    bundle_sha256: str


@dataclass(frozen=True)
class SignedReceiptOutcome:
    """Complete result of Stage 2 OIDC signing."""

    repo_slug: str
    head_sha: str
    head_tree: str
    parents: tuple[str, ...]
    workflow_path: str
    run_id: int
    signed_at: int
    surfaces: tuple[SignedSurfaceArtifact, ...]
    summary_path: Path


class _WireJsonMap(dict[str, object]):
    """Canonical JSON object map for wire serialization (PY-002)."""


class _SignerLike(Protocol):
    def sign(self, statement: bytes) -> bytes: ...


class WorkflowJobStatus(Enum):
    """GitHub Actions job status parsed at the API boundary."""

    COMPLETED = "completed"
    OTHER = "other"


class WorkflowJobConclusion(Enum):
    """GitHub Actions job conclusion parsed at the API boundary."""

    SUCCESS = "success"
    OTHER = "other"


class WorkflowRunEvent(Enum):
    """GitHub Actions workflow_run triggering event parsed at the API boundary."""

    PULL_REQUEST = "pull_request"
    OTHER = "other"


class SurfaceStage(Enum):
    """Declared `ci-attestations.yml` surface stage parsed at the policy edge."""

    LINT = "lint"
    TEST = "test"
    OTHER = "other"


# stringly: edge
def _parse_job_status(raw: object) -> WorkflowJobStatus:
    return (
        WorkflowJobStatus.COMPLETED
        if raw == WorkflowJobStatus.COMPLETED.value
        else WorkflowJobStatus.OTHER
    )


# stringly: edge
def _parse_job_conclusion(raw: object) -> WorkflowJobConclusion:
    return (
        WorkflowJobConclusion.SUCCESS
        if raw == WorkflowJobConclusion.SUCCESS.value
        else WorkflowJobConclusion.OTHER
    )


# stringly: edge
def _parse_run_event(raw: object) -> WorkflowRunEvent:
    return (
        WorkflowRunEvent.PULL_REQUEST
        if raw == WorkflowRunEvent.PULL_REQUEST.value
        else WorkflowRunEvent.OTHER
    )


# stringly: edge
def _parse_surface_stage(raw: object) -> SurfaceStage:
    if raw == SurfaceStage.LINT.value:
        return SurfaceStage.LINT
    if raw == SurfaceStage.TEST.value:
        return SurfaceStage.TEST
    return SurfaceStage.OTHER


class _ProofClaimParser(Protocol):
    def parse(self, payload: bytes) -> object: ...


class _ProofSigningLike(Protocol):
    def proof_statement(
        self,
        *,
        tree: str,
        parents: Sequence[str],
        predicate: _WireJsonMap,
    ) -> bytes: ...

    def bundle_digest(self, bundle: bytes) -> str: ...

    @property
    def ProofClaim(self) -> _ProofClaimParser: ...

    def SigstoreSigner(self) -> _SignerLike: ...


HTTP = HttpClient()
NO_ANSWER_STATUS = 0


def github_api_fetch(
    url: str, token: str, *, timeout: float = 20.0, http: HttpClient = HTTP
) -> ApiResponse:
    """GET from the GitHub REST API.

    `NO_ANSWER_STATUS` means the server gave no usable answer. Callers accept
    only 200, so it can never count as proof. The client logs the cause.
    """
    headers = HttpHeaders(
        {
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "Cache-Control": "no-cache",
        }
    )
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = HttpRequest(url, headers=headers)
    try:
        response = http.fetch(request, policy=RetryPolicy.within(timeout))
        return ApiResponse(response.http_status, parse_json_body(response.body).value)
    except NetworkFailure as failure:
        if failure.http_status is None:
            return ApiResponse(NO_ANSWER_STATUS, {})
        try:
            said = parse_json_body(failure.answer_body).value
        except ValueError:
            said = cast(object, {})
        return ApiResponse(failure.http_status, said)
    except ValueError:
        return ApiResponse(NO_ANSWER_STATUS, {})


def _api_get_dict(fetch: ApiFetchFn, token: str, path: str) -> _WireJsonMap | None:
    reply = fetch(f"{_API}{path}", token)
    if reply.status != 200 or not isinstance(reply.body, dict):
        return None
    return _WireJsonMap(cast(dict[str, object], reply.body))


def _pr_attest_job_succeeded(jobs_body: _WireJsonMap) -> bool:
    raw_jobs = jobs_body.get("jobs")
    if not isinstance(raw_jobs, list):
        return False
    for raw_job in cast(list[object], raw_jobs):
        if not isinstance(raw_job, dict):
            continue
        job = cast(dict[str, object], raw_job)
        if (
            job.get("name") == PR_ATTEST_JOB_NAME
            and _parse_job_status(job.get("status")) is WorkflowJobStatus.COMPLETED
            and _parse_job_conclusion(job.get("conclusion"))
            is WorkflowJobConclusion.SUCCESS
        ):
            return True
    return False


def _artifact_exists(artifacts_body: _WireJsonMap, artifact_name: str) -> bool:
    raw_artifacts = artifacts_body.get("artifacts")
    if not isinstance(raw_artifacts, list):
        return False
    return any(
        isinstance(item, dict)
        and cast(dict[str, object], item).get("name") == artifact_name
        and cast(dict[str, object], item).get("expired") is not True
        for item in cast(list[object], raw_artifacts)
    )


def plan_signing(
    event: _WireJsonMap,
    repo_slug: str,
    *,
    fetch: ApiFetchFn,
    token: str,
) -> SignPlan:
    """Decide whether a completed `CI` `workflow_run` needs Stage 2 OIDC signing."""
    if not _SLUG_RE.fullmatch(repo_slug):
        return SignPlan(False, PlanDecisionReason.INVALID_RUN_METADATA)
    raw_run = event.get("workflow_run")
    if not isinstance(raw_run, dict):
        return SignPlan(False, PlanDecisionReason.INVALID_RUN_METADATA)
    run = cast(dict[str, object], raw_run)
    if _parse_run_event(run.get("event")) is not WorkflowRunEvent.PULL_REQUEST:
        return SignPlan(False, PlanDecisionReason.NOT_PULL_REQUEST)
    if run.get("path") != CI_WORKFLOW_PATH:
        return SignPlan(False, PlanDecisionReason.WRONG_WORKFLOW)
    run_id = run.get("id")
    head_sha = run.get("head_sha")
    if (
        not isinstance(run_id, int)
        or isinstance(run_id, bool)
        or run_id <= 0
        or not isinstance(head_sha, str)
        or not _SHA40_RE.fullmatch(head_sha.lower())
    ):
        return SignPlan(False, PlanDecisionReason.INVALID_RUN_METADATA)
    normalized_sha = head_sha.lower()
    jobs_body = _api_get_dict(
        fetch, token, f"/repos/{repo_slug}/actions/runs/{run_id}/jobs?per_page=100"
    )
    if jobs_body is None:
        return SignPlan(False, PlanDecisionReason.API_UNREADABLE)
    if not _pr_attest_job_succeeded(jobs_body):
        return SignPlan(False, PlanDecisionReason.PR_ATTEST_NOT_SUCCESS)
    artifact_name = f"{RECEIPT_ARTIFACT_PREFIX}{normalized_sha}"
    artifacts_body = _api_get_dict(
        fetch,
        token,
        f"/repos/{repo_slug}/actions/runs/{run_id}/artifacts?per_page=100",
    )
    if artifacts_body is None:
        return SignPlan(False, PlanDecisionReason.API_UNREADABLE)
    if not _artifact_exists(artifacts_body, artifact_name):
        return SignPlan(False, PlanDecisionReason.RECEIPT_ARTIFACT_MISSING)
    return SignPlan(
        should_sign=True,
        reason=PlanDecisionReason.READY,
        run_id=run_id,
        head_sha=normalized_sha,
        artifact_name=artifact_name,
    )


def _parse_receipt_surfaces(obj: _WireJsonMap) -> tuple[str, ...]:
    raw_surfaces = obj.get("surfaces")
    surfaces: list[str] = []
    if isinstance(raw_surfaces, list):
        for item in cast(list[object], raw_surfaces):
            if not isinstance(item, str) or not item.strip():
                raise ValueError("pr-attest receipt surfaces must be non-empty strings")
            surfaces.append(item.strip())
    elif isinstance(obj.get("surface"), str) and cast(str, obj["surface"]).strip():
        surfaces.append(cast(str, obj["surface"]).strip())
    if not surfaces:
        raise ValueError("pr-attest receipt must declare at least one surface")
    return tuple(dict.fromkeys(surfaces))


def _parse_receipt_claimed_digests(
    raw_domains: object,
) -> tuple[DomainDigest, ...]:
    if raw_domains is None or isinstance(raw_domains, list):
        return ()
    if not isinstance(raw_domains, dict):
        raise ValueError("pr-attest receipt domains must be a list or mapping")
    claimed: list[DomainDigest] = []
    for dom_name, dom_val in sorted(cast(dict[str, object], raw_domains).items()):
        if not isinstance(dom_val, str) or not _HEX32_RE.fullmatch(dom_val.lower()):
            raise ValueError(
                f"pr-attest receipt domain digest for {dom_name!r} is malformed"
            )
        claimed.append(DomainDigest(str(dom_name), dom_val.lower()))
    return tuple(claimed)


def parse_untrusted_receipt(raw_text: str) -> UntrustedArtifactReceipt:
    """Parse fork-produced JSON receipt strictly as untrusted data."""
    parsed: object = json.loads(raw_text)
    if not isinstance(parsed, dict):
        raise ValueError("pr-attest receipt must be a JSON object")
    obj = _WireJsonMap(cast(dict[str, object], parsed))
    if obj.get("passed") is not True:
        raise ValueError("pr-attest receipt must declare passed=true")
    head_sha = obj.get("head_sha")
    if not isinstance(head_sha, str) or not _SHA40_RE.fullmatch(head_sha.lower()):
        raise ValueError("pr-attest receipt head_sha must be a 40-hex SHA")
    claimed_tree_raw = obj.get("head_tree")
    if claimed_tree_raw is not None and not isinstance(claimed_tree_raw, str):
        raise ValueError("pr-attest receipt head_tree must be a string if present")
    return UntrustedArtifactReceipt(
        head_sha=head_sha.lower(),
        surfaces=_parse_receipt_surfaces(obj),
        passed=True,
        claimed_head_tree=(
            claimed_tree_raw.strip().lower()
            if isinstance(claimed_tree_raw, str)
            else None
        ),
        claimed_domain_digests=_parse_receipt_claimed_digests(obj.get("domains")),
    )


def fetch_api_commit_truth(
    repo_slug: str,
    head_sha: str,
    *,
    fetch: ApiFetchFn,
    token: str,
) -> ApiCommitTruth:
    """Derive authoritative `head_tree` and `parents` strictly from GitHub API."""
    body = _api_get_dict(fetch, token, f"/repos/{repo_slug}/git/commits/{head_sha}")
    if body is None:
        raise ValueError(
            f"cannot fetch authoritative commit metadata for {head_sha[:12]} from GitHub API"
        )
    tree_obj = body.get("tree")
    api_tree = (
        cast(dict[str, object], tree_obj).get("sha")
        if isinstance(tree_obj, dict)
        else None
    )
    if not isinstance(api_tree, str) or not _SHA40_RE.fullmatch(api_tree.lower()):
        raise ValueError("GitHub API commit payload missing valid 40-hex tree.sha")
    raw_parents = body.get("parents")
    parents: list[str] = []
    if isinstance(raw_parents, list):
        for item in cast(list[object], raw_parents):
            if isinstance(item, dict):
                psha = cast(dict[str, object], item).get("sha")
                if isinstance(psha, str) and _SHA40_RE.fullmatch(psha.lower()):
                    parents.append(psha.lower())
    return ApiCommitTruth(
        head_sha=head_sha.lower(),
        head_tree=api_tree.lower(),
        parents=tuple(parents),
    )


def verify_run_pr_attest_success(
    repo_slug: str,
    run_id: int,
    head_sha: str,
    *,
    fetch: ApiFetchFn,
    token: str,
) -> None:
    """Re-verify via GitHub API that `ci.yml:pr-attest` succeeded on `head_sha`."""
    run_body = _api_get_dict(fetch, token, f"/repos/{repo_slug}/actions/runs/{run_id}")
    if run_body is None:
        raise ValueError(f"cannot read workflow run {run_id} from GitHub API")
    if run_body.get("path") != CI_WORKFLOW_PATH:
        raise ValueError(
            f"workflow run {run_id} path {run_body.get('path')!r} != {CI_WORKFLOW_PATH!r}"
        )
    if _parse_run_event(run_body.get("event")) is not WorkflowRunEvent.PULL_REQUEST:
        raise ValueError(
            f"workflow run {run_id} event {run_body.get('event')!r} != 'pull_request'"
        )
    if str(run_body.get("head_sha", "")).lower() != head_sha.lower():
        raise ValueError(
            f"workflow run {run_id} head_sha disagrees with {head_sha[:12]}"
        )
    jobs_body = _api_get_dict(
        fetch, token, f"/repos/{repo_slug}/actions/runs/{run_id}/jobs?per_page=100"
    )
    if jobs_body is None or not _pr_attest_job_succeeded(jobs_body):
        raise ValueError(
            f"job {PR_ATTEST_JOB_NAME!r} did not conclude success in run {run_id}"
        )


async def ensure_commit_object_without_checkout(
    repo: Path, head_sha: str, *, fetch_remote: bool = True
) -> None:
    """Ensure `head_sha` exists in git object DB via blobless fetch — NEVER checks out fork code."""
    git = AsyncGitClient.for_attestation(repo)
    if await git.commit_object_exists(Revision(head_sha)):
        return
    if not fetch_remote:
        raise ValueError(f"commit object {head_sha[:12]} is not present in git store")
    remote_client = AsyncGitRemoteClient(
        repo,
        AsyncGitOptions(
            trust=RepositoryTrust.WORKSPACE,
            locks=OptionalLocks.DISABLED,
            deadline=ProbeDeadline.BATCH,
        ),
    )
    fetch_out = await remote_client.fetch_ref(
        RemoteName("origin"),
        RefSpec(head_sha),
        no_tags=True,
        quiet=False,
        depth=1,
        filter_blob_none=True,
    )
    if fetch_out.returncode != 0:
        err_text = fetch_out.stderr.decode("utf-8", errors="replace").strip()
        raise ValueError(f"git fetch origin {head_sha[:12]} failed: {err_text}")


class _SurfaceDefLike(Protocol):
    @property
    def name(self) -> str: ...

    @property
    def stage(self) -> str: ...

    @property
    def canonical_cmd(self) -> str: ...

    @property
    def proves_domains(self) -> Sequence[str]: ...


class _ProofPolicyLike(Protocol):
    def surface(self, name: str) -> _SurfaceDefLike | None: ...

    def domain(self, name: str) -> object | None: ...


class _ProofV3Like(Protocol):
    def compute_domain_digest(
        self, repo: Path, rev: str, domain_def: object
    ) -> str: ...


@dataclass(frozen=True)
class _SigningContext:
    repo: Path
    repo_slug: str
    head_sha: str
    commit_truth: ApiCommitTruth
    policy: _ProofPolicyLike
    proof_v3: _ProofV3Like
    signing_mod: _ProofSigningLike
    signer: _SignerLike
    signed_at: int
    claimed_digests: tuple[DomainDigest, ...]
    out_dir: Path


def _lookup_claimed_digest(
    claimed: tuple[DomainDigest, ...], domain: str
) -> str | None:
    for item in claimed:
        if item.domain == domain:
            return item.digest
    return None


def _sign_single_surface(
    ctx: _SigningContext, surface_name: str
) -> SignedSurfaceArtifact:
    surface_def = ctx.policy.surface(surface_name)
    if surface_def is None:
        raise ValueError(
            f"surface {surface_name!r} is not declared in main ci-attestations.yml"
        )
    if _parse_surface_stage(surface_def.stage) is not SurfaceStage.LINT:
        raise ValueError(
            f"GATE-019: refusing to sign non-lint surface {surface_name!r} "
            f"(stage={surface_def.stage!r})"
        )
    live_domains: list[DomainDigest] = []
    for dom_name in surface_def.proves_domains:
        dom_def = ctx.policy.domain(dom_name)
        if dom_def is None:
            raise ValueError(
                f"domain {dom_name!r} for surface {surface_name!r} missing from main policy"
            )
        digest = str(
            ctx.proof_v3.compute_domain_digest(ctx.repo, ctx.head_sha, dom_def)
        )
        claimed_val = _lookup_claimed_digest(ctx.claimed_digests, dom_name)
        if claimed_val is not None and claimed_val != digest:
            raise ValueError(
                f"tampered receipt: claimed digest for domain {dom_name!r} "
                "disagrees with base-policy live digest"
            )
        live_domains.append(DomainDigest(dom_name, digest))
    live_domains.sort(key=lambda item: item.domain)
    predicate = _WireJsonMap(
        {
            "scope": ctx.repo_slug,
            "surface": surface_def.name,
            "cmd": surface_def.canonical_cmd,
            "domains": {item.domain: item.digest for item in live_domains},
            "at": ctx.signed_at,
            "head": ctx.head_sha,
            "host": "ubuntu-24.04",
            "secs": None,
        }
    )
    statement_bytes = ctx.signing_mod.proof_statement(
        tree=ctx.commit_truth.head_tree,
        parents=ctx.commit_truth.parents,
        predicate=predicate,
    )
    ctx.signing_mod.ProofClaim.parse(statement_bytes)
    bundle_bytes = ctx.signer.sign(statement_bytes)
    digest_hex = hashlib.sha256(bundle_bytes).hexdigest()
    surf_dir = ctx.out_dir / surface_def.name
    surf_dir.mkdir(parents=True, exist_ok=True)
    stmt_path = surf_dir / "proof-statement.json"
    bundle_path = surf_dir / "proof.sigstore.json"
    stmt_path.write_bytes(statement_bytes)
    bundle_path.write_bytes(bundle_bytes)
    return SignedSurfaceArtifact(
        surface=surface_def.name,
        cmd=surface_def.canonical_cmd,
        domains=tuple(live_domains),
        statement_path=stmt_path,
        bundle_path=bundle_path,
        bundle_sha256=digest_hex,
    )


def _load_main_proof_policy(repo: Path, policy_rev: str) -> _ProofPolicyLike:
    attest = importlib.import_module("ci_lint.attestations")
    loaded = attest.load_definition(repo, rev=policy_rev)
    if (
        loaded is None
        or loaded.findings
        or loaded.definition is None
        or loaded.definition.proof_policy is None
    ):
        raise ValueError("main ci-attestations.yml lacks a valid v3 proof policy")
    return cast(_ProofPolicyLike, loaded.definition.proof_policy)


async def sign_pr_attestation(
    repo: Path,
    *,
    repo_slug: str,
    run_id: int,
    head_sha: str,
    receipt_path: Path,
    out_dir: Path,
    fetch: ApiFetchFn,
    token: str,
    policy_rev: str = "HEAD",
    fetch_remote: bool = True,
    signing_module: _ProofSigningLike | None = None,
    signer: _SignerLike | None = None,
    now: int | None = None,
) -> SignedReceiptOutcome:
    """Verify `pr-attest` via GitHub API and sign a `Ci-Proof:` v3 OIDC DSSE receipt.

    Fail closed on any mismatch between GitHub API truth, `main`'s
    `ci-attestations.yml`, local git objects, and the untrusted artifact JSON.
    """
    normalized_sha = head_sha.lower()
    if not _SLUG_RE.fullmatch(repo_slug):
        raise ValueError(f"invalid repository slug: {repo_slug!r}")
    if not _SHA40_RE.fullmatch(normalized_sha):
        raise ValueError(f"invalid head_sha: {head_sha!r}")

    untrusted = parse_untrusted_receipt(receipt_path.read_text(encoding="utf-8"))
    if untrusted.head_sha != normalized_sha:
        raise ValueError(
            f"tampered receipt: artifact head_sha {untrusted.head_sha[:12]} != {normalized_sha[:12]}"
        )

    verify_run_pr_attest_success(
        repo_slug, run_id, normalized_sha, fetch=fetch, token=token
    )
    commit_truth = fetch_api_commit_truth(
        repo_slug, normalized_sha, fetch=fetch, token=token
    )
    if (
        untrusted.claimed_head_tree is not None
        and untrusted.claimed_head_tree != commit_truth.head_tree
    ):
        raise ValueError(
            f"tampered receipt: claimed head_tree {untrusted.claimed_head_tree[:12]} "
            f"disagrees with API tree {commit_truth.head_tree[:12]}"
        )

    await ensure_commit_object_without_checkout(
        repo, normalized_sha, fetch_remote=fetch_remote
    )
    try:
        local_tree = await AsyncGitClient.for_attestation(repo).rev_parse(
            Revision(f"{normalized_sha}^{{tree}}")
        )
    except AsyncGitError as exc:
        raise ValueError(
            f"git rev-parse {normalized_sha}^{{tree}} failed: {exc.detail}"
        ) from exc
    if local_tree != commit_truth.head_tree:
        raise ValueError(
            f"git tree mismatch: fetched {local_tree[:12]} != API {commit_truth.head_tree[:12]}"
        )

    policy = _load_main_proof_policy(repo, policy_rev)
    proof_v3 = cast(_ProofV3Like, importlib.import_module("ci_lint.proof_v3"))
    resolved_signing = (
        signing_module
        if signing_module is not None
        else cast(_ProofSigningLike, importlib.import_module("prooft.signing"))
    )
    resolved_signer = (
        signer if signer is not None else resolved_signing.SigstoreSigner()
    )
    signed_at = int(time.time()) if now is None else now
    out_dir.mkdir(parents=True, exist_ok=True)
    ctx = _SigningContext(
        repo=repo,
        repo_slug=repo_slug,
        head_sha=normalized_sha,
        commit_truth=commit_truth,
        policy=policy,
        proof_v3=proof_v3,
        signing_mod=resolved_signing,
        signer=resolved_signer,
        signed_at=signed_at,
        claimed_digests=untrusted.claimed_domain_digests,
        out_dir=out_dir,
    )
    signed_surfaces = tuple(
        _sign_single_surface(ctx, name) for name in untrusted.surfaces
    )

    summary_payload = _WireJsonMap(
        {
            "schema_version": SIGNED_SUMMARY_SCHEMA,
            "repo_slug": repo_slug,
            "workflow_path": CI_WORKFLOW_PATH,
            "job_name": PR_ATTEST_JOB_NAME,
            "run_id": run_id,
            "head_sha": normalized_sha,
            "head_tree": commit_truth.head_tree,
            "parents": list(commit_truth.parents),
            "signed_at": signed_at,
            "surfaces": [
                {
                    "surface": item.surface,
                    "cmd": item.cmd,
                    "domains": {d.domain: d.digest for d in item.domains},
                    "bundle_sha256": item.bundle_sha256,
                }
                for item in signed_surfaces
            ],
        }
    )
    summary_path = out_dir / "receipt-summary.json"
    summary_path.write_text(
        json.dumps(summary_payload, sort_keys=True, indent=2) + "\n", encoding="utf-8"
    )
    return SignedReceiptOutcome(
        repo_slug=repo_slug,
        head_sha=normalized_sha,
        head_tree=commit_truth.head_tree,
        parents=commit_truth.parents,
        workflow_path=CI_WORKFLOW_PATH,
        run_id=run_id,
        signed_at=signed_at,
        surfaces=signed_surfaces,
        summary_path=summary_path,
    )


def _write_github_outputs(path: Path, pairs: Sequence[GithubOutputPair]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        for pair in pairs:
            handle.write(f"{pair.key}={pair.value}\n")


class PlanArgs(NamedTuple):
    event_path: str
    repo_slug: str
    github_output: str


class SignArgs(NamedTuple):
    repo: str
    repo_slug: str
    run_id: int
    head_sha: str
    receipt: str
    out_dir: str
    github_output: str


def _cmd_plan(args: PlanArgs) -> int:
    event_path = args.event_path or _env.get(EnvKey.GITHUB_EVENT_PATH, "")
    repo_slug = args.repo_slug or _env.get(EnvKey.GITHUB_REPOSITORY, "")
    token = _env.get(EnvKey.GITHUB_TOKEN, "")
    out_path = args.github_output or _env.get(EnvKey.GITHUB_OUTPUT, "")
    event_raw: object = (
        json.loads(Path(event_path).read_text(encoding="utf-8"))
        if event_path and Path(event_path).is_file()
        else {}
    )
    event_map = (
        _WireJsonMap(cast(dict[str, object], event_raw))
        if isinstance(event_raw, dict)
        else _WireJsonMap()
    )
    plan = plan_signing(event_map, repo_slug, fetch=github_api_fetch, token=token)
    pairs = [
        GithubOutputPair("should_sign", "true" if plan.should_sign else "false"),
        GithubOutputPair("reason", plan_reason_wire(plan.reason)),
        GithubOutputPair("run_id", str(plan.run_id) if plan.run_id is not None else ""),
        GithubOutputPair("head_sha", plan.head_sha),
        GithubOutputPair("artifact_name", plan.artifact_name),
    ]
    if out_path:
        _write_github_outputs(Path(out_path), pairs)
    print(
        f"sign-pr-attestation plan: should_sign={'true' if plan.should_sign else 'false'} "
        f"(reason={plan_reason_wire(plan.reason)})"
    )
    return 0


def _cmd_sign(args: SignArgs) -> int:
    if not _env.get(EnvKey.ACTIONS_ID_TOKEN_REQUEST_URL) or not _env.get(
        EnvKey.ACTIONS_ID_TOKEN_REQUEST_TOKEN
    ):
        raise SystemExit(
            "Stage 2 OIDC signing requires GitHub Actions OIDC credentials (id-token: write)"
        )
    repo_slug = args.repo_slug or _env.require(EnvKey.GITHUB_REPOSITORY)
    token = _env.require(EnvKey.GITHUB_TOKEN)
    out_path = args.github_output or _env.get(EnvKey.GITHUB_OUTPUT, "")
    outcome = asyncio.run(
        sign_pr_attestation(
            Path(args.repo),
            repo_slug=repo_slug,
            run_id=int(args.run_id),
            head_sha=str(args.head_sha),
            receipt_path=Path(args.receipt),
            out_dir=Path(args.out_dir),
            fetch=github_api_fetch,
            token=token,
        )
    )
    if out_path:
        _write_github_outputs(
            Path(out_path),
            [
                GithubOutputPair("head_tree", outcome.head_tree),
                GithubOutputPair("head_sha", outcome.head_sha),
                GithubOutputPair(
                    "surfaces",
                    ",".join(item.surface for item in outcome.surfaces),
                ),
            ],
        )
    print(
        f"sign-pr-attestation: signed {len(outcome.surfaces)} surface(s) for "
        f"{outcome.head_sha[:12]} (tree {outcome.head_tree[:12]})"
    )
    return 0


def parse_cli(argv: Sequence[str] | None) -> PlanArgs | SignArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    plan_p = sub.add_parser("plan", help="Decide whether workflow_run needs signing")
    plan_p.add_argument("--event-path", default="")
    plan_p.add_argument("--repo-slug", default="")
    plan_p.add_argument("--github-output", default="")

    sign_p = sub.add_parser(
        "sign", help="Verify pr-attest via API and sign OIDC Ci-Proof v3 receipt"
    )
    sign_p.add_argument("--repo", default=".")
    sign_p.add_argument("--repo-slug", default="")
    sign_p.add_argument("--run-id", type=int, required=True)
    sign_p.add_argument("--head-sha", required=True)
    sign_p.add_argument("--receipt", required=True)
    sign_p.add_argument("--out-dir", required=True)
    sign_p.add_argument("--github-output", default="")

    raw = parser.parse_args(argv)
    if raw.command == "plan":
        return PlanArgs(raw.event_path, raw.repo_slug, raw.github_output)
    return SignArgs(
        repo=raw.repo,
        repo_slug=raw.repo_slug,
        run_id=raw.run_id,
        head_sha=raw.head_sha,
        receipt=raw.receipt,
        out_dir=raw.out_dir,
        github_output=raw.github_output,
    )


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_cli(argv)
    if isinstance(args, PlanArgs):
        return _cmd_plan(args)
    return _cmd_sign(args)


if __name__ == "__main__":
    raise SystemExit(main())

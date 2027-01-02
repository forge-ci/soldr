"""External-contributor (fork PR) half of `verify_owner_attestation.py`.

Holds the 2-stage OIDC receipt check and the GitHub API read it needs (GATE-008,
soldr#5579). The verifier imports this file only for a non-writer contributor:
isolated writer staging (`gh-runner/scripts/remote_gate_verify.py`) copies the
verifier without it. Trusted-base sparse checkouts must list it.
"""

from __future__ import annotations

import importlib
import json
import sys
import time
from collections.abc import Callable, Coroutine, Sequence
from contextlib import AbstractContextManager
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, Protocol, cast

if TYPE_CHECKING:
    import http.client
    import urllib.request


class _ProofV3Module(Protocol):
    verify_external_pr_receipt_from_api: Callable[..., _ExternalCheckLike]


class OwnerVerifier(Protocol):
    """What this file uses from the running `verify_owner_attestation.py`.

    Passed in rather than imported: the verifier runs as `__main__`, and a second
    import would not be the same module.
    """

    def sanitize_receipt_detail(self, raw: str, *, max_chars: int = ...) -> str: ...

    def _memoized_domain_digests(
        self, proof_v3: Any
    ) -> AbstractContextManager[None]: ...

    def _missing_member_failure(self, exc: AttributeError) -> str: ...

    def verify(
        self,
        repo: Path,
        base: str,
        head: str,
        *,
        allow_stamp: bool = ...,
        expected_scope: str | None = ...,
        external_receipts: Sequence[object] = ...,
        now: float | None = ...,
    ) -> Coroutine[object, object, list[str]]: ...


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


def _external_check_failure(
    owner: OwnerVerifier, check: _ExternalCheckLike
) -> str | None:
    """The failure line for an external receipt check, or None when it passed."""
    if check.ok and check.receipt is not None:
        return None
    detail = owner.sanitize_receipt_detail(str(check.detail or ""))
    return (
        f"proof/all/external: {check.reason} ({detail})"
        if detail
        else f"proof/all/external: {check.reason}"
    )


async def verify_external_pr(
    owner: OwnerVerifier,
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
        with owner._memoized_domain_digests(proof_v3):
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
            failure = _external_check_failure(owner, check)
            if failure is not None:
                return [failure]
            return await owner.verify(
                repo,
                base,
                head,
                allow_stamp=False,
                expected_scope=slug,
                external_receipts=(check.receipt,),
                now=now,
            )
    except AttributeError as exc:
        return [owner._missing_member_failure(exc)]


_API_FETCH_TIMEOUT_SECS = 20.0


_EXTERNAL_PR_SURFACES: tuple[str, ...] = (
    "soldr-local-gate",
    "soldr-lint-guards",
    "soldr-lint-python",
)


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


async def verify_external_surfaces(
    owner: OwnerVerifier,
    repo: Path,
    slug: str,
    base: str,
    head: str,
    *,
    fetch: object | None,
    token: str,
    oidc_verifier: object | None,
    now: float | None,
) -> list[str]:
    """Try each external PR surface; empty when one of them verifies."""
    api_fetch: object = github_api_fetch if fetch is None else fetch
    last_failures: list[str] = []
    for surface_name in _EXTERNAL_PR_SURFACES:
        attempt = await verify_external_pr(
            owner,
            repo,
            slug,
            base,
            head,
            surface_name=surface_name,
            fetch=api_fetch,
            token=token,
            oidc_verifier=oidc_verifier,
            now=now,
        )
        if not attempt:
            return []
        last_failures = attempt
    return last_failures

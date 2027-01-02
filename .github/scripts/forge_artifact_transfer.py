#!/usr/bin/env python3
"""Cross-platform Forge CI streaming artifact transfer helper for soldr spike (gh-runner#568).

Zero third-party dependencies (Python 3 stdlib only) so it runs identically on:
- Self-hosted Linux x86_64 Dell runners (streams packed `.tar` to local
  `forge-artifact daemon` via `PUT /v1/handoff/{key}` in <1s, or falls back to
  direct streaming upload to `artifacts.forge-ci.com`)
- GitHub-hosted macOS, Windows, and ARM64 target runners (acquires a lease on
  `artifacts.forge-ci.com`, either direct-downloading from presigned Cloudflare R2 URL
  or joining the live cut-through stalled HTTP stream, verifying SHA-256, and extracting).
"""

# pyright: strict

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import http.client
import json
import os
import re
import shutil
import ssl
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable
from dataclasses import asdict, dataclass
from enum import Enum
from pathlib import Path
from typing import Any, NamedTuple, Protocol, TypedDict, cast

_SCRIPTS = Path(__file__).resolve().parent
for _p in (_SCRIPTS, _SCRIPTS.parents[1] / "src"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    classify_failure,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

JsonDict = dict[str, Any]

CHUNK_SIZE = 64 * 1024
VALID_PRIORITIES = ("high", "normal", "low")
DEFAULT_PRIORITY = "normal"
VALID_COMPRESS_MODES = ("auto", "zstd", "none")
DEFAULT_COMPRESS = "auto"
LOCAL_LAN_PROBE_TIMEOUT_SECS = 2.0
LOCAL_LAN_STREAM_TIMEOUT_SECS = 120.0
OIDC_TIMEOUT_SECS = 10.0


@dataclass(frozen=True)
class DirectR2Limits:
    min_bytes: int = 8 * 1024 * 1024
    max_workers: int = 3
    max_part_retries: int = 3


DIRECT_R2 = DirectR2Limits()


DIRECT_R2_INITIAL_BACKOFF_SECS = 0.25
DIRECT_R2_MAX_BACKOFF_SECS = 30.0


@dataclass(frozen=True)
class FileDigest:
    size_bytes: int
    sha256: str


@dataclass(frozen=True)
class HttpResponse:
    status: int
    body_text: str


@dataclass(frozen=True)
class DaemonHandoffResult:
    size_bytes: int
    sha256: str


class TransferMode(Enum):
    DIRECT = "direct"
    DIRECT_R2 = "direct-r2"
    DAEMON = "daemon"
    REDIRECT_R2 = "redirect-r2"
    STREAM_SPOOL = "stream-spool"
    LOCAL_LAN = "local-lan"
    LEASE_REDIRECT_R2 = "redirect_r2"
    LEASE_STREAM = "stream_lease"
    LEASE_R2_DIRECT = "r2_direct"
    UNKNOWN = "unknown"


def parse_transfer_mode(raw: TransferMode | str) -> TransferMode:
    if isinstance(raw, TransferMode):
        return raw
    for member in TransferMode:
        if member is not TransferMode.UNKNOWN and member.value == raw:
            return member
    return TransferMode.UNKNOWN


# stringly: edge
def _transfer_mode_wire(mode: TransferMode) -> str:
    return mode.value


@dataclass(frozen=True)
class UploadResult:
    size_bytes: int
    sha256: str
    mode: TransferMode = TransferMode.DIRECT


@dataclass(frozen=True)
class DirectR2Part:
    part_number: int
    offset: int
    size: int
    url: str


@dataclass(frozen=True)
class DirectR2Session:
    upload_id: str
    r2_upload_id: str
    parts: tuple[DirectR2Part, ...]


@dataclass(frozen=True)
class DirectR2CompletedPart:
    part_number: int
    etag: str


@dataclass(frozen=True)
class DirectR2InitPayload:
    size_bytes: int
    sha256: str
    content_type: str
    ttl_secs: int | None = None


@dataclass(frozen=True)
class DirectR2CompletePayload:
    upload_id: str
    r2_upload_id: str
    parts: tuple[DirectR2CompletedPart, ...]
    sha256: str
    size_bytes: int


@dataclass(frozen=True)
class DirectR2PartPutResponse:
    status: int
    etag: str | None
    body: str


@dataclass(frozen=True)
class DirectR2PartAttempt:
    completed: DirectR2CompletedPart | None
    error: str | None


class _StreamResponse(Protocol):
    status: int

    def read(self, amt: int | None = None, /) -> bytes: ...

    def close(self) -> None: ...


@dataclass(frozen=True)
class StreamAttempt:
    redirect_url: str | None
    response: _StreamResponse | None


class ChecksumStatus(Enum):
    VERIFIED = "verified"
    UNAVAILABLE_METADATA = "unavailable_metadata"
    MISMATCH = "mismatch"


class ChecksumMetadataSource(Enum):
    LOCAL_LAN_HEADER = "local_lan_header"
    LEASE_RESPONSE = "lease_response"
    ARTIFACT_HEAD = "artifact_head"
    NATIVE_CLI = "native_cli"
    NONE = "none"


class ChecksumUnavailableReason(Enum):
    MISSING_LAN_HEADER = "missing_lan_header"
    ABSENT_LEASE_DIGEST = "absent_lease_digest"
    HEAD_HEADER_MISSING = "head_header_missing"
    HEAD_LOOKUP_FAILED = "head_lookup_failed"
    NATIVE_METADATA_ABSENT = "native_metadata_absent"


class TransferOperation(Enum):
    FETCH_LOCAL_LAN = "fetch_local_lan"
    FETCH_REDIRECT_R2 = "fetch_redirect_r2"
    FETCH_STREAM_SPOOL = "fetch_stream_spool"
    FETCH_NATIVE = "fetch_native"


# stringly: edge
def _checksum_status_wire(status: ChecksumStatus) -> str:
    return status.value


# stringly: edge
def _checksum_metadata_source_wire(source: ChecksumMetadataSource) -> str:
    return source.value


# stringly: edge
def _checksum_unavailable_reason_wire(reason: ChecksumUnavailableReason) -> str:
    return reason.value


# stringly: edge
def _transfer_operation_wire(operation: TransferOperation) -> str:
    return operation.value


@dataclass(frozen=True)
class ChecksumMetadataLookup:
    expected_sha256: str | None
    source: ChecksumMetadataSource
    unavailable_reason: ChecksumUnavailableReason | None = None
    lookup_detail: str | None = None


@dataclass(frozen=True)
class ChecksumVerification:
    status: ChecksumStatus
    operation: TransferOperation
    artifact_key: str
    actual_sha256: str
    expected_sha256: str | None
    metadata_source: ChecksumMetadataSource
    unavailable_reason: ChecksumUnavailableReason | None = None
    lookup_detail: str | None = None
    recovery_hint: str = ""


class ChecksumMismatchError(RuntimeError):
    """Hard failure raised when observed artifact bytes disagree with expected SHA-256."""

    def __init__(self, verification: ChecksumVerification, message: str) -> None:
        super().__init__(message)
        self.verification = verification


_REDACT_URL_RE = re.compile(
    r"(?<!\[redacted-url:)https?://[^\s'\"<>\]]+", re.IGNORECASE
)
_REDACT_AUTH_HEADER_RE = re.compile(
    r"(?i)\b(?:authorization|cookie|set-cookie|x-amz-[a-z0-9-]+)\s*[:=]\s*[^\n,;]+"
)
_REDACT_AUTH_SCHEME_RE = re.compile(r"(?i)\b(bearer|basic|token)\s+[A-Za-z0-9._~+/=-]+")
_REDACT_TOKEN_RE = re.compile(r"\b(?:fo1\.[A-Za-z0-9._-]+|gh[pousr]_[A-Za-z0-9_]+)\b")
_REDACT_SENSITIVE_KV_RE = re.compile(
    r"(?i)\b(?:x-amz-[a-z0-9-]+|signature|sig|credential|access_key|secret|token|lease|auth)=[^\s&'\",;]+"
)


def _redact_url_match(match: re.Match[str]) -> str:
    try:
        parsed = urllib.parse.urlparse(match.group(0))
        host = parsed.hostname or "unknown-host"
        scheme = parsed.scheme.lower() or "http"
    except ValueError:
        return "[redacted-url]"
    return f"[redacted-url:{scheme}://{host}]"


def _sanitize_diagnostic_detail(text: str) -> str:
    """Strip signed URLs, query secrets, headers, and bearer tokens from diagnostics."""
    cleaned = _REDACT_URL_RE.sub(_redact_url_match, text)
    cleaned = _REDACT_AUTH_HEADER_RE.sub("<header-redacted>", cleaned)
    cleaned = _REDACT_AUTH_SCHEME_RE.sub(r"\1 <redacted>", cleaned)
    cleaned = _REDACT_TOKEN_RE.sub("<token-redacted>", cleaned)
    cleaned = _REDACT_SENSITIVE_KV_RE.sub("<redacted>", cleaned)
    return " ".join(cleaned.split())


def _recovery_hint_for_checksum(
    status: ChecksumStatus,
    operation: TransferOperation,
    reason: ChecksumUnavailableReason | None,
) -> str:
    if status is ChecksumStatus.VERIFIED:
        return ""
    if status is ChecksumStatus.MISMATCH:
        if operation is TransferOperation.FETCH_LOCAL_LAN:
            return (
                "discarding local-lan payload and falling back to remote artifact "
                "cache; inspect host forge-artifact daemon cache if mismatches persist"
            )
        return (
            "discard corrupted download and re-run fetch (or re-run producer job "
            "if stored artifact is corrupt)"
        )
    if reason is ChecksumUnavailableReason.MISSING_LAN_HEADER:
        return (
            "verify host forge-artifact daemon returns X-Artifact-Sha256 on "
            "/v1/local/<key>, or re-fetch without --daemon-url to verify against "
            "remote cache metadata"
        )
    if reason is ChecksumUnavailableReason.ABSENT_LEASE_DIGEST:
        return (
            "verify artifact cache lease endpoint includes sha256 metadata and "
            "re-run producer/fetch if checksum verification is required"
        )
    if reason is ChecksumUnavailableReason.HEAD_LOOKUP_FAILED:
        return (
            "check artifact cache metadata service reachability and re-run fetch "
            "if checksum verification is required"
        )
    return (
        "verify artifact metadata endpoint returns X-Artifact-Sha256 and re-run "
        "fetch if checksum verification is required"
    )


def _evaluate_checksum(
    *,
    operation: TransferOperation,
    artifact_key: str,
    actual_sha256: str,
    lookup: ChecksumMetadataLookup,
) -> ChecksumVerification:
    expected = lookup.expected_sha256
    if expected is not None:
        if expected.lower() == actual_sha256.lower():
            return ChecksumVerification(
                status=ChecksumStatus.VERIFIED,
                operation=operation,
                artifact_key=artifact_key,
                actual_sha256=actual_sha256,
                expected_sha256=expected,
                metadata_source=lookup.source,
            )
        return ChecksumVerification(
            status=ChecksumStatus.MISMATCH,
            operation=operation,
            artifact_key=artifact_key,
            actual_sha256=actual_sha256,
            expected_sha256=expected,
            metadata_source=lookup.source,
            recovery_hint=_recovery_hint_for_checksum(
                ChecksumStatus.MISMATCH, operation, None
            ),
        )
    reason = lookup.unavailable_reason
    detail = (
        _sanitize_diagnostic_detail(lookup.lookup_detail)
        if lookup.lookup_detail
        else None
    )
    return ChecksumVerification(
        status=ChecksumStatus.UNAVAILABLE_METADATA,
        operation=operation,
        artifact_key=artifact_key,
        actual_sha256=actual_sha256,
        expected_sha256=None,
        metadata_source=lookup.source,
        unavailable_reason=reason,
        lookup_detail=detail,
        recovery_hint=_recovery_hint_for_checksum(
            ChecksumStatus.UNAVAILABLE_METADATA, operation, reason
        ),
    )


def _format_checksum_telemetry(verification: ChecksumVerification) -> str:
    if verification.status is ChecksumStatus.VERIFIED:
        return "sha256_ok=true"
    status_wire = _checksum_status_wire(verification.status)
    source_wire = _checksum_metadata_source_wire(verification.metadata_source)
    if verification.status is ChecksumStatus.UNAVAILABLE_METADATA:
        parts = [
            f"sha256_status={status_wire}",
            "metadata_available=false",
            f"metadata_source={source_wire}",
        ]
        if verification.unavailable_reason is not None:
            parts.append(
                f"metadata_reason={_checksum_unavailable_reason_wire(verification.unavailable_reason)}"
            )
        return " ".join(parts)
    return f"sha256_status={status_wire} metadata_available=true metadata_source={source_wire}"


def _format_checksum_diagnostic(
    verification: ChecksumVerification, *, prefix: str = ""
) -> str:
    status_wire = _checksum_status_wire(verification.status)
    op_wire = _transfer_operation_wire(verification.operation)
    source_wire = _checksum_metadata_source_wire(verification.metadata_source)
    meta_avail = "false" if verification.expected_sha256 is None else "true"
    fields = [
        f"checksum_status={status_wire}",
        f"operation={op_wire}",
        f"key={verification.artifact_key}",
        f"metadata_available={meta_avail}",
        f"metadata_source={source_wire}",
    ]
    if verification.unavailable_reason is not None:
        fields.append(
            f"reason={_checksum_unavailable_reason_wire(verification.unavailable_reason)}"
        )
    if verification.lookup_detail:
        fields.append(
            f"detail={_sanitize_diagnostic_detail(verification.lookup_detail)}"
        )
    if verification.expected_sha256 is not None:
        fields.append(f"expected_sha256={verification.expected_sha256}")
    fields.append(f"observed_sha256={verification.actual_sha256}")
    if verification.recovery_hint:
        fields.append(f"recovery={verification.recovery_hint}")
    return f"{prefix}{' '.join(fields)}"


@dataclass(frozen=True)
class DownloadResult:
    size_bytes: int
    sha256: str
    mode: TransferMode
    checksum: ChecksumVerification | None = None


@dataclass(frozen=True)
class LocalLanFetchResult:
    size_bytes: int
    sha256: str
    checksum: ChecksumVerification | None = None


@dataclass(frozen=True)
class LeaseResponse:
    mode: TransferMode
    url: str | None
    stream_url: str | None
    sha256: str | None


@dataclass(frozen=True)
class NativeRunResult:
    returncode: int
    stdout: str
    elapsed_ms: int


@dataclass(frozen=True)
class NativeTelemetry:
    mode: TransferMode
    size_bytes: int
    checksum_status: ChecksumStatus = ChecksumStatus.VERIFIED
    unavailable_reason: ChecksumUnavailableReason | None = None


@dataclass(frozen=True)
class PurgePrefixResult:
    deleted: int
    bytes_reclaimed: int


def _default_daemon_url() -> str | None:
    return (
        _env.get(EnvKey.FORGE_ARTIFACT_UPLOADER_URL)
        or _env.get(EnvKey.FORGE_ARTIFACT_DAEMON_URL)
        or None
    )


def _default_use_oidc() -> bool:
    return _env.flag(EnvKey.FORGE_ARTIFACT_USE_OIDC)


def _oidc_env_available() -> bool:
    return bool(
        _optional_str(_env.get(EnvKey.ACTIONS_ID_TOKEN_REQUEST_URL))
        and _optional_str(_env.get(EnvKey.ACTIONS_ID_TOKEN_REQUEST_TOKEN))
    )


def sha256_file(path: Path) -> FileDigest:
    h = hashlib.sha256()
    total = 0
    with path.open("rb") as f:
        while True:
            chunk = f.read(CHUNK_SIZE)
            if not chunk:
                break
            h.update(chunk)
            total += len(chunk)
    return FileDigest(size_bytes=total, sha256=h.hexdigest())


def pack_tar(base_dir: Path | None, paths: list[Path], out_tar: Path) -> None:
    with tarfile.open(out_tar, "w") as tf:
        for p in paths:
            abs_p = p if p.is_absolute() else ((base_dir / p) if base_dir else p)
            if not abs_p.exists():
                raise FileNotFoundError(f"artifact path does not exist: {abs_p}")
            if base_dir is not None:
                try:
                    arcname = abs_p.relative_to(base_dir).as_posix()
                except ValueError:
                    arcname = abs_p.name
            else:
                arcname = abs_p.name
            tf.add(abs_p, arcname=arcname, recursive=True)


def safe_extract_tar(tar_path: Path, dest_dir: Path) -> None:
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest_resolved = dest_dir.resolve()
    with tarfile.open(tar_path, "r") as tf:
        for member in tf.getmembers():
            target = (dest_dir / member.name).resolve()
            if (
                not str(target).startswith(str(dest_resolved) + os.sep)
                and target != dest_resolved
            ):
                raise ValueError(f"refusing path traversal tar entry: {member.name}")
        if sys.version_info >= (3, 12):
            tf.extractall(dest_dir, filter="tar")
        else:
            tf.extractall(dest_dir)


class _UrlScheme(Enum):
    HTTPS = "https"
    OTHER = "other"


class _DirectR2Mode(Enum):
    DIRECT_R2 = "direct_r2"
    OTHER = "other"


# stringly: edge
def _parse_url_scheme(raw: str) -> _UrlScheme:
    return _UrlScheme.HTTPS if raw == "https" else _UrlScheme.OTHER


# stringly: edge
def _parse_direct_r2_mode(raw: str | None) -> _DirectR2Mode:
    return _DirectR2Mode.DIRECT_R2 if raw == "direct_r2" else _DirectR2Mode.OTHER


def _open_http_conn(
    parsed: urllib.parse.ParseResult, timeout: float
) -> http.client.HTTPConnection:
    host = parsed.hostname or "127.0.0.1"
    if _parse_url_scheme(parsed.scheme) is _UrlScheme.HTTPS:
        port = parsed.port or 443
        return http.client.HTTPSConnection(
            host, port, timeout=timeout, context=ssl.create_default_context()
        )
    port = parsed.port or 80
    return http.client.HTTPConnection(host, port, timeout=timeout)


def _http_json_request(
    method: str,
    url: str,
    token: str | None = None,
    payload_json: str | None = None,
    timeout: float = 30.0,
) -> HttpResponse:
    data = payload_json.encode("utf-8") if payload_json is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", "replace")
            return HttpResponse(status=resp.status, body_text=raw)
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", "replace")
        return HttpResponse(status=e.code, body_text=raw)
    except (OSError, http.client.HTTPException) as e:
        _log_network_failure(method, urllib.parse.urlsplit(url).hostname, e)
        raise


def _log_network_failure(operation: str, host: str | None, error: Exception) -> None:
    """Name the kind of failure. The message may hold a signed URL, so leave it out.

    This script keeps its own transport: it streams bulk data and speaks the
    LAN daemon's protocol, with resume and retry rules of its own (soldr#6006).
    """
    print(
        f"forge-artifact: network failure: operation={operation} host={host} "
        f"kind={classify_failure(error)} ({type(error).__name__})",
        file=sys.stderr,
    )


def _optional_str(value: object) -> str | None:
    return value if isinstance(value, str) and value else None


def _optional_int(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def _first_int(mapping: object, *keys: str) -> int:
    if not isinstance(mapping, dict):
        return 0
    mapping_dict = cast(JsonDict, mapping)
    for key in keys:
        val = _optional_int(mapping_dict.get(key))
        if val is not None:
            return val
    return 0


def _extract_json_str_field(body_text: str, field: str, context: str) -> str:
    try:
        parsed: object = json.loads(body_text) if body_text.strip() else {}
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"{context} returned invalid JSON") from exc
    if not isinstance(parsed, dict):
        raise RuntimeError(f"{context} returned non-object JSON")
    value = _optional_str(cast(JsonDict, parsed).get(field))
    if value is None:
        raise RuntimeError(f"{context} missing '{field}'")
    return value


def _build_oidc_request_url(base_req_url: str, audience: str) -> str:
    if base_req_url.endswith(("?", "&")):
        sep = ""
    elif "?" in base_req_url:
        sep = "&"
    else:
        sep = "?"
    query = urllib.parse.urlencode({"audience": audience})
    return f"{base_req_url}{sep}{query}"


def exchange_github_oidc_token(
    cache_url: str,
    audience: str | None = None,
    timeout_s: float = OIDC_TIMEOUT_SECS,
) -> str:
    """Exchange a GitHub Actions OIDC JWT for a run-scoped `fo1.*` bearer token."""
    req_url = _optional_str(_env.get(EnvKey.ACTIONS_ID_TOKEN_REQUEST_URL))
    req_token = _optional_str(_env.get(EnvKey.ACTIONS_ID_TOKEN_REQUEST_TOKEN))
    if not req_url or not req_token:
        raise RuntimeError(
            "GitHub Actions OIDC environment variables "
            "ACTIONS_ID_TOKEN_REQUEST_URL and ACTIONS_ID_TOKEN_REQUEST_TOKEN "
            "are required"
        )
    base = cache_url.rstrip("/")
    resolved_audience = audience if audience else base
    oidc_url = _build_oidc_request_url(req_url, resolved_audience)
    try:
        oidc_resp = _http_json_request(
            "GET", oidc_url, token=req_token, timeout=timeout_s
        )
    except urllib.error.URLError as exc:
        raise RuntimeError(f"GitHub OIDC token request failed: {exc.reason}") from exc
    if not (200 <= oidc_resp.status < 300):
        raise RuntimeError(f"GitHub OIDC token request failed: HTTP {oidc_resp.status}")
    jwt = _extract_json_str_field(oidc_resp.body_text, "value", "GitHub OIDC response")

    exchange_url = f"{base}/v1/auth/oidc"
    try:
        exchange_resp = _http_json_request(
            "POST",
            exchange_url,
            payload_json=json.dumps({"token": jwt}),
            timeout=timeout_s,
        )
    except urllib.error.URLError as exc:
        raise RuntimeError(f"OIDC token exchange failed: {exc.reason}") from exc
    if not (200 <= exchange_resp.status < 300):
        raise RuntimeError(f"OIDC token exchange failed: HTTP {exchange_resp.status}")
    return _extract_json_str_field(
        exchange_resp.body_text, "token", "OIDC exchange response"
    )


class _HandoffArgs(NamedTuple):
    key: str
    paths: list[str]
    base_dir: str | None
    daemon_url: str | None
    cache_url: str
    token: str | None
    oidc: bool
    ttl_secs: int | None
    priority: str
    compress: str
    force_python: bool


class _FetchArgs(NamedTuple):
    key: str
    out: str
    extract: bool
    daemon_url: str | None
    cache_url: str
    token: str | None
    oidc: bool
    wait_secs: int
    force_python: bool
    prior_attempts: bool


class _PurgeArgs(NamedTuple):
    cache_url: str
    prefix: str
    token: str | None
    oidc: bool
    best_effort: bool


def parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _HandoffArgs | _FetchArgs | _PurgeArgs:
    raw = parser.parse_args(argv)
    if raw.cmd == "handoff":
        return _HandoffArgs(
            key=raw.key,
            paths=raw.paths,
            base_dir=raw.base_dir,
            daemon_url=raw.daemon_url,
            cache_url=raw.cache_url,
            token=raw.token,
            oidc=raw.oidc,
            ttl_secs=raw.ttl_secs,
            priority=raw.priority,
            compress=raw.compress,
            force_python=raw.force_python,
        )
    if raw.cmd == "fetch":
        return _FetchArgs(
            key=raw.key,
            out=raw.out,
            extract=raw.extract,
            daemon_url=raw.daemon_url,
            cache_url=raw.cache_url,
            token=raw.token,
            oidc=raw.oidc,
            wait_secs=raw.wait_secs,
            force_python=raw.force_python,
            prior_attempts=raw.prior_attempts,
        )
    if raw.cmd == "purge-prefix":
        return _PurgeArgs(
            cache_url=raw.cache_url,
            prefix=raw.prefix,
            token=raw.token,
            oidc=raw.oidc,
            best_effort=raw.best_effort,
        )
    return parser.error("unknown subcommand")


def _resolve_auth_token(
    args: _HandoffArgs | _FetchArgs | _PurgeArgs,
    *,
    exchange: Callable[[str], str] = exchange_github_oidc_token,
) -> str | None:
    static_token = _optional_str(args.token)
    use_oidc = args.oidc or _default_use_oidc()
    should_try_oidc = _oidc_env_available() and (use_oidc or not static_token)
    if not should_try_oidc:
        return static_token
    try:
        return exchange(args.cache_url)
    except Exception as exc:
        if static_token:
            safe_exc = _sanitize_diagnostic_detail(str(exc))
            print(
                f"forge-artifact: OIDC token exchange failed ({safe_exc}); "
                "falling back to static token",
                file=sys.stderr,
            )
            return static_token
        raise


def _stream_put_file(
    url: str,
    tar_path: Path,
    headers: dict[str, str],
    timeout: float,
) -> HttpResponse:
    parsed = urllib.parse.urlparse(url)
    conn = _open_http_conn(parsed, timeout=timeout)
    path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
    try:
        conn.putrequest("PUT", path)
        for k, v in headers.items():
            conn.putheader(k, v)
        conn.endheaders()
        with tar_path.open("rb") as f:
            while True:
                chunk = f.read(CHUNK_SIZE)
                if not chunk:
                    break
                conn.send(chunk)
        resp = conn.getresponse()
        body = resp.read().decode("utf-8", "replace")
        return HttpResponse(status=resp.status, body_text=body)
    finally:
        conn.close()


def _parse_direct_r2_part(item: object, file_size: int) -> DirectR2Part:
    if not isinstance(item, dict):
        raise RuntimeError("direct-r2/init part entry must be a JSON object")
    item_map = cast(JsonDict, item)
    part_number = _optional_int(item_map.get("part_number"))
    offset = _optional_int(item_map.get("offset"))
    size = _optional_int(item_map.get("size"))
    url = _optional_str(item_map.get("url"))
    if (
        part_number is None
        or part_number < 1
        or offset is None
        or offset < 0
        or size is None
        or size <= 0
        or offset + size > file_size
        or url is None
    ):
        raise RuntimeError(f"invalid direct-r2 part descriptor: {item!r}")
    return DirectR2Part(part_number=part_number, offset=offset, size=size, url=url)


def _init_direct_r2_session(
    base: str,
    token: str | None,
    key: str,
    file_digest: FileDigest,
    ttl_secs: int | None,
) -> DirectR2Session | None:
    init_req = DirectR2InitPayload(
        size_bytes=file_digest.size_bytes,
        sha256=file_digest.sha256,
        content_type="application/octet-stream",
        ttl_secs=ttl_secs,
    )
    init_body = {k: v for k, v in asdict(init_req).items() if v is not None}
    resp = _http_json_request(
        "POST",
        f"{base}/v1/direct-r2/init/{key.lstrip('/')}",
        token=token,
        payload_json=json.dumps(init_body),
        timeout=30.0,
    )
    if resp.status in (404, 405, 501):
        return None
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"direct-r2/init HTTP {resp.status}: {resp.body_text}")
    parsed: object = json.loads(resp.body_text) if resp.body_text.strip() else {}
    if not isinstance(parsed, dict):
        raise RuntimeError(f"invalid direct-r2/init JSON: {resp.body_text}")
    parsed_map = cast(JsonDict, parsed)
    mode = _optional_str(parsed_map.get("mode"))
    if _parse_direct_r2_mode(mode) is not _DirectR2Mode.DIRECT_R2:
        return None
    upload_id = _optional_str(parsed_map.get("upload_id"))
    r2_upload_id = _optional_str(parsed_map.get("r2_upload_id"))
    raw_parts: object = parsed_map.get("parts")
    if (
        not upload_id
        or not r2_upload_id
        or not isinstance(raw_parts, list)
        or not raw_parts
    ):
        raise RuntimeError(f"invalid direct-r2/init response: {resp.body_text}")
    parts = tuple(
        _parse_direct_r2_part(item, file_digest.size_bytes)
        for item in cast(list[object], raw_parts)
    )
    return DirectR2Session(
        upload_id=upload_id,
        r2_upload_id=r2_upload_id,
        parts=parts,
    )


def _put_direct_r2_part_once(
    tar_path: Path, part: DirectR2Part
) -> DirectR2PartPutResponse:
    parsed = urllib.parse.urlparse(part.url)
    conn = _open_http_conn(parsed, timeout=300.0)
    path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
    try:
        # CRITICAL: zero Authorization header on presigned R2 URLs!
        conn.putrequest("PUT", path)
        conn.putheader("Content-Length", str(part.size))
        conn.endheaders()
        with tar_path.open("rb") as f:
            f.seek(part.offset)
            remaining = part.size
            while remaining > 0:
                chunk = f.read(min(CHUNK_SIZE, remaining))
                if not chunk:
                    raise RuntimeError(
                        f"short read on direct-r2 part {part.part_number}"
                    )
                conn.send(chunk)
                remaining -= len(chunk)
        resp = conn.getresponse()
        body = resp.read().decode("utf-8", "replace")
        raw_etag = resp.getheader("ETag")
        etag = (
            raw_etag.strip() if isinstance(raw_etag, str) and raw_etag.strip() else None
        )
        return DirectR2PartPutResponse(status=resp.status, etag=etag, body=body)
    finally:
        conn.close()


def _attempt_direct_r2_part_put(
    tar_path: Path, part: DirectR2Part
) -> DirectR2PartAttempt:
    try:
        put_resp = _put_direct_r2_part_once(tar_path, part)
    except (OSError, http.client.HTTPException) as exc:
        _log_network_failure("part-put", "r2", exc)
        return DirectR2PartAttempt(completed=None, error=f"network error: {exc}")
    if 200 <= put_resp.status < 300:
        if put_resp.etag:
            return DirectR2PartAttempt(
                completed=DirectR2CompletedPart(
                    part_number=part.part_number, etag=put_resp.etag
                ),
                error=None,
            )
        return DirectR2PartAttempt(completed=None, error="missing ETag header")
    if put_resp.status in (400, 403, 404, 413):
        raise RuntimeError(
            f"direct-r2 part {part.part_number} HTTP {put_resp.status}: {put_resp.body}"
        )
    return DirectR2PartAttempt(
        completed=None, error=f"HTTP {put_resp.status}: {put_resp.body}"
    )


def _upload_direct_r2_part(
    tar_path: Path,
    part: DirectR2Part,
    *,
    max_retries: int | None = None,
    initial_backoff: float | None = None,
) -> DirectR2CompletedPart:
    retries = DIRECT_R2.max_part_retries if max_retries is None else max_retries
    backoff = (
        DIRECT_R2_INITIAL_BACKOFF_SECS if initial_backoff is None else initial_backoff
    )
    last_err = "unknown error"
    for attempt in range(retries + 1):
        res = _attempt_direct_r2_part_put(tar_path, part)
        if res.completed is not None:
            return res.completed
        last_err = res.error or last_err
        if attempt < retries:
            time.sleep(backoff)
            backoff = min(backoff * 2.0, DIRECT_R2_MAX_BACKOFF_SECS)
    raise RuntimeError(
        f"direct-r2 part {part.part_number} failed after {retries} retries: {last_err}"
    )


def _upload_direct_r2_parts_concurrent(
    tar_path: Path,
    parts: tuple[DirectR2Part, ...],
    *,
    max_workers: int | None = None,
    initial_backoff: float | None = None,
) -> list[DirectR2CompletedPart]:
    workers = DIRECT_R2.max_workers if max_workers is None else max_workers
    worker_count = max(1, min(workers, len(parts)))
    completed: list[DirectR2CompletedPart] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=worker_count) as pool:
        futures = [
            pool.submit(
                _upload_direct_r2_part, tar_path, part, initial_backoff=initial_backoff
            )
            for part in parts
        ]
        try:
            for fut in concurrent.futures.as_completed(futures):
                completed.append(fut.result())
        except Exception:
            for fut in futures:
                fut.cancel()
            raise
    completed.sort(key=lambda p: p.part_number)
    return completed


def _complete_direct_r2_upload(
    base: str,
    token: str | None,
    key: str,
    session: DirectR2Session,
    completed_parts: list[DirectR2CompletedPart],
    file_digest: FileDigest,
) -> UploadResult:
    complete_req = DirectR2CompletePayload(
        upload_id=session.upload_id,
        r2_upload_id=session.r2_upload_id,
        parts=tuple(completed_parts),
        sha256=file_digest.sha256,
        size_bytes=file_digest.size_bytes,
    )
    resp = _http_json_request(
        "POST",
        f"{base}/v1/direct-r2/complete/{key.lstrip('/')}",
        token=token,
        payload_json=json.dumps(asdict(complete_req)),
        timeout=300.0,
    )
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"direct-r2/complete HTTP {resp.status}: {resp.body_text}")
    parsed_body: object = json.loads(resp.body_text) if resp.body_text.strip() else {}
    if isinstance(parsed_body, dict):
        remote_sha = _optional_str(cast(JsonDict, parsed_body).get("sha256"))
        if remote_sha and remote_sha.lower() != file_digest.sha256.lower():
            raise RuntimeError(
                f"upload SHA-256 mismatch: expected {file_digest.sha256}, "
                f"server reported {remote_sha}"
            )
    return UploadResult(
        size_bytes=file_digest.size_bytes,
        sha256=file_digest.sha256,
        mode=TransferMode.DIRECT_R2,
    )


def _try_upload_direct_r2(
    base: str,
    token: str | None,
    key: str,
    tar_path: Path,
    ttl_secs: int | None,
    file_digest: FileDigest,
    *,
    min_bytes: int | None = None,
    initial_backoff: float | None = None,
) -> UploadResult | None:
    threshold = DIRECT_R2.min_bytes if min_bytes is None else min_bytes
    if threshold <= 0 or file_digest.size_bytes < threshold:
        return None
    session = _init_direct_r2_session(base, token, key, file_digest, ttl_secs)
    if session is None:
        return None
    completed_parts = _upload_direct_r2_parts_concurrent(
        tar_path, session.parts, initial_backoff=initial_backoff
    )
    return _complete_direct_r2_upload(
        base, token, key, session, completed_parts, file_digest
    )


def upload_direct_streaming(
    cache_url: str,
    token: str | None,
    key: str,
    tar_path: Path,
    ttl_secs: int | None,
    digest: FileDigest | None = None,
    *,
    direct_r2_min_bytes: int | None = None,
    direct_r2_initial_backoff: float | None = None,
) -> UploadResult:
    file_digest = digest if digest is not None else sha256_file(tar_path)
    base = cache_url.rstrip("/")
    direct_r2_res = _try_upload_direct_r2(
        base,
        token,
        key,
        tar_path,
        ttl_secs,
        file_digest,
        min_bytes=direct_r2_min_bytes,
        initial_backoff=direct_r2_initial_backoff,
    )
    if direct_r2_res is not None:
        return direct_r2_res

    headers = {
        "Content-Type": "application/octet-stream",
        "Content-Length": str(file_digest.size_bytes),
        "X-Artifact-Sha256": file_digest.sha256,
        "X-Artifact-Size": str(file_digest.size_bytes),
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if ttl_secs is not None:
        headers["X-Artifact-Ttl-Secs"] = str(ttl_secs)

    resp = _stream_put_file(
        f"{base}/v1/upload/{key.lstrip('/')}",
        tar_path,
        headers=headers,
        timeout=600.0,
    )
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"direct upload HTTP {resp.status}: {resp.body_text}")
    parsed_body: object = json.loads(resp.body_text) if resp.body_text.strip() else {}
    if isinstance(parsed_body, dict):
        remote_sha = _optional_str(cast(JsonDict, parsed_body).get("sha256"))
        if remote_sha and remote_sha.lower() != file_digest.sha256.lower():
            raise RuntimeError(
                f"upload SHA-256 mismatch: expected {file_digest.sha256}, "
                f"server reported {remote_sha}"
            )
    return UploadResult(
        size_bytes=file_digest.size_bytes,
        sha256=file_digest.sha256,
        mode=TransferMode.DIRECT,
    )


def _normalize_native_path(base_dir: Path, raw_path: str) -> str:
    """Strip `base_dir` prefix for native `forge-artifact` (which joins `base_dir.join(p)`)."""
    candidate = Path(raw_path)
    try:
        return candidate.relative_to(base_dir).as_posix()
    except ValueError:
        pass
    resolved_base = base_dir.resolve()
    resolved_candidate = (
        candidate.resolve()
        if candidate.is_absolute()
        else (Path.cwd() / candidate).resolve()
    )
    if resolved_candidate.exists():
        try:
            return resolved_candidate.relative_to(resolved_base).as_posix()
        except ValueError:
            pass
    return raw_path


class SupportsFlag(Protocol):
    """`_native_subcommand_supports_flag`: does ``<native> <subcmd> --help`` list ``flag``."""

    def __call__(self, native: str, subcmd: str, flag: str, /) -> bool: ...


class WhichFn(Protocol):
    """`shutil.which`: the path of a command on PATH, or None."""

    def __call__(self, cmd: str, /) -> str | None: ...


class HeadOpen(Protocol):
    """`urllib.request.urlopen` as the HEAD checksum lookup calls it."""

    def __call__(
        self, req: urllib.request.Request, /, *, timeout: float
    ) -> http.client.HTTPResponse: ...


def _native_subcommand_supports_flag(native: str, subcmd: str, flag: str) -> bool:
    """Return True if ``<native> <subcmd> --help`` advertises ``flag``.

    Uses a temporary file rather than a subprocess pipe (PY-003) and fails
    closed (False) when the binary is absent or older (v0.3.0 vs v0.4.0+).
    """
    try:
        with tempfile.TemporaryFile(mode="w+b") as out_file:
            proc = subprocess.run(
                [native, subcmd, "--help"],
                stdout=out_file,
                stderr=subprocess.STDOUT,
                check=False,
                timeout=5.0,
            )
            out_file.seek(0)
            help_text = out_file.read().decode("utf-8", "replace")
    except (OSError, subprocess.TimeoutExpired):
        return False
    return proc.returncode == 0 and flag in help_text


def _maybe_append_native_flag(
    cmd: list[str],
    native: str,
    subcmd: str,
    flag: str,
    value: str,
    supported: bool | None = None,
    supports_flag: SupportsFlag = _native_subcommand_supports_flag,
) -> None:
    can_forward = (
        supported if supported is not None else supports_flag(native, subcmd, flag)
    )
    if can_forward:
        cmd += [flag, value]


def _build_native_handoff_cmd(
    native: str,
    args: _HandoffArgs,
    *,
    supports_priority: bool | None = None,
    supports_compress: bool | None = None,
    token: str | None = None,
    supports_flag: SupportsFlag = _native_subcommand_supports_flag,
) -> list[str]:
    cmd = [native, "handoff", "--key", args.key, "--cache-url", args.cache_url]
    base_dir = Path(args.base_dir) if args.base_dir else None
    if base_dir is not None:
        cmd += ["--base-dir", str(args.base_dir)]
    for p in args.paths:
        raw_p = str(p)
        norm_p = (
            _normalize_native_path(base_dir, raw_p) if base_dir is not None else raw_p
        )
        cmd += ["--path", norm_p]
    if args.daemon_url:
        cmd += ["--daemon-url", args.daemon_url]
    resolved_token = token if token is not None else _optional_str(args.token)
    if resolved_token:
        cmd += ["--token", resolved_token, "--fallback-direct"]
    if args.ttl_secs is not None:
        cmd += ["--ttl-secs", str(args.ttl_secs)]
    priority = _optional_str(args.priority) or DEFAULT_PRIORITY
    _maybe_append_native_flag(
        cmd,
        native,
        "handoff",
        "--priority",
        priority,
        supported=supports_priority,
        supports_flag=supports_flag,
    )
    compress = _optional_str(args.compress) or DEFAULT_COMPRESS
    _maybe_append_native_flag(
        cmd,
        native,
        "handoff",
        "--compress",
        compress,
        supported=supports_compress,
        supports_flag=supports_flag,
    )
    return cmd


def _run_native_cmd(cmd: list[str]) -> NativeRunResult:
    start = time.monotonic()
    with tempfile.TemporaryFile(mode="w+b") as stdout_file:
        proc = subprocess.run(cmd, stdout=stdout_file, check=False)
        elapsed_ms = int((time.monotonic() - start) * 1000)
        stdout_file.seek(0)
        raw_stdout = stdout_file.read().decode("utf-8", "replace")
    if raw_stdout:
        sys.stdout.write(raw_stdout)
        if not raw_stdout.endswith("\n"):
            sys.stdout.write("\n")
        sys.stdout.flush()
    return NativeRunResult(
        returncode=proc.returncode,
        stdout=raw_stdout,
        elapsed_ms=elapsed_ms,
    )


NativeRunner = Callable[[list[str]], NativeRunResult]


def _parse_last_json_object(stdout: str) -> object:
    text = stdout.strip()
    if not text:
        return None
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        pass
    for idx in (text.rfind("\n{"), text.find("{")):
        if idx >= 0:
            candidate = text[idx:].lstrip()
            try:
                return json.loads(candidate)
            except json.JSONDecodeError:
                continue
    return None


# stringly: edge
def _normalize_handoff_mode(
    via: str | None, raw_mode: str | None, default_mode: TransferMode | str
) -> TransferMode:
    if via in ("direct_r2", "direct-r2") or raw_mode in ("direct_r2", "direct-r2"):
        return TransferMode.DIRECT_R2
    if via == "daemon":
        return TransferMode.DAEMON
    if via in ("direct_upload", "direct"):
        return TransferMode.DIRECT
    return parse_transfer_mode(default_mode)


def _parse_native_handoff_telemetry(
    stdout: str, default_mode: TransferMode | str
) -> NativeTelemetry:
    fallback = parse_transfer_mode(default_mode)
    parsed = _parse_last_json_object(stdout)
    if isinstance(parsed, dict):
        parsed_map = cast(JsonDict, parsed)
        via = _optional_str(parsed_map.get("via"))
        raw_mode = _optional_str(parsed_map.get("mode"))
        mode = _normalize_handoff_mode(via, raw_mode, fallback)
        size_bytes = _optional_int(parsed_map.get("size_bytes")) or 0
        return NativeTelemetry(mode=mode, size_bytes=size_bytes)
    return NativeTelemetry(mode=fallback, size_bytes=0)


# stringly: edge
def _parse_native_fetch_telemetry(stdout: str) -> NativeTelemetry:
    parsed = _parse_last_json_object(stdout)
    if isinstance(parsed, dict):
        parsed_map = cast(JsonDict, parsed)
        raw_mode = _optional_str(parsed_map.get("mode"))
        if raw_mode in ("r2_direct", "redirect_r2", "redirect-r2"):
            mode = TransferMode.REDIRECT_R2
        elif raw_mode in ("stream_lease", "stream_spool", "stream-spool"):
            mode = TransferMode.STREAM_SPOOL
        elif raw_mode in ("local_lan", "local-lan"):
            mode = TransferMode.LOCAL_LAN
        else:
            mode = (
                parse_transfer_mode(raw_mode) if raw_mode else TransferMode.REDIRECT_R2
            )
        size_bytes = _optional_int(parsed_map.get("size_bytes")) or 0
        raw_status = _optional_str(parsed_map.get("sha256_status"))
        sha256_ok_raw: object = parsed_map.get("sha256_ok")
        has_sha = _optional_str(parsed_map.get("sha256")) is not None
        if (
            raw_status == "unavailable_metadata"
            or sha256_ok_raw is False
            or not has_sha
        ):
            return NativeTelemetry(
                mode=mode,
                size_bytes=size_bytes,
                checksum_status=ChecksumStatus.UNAVAILABLE_METADATA,
                unavailable_reason=ChecksumUnavailableReason.NATIVE_METADATA_ABSENT,
            )
        return NativeTelemetry(
            mode=mode,
            size_bytes=size_bytes,
            checksum_status=ChecksumStatus.VERIFIED,
        )
    return NativeTelemetry(
        mode=TransferMode.REDIRECT_R2,
        size_bytes=0,
        checksum_status=ChecksumStatus.UNAVAILABLE_METADATA,
        unavailable_reason=ChecksumUnavailableReason.NATIVE_METADATA_ABSENT,
    )


def _run_native_handoff(
    native: str,
    args: _HandoffArgs,
    *,
    token: str | None = None,
    run_native: NativeRunner = _run_native_cmd,
    supports_flag: SupportsFlag = _native_subcommand_supports_flag,
) -> int:
    cmd = _build_native_handoff_cmd(
        native, args, token=token, supports_flag=supports_flag
    )
    res = run_native(cmd)
    if res.returncode == 0:
        default_mode = TransferMode.DAEMON if args.daemon_url else TransferMode.DIRECT
        telem = _parse_native_handoff_telemetry(res.stdout, default_mode)
        print(
            f"[forge-artifact] action=handoff mode={_transfer_mode_wire(telem.mode)} "
            f"key={args.key} handoff_ms={res.elapsed_ms} "
            f"bytes={telem.size_bytes} sha256_ok=true"
        )
    return res.returncode


def _try_daemon_handoff(
    daemon_url: str,
    key: str,
    tmp_tar: Path,
    ttl_secs: int | None,
    digest: FileDigest,
    priority: str = DEFAULT_PRIORITY,
    *,
    put: Callable[..., HttpResponse] = _stream_put_file,
) -> DaemonHandoffResult | None:
    handoff_url = f"{daemon_url.rstrip('/')}/v1/handoff/{key.lstrip('/')}"
    headers = {
        "Content-Type": "application/x-tar",
        "Content-Length": str(digest.size_bytes),
        "X-Artifact-Sha256": digest.sha256,
        "X-Artifact-Priority": priority,
    }
    if ttl_secs is not None:
        headers["X-Artifact-Ttl-Secs"] = str(ttl_secs)

    try:
        resp = put(
            handoff_url,
            tmp_tar,
            headers=headers,
            timeout=120.0,
        )
        if resp.status in (200, 202):
            size_bytes = digest.size_bytes
            if resp.body_text.strip():
                try:
                    parsed: object = json.loads(resp.body_text)
                except json.JSONDecodeError:
                    parsed = None
                if isinstance(parsed, dict):
                    parsed_map = cast(JsonDict, parsed)
                    reported_size = _optional_int(parsed_map.get("size_bytes"))
                    if reported_size is not None:
                        size_bytes = reported_size
                    remote_sha = _optional_str(parsed_map.get("sha256"))
                    if remote_sha and remote_sha.lower() != digest.sha256.lower():
                        raise RuntimeError(
                            f"daemon SHA-256 mismatch: expected {digest.sha256}, "
                            f"daemon reported {remote_sha}"
                        )
            return DaemonHandoffResult(size_bytes=size_bytes, sha256=digest.sha256)
        safe_body = _sanitize_diagnostic_detail(resp.body_text)
        print(
            f"forge-artifact: daemon returned HTTP {resp.status}: {safe_body}",
            file=sys.stderr,
        )
    except Exception as exc:
        safe_exc = _sanitize_diagnostic_detail(str(exc))
        print(
            f"forge-artifact: daemon handoff failed ({safe_exc}); "
            "falling back to direct upload",
            file=sys.stderr,
        )
    return None


class _HandoffAck(TypedDict):
    job_id: str
    key: str
    size_bytes: int
    sha256: str


# pyrighter: edge
def queue_local_archive(key: str, path: Path, digest: FileDigest) -> bool:
    """Queue already-compressed bytes without any direct WAN upload.

    A missing daemon selects GitHub. Once a daemon accepts the job, its
    persisted queue owns registration retries, including registered=false.
    """
    daemon = _default_daemon_url()
    if not daemon:
        return False
    try:
        response = _stream_put_file(
            f"{daemon.rstrip('/')}/v1/handoff/{key}",
            path,
            headers={
                "Content-Length": str(digest.size_bytes),
                "Content-Type": "application/zstd",
                "X-Artifact-Sha256": digest.sha256,
                "X-Artifact-Priority": "high",
                "X-Artifact-Ttl-Secs": "604800",
            },
            timeout=120.0,
        )
    except ConnectionRefusedError:
        return False
    if response.status != 202:
        raise RuntimeError(f"bootstrap handoff failed HTTP {response.status}")
    data: _HandoffAck = json.loads(response.body_text)
    if (
        not data.get("job_id")
        or data.get("key") != key
        or data.get("size_bytes") != digest.size_bytes
        or data.get("sha256") != digest.sha256
    ):
        raise RuntimeError("invalid bootstrap handoff acknowledgement")
    return True


@dataclass(frozen=True)
class NativeProbes:
    """Host lookups the native `forge-artifact` path makes; tests pass typed fakes.

    The defaults are the real calls: PATH lookup, the `--help` flag probe and
    the urlopen used for the HEAD checksum lookup.
    """

    which: WhichFn = shutil.which
    supports_flag: SupportsFlag = _native_subcommand_supports_flag
    head_open: HeadOpen = urllib.request.urlopen


def cmd_handoff(
    args: _HandoffArgs,
    *,
    run_native: NativeRunner = _run_native_cmd,
    direct_r2_min_bytes: int | None = None,
    direct_r2_initial_backoff: float | None = None,
    probes: NativeProbes | None = None,
) -> int:
    probes = NativeProbes() if probes is None else probes
    token = _resolve_auth_token(args)
    native = probes.which("forge-artifact")
    if native and not args.force_python:
        return _run_native_handoff(
            native,
            args,
            token=token,
            run_native=run_native,
            supports_flag=probes.supports_flag,
        )

    start = time.monotonic()
    with tempfile.NamedTemporaryFile(
        prefix="forge-artifact-", suffix=".tar", delete=False
    ) as tf:
        tmp_tar = Path(tf.name)
    try:
        pack_tar(
            Path(args.base_dir) if args.base_dir else None,
            [Path(p) for p in args.paths],
            tmp_tar,
        )
        digest = sha256_file(tmp_tar)
        if args.daemon_url:
            priority = _optional_str(args.priority) or DEFAULT_PRIORITY
            daemon_res = _try_daemon_handoff(
                args.daemon_url,
                args.key,
                tmp_tar,
                args.ttl_secs,
                digest,
                priority=priority,
            )
            if daemon_res is not None:
                elapsed_ms = int((time.monotonic() - start) * 1000)
                print(
                    f"[forge-artifact] action=handoff mode=daemon "
                    f"key={args.key} handoff_ms={elapsed_ms} "
                    f"bytes={daemon_res.size_bytes} sha256_ok=true"
                )
                return 0
        upload_res = upload_direct_streaming(
            args.cache_url,
            token,
            args.key,
            tmp_tar,
            args.ttl_secs,
            digest=digest,
            direct_r2_min_bytes=direct_r2_min_bytes,
            direct_r2_initial_backoff=direct_r2_initial_backoff,
        )
        elapsed_ms = int((time.monotonic() - start) * 1000)
        print(
            f"[forge-artifact] action=handoff mode={_transfer_mode_wire(upload_res.mode)} "
            f"key={args.key} handoff_ms={elapsed_ms} "
            f"bytes={upload_res.size_bytes} sha256_ok=true"
        )
        return 0
    finally:
        tmp_tar.unlink(missing_ok=True)


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
        return None


def _open_stream_once(
    opener: urllib.request.OpenerDirector,
    url: str,
    token: str | None,
    offset: int,
) -> StreamAttempt:
    headers: dict[str, str] = {}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if offset > 0:
        headers["Range"] = f"bytes={offset}-"
    req = urllib.request.Request(url, headers=headers)
    try:
        return StreamAttempt(
            redirect_url=None, response=opener.open(req, timeout=300.0)
        )
    except urllib.error.HTTPError as e:
        if e.code in (302, 307) and e.headers.get("Location"):
            return StreamAttempt(redirect_url=e.headers["Location"], response=None)
        detail = e.read().decode("utf-8", "replace")
        raise RuntimeError(f"stream download HTTP {e.code}: {detail}") from e


_OpenStreamOnce = Callable[
    [urllib.request.OpenerDirector, str, str | None, int], StreamAttempt
]


def _stream_download(
    url: str,
    dest_file: Path,
    token: str | None,
    max_retries: int = 5,
    *,
    open_once: _OpenStreamOnce = _open_stream_once,
    wait: Callable[[float], None] = time.sleep,
) -> DownloadResult:
    offset = 0
    hasher = hashlib.sha256()
    opener = urllib.request.build_opener(_NoRedirect())
    attempts = 0
    mode = "wb"
    while True:
        try:
            attempt = open_once(opener, url, token, offset)
            if attempt.redirect_url is not None:
                return _download_plain(attempt.redirect_url, dest_file)
            resp = attempt.response
            if resp is None:
                raise RuntimeError("stream download gave neither a body nor a redirect")
            try:
                if resp.status == 200 and offset > 0:
                    offset = 0
                    hasher = hashlib.sha256()
                    mode = "wb"
                with dest_file.open(mode) as f:
                    mode = "ab"
                    while True:
                        chunk = resp.read(CHUNK_SIZE)
                        if not chunk:
                            break
                        f.write(chunk)
                        hasher.update(chunk)
                        offset += len(chunk)
                return DownloadResult(
                    size_bytes=offset,
                    sha256=hasher.hexdigest(),
                    mode=TransferMode.STREAM_SPOOL,
                )
            finally:
                resp.close()
        except RuntimeError:
            raise
        except Exception as exc:
            _log_network_failure("stream", urllib.parse.urlsplit(url).hostname, exc)
            if attempts >= max_retries:
                raise
            attempts += 1
            wait(0.25 * attempts)


_RETRYABLE_R2_GET_STATUSES = frozenset({429, 500, 502, 503, 504})
_DOWNLOAD_PLAIN_MAX_BACKOFF_SECS = 8.0


class _UrlOpen(Protocol):
    def __call__(self, url: str, /, *, timeout: float) -> http.client.HTTPResponse: ...


def _download_plain_once(
    url: str, dest_file: Path, urlopen: _UrlOpen
) -> DownloadResult:
    hasher = hashlib.sha256()
    total = 0
    with urlopen(url, timeout=600.0) as resp, dest_file.open("wb") as f:
        while True:
            chunk = resp.read(CHUNK_SIZE)
            if not chunk:
                break
            f.write(chunk)
            hasher.update(chunk)
            total += len(chunk)
    return DownloadResult(
        size_bytes=total,
        sha256=hasher.hexdigest(),
        mode=TransferMode.REDIRECT_R2,
    )


def _download_plain(
    url: str,
    dest_file: Path,
    *,
    max_attempts: int = 5,
    initial_backoff_s: float = 0.5,
    urlopen: _UrlOpen = urllib.request.urlopen,
    wait: Callable[[float], None] = time.sleep,
) -> DownloadResult:
    attempts = max(1, max_attempts)
    for attempt in range(attempts):
        try:
            return _download_plain_once(url, dest_file, urlopen)
        except urllib.error.HTTPError as exc:
            if exc.code not in _RETRYABLE_R2_GET_STATUSES or attempt + 1 >= attempts:
                raise
            delay = min(
                initial_backoff_s * (2**attempt), _DOWNLOAD_PLAIN_MAX_BACKOFF_SECS
            )
            print(
                f"forge-artifact: presigned GET HTTP {exc.code} "
                f"(attempt {attempt + 1}/{attempts}); retrying in {delay:.2f}s",
                file=sys.stderr,
            )
            wait(delay)
        except (
            urllib.error.URLError,
            http.client.IncompleteRead,
            TimeoutError,
            OSError,
        ) as exc:
            if attempt + 1 >= attempts:
                raise
            delay = min(
                initial_backoff_s * (2**attempt), _DOWNLOAD_PLAIN_MAX_BACKOFF_SECS
            )
            print(
                "forge-artifact: presigned GET transient error "
                f"kind={classify_failure(exc)} ({type(exc).__name__}) "
                f"(attempt {attempt + 1}/{attempts}); retrying in {delay:.2f}s",
                file=sys.stderr,
            )
            wait(delay)
    raise RuntimeError("presigned GET retry loop exhausted unexpectedly")


def _try_local_lan_fetch(
    daemon_url: str,
    key: str,
    dest_file: Path,
    *,
    probe_timeout: float = LOCAL_LAN_PROBE_TIMEOUT_SECS,
    stream_timeout: float = LOCAL_LAN_STREAM_TIMEOUT_SECS,
) -> LocalLanFetchResult | None:
    """Probe the local host daemon's LAN cache (`GET /v1/local/{key}`).

    Uses a tight 2s probe timeout so unreachable or cold daemons fall through
    immediately to `artifacts.forge-ci.com`, then raises the socket timeout
    once `200 OK` headers arrive so large tar streams complete cleanly.
    """
    local_url = f"{daemon_url.rstrip('/')}/v1/local/{key.lstrip('/')}"
    parsed = urllib.parse.urlparse(local_url)
    path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
    conn = _open_http_conn(parsed, timeout=probe_timeout)
    try:
        conn.request("GET", path)
        resp = conn.getresponse()
        if resp.status != 200:
            resp.read(4096)
            return None
        if conn.sock is not None:
            conn.sock.settimeout(stream_timeout)
        expected_sha = _optional_str(resp.getheader("X-Artifact-Sha256"))
        hasher = hashlib.sha256()
        total = 0
        with dest_file.open("wb") as f:
            while True:
                chunk = resp.read(CHUNK_SIZE)
                if not chunk:
                    break
                f.write(chunk)
                hasher.update(chunk)
                total += len(chunk)
        actual_sha = hasher.hexdigest()
        lookup = ChecksumMetadataLookup(
            expected_sha256=expected_sha,
            source=ChecksumMetadataSource.LOCAL_LAN_HEADER,
            unavailable_reason=(
                None
                if expected_sha is not None
                else ChecksumUnavailableReason.MISSING_LAN_HEADER
            ),
        )
        checksum = _evaluate_checksum(
            operation=TransferOperation.FETCH_LOCAL_LAN,
            artifact_key=key,
            actual_sha256=actual_sha,
            lookup=lookup,
        )
        if checksum.status is ChecksumStatus.MISMATCH:
            raise ChecksumMismatchError(
                checksum,
                _format_checksum_diagnostic(
                    checksum, prefix="local-lan SHA-256 mismatch: "
                ),
            )
        return LocalLanFetchResult(
            size_bytes=total, sha256=actual_sha, checksum=checksum
        )
    except Exception as exc:
        safe_exc = _sanitize_diagnostic_detail(str(exc))
        _log_network_failure("local-lan", parsed.hostname, exc)
        print(
            f"forge-artifact: local-lan fetch failed ({safe_exc}); "
            "falling back to artifact cache",
            file=sys.stderr,
        )
        return None
    finally:
        conn.close()


def _build_native_fetch_cmd(
    native: str,
    args: _FetchArgs,
    *,
    supports_daemon_url: bool | None = None,
    token: str | None = None,
) -> list[str]:
    cmd = [
        native,
        "fetch",
        "--key",
        args.key,
        "--out",
        str(args.out),
        "--cache-url",
        args.cache_url,
        "--wait-secs",
        str(args.wait_secs),
    ]
    if args.extract:
        cmd.append("--extract")
    resolved_token = token if token is not None else _optional_str(args.token)
    if resolved_token:
        cmd += ["--token", resolved_token]
    daemon_url = _optional_str(args.daemon_url)
    if daemon_url:
        _maybe_append_native_flag(
            cmd,
            native,
            "fetch",
            "--daemon-url",
            daemon_url,
            supported=supports_daemon_url,
        )
    return cmd


def _run_native_fetch(
    native: str,
    args: _FetchArgs,
    *,
    supports_daemon_url: bool | None = None,
    token: str | None = None,
    run_native: NativeRunner = _run_native_cmd,
) -> int:
    cmd = _build_native_fetch_cmd(
        native, args, supports_daemon_url=supports_daemon_url, token=token
    )
    res = run_native(cmd)
    if res.returncode == 0:
        telem = _parse_native_fetch_telemetry(res.stdout)
        if telem.checksum_status is ChecksumStatus.VERIFIED:
            checksum_field = "sha256_ok=true"
        else:
            verification = ChecksumVerification(
                status=ChecksumStatus.UNAVAILABLE_METADATA,
                operation=TransferOperation.FETCH_NATIVE,
                artifact_key=args.key,
                actual_sha256="unknown",
                expected_sha256=None,
                metadata_source=ChecksumMetadataSource.NATIVE_CLI,
                unavailable_reason=telem.unavailable_reason
                or ChecksumUnavailableReason.NATIVE_METADATA_ABSENT,
                recovery_hint=_recovery_hint_for_checksum(
                    ChecksumStatus.UNAVAILABLE_METADATA,
                    TransferOperation.FETCH_NATIVE,
                    telem.unavailable_reason,
                ),
            )
            print(
                f"forge-artifact: {_format_checksum_diagnostic(verification)}",
                file=sys.stderr,
            )
            checksum_field = _format_checksum_telemetry(verification)
        print(
            f"[forge-artifact] action=fetch mode={_transfer_mode_wire(telem.mode)} "
            f"key={args.key} fetch_ms={res.elapsed_ms} "
            f"bytes={telem.size_bytes} {checksum_field}"
        )
    return res.returncode


def _finalize_fetched_tar(tmp_tar: Path, out_path: Path, extract: bool) -> None:
    if extract:
        safe_extract_tar(tmp_tar, out_path)
    else:
        out_path.parent.mkdir(parents=True, exist_ok=True)
        shutil.move(str(tmp_tar), str(out_path))


# soldr#4624: a 409 "uploading directly to R2" is live progress, not failure.
# The producer skips the GitHub artifact once its handoff starts, so giving up
# early leaves the consumer nothing to fall back to. A 660 MB cross-build
# archive outlasted the old 180 s budget on release full CI 47559565632.
DIRECT_R2_READY_MIN_WAIT_SECS = 1800.0


def _is_direct_r2_inflight_conflict(resp: HttpResponse) -> bool:
    if resp.status != 409:
        return False
    body = resp.body_text.lower()
    return "directly to r2" in body or "retry once ready" in body


def _should_retry_lease(
    resp: HttpResponse,
    now: float,
    not_found_deadline: float,
    direct_r2_deadline: float,
) -> bool:
    if resp.status in (404, 429, 500, 502, 503, 504) and now < not_found_deadline:
        return True
    return _is_direct_r2_inflight_conflict(resp) and now < direct_r2_deadline


def _acquire_lease(
    base: str,
    key: str,
    token: str | None,
    wait_secs: int,
    *,
    direct_r2_min_wait_secs: float = DIRECT_R2_READY_MIN_WAIT_SECS,
    poll_interval_secs: float = 0.5,
) -> LeaseResponse:
    lease_url = f"{base}/v1/lease/{key.lstrip('/')}"
    start = time.monotonic()
    not_found_deadline = start + float(wait_secs)
    direct_r2_deadline = start + max(float(wait_secs), direct_r2_min_wait_secs)
    last_wait_log = 0.0
    while True:
        resp = _http_json_request("POST", lease_url, token=token, timeout=20.0)
        now = time.monotonic()
        if _should_retry_lease(resp, now, not_found_deadline, direct_r2_deadline):
            if _is_direct_r2_inflight_conflict(resp) and now - last_wait_log >= 15.0:
                print(
                    f"[forge-artifact] waiting for in-flight direct-to-R2 upload "
                    f"key={key} elapsed_s={int(now - start)}"
                )
                last_wait_log = now
            time.sleep(poll_interval_secs)
            continue
        if not (200 <= resp.status < 300):
            raise RuntimeError(f"lease failed HTTP {resp.status}: {resp.body_text}")
        try:
            parsed: object = json.loads(resp.body_text) if resp.body_text else {}
        except json.JSONDecodeError as exc:
            raise RuntimeError(
                f"lease returned invalid JSON: {resp.body_text}"
            ) from exc
        if not isinstance(parsed, dict):
            raise RuntimeError(f"lease failed HTTP {resp.status}: {resp.body_text}")
        parsed_map = cast(JsonDict, parsed)
        mode = _optional_str(parsed_map.get("mode"))
        if mode is None:
            raise RuntimeError(f"lease missing mode: {resp.body_text}")
        return LeaseResponse(
            mode=parse_transfer_mode(mode),
            url=_optional_str(parsed_map.get("url")),
            stream_url=_optional_str(parsed_map.get("stream_url")),
            sha256=_optional_str(parsed_map.get("sha256")),
        )


def _lookup_head_sha256(
    base: str,
    key: str,
    token: str | None,
    probes: NativeProbes | None = None,
) -> ChecksumMetadataLookup:
    probes = NativeProbes() if probes is None else probes
    req = urllib.request.Request(
        f"{base}/v1/artifacts/{key.lstrip('/')}",
        method="HEAD",
        headers={"Authorization": f"Bearer {token}"} if token else {},
    )
    try:
        with probes.head_open(req, timeout=15.0) as resp:
            expected_sha = _optional_str(resp.headers.get("X-Artifact-Sha256"))
            if expected_sha is not None:
                return ChecksumMetadataLookup(
                    expected_sha256=expected_sha,
                    source=ChecksumMetadataSource.ARTIFACT_HEAD,
                )
            return ChecksumMetadataLookup(
                expected_sha256=None,
                source=ChecksumMetadataSource.ARTIFACT_HEAD,
                unavailable_reason=ChecksumUnavailableReason.HEAD_HEADER_MISSING,
            )
    except urllib.error.HTTPError as exc:
        return ChecksumMetadataLookup(
            expected_sha256=None,
            source=ChecksumMetadataSource.ARTIFACT_HEAD,
            unavailable_reason=ChecksumUnavailableReason.HEAD_LOOKUP_FAILED,
            lookup_detail=f"HTTP {exc.code}",
        )
    except urllib.error.URLError as exc:
        _log_network_failure("head", urllib.parse.urlsplit(base).hostname, exc)
        return ChecksumMetadataLookup(
            expected_sha256=None,
            source=ChecksumMetadataSource.ARTIFACT_HEAD,
            unavailable_reason=ChecksumUnavailableReason.HEAD_LOOKUP_FAILED,
            lookup_detail=f"URLError: {_sanitize_diagnostic_detail(str(exc.reason))}",
        )
    except Exception as exc:
        return ChecksumMetadataLookup(
            expected_sha256=None,
            source=ChecksumMetadataSource.ARTIFACT_HEAD,
            unavailable_reason=ChecksumUnavailableReason.HEAD_LOOKUP_FAILED,
            lookup_detail=(
                f"{type(exc).__name__}: {_sanitize_diagnostic_detail(str(exc))}"
            ),
        )


def _resolve_fetch_daemon_url(args: _FetchArgs) -> str | None:
    return _optional_str(args.daemon_url)


def _try_local_lan_fetch_and_extract(
    daemon_url: str,
    args: _FetchArgs,
    start: float,
) -> bool:
    out_path = Path(args.out)
    with tempfile.NamedTemporaryFile(
        prefix="forge-artifact-lan-", suffix=".tar", delete=False
    ) as tf:
        tmp_tar = Path(tf.name)
    try:
        lan_res = _try_local_lan_fetch(daemon_url, args.key, tmp_tar)
        if lan_res is None:
            return False
        _finalize_fetched_tar(tmp_tar, out_path, args.extract)
        elapsed_ms = int((time.monotonic() - start) * 1000)
        checksum = lan_res.checksum or _evaluate_checksum(
            operation=TransferOperation.FETCH_LOCAL_LAN,
            artifact_key=args.key,
            actual_sha256=lan_res.sha256,
            lookup=ChecksumMetadataLookup(
                expected_sha256=None,
                source=ChecksumMetadataSource.LOCAL_LAN_HEADER,
                unavailable_reason=ChecksumUnavailableReason.MISSING_LAN_HEADER,
            ),
        )
        if checksum.status is ChecksumStatus.UNAVAILABLE_METADATA:
            print(
                f"forge-artifact: {_format_checksum_diagnostic(checksum)}",
                file=sys.stderr,
            )
        print(
            f"[forge-artifact] action=fetch mode=local-lan "
            f"key={args.key} fetch_ms={elapsed_ms} "
            f"bytes={lan_res.size_bytes} {_format_checksum_telemetry(checksum)}"
        )
        return True
    finally:
        tmp_tar.unlink(missing_ok=True)


def _download_from_lease(
    base: str,
    lease: LeaseResponse,
    args: _FetchArgs,
    tmp_tar: Path,
    *,
    token: str | None = None,
    probes: NativeProbes | None = None,
) -> DownloadResult:
    probes = NativeProbes() if probes is None else probes
    resolved_token = token if token is not None else _optional_str(args.token)
    if lease.mode is TransferMode.LEASE_REDIRECT_R2:
        if lease.url is None:
            raise RuntimeError("redirect_r2 lease missing url")
        dl = _download_plain(lease.url, tmp_tar)
        operation = TransferOperation.FETCH_REDIRECT_R2
        lookup = ChecksumMetadataLookup(
            expected_sha256=lease.sha256,
            source=ChecksumMetadataSource.LEASE_RESPONSE,
            unavailable_reason=(
                None
                if lease.sha256 is not None
                else ChecksumUnavailableReason.ABSENT_LEASE_DIGEST
            ),
        )
    elif lease.mode is TransferMode.LEASE_STREAM:
        if lease.stream_url is None:
            raise RuntimeError("stream_lease lease missing stream_url")
        surl = lease.stream_url
        if not surl.startswith(("http://", "https://")):
            surl = f"{base}{surl}"
        dl = _stream_download(surl, tmp_tar, token=resolved_token)
        operation = TransferOperation.FETCH_STREAM_SPOOL
        if lease.sha256 is not None:
            lookup = ChecksumMetadataLookup(
                expected_sha256=lease.sha256,
                source=ChecksumMetadataSource.LEASE_RESPONSE,
            )
        else:
            lookup = _lookup_head_sha256(base, args.key, resolved_token, probes)
    else:
        raise RuntimeError(f"unknown lease mode: {_transfer_mode_wire(lease.mode)}")

    checksum = _evaluate_checksum(
        operation=operation,
        artifact_key=args.key,
        actual_sha256=dl.sha256,
        lookup=lookup,
    )
    if checksum.status is ChecksumStatus.MISMATCH:
        raise ChecksumMismatchError(
            checksum,
            _format_checksum_diagnostic(checksum, prefix="SHA-256 mismatch: "),
        )
    return DownloadResult(
        size_bytes=dl.size_bytes,
        sha256=dl.sha256,
        mode=dl.mode,
        checksum=checksum,
    )


def _dispatch_native_fetch(
    native: str,
    daemon_url: str | None,
    args: _FetchArgs,
    start: float,
    *,
    token: str | None = None,
    run_native: NativeRunner = _run_native_cmd,
    supports_flag: SupportsFlag = _native_subcommand_supports_flag,
) -> int:
    if daemon_url:
        if supports_flag(native, "fetch", "--daemon-url"):
            return _run_native_fetch(
                native,
                args,
                supports_daemon_url=True,
                token=token,
                run_native=run_native,
            )
        if _try_local_lan_fetch_and_extract(daemon_url, args, start):
            return 0
    return _run_native_fetch(
        native,
        args,
        supports_daemon_url=False,
        token=token,
        run_native=run_native,
    )


_RUN_ATTEMPT_KEY = re.compile(r"^(?P<head>[^/]+/\d+/)(?P<attempt>\d+)(?P<tail>/.+)$")


def prior_attempt_keys(key: str) -> list[str]:
    """Keys for earlier run attempts, newest first (soldr#4624).

    `gh run rerun --failed` does not rerun the producers, so attempt N's
    consumers must find uploads keyed under attempts N-1 .. 1.
    """
    match = _RUN_ATTEMPT_KEY.match(key)
    if match is None:
        return []
    attempt = int(match.group("attempt"))
    head, tail = match.group("head"), match.group("tail")
    return [f"{head}{n}{tail}" for n in range(attempt - 1, 0, -1)]


def _fetch_one(
    args: _FetchArgs,
    run_native: NativeRunner = _run_native_cmd,
    probes: NativeProbes | None = None,
) -> int:
    probes = NativeProbes() if probes is None else probes
    start = time.monotonic()
    daemon_url = _resolve_fetch_daemon_url(args)
    native = probes.which("forge-artifact")
    if native and not args.force_python:
        token = _resolve_auth_token(args)
        return _dispatch_native_fetch(
            native,
            daemon_url,
            args,
            start,
            token=token,
            run_native=run_native,
            supports_flag=probes.supports_flag,
        )

    if daemon_url and _try_local_lan_fetch_and_extract(daemon_url, args, start):
        return 0

    token = _resolve_auth_token(args)
    base = args.cache_url.rstrip("/")
    lease = _acquire_lease(base, args.key, token, args.wait_secs)
    out_path = Path(args.out)

    with tempfile.NamedTemporaryFile(
        prefix="forge-artifact-dl-", suffix=".tar", delete=False
    ) as tf:
        tmp_tar = Path(tf.name)
    try:
        dl = _download_from_lease(
            base, lease, args, tmp_tar, token=token, probes=probes
        )
        _finalize_fetched_tar(tmp_tar, out_path, args.extract)
        elapsed_ms = int((time.monotonic() - start) * 1000)
        checksum = dl.checksum or _evaluate_checksum(
            operation=(
                TransferOperation.FETCH_STREAM_SPOOL
                if dl.mode is TransferMode.STREAM_SPOOL
                else TransferOperation.FETCH_REDIRECT_R2
            ),
            artifact_key=args.key,
            actual_sha256=dl.sha256,
            lookup=ChecksumMetadataLookup(
                expected_sha256=None,
                source=ChecksumMetadataSource.NONE,
                unavailable_reason=ChecksumUnavailableReason.ABSENT_LEASE_DIGEST,
            ),
        )
        if checksum.status is ChecksumStatus.UNAVAILABLE_METADATA:
            print(
                f"forge-artifact: {_format_checksum_diagnostic(checksum)}",
                file=sys.stderr,
            )
        print(
            f"[forge-artifact] action=fetch mode={_transfer_mode_wire(dl.mode)} "
            f"key={args.key} fetch_ms={elapsed_ms} "
            f"bytes={dl.size_bytes} {_format_checksum_telemetry(checksum)}"
        )
        return 0
    finally:
        tmp_tar.unlink(missing_ok=True)


def cmd_fetch(
    args: _FetchArgs,
    *,
    run_native: NativeRunner = _run_native_cmd,
    fetch_one: Callable[[_FetchArgs, NativeRunner, NativeProbes], int] = _fetch_one,
    probes: NativeProbes | None = None,
) -> int:
    probes = NativeProbes() if probes is None else probes
    fallbacks = prior_attempt_keys(args.key) if args.prior_attempts else []
    if not fallbacks:
        return fetch_one(args, run_native, probes)
    keys = [args.key, *fallbacks]
    for idx, key in enumerate(keys):
        # Missing earlier attempts cannot appear later. In-flight 409s still wait.
        attempt_args = _FetchArgs(
            key=key,
            out=args.out,
            extract=args.extract,
            daemon_url=_resolve_fetch_daemon_url(args),
            cache_url=args.cache_url,
            token=args.token,
            oidc=args.oidc,
            wait_secs=args.wait_secs if idx == 0 else 0,
            force_python=args.force_python,
            prior_attempts=args.prior_attempts,
        )
        last = idx == len(keys) - 1
        try:
            rc = fetch_one(attempt_args, run_native, probes)
        except ChecksumMismatchError:
            raise
        except Exception as exc:
            if last:
                raise
            safe_exc = _sanitize_diagnostic_detail(str(exc))
            print(
                f"[forge-artifact] fetch miss key={key} ({safe_exc}); "
                "trying prior attempt"
            )
            continue
        if rc == 0 or last:
            return rc
        print(f"[forge-artifact] fetch miss key={key} rc={rc}; trying prior attempt")
    return 1


def purge_prefix(
    cache_url: str,
    prefix: str,
    token: str | None,
    timeout_s: float = 30.0,
) -> PurgePrefixResult:
    base = cache_url.rstrip("/")
    purge_url = f"{base}/v1/artifacts/prefix/{prefix.lstrip('/')}"
    resp = _http_json_request("DELETE", purge_url, token=token, timeout=timeout_s)
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"purge-prefix HTTP {resp.status}: {resp.body_text}")
    deleted = 0
    bytes_reclaimed = 0
    if resp.body_text.strip():
        try:
            parsed: object = json.loads(resp.body_text)
        except json.JSONDecodeError:
            parsed = None
        if isinstance(parsed, dict):
            parsed_map = cast(JsonDict, parsed)
            deleted = _first_int(
                parsed_map,
                "deleted",
                "deleted_r2_objects",
                "deleted_entries",
                "deleted_count",
            )
            bytes_reclaimed = _first_int(
                parsed_map, "bytes_reclaimed", "reclaimed_bytes", "freed_bytes"
            )
    return PurgePrefixResult(deleted=deleted, bytes_reclaimed=bytes_reclaimed)


def cmd_purge_prefix(
    args: _PurgeArgs,
    *,
    purge: Callable[[str, str, str | None], PurgePrefixResult] = purge_prefix,
) -> int:
    best_effort = args.best_effort
    try:
        token = _resolve_auth_token(args)
        res = purge(args.cache_url, args.prefix, token)
    except Exception as exc:
        if best_effort:
            safe_exc = _sanitize_diagnostic_detail(str(exc))
            print(
                f"forge-artifact: purge-prefix failed for {args.prefix} "
                f"({safe_exc}); ignoring (--best-effort)",
                file=sys.stderr,
            )
            return 0
        raise
    print(
        f"[forge-artifact] action=purge-prefix mode=r2 "
        f"prefix={args.prefix} deleted={res.deleted} "
        f"bytes_reclaimed={res.bytes_reclaimed}"
    )
    return 0


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Forge CI streaming artifact cache client"
    )
    sub = parser.add_subparsers(dest="cmd", required=True)
    default_cache_url = _env.get(
        EnvKey.FORGE_ARTIFACT_CACHE_URL, "https://artifacts.forge-ci.com"
    )

    p_ho = sub.add_parser("handoff")
    p_ho.add_argument("--key", required=True)
    p_ho.add_argument("--path", dest="paths", action="append", required=True)
    p_ho.add_argument("--base-dir")
    p_ho.add_argument("--daemon-url", default=_default_daemon_url())
    p_ho.add_argument("--cache-url", default=default_cache_url)
    p_ho.add_argument("--token", default=_env.get(EnvKey.FORGE_ARTIFACT_UPLOAD_TOKEN))
    p_ho.add_argument("--oidc", action="store_true")
    p_ho.add_argument("--ttl-secs", type=int, default=86400)
    p_ho.add_argument(
        "--priority",
        choices=VALID_PRIORITIES,
        default=DEFAULT_PRIORITY,
    )
    p_ho.add_argument(
        "--compress",
        choices=VALID_COMPRESS_MODES,
        default=DEFAULT_COMPRESS,
    )
    p_ho.add_argument("--force-python", action="store_true")

    p_fe = sub.add_parser("fetch")
    p_fe.add_argument("--key", required=True)
    p_fe.add_argument("--out", required=True)
    p_fe.add_argument("--extract", action="store_true")
    p_fe.add_argument("--daemon-url", default=_default_daemon_url())
    p_fe.add_argument("--cache-url", default=default_cache_url)
    p_fe.add_argument("--token", default=_env.get(EnvKey.FORGE_ARTIFACT_DOWNLOAD_TOKEN))
    p_fe.add_argument("--oidc", action="store_true")
    p_fe.add_argument("--wait-secs", type=int, default=90)
    p_fe.add_argument("--force-python", action="store_true")
    p_fe.add_argument(
        "--prior-attempts",
        action="store_true",
        help="on a miss for soldr/<run>/<attempt>/..., retry attempts N-1..1",
    )

    p_purge = sub.add_parser("purge-prefix")
    p_purge.add_argument("--cache-url", default=default_cache_url)
    p_purge.add_argument("--prefix", required=True)
    p_purge.add_argument(
        "--token",
        default=(
            _env.get(EnvKey.FORGE_ARTIFACT_PURGE_TOKEN)
            or _env.get(EnvKey.FORGE_ARTIFACT_UPLOAD_TOKEN)
        ),
    )
    p_purge.add_argument("--oidc", action="store_true")
    p_purge.add_argument("--best-effort", action="store_true")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = parse_cli_args(_build_parser(), argv)
    if isinstance(args, _HandoffArgs):
        return cmd_handoff(args)
    if isinstance(args, _FetchArgs):
        return cmd_fetch(args)
    return cmd_purge_prefix(args)


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""The one HTTP client for repository scripts: typed, retried and logged (soldr#6004).

Standard library only, with no `soldr` import, so a script that runs before the
package is available can still use it. It also owns the HTTPS and redirect rules
that `catalogue_http.py` re-exports.

- `HttpClient.fetch` sends one request. `HttpClient.fetch_first` tries several
  URLs for the same content. Both stay inside one time budget.
- `HttpClient.download` streams into a file and resumes it after a failure.
- Only GET and HEAD are retried, unless the request says why repeating it is
  safe. A permanent answer such as 404 is never retried.
- Callers check digests and sizes on the returned body, outside the retry loop,
  so a mismatch is always fatal on the first try.
"""

# pyright: strict

from __future__ import annotations

import errno
import http.client
import json
import math
import random
import socket
import ssl
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field, replace
from datetime import timezone
from email.message import Message
from email.utils import parsedate_to_datetime
from enum import Enum
from pathlib import Path
from typing import Any, BinaryIO, Callable, Mapping, Protocol, Sequence, TypeVar, cast
from urllib.parse import urlsplit, urlunsplit

T = TypeVar("T")

MAX_URL_BYTES = 8192


@dataclass(frozen=True)
class _ReadLimits:
    chunk_bytes: int = 1024 * 1024
    answer_body_bytes: int = 64 * 1024


_READ = _ReadLimits()


# --- URL policy -------------------------------------------------------------


class _UrlScheme(Enum):
    HTTPS = "https"
    OTHER = "other"


# stringly: edge
def _parse_url_scheme(raw: str) -> _UrlScheme:
    return _UrlScheme.HTTPS if raw == "https" else _UrlScheme.OTHER


# stringly: edge
def _is_ipv6_host(hostname: str) -> bool:
    return ":" in hostname


def validate_https_url(value: object, *, label: str) -> str:
    """Require a bounded, credential-free absolute HTTPS URL."""
    if not isinstance(value, str) or not value or len(value) > MAX_URL_BYTES:
        raise SystemExit(f"{label} has invalid URL length")
    if any(ord(char) < 32 or ord(char) == 127 for char in value):
        raise SystemExit(f"{label} contains control characters")
    try:
        parsed = urlsplit(value)
        hostname = parsed.hostname
        username = parsed.username
        password = parsed.password
        _ = parsed.port
    except ValueError as error:
        raise SystemExit(f"{label} is not a valid absolute URL: {error}") from error
    if (
        _parse_url_scheme(parsed.scheme) is not _UrlScheme.HTTPS
        or hostname is None
        or username is not None
        or password is not None
    ):
        raise SystemExit(f"{label} must be credential-free absolute HTTPS")
    return value


def display_url(value: object) -> str:
    """Render a URL for logs without userinfo, query credentials, or fragments."""
    if not isinstance(value, str):
        return "<invalid-url>"
    try:
        parsed = urlsplit(value)
        hostname = parsed.hostname
        port = parsed.port
    except ValueError:
        return "<invalid-url>"
    if not parsed.scheme or hostname is None:
        return "<invalid-url>"
    display_host = f"[{hostname}]" if _is_ipv6_host(hostname) else hostname
    netloc = f"{display_host}:{port}" if port is not None else display_host
    return urlunsplit((parsed.scheme, netloc, parsed.path, "", ""))


class SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Retain the credential-free HTTPS policy across every redirect hop."""

    max_redirections = 5

    # urllib defines this six-argument callback; the override must match it.
    # pylint: disable-next=too-many-positional-arguments
    def redirect_request(
        self,
        req: urllib.request.Request,
        fp: Any,
        code: int,
        msg: str,
        headers: Any,
        newurl: str,
    ) -> urllib.request.Request | None:
        validate_https_url(newurl, label=f"redirect from {display_url(req.full_url)}")
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        # urllib forwards every header, which would hand a GitHub token to the
        # storage host that an artifact download redirects to.
        if redirected is not None and redirected.host != req.host:
            redirected.remove_header("Authorization")
        return redirected


SAFE_URL_OPENER = urllib.request.build_opener(SafeRedirectHandler())


def open_url(request: urllib.request.Request, *, timeout: float) -> Any:
    """Open a request through the shared redirect-revalidating opener."""
    validate_https_url(request.full_url, label="request URL")
    return SAFE_URL_OPENER.open(request, timeout=timeout)


def open_lan_url(request: urllib.request.Request, *, timeout: float) -> Any:
    """Plain HTTP for a service on the runner's own network, such as a mirror.

    Never send a token through it.
    """
    return urllib.request.urlopen(request, timeout=timeout)


# --- Failure types ----------------------------------------------------------


class NetworkFailureKind(Enum):
    """What went wrong on the wire, derived from exception types and errno."""

    RESET = "reset"
    REFUSED = "refused"
    TIMEOUT = "timeout"
    DNS = "dns"
    TLS = "tls"
    TRUNCATED_BODY = "truncated-body"
    RATE_LIMITED = "rate-limited"
    SERVER_ERROR = "server-error"
    CLIENT_ERROR = "client-error"
    OTHER = "other"

    # stringly: edge
    def __str__(self) -> str:
        return self.value


_RESET_ERRNOS = frozenset({errno.ECONNRESET, errno.ECONNABORTED, errno.EPIPE})


_KIND_BY_TYPE: Mapping[type[BaseException], NetworkFailureKind] = {
    ConnectionRefusedError: NetworkFailureKind.REFUSED,
    TimeoutError: NetworkFailureKind.TIMEOUT,
    socket.gaierror: NetworkFailureKind.DNS,
    ssl.SSLError: NetworkFailureKind.TLS,
    http.client.IncompleteRead: NetworkFailureKind.TRUNCATED_BODY,
}


def _classify_status(error: urllib.error.HTTPError) -> NetworkFailureKind:
    # GitHub reports its rate limits as 403: the primary one with no requests
    # remaining, the secondary one with Retry-After.
    if error.code == 429 or (
        error.code == 403 and (_quota_is_spent(error) or _header(error, "Retry-After"))
    ):
        return NetworkFailureKind.RATE_LIMITED
    if error.code == 408:
        return NetworkFailureKind.TIMEOUT
    if error.code >= 500:
        return NetworkFailureKind.SERVER_ERROR
    return NetworkFailureKind.CLIENT_ERROR


def _underlying(error: BaseException) -> BaseException:
    """The exception urllib wrapped in a URLError, or the error itself."""
    if isinstance(error, urllib.error.URLError) and not isinstance(
        error, urllib.error.HTTPError
    ):
        reason = cast(object, error.reason)
        if isinstance(reason, BaseException):
            return reason
    return error


def classify_failure(error: BaseException) -> NetworkFailureKind:
    """Map an exception to its kind without reading its message."""
    if isinstance(error, urllib.error.HTTPError):
        return _classify_status(error)
    error = _underlying(error)
    # RemoteDisconnected is a ConnectionResetError. An SSLEOFError is a peer
    # that closed the connection without finishing the TLS exchange.
    if isinstance(
        error,
        (
            ConnectionResetError,
            ConnectionAbortedError,
            BrokenPipeError,
            ssl.SSLEOFError,
        ),
    ) or (isinstance(error, OSError) and error.errno in _RESET_ERRNOS):
        return NetworkFailureKind.RESET
    for error_type, kind in _KIND_BY_TYPE.items():
        if isinstance(error, error_type):
            return kind
    return NetworkFailureKind.OTHER


def is_retryable(error: BaseException) -> bool:
    """Whether the same request might succeed if it is sent again.

    A server's definite answer and a rejected certificate will not change.
    """
    return classify_failure(
        error
    ) is not NetworkFailureKind.CLIENT_ERROR and not isinstance(
        _underlying(error), ssl.SSLCertVerificationError
    )


def _cause(error: BaseException) -> str:
    """Name the exception type and OS error symbol, never its message."""
    underlying = _underlying(error)
    name = type(underlying).__name__
    # These two store library codes in `errno`, which would name a wrong symbol.
    if not isinstance(underlying, OSError) or isinstance(
        underlying, (ssl.SSLError, socket.gaierror)
    ):
        return name
    symbol = errno.errorcode.get(underlying.errno or 0)
    return f"{name} {symbol}" if symbol else name


@dataclass(frozen=True)
class FailureRecord:
    """Everything a log may say about a failed request; never a query or token."""

    kind: NetworkFailureKind
    method: HttpMethod
    host: str
    path: str
    attempts: int
    max_attempts: int
    elapsed_secs: float
    http_status: int | None
    cause: str
    retryable: bool

    # stringly: edge
    def describe(self) -> str:
        """Render the record as the single line used in logs and errors."""
        detail = (
            f"HTTP {self.http_status}" if self.http_status is not None else self.cause
        )
        return (
            f"{self.method.value} {self.host}{self.path} failed: "
            f"kind={self.kind.value} ({detail}) "
            f"attempt={self.attempts}/{self.max_attempts} "
            f"elapsed={self.elapsed_secs:.1f}s"
        )


class NetworkFailure(OSError):
    """A request got no usable response.

    `is_answer` separates a server's definite negative answer (`http_status`
    holds it) from every failure to get an answer.
    """

    def __init__(self, record: FailureRecord, *, answer_body: bytes = b"") -> None:
        self.record = record
        self.answer_body = answer_body
        """What the server said with its "no". It is not in the message."""
        verdict = (
            "the server answered no, which is not a network problem"
            if self.is_answer
            else "no usable answer, which is a network problem and not a verdict"
        )
        super().__init__(f"{record.describe()}; {verdict}")

    @property
    def kind(self) -> NetworkFailureKind:
        return self.record.kind

    @property
    def http_status(self) -> int | None:
        return self.record.http_status

    @property
    def is_answer(self) -> bool:
        return self.kind is NetworkFailureKind.CLIENT_ERROR


class BodyTooLarge(ValueError):
    """The body passed `HttpRequest.max_body_bytes`. Asking again cannot help."""


# --- Requests and policy ----------------------------------------------------


class HttpMethod(Enum):
    GET = "GET"
    HEAD = "HEAD"
    POST = "POST"
    PUT = "PUT"
    PATCH = "PATCH"
    DELETE = "DELETE"


class HttpHeaders(dict[str, str]):
    """Request header names and values (PY-002)."""


@dataclass(frozen=True)
class HttpRequest:
    """One request. The URL, headers and body stay out of `repr`."""

    url: str = field(repr=False)
    method: HttpMethod = HttpMethod.GET
    headers: HttpHeaders = field(default_factory=HttpHeaders, repr=False)
    body: bytes | None = field(default=None, repr=False)
    repeat_safe_because: str = ""
    """Why sending a write twice is harmless. Without it a write is sent once."""
    max_body_bytes: float = math.inf
    """Stop reading and raise `BodyTooLarge` beyond this size."""
    keep_body_bytes: float = math.inf
    """Stop reading at this size and return that much, as for a long log."""

    @property
    def repeatable(self) -> bool:
        return self.method in {HttpMethod.GET, HttpMethod.HEAD} or bool(
            self.repeat_safe_because.strip()
        )


@dataclass(frozen=True)
class HttpResponse:
    """A complete, length-checked response."""

    url: str = field(repr=False)
    http_status: int
    headers: Message = field(repr=False)
    body: bytes = field(repr=False)


@dataclass(frozen=True)
class JsonBody:
    """A decoded JSON document. The caller checks what `value` holds."""

    value: object


def parse_json_body(body: bytes) -> JsonBody:
    return JsonBody(json.loads(body))


@dataclass(frozen=True)
class RetryPolicy:
    """Bounds for one logical fetch; `budget_secs` covers every attempt and wait."""

    attempts: int = 5
    timeout_secs: float = 30.0
    budget_secs: float = 120.0
    base_delay_secs: float = 1.0
    max_delay_secs: float = 15.0
    single_attempt_because: str = ""

    def __post_init__(self) -> None:
        if self.attempts < 1:
            raise ValueError("a retry policy needs at least one attempt")
        if self.attempts == 1 and not self.single_attempt_because.strip():
            raise ValueError("a single-attempt policy must say why it does not retry")

    @classmethod
    def once(cls, because: str, *, timeout_secs: float) -> RetryPolicy:
        """A deliberate single attempt, such as a fail-fast probe."""
        return cls(
            attempts=1,
            timeout_secs=timeout_secs,
            budget_secs=timeout_secs,
            single_attempt_because=because,
        )

    @classmethod
    def within(cls, secs: float) -> RetryPolicy:
        """Retry only inside the time that one attempt may take.

        A server that hangs costs no more than a single attempt would. A reset
        or a 502 comes back fast and is repeated.
        """
        return cls(attempts=3, timeout_secs=secs, budget_secs=secs)


DEFAULT_RETRY_POLICY = RetryPolicy()


def _header(error: urllib.error.HTTPError, name: str) -> str:
    headers = cast(Message | None, error.headers)
    return str(headers.get(name) or "").strip() if headers else ""


# stringly: edge
def _quota_is_spent(error: urllib.error.HTTPError) -> bool:
    return _header(error, "X-RateLimit-Remaining") == "0"


def _requested_wait(error: BaseException, now: float) -> float:
    """Seconds the server asked us to wait, or 0 when it did not say."""
    if not isinstance(error, urllib.error.HTTPError):
        return 0.0
    retry_after = _parse_retry_after(_header(error, "Retry-After"), now)
    if retry_after is not None:
        return retry_after
    reset = _header(error, "X-RateLimit-Reset")
    if _quota_is_spent(error) and reset.isascii() and reset.isdigit():
        return max(0.0, int(reset) - now)
    return 0.0


def _parse_retry_after(value: str, now: float) -> float | None:
    """Seconds from either Retry-After form, a number or an HTTP date."""
    if value.isascii() and value.isdigit():
        return float(value)
    try:
        when = parsedate_to_datetime(value)
    except ValueError:
        return None
    if when.tzinfo is None:
        when = when.replace(tzinfo=timezone.utc)
    return max(0.0, when.timestamp() - now)


# --- Client -----------------------------------------------------------------


class OpenedResponse(Protocol):
    """The part of `http.client.HTTPResponse` the client reads."""

    status: int
    headers: Message

    def read1(self, n: int = -1, /) -> bytes: ...

    def close(self) -> None: ...


class Transport(Protocol):
    """Opens one request. `open_url` is the only production transport."""

    def __call__(
        self, request: urllib.request.Request, *, timeout: float
    ) -> OpenedResponse: ...


def _log_to_stderr(line: str) -> None:
    print(line, file=sys.stderr, flush=True)


class _LocalFileError(Exception):
    """Carries a disk error past the retry loop, which is only for the network."""

    def __init__(self, cause: OSError) -> None:
        super().__init__(str(cause))
        self.cause = cause


@dataclass(frozen=True)
class HttpClient:
    """Sends requests under a `RetryPolicy`.

    The HTTPS rule lives in the default transport. Tests pass a transport that
    connects to a local server, plus `sleep` and `monotonic` that do not wait.
    `now` is the wall clock, for the dates that a server sends.
    """

    transport: Transport = open_url
    sleep: Callable[[float], None] = time.sleep
    monotonic: Callable[[], float] = time.monotonic
    jitter: Callable[[], float] = random.random
    log: Callable[[str], None] = _log_to_stderr
    now: Callable[[], float] = time.time

    def fetch(
        self,
        request: HttpRequest | str,
        *,
        policy: RetryPolicy = DEFAULT_RETRY_POLICY,
        deadline: float = math.inf,
    ) -> HttpResponse:
        """Return the complete response or raise `NetworkFailure`.

        `deadline` is a `monotonic()` time that can only shorten the policy's
        budget. It lets several fetches share one budget.
        """
        sent = HttpRequest(request) if isinstance(request, str) else request
        return self._repeat(
            sent,
            lambda timeout, limit: self._attempt(sent, timeout, limit),
            policy=policy,
            deadline=deadline,
        )

    def download(
        self,
        url: str,
        destination: Path,
        *,
        policy: RetryPolicy,
        expected_bytes: int | None = None,
    ) -> None:
        """Stream `url` into a new file. A retry resumes the part already there.

        The caller checks the digest. Fewer than `expected_bytes` is a network
        failure; more is left for the caller to reject.
        """
        request = HttpRequest(url)
        try:
            destination.unlink(missing_ok=True)
            self._repeat(
                request,
                lambda timeout, limit: self._transfer(
                    request, destination, expected_bytes, timeout, limit
                ),
                policy=policy,
                deadline=math.inf,
            )
        except _LocalFileError as error:
            raise error.cause from None

    def _repeat(
        self,
        request: HttpRequest,
        attempt_once: Callable[[float, float], T],
        *,
        policy: RetryPolicy,
        deadline: float,
    ) -> T:
        started = self.monotonic()
        limit = min(started + policy.budget_secs, deadline)
        max_attempts = policy.attempts if request.repeatable else 1

        def failed(attempt: int, error: BaseException) -> NetworkFailure:
            elapsed = self.monotonic() - started
            return NetworkFailure(
                _record(request, error, attempt, max_attempts, elapsed),
                answer_body=_take_answer_body(error),
            )

        attempt = 0
        while True:
            remaining = limit - self.monotonic()
            if remaining <= 0:
                raise failed(attempt, TimeoutError())
            attempt += 1
            try:
                result = attempt_once(min(policy.timeout_secs, remaining), limit)
            except (OSError, http.client.HTTPException) as error:
                failure = failed(attempt, error)
                delay = self._delay(policy, attempt, _requested_wait(error, self.now()))
                if isinstance(error, urllib.error.HTTPError):
                    error.close()
            else:
                if attempt > 1:
                    self.log(
                        f"network: {_endpoint(request.url).label} succeeded on "
                        f"attempt={attempt}/{max_attempts} "
                        f"elapsed={self.monotonic() - started:.1f}s"
                    )
                return result
            will_retry = (
                failure.record.retryable
                and attempt < max_attempts
                and self.monotonic() + delay < limit
            )
            outcome = f"retrying in {delay:.1f}s" if will_retry else "giving up"
            self.log(f"network: {failure.record.describe()}; {outcome}")
            if not will_retry:
                # `from None`: urllib's message can repeat the URL or a token.
                raise failure from None
            self.sleep(delay)

    def fetch_first(
        self, urls: Sequence[str], *, policy: RetryPolicy = DEFAULT_RETRY_POLICY
    ) -> HttpResponse:
        """Fetch the same content from the first URL that serves it.

        All URLs share `policy.budget_secs`: each may use an equal part of what
        is left, so a dead first mirror cannot starve the others.
        """
        if not urls:
            raise ValueError("fetch_first needs at least one URL")
        limit = self.monotonic() + policy.budget_secs
        for index, url in enumerate(urls):
            now = self.monotonic()
            share = (limit - now) / (len(urls) - index)
            try:
                return self.fetch(url, policy=policy, deadline=now + share)
            except NetworkFailure:
                if index == len(urls) - 1:
                    raise
                following = _endpoint(urls[index + 1])
                self.log(f"network: trying the next URL: {following.label}")
        raise AssertionError("URL loop exhausted without returning or raising")

    def _attempt(
        self, request: HttpRequest, timeout: float, limit: float
    ) -> HttpResponse:
        opened = self.transport(_wire_request(request), timeout=timeout)
        try:
            return HttpResponse(
                url=request.url,
                http_status=opened.status,
                headers=opened.headers,
                body=self._read_body(request, opened, limit),
            )
        finally:
            opened.close()

    def _transfer(
        self,
        request: HttpRequest,
        destination: Path,
        expected_bytes: int | None,
        timeout: float,
        limit: float,
    ) -> None:
        offset = destination.stat().st_size if destination.exists() else 0
        if expected_bytes is not None and offset >= expected_bytes:
            offset = 0
        headers = HttpHeaders({"Range": f"bytes={offset}-"} if offset else {})
        wire = _wire_request(replace(request, headers=headers))
        try:
            opened = self.transport(wire, timeout=timeout)
        except urllib.error.HTTPError as error:
            if error.code != 416 or not offset:
                raise
            # The part on disk does not match what the server has: start over.
            error.close()
            destination.unlink()
            raise http.client.IncompleteRead(b"") from None
        try:
            served = str(opened.headers.get("Content-Range") or "")
            resumed = opened.status == 206 and served.startswith(f"bytes {offset}-")
            received = self._copy(opened, destination, limit, append=resumed)
            declared = str(opened.headers.get("Content-Length") or "")
            total = received + (offset if resumed else 0)
            missing = max(
                int(declared) - received if declared.isdigit() else 0,
                (expected_bytes or 0) - total,
            )
            if missing > 0:
                raise http.client.IncompleteRead(b"", missing)
        finally:
            opened.close()

    def _copy(
        self, opened: OpenedResponse, destination: Path, limit: float, *, append: bool
    ) -> int:
        received = 0
        with _local_file(destination, append=append) as handle:
            while chunk := opened.read1(_READ.chunk_bytes):
                try:
                    handle.write(chunk)
                    handle.flush()
                except OSError as error:
                    raise _LocalFileError(error) from error
                received += len(chunk)
                if self.monotonic() > limit:
                    raise TimeoutError
        return received

    def _read_body(
        self, request: HttpRequest, opened: OpenedResponse, limit: float
    ) -> bytes:
        """Read to the end, enforcing the budget and the declared length."""
        body = bytearray()
        # `read1` returns after one socket read, so a slow trickle is noticed.
        while chunk := opened.read1(_READ.chunk_bytes):
            body += chunk
            if len(body) >= request.keep_body_bytes:
                return bytes(body[: int(request.keep_body_bytes)])
            if len(body) > request.max_body_bytes:
                raise BodyTooLarge(f"body exceeds {request.max_body_bytes} bytes")
            if self.monotonic() > limit:
                raise TimeoutError
        # Sized reads report an early end of stream as a normal one.
        declared = str(opened.headers.get("Content-Length") or "")
        if (
            request.method is not HttpMethod.HEAD
            and declared.isdigit()
            and len(body) < int(declared)
        ):
            raise http.client.IncompleteRead(b"", int(declared) - len(body))
        return bytes(body)

    def _delay(self, policy: RetryPolicy, attempt: int, requested_wait: float) -> float:
        backoff = min(
            policy.base_delay_secs * 2 ** (attempt - 1), policy.max_delay_secs
        )
        jittered = backoff * (0.5 + self.jitter() / 2)
        return max(jittered, requested_wait)


@dataclass(frozen=True)
class _Endpoint:
    host: str
    path: str

    @property
    def label(self) -> str:
        return f"{self.host}{self.path}"


def _endpoint(url: str) -> _Endpoint:
    try:
        parsed = urlsplit(url)
        return _Endpoint(parsed.hostname or "<invalid-url>", parsed.path)
    except ValueError:
        return _Endpoint("<invalid-url>", "")


def _local_file(path: Path, *, append: bool) -> BinaryIO:
    try:
        return path.open("ab" if append else "wb")
    except OSError as error:
        raise _LocalFileError(error) from error


def _take_answer_body(error: BaseException) -> bytes:
    """Close a refused response, keeping a bounded copy of a definite "no"."""
    if not isinstance(error, urllib.error.HTTPError):
        return b""
    try:
        if classify_failure(error) is NetworkFailureKind.CLIENT_ERROR:
            return error.read(_READ.answer_body_bytes)
        return b""
    except (OSError, ValueError, AttributeError, http.client.HTTPException):
        return b""
    finally:
        error.close()


# stringly: edge
def _wire_request(request: HttpRequest) -> urllib.request.Request:
    return urllib.request.Request(
        request.url,
        data=request.body,
        method=request.method.value,
        headers={"Accept-Encoding": "identity", **request.headers},
    )


def _record(
    request: HttpRequest,
    error: BaseException,
    attempt: int,
    max_attempts: int,
    elapsed_secs: float,
) -> FailureRecord:
    endpoint = _endpoint(request.url)
    return FailureRecord(
        kind=classify_failure(error),
        method=request.method,
        host=endpoint.host,
        path=endpoint.path,
        attempts=attempt,
        max_attempts=max_attempts,
        elapsed_secs=elapsed_secs,
        http_status=error.code if isinstance(error, urllib.error.HTTPError) else None,
        cause=_cause(error),
        retryable=is_retryable(error),
    )


def lan_client() -> HttpClient:
    """A client for plain HTTP on the runner's own network. Send it no token."""
    return HttpClient(transport=open_lan_url)

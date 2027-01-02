"""Typed, retried and logged reads for the setup-soldr action (stdlib only).

The public action ships only this directory and a few `src/soldr` files, so the
repository client in `.github/scripts/network_client.py` is not there to import
(soldr#6006). This keeps the same rules: kinds come from exception types, only
reads are repeated, and logs hold no query string, token or error message.
"""

# pyright: strict

from __future__ import annotations

import http.client
import json
import shutil
import socket
import ssl
import sys
import time
import urllib.error
import urllib.request
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from email.message import Message
from enum import Enum
from pathlib import Path
from typing import Protocol, TypeVar, cast
from urllib.parse import urlsplit

ATTEMPTS = 3
T = TypeVar("T")


class FailureKind(Enum):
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


# In order: the first matching type wins.
_KIND_BY_TYPE: Mapping[type[BaseException], FailureKind] = {
    ConnectionRefusedError: FailureKind.REFUSED,
    ConnectionError: FailureKind.RESET,
    ssl.SSLEOFError: FailureKind.RESET,
    TimeoutError: FailureKind.TIMEOUT,
    socket.gaierror: FailureKind.DNS,
    ssl.SSLError: FailureKind.TLS,
    http.client.IncompleteRead: FailureKind.TRUNCATED_BODY,
}
_REPEATED = frozenset(
    {
        FailureKind.RESET,
        FailureKind.REFUSED,
        FailureKind.TIMEOUT,
        FailureKind.DNS,
        FailureKind.TRUNCATED_BODY,
        FailureKind.RATE_LIMITED,
        FailureKind.SERVER_ERROR,
    }
)


def classify(error: BaseException) -> FailureKind:
    if isinstance(error, urllib.error.HTTPError):
        if error.code == 429:
            return FailureKind.RATE_LIMITED
        if error.code == 408:
            return FailureKind.TIMEOUT
        return (
            FailureKind.SERVER_ERROR if error.code >= 500 else FailureKind.CLIENT_ERROR
        )
    if isinstance(error, urllib.error.URLError):
        reason = cast(object, error.reason)
        error = reason if isinstance(reason, BaseException) else error
    for error_type, kind in _KIND_BY_TYPE.items():
        if isinstance(error, error_type):
            return kind
    return FailureKind.OTHER


def is_repeatable(error: BaseException) -> bool:
    return classify(error) in _REPEATED


class NetworkError(urllib.error.URLError):
    """The last failure of a read, with what was tried in its message."""

    def __init__(self, summary: str, cause: BaseException) -> None:
        super().__init__(summary)
        self.cause = cause


class UrlOpen(Protocol):
    def __call__(
        self, url: str | urllib.request.Request, /, *, timeout: float
    ) -> http.client.HTTPResponse: ...


@dataclass(frozen=True)
class Network:
    """What a read depends on. Tests pass their own."""

    urlopen: UrlOpen = urllib.request.urlopen
    sleep: Callable[[float], None] = time.sleep
    monotonic: Callable[[], float] = time.monotonic


NETWORK = Network()


def read(
    url: str,
    attempt_once: Callable[[], T],
    *,
    window_secs: float,
    network: Network = NETWORK,
) -> T:
    """Run a read again after a network failure.

    A new attempt starts only within `window_secs`, the timeout of one attempt.
    So a server that hangs is not waited for twice, and a slow download that
    keeps moving is never cut short.
    """
    parsed = urlsplit(url)
    started = network.monotonic()
    attempt = 1
    while True:
        try:
            return attempt_once()
        except (OSError, http.client.HTTPException) as error:
            detail = (
                f"HTTP {error.code}"
                if isinstance(error, urllib.error.HTTPError)
                else type(error).__name__
            )
            summary = (
                f"GET {parsed.hostname}{parsed.path} failed: "
                f"kind={classify(error)} ({detail}) attempt={attempt}/{ATTEMPTS}"
            )
            delay = float(2 ** (attempt - 1))
            again = (
                is_repeatable(error)
                and attempt < ATTEMPTS
                and network.monotonic() - started + delay < window_secs
            )
            print(
                f"setup-soldr: network: {summary}; "
                + ("retrying" if again else "giving up"),
                file=sys.stderr,
            )
            if not again:
                raise NetworkError(summary, error) from error
        network.sleep(delay)
        attempt += 1


@dataclass(frozen=True)
class JsonBody:
    """A decoded JSON body of any shape."""

    value: object


def parse_json_body(raw: bytes) -> JsonBody:
    return JsonBody(cast(object, json.loads(raw)))


def fetch(
    request: urllib.request.Request, *, timeout: float, network: Network = NETWORK
) -> bytes:
    """GET a small body."""

    def attempt_once() -> bytes:
        with network.urlopen(request, timeout=timeout) as response:
            return bytes(response.read())

    return read(request.full_url, attempt_once, window_secs=timeout, network=network)


def download(
    url: str, destination: Path, *, timeout: float, network: Network = NETWORK
) -> None:
    """GET a file. A body shorter than the server declared is a failure."""

    def attempt_once() -> None:
        with (
            network.urlopen(url, timeout=timeout) as response,
            destination.open("wb") as handle,
        ):
            shutil.copyfileobj(response, handle)
            headers: Message = response.headers
            declared = str(headers.get("Content-Length") or "")
            if declared.isdigit() and handle.tell() < int(declared):
                raise http.client.IncompleteRead(b"", int(declared) - handle.tell())

    read(url, attempt_once, window_secs=timeout, network=network)

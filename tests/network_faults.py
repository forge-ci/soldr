"""A scripted local HTTP server whose connections really fail (soldr#6004).

`FaultServer` listens on a loopback socket and plays a list of actions per
URL. `client()` returns the production `HttpClient` with a transport that keeps
the HTTPS-only check but connects to this server, and with waits that are
recorded instead of slept.
"""

# pyright: strict

from __future__ import annotations

import io
import socket
import struct
import sys
import threading
import time
import urllib.error
import urllib.request
from collections import Counter
from dataclasses import dataclass, field
from email.message import Message
from email.utils import formatdate
from enum import Enum, auto
from pathlib import Path
from types import TracebackType
from typing import Callable, Mapping, Sequence
from urllib.parse import urlsplit

_SCRIPTS = Path(__file__).resolve().parents[1] / ".github" / "scripts"
if str(_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS))  # pyright: ignore[reportSysPathMutation]

from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpHeaders,
    NetworkFailure,
    OpenedResponse,
    Transport,
    validate_https_url,
)


class Fault(Enum):
    RESET = auto()
    """Abort the connection (RST) before any response byte."""
    RESET_MID_BODY = auto()
    """Send the headers and half of the body, then abort the connection."""
    TRUNCATE = auto()
    """Send half of the body, then close the connection normally."""


@dataclass(frozen=True)
class Reply:
    body: bytes = b""
    http_status: int = 200
    headers: HttpHeaders = field(default_factory=HttpHeaders)


Action = Reply | Fault


class Script(dict[str, list[Action]]):
    """The actions to play for each URL (PY-002)."""


HALF_BODY = b"half of the body"


def _stopped_clock() -> float:
    """Retry budgets are spent by the scripted waits, never by a slow machine."""
    return 0.0


def _abort(connection: socket.socket) -> None:
    """Close with a zero linger time, which makes the kernel send RST."""
    connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    connection.close()


class FaultServer:
    """Plays each URL's actions in order and repeats the last one."""

    def __init__(
        self,
        script: Mapping[str, Sequence[Action]],
        *,
        now: Callable[[], float] = time.time,
    ) -> None:
        self._now = now
        self._script = {url: list(actions) for url, actions in script.items()}
        self.hits: Counter[str] = Counter()
        self.request_heads: list[str] = []
        self.waits: list[float] = []
        self.log: list[str] = []
        self._halves_read = threading.Semaphore(0)
        self._stopping = threading.Event()
        self._listener = socket.create_server(("127.0.0.1", 0))
        self._thread = threading.Thread(target=self._serve, daemon=True)

    def __enter__(self) -> FaultServer:
        self._thread.start()
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        # Closing a listener does not wake a blocked accept on every platform.
        self._stopping.set()
        socket.create_connection(self._listener.getsockname(), timeout=5).close()
        self._thread.join(timeout=5)
        self._listener.close()

    def _serve(self) -> None:
        while True:
            connection, _ = self._listener.accept()
            with connection:
                if self._stopping.is_set():
                    return
                self._answer(connection)

    def _answer(self, connection: socket.socket) -> None:
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = connection.recv(65536)
            if not chunk:
                return
            head += chunk
        text = head.decode("latin-1")
        self.request_heads.append(text)
        host = next(
            line.split(":", 1)[1].strip()
            for line in text.split("\r\n")
            if line.lower().startswith("host:")
        )
        url = f"https://{host}{urlsplit(text.split(' ')[1]).path}"
        self.hits[url] += 1
        actions = self._script.get(url, [Reply(http_status=404)])
        action = actions.pop(0) if len(actions) > 1 else actions[0]
        if isinstance(action, Reply):
            self._send(connection, action, len(action.body))
            return
        if action is not Fault.RESET:
            self._send(connection, Reply(HALF_BODY), 2 * len(HALF_BODY))
        if action is Fault.TRUNCATE:
            return
        if action is Fault.RESET_MID_BODY:
            # Abort only once the client has read the half, so the reset
            # surfaces from `response.read()` and not from `open()`.
            self._halves_read.acquire(timeout=5)
        _abort(connection)

    def _send(self, connection: socket.socket, reply: Reply, declared: int) -> None:
        # Stamped when sent, as a real server does: a test may run minutes after
        # its replies were built, and some callers reject an old answer.
        headers = {
            "Content-Length": str(declared),
            "Date": formatdate(self._now(), usegmt=True),
            **reply.headers,
        }
        lines = [f"HTTP/1.1 {reply.http_status} Scripted", "Connection: close"]
        lines += [f"{name}: {value}" for name, value in headers.items()]
        connection.sendall("\r\n".join([*lines, "", ""]).encode() + reply.body)

    def transport(
        self, request: urllib.request.Request, *, timeout: float
    ) -> OpenedResponse:
        """Keep the production HTTPS rule, then connect to this server."""
        validate_https_url(request.full_url, label="request URL")
        opened = self.urlopen(request, timeout=timeout)
        return _SignallingResponse(opened, self._halves_read.release)

    def urlopen(
        self, target: urllib.request.Request | str, timeout: float
    ) -> OpenedResponse:
        """Stands in for `urllib.request.urlopen` in a self-contained script."""
        request = urllib.request.Request(target) if isinstance(target, str) else target
        parsed = urlsplit(request.full_url)
        port = self._listener.getsockname()[1]
        local = urllib.request.Request(
            parsed._replace(scheme="http", netloc=f"127.0.0.1:{port}").geturl(),
            data=request.data,
            method=request.get_method(),
            headers={**dict(request.header_items()), "Host": parsed.netloc},
        )
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        return opener.open(local, timeout=timeout)

    def client(self) -> HttpClient:
        return HttpClient(
            transport=self.transport,
            sleep=self.waits.append,
            monotonic=_stopped_clock,
            jitter=lambda: 1.0,
            log=self.log.append,
            now=self._now,
        )


class _SignallingResponse:
    """Delegates to the real response and reports each completed body read."""

    def __init__(self, opened: OpenedResponse, on_read: Callable[[], None]) -> None:
        self._opened = opened
        self._on_read = on_read
        self.status = opened.status
        self.headers = opened.headers

    def read1(self, n: int = -1, /) -> bytes:
        chunk = self._opened.read1(n)
        self._on_read()
        return chunk

    def close(self) -> None:
        self._opened.close()


class _CannedResponse:
    def __init__(self, reply: Reply) -> None:
        self._body = io.BytesIO(reply.body)
        self.status = reply.http_status
        self.headers = _message(reply.headers)

    def read1(self, n: int = -1, /) -> bytes:
        return self._body.read(n)

    def close(self) -> None:
        self._body.close()


def _message(headers: HttpHeaders) -> Message:
    message = Message()
    for name, value in headers.items():
        message[name] = value
    return message


@dataclass(frozen=True)
class Sent:
    """One request as it reached the transport."""

    request: urllib.request.Request
    timeout: float


def canned_client(
    *results: Reply | Exception,
    sent: list[Sent] | None = None,
    now: Callable[[], float] = time.time,
) -> HttpClient:
    """Plays `results` in order and repeats the last, without any connection."""
    remaining = list(results)

    def answer(request: urllib.request.Request, *, timeout: float) -> OpenedResponse:
        if sent is not None:
            sent.append(Sent(request, timeout))
        result = remaining.pop(0) if len(remaining) > 1 else remaining[0]
        return _answer_with(request, result)

    return _client_without_waits(answer, now)


def canned_routes(routes: Mapping[str, Reply | Exception]) -> HttpClient:
    """Always gives a URL the same result. Fails on a URL without one."""

    def answer(request: urllib.request.Request, *, timeout: float) -> OpenedResponse:
        del timeout
        if request.full_url not in routes:
            raise AssertionError(f"unexpected request: {request.full_url}")
        return _answer_with(request, routes[request.full_url])

    return _client_without_waits(answer, time.time)


def _answer_with(
    request: urllib.request.Request, result: Reply | Exception
) -> OpenedResponse:
    if isinstance(result, Exception):
        raise result
    if result.http_status >= 400:
        raise urllib.error.HTTPError(
            request.full_url,
            result.http_status,
            "",
            _message(result.headers),
            io.BytesIO(result.body),
        )
    return _CannedResponse(result)


def _client_without_waits(transport: Transport, now: Callable[[], float]) -> HttpClient:
    return HttpClient(
        transport=transport,
        sleep=lambda _seconds: None,
        monotonic=_stopped_clock,
        now=now,
    )


def canned_failure(result: Reply | Exception) -> NetworkFailure:
    """The error the production client raises for `result`."""
    try:
        canned_client(result).fetch("https://example.com/canned")
    except NetworkFailure as failure:
        return failure
    raise AssertionError(f"{result} is not a failure")

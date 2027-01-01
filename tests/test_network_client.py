"""Tests for the shared typed HTTP client (soldr#6004)."""

from __future__ import annotations

import errno
import http.client
import io
import re
import socket
import ssl
import sys
import time
import urllib.error
import urllib.request
from email.message import Message
from email.utils import formatdate
from pathlib import Path

import pytest

_SCRIPTS = Path(__file__).resolve().parents[1] / ".github" / "scripts"
if str(_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS))  # pyright: ignore[reportSysPathMutation]

from network_client import (  # noqa: E402
    FailureRecord,
    HttpClient,
    HttpHeaders,
    HttpMethod,
    HttpRequest,
    NetworkFailure,
    NetworkFailureKind,
    OpenedResponse,
    RetryPolicy,
    SafeRedirectHandler,
    classify_failure,
)
from network_faults import Fault, FaultServer, Reply, Script  # noqa: E402

URL = "https://one.invalid/files/tool.json"
MIRROR = "https://two.invalid/files/tool.json"
SECRET = "token-must-not-leak"


def http_error(status: int, headers: dict[str, str] | None = None) -> Exception:
    message = Message()
    for name, value in (headers or {}).items():
        message[name] = value
    return urllib.error.HTTPError(URL, status, "", message, io.BytesIO())


@pytest.mark.parametrize(
    ("error", "kind"),
    [
        (ConnectionResetError(), NetworkFailureKind.RESET),
        (ConnectionAbortedError(), NetworkFailureKind.RESET),
        (OSError(errno.ECONNRESET, "x"), NetworkFailureKind.RESET),
        (ssl.SSLError(errno.ECONNRESET, "x"), NetworkFailureKind.RESET),
        (http.client.RemoteDisconnected(""), NetworkFailureKind.RESET),
        (ssl.SSLEOFError(), NetworkFailureKind.RESET),
        (ConnectionRefusedError(), NetworkFailureKind.REFUSED),
        (TimeoutError(), NetworkFailureKind.TIMEOUT),
        (socket.gaierror(), NetworkFailureKind.DNS),
        (ssl.SSLCertVerificationError(), NetworkFailureKind.TLS),
        (http.client.IncompleteRead(b""), NetworkFailureKind.TRUNCATED_BODY),
        (OSError(errno.ENETUNREACH, "x"), NetworkFailureKind.OTHER),
        (http.client.BadStatusLine("x"), NetworkFailureKind.OTHER),
    ],
)
def test_transport_errors_classify_bare_and_inside_urlerror(
    error: Exception, kind: NetworkFailureKind
) -> None:
    assert classify_failure(error) is kind
    assert classify_failure(urllib.error.URLError(error)) is kind


@pytest.mark.parametrize(
    ("status", "headers", "kind"),
    [
        (404, {}, NetworkFailureKind.CLIENT_ERROR),
        (403, {}, NetworkFailureKind.CLIENT_ERROR),
        (403, {"Retry-After": "1"}, NetworkFailureKind.RATE_LIMITED),
        (408, {}, NetworkFailureKind.TIMEOUT),
        (429, {}, NetworkFailureKind.RATE_LIMITED),
        (403, {"X-RateLimit-Remaining": "0"}, NetworkFailureKind.RATE_LIMITED),
        (403, {"X-RateLimit-Remaining": "7"}, NetworkFailureKind.CLIENT_ERROR),
        (404, {"X-RateLimit-Remaining": "0"}, NetworkFailureKind.CLIENT_ERROR),
        (502, {}, NetworkFailureKind.SERVER_ERROR),
    ],
)
def test_http_statuses_classify(
    status: int, headers: dict[str, str], kind: NetworkFailureKind
) -> None:
    assert classify_failure(http_error(status, headers)) is kind


def test_rust_names_the_same_failure_kinds() -> None:
    root = Path(__file__).resolve().parents[1]
    source = root / "crates" / "soldr-core" / "src" / "core" / "network_error.rs"
    names = source.read_text(encoding="utf-8").split("fn as_str", 1)[1]
    names = names.split("fn from_status", 1)[0]
    rust = re.findall(r'Self::\w+ => "([a-z-]+)"', names)
    assert rust == [kind.value for kind in NetworkFailureKind]


def test_message_text_never_decides_the_kind() -> None:
    misleading = urllib.error.URLError("[Errno 104] Connection reset by peer")
    assert classify_failure(misleading) is NetworkFailureKind.OTHER


@pytest.mark.parametrize(
    ("first", "kind"),
    [
        (Fault.RESET, NetworkFailureKind.RESET),
        (Fault.RESET_MID_BODY, NetworkFailureKind.RESET),
        (Fault.TRUNCATE, NetworkFailureKind.TRUNCATED_BODY),
        (Reply(http_status=502), NetworkFailureKind.SERVER_ERROR),
    ],
)
def test_one_transient_failure_is_retried_and_both_outcomes_logged(
    first: Fault | Reply, kind: NetworkFailureKind
) -> None:
    with FaultServer({URL: [first, Reply(b"whole")]}) as server:
        assert server.client().fetch(URL).body == b"whole"
    assert server.hits[URL] == 2
    assert server.waits == [1.0]
    failed, succeeded = server.log
    assert f"GET one.invalid/files/tool.json failed: kind={kind.value}" in failed
    assert "attempt=1/5" in failed and "retrying in 1.0s" in failed
    assert "one.invalid/files/tool.json succeeded on attempt=2/5" in succeeded


def test_exhausted_attempts_name_everything_needed() -> None:
    with FaultServer({URL: [Fault.RESET]}) as server:
        with pytest.raises(NetworkFailure) as raised:
            server.client().fetch(URL, policy=RetryPolicy(attempts=3))
    record: FailureRecord = raised.value.record
    assert (record.kind, record.host, record.path, record.attempts) == (
        NetworkFailureKind.RESET,
        "one.invalid",
        "/files/tool.json",
        3,
    )
    assert "elapsed=" in str(raised.value)
    assert len(server.log) == 3 and "giving up" in server.log[-1]
    assert raised.value.__suppress_context__


def test_permanent_404_is_asked_once() -> None:
    with FaultServer({}) as server, pytest.raises(NetworkFailure) as raised:
        server.client().fetch(URL)
    assert raised.value.kind is NetworkFailureKind.CLIENT_ERROR
    assert raised.value.http_status == 404 and raised.value.is_answer
    assert server.hits[URL] == 1 and not server.waits


def test_secrets_reach_the_server_but_never_a_log_error_or_repr() -> None:
    request = HttpRequest(
        f"{URL}?sig={SECRET}",
        headers=HttpHeaders({"Authorization": f"Bearer {SECRET}"}),
    )
    with FaultServer({URL: [Fault.RESET]}) as server:
        with pytest.raises(NetworkFailure) as raised:
            server.client().fetch(request)
    assert SECRET in server.request_heads[0]
    visible = [*server.log, str(raised.value), repr(raised.value), repr(request)]
    assert SECRET not in "\n".join(visible)


def test_userinfo_is_refused_and_never_shown() -> None:
    with FaultServer({}) as server, pytest.raises(SystemExit) as raised:
        server.client().fetch(f"https://user:{SECRET}@one.invalid/x")
    assert SECRET not in "\n".join([*server.log, str(raised.value)])


def test_plain_http_is_refused_by_the_default_client() -> None:
    with pytest.raises(SystemExit, match="must be credential-free absolute HTTPS"):
        HttpClient().fetch("http://127.0.0.1:1/x")


@pytest.mark.parametrize("method", [HttpMethod.POST, HttpMethod.DELETE])
def test_a_write_is_sent_once_unless_the_caller_says_why(method: HttpMethod) -> None:
    with FaultServer({URL: [Fault.RESET, Reply(b"ok")]}) as server:
        with pytest.raises(NetworkFailure):
            server.client().fetch(HttpRequest(URL, method, body=b"x"))
        assert server.hits[URL] == 1
        safe = HttpRequest(URL, method, body=b"x", repeat_safe_because="same content")
        assert server.client().fetch(safe).body == b"ok"


def test_retry_after_is_honoured_in_both_forms() -> None:
    limited = Reply(http_status=429, headers=HttpHeaders({"Retry-After": "20"}))
    dated = Reply(
        http_status=503,
        headers=HttpHeaders({"Retry-After": formatdate(4102444800, usegmt=True)}),
    )
    with FaultServer({URL: [limited, Reply(b"ok")], MIRROR: [dated]}) as server:
        assert server.client().fetch(URL).body == b"ok"
        assert server.waits == [20.0]
        # A wait beyond the budget cannot succeed, so it fails now.
        with pytest.raises(NetworkFailure) as raised:
            server.client().fetch(MIRROR)
    assert raised.value.kind is NetworkFailureKind.SERVER_ERROR
    assert server.hits[MIRROR] == 1 and server.waits == [20.0]


def test_githubs_primary_rate_limit_waits_for_its_reset_time(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    now = int(time.time())
    monkeypatch.setattr(time, "time", lambda: now)

    def limited(reset_in: int) -> Reply:
        return Reply(
            http_status=403,
            headers=HttpHeaders(
                {
                    "X-RateLimit-Remaining": "0",
                    "X-RateLimit-Reset": str(now + reset_in),
                }
            ),
        )

    script = {URL: [limited(30), Reply(b"ok")], MIRROR: [limited(3000)]}
    with FaultServer(script) as server:
        assert server.client().fetch(URL).body == b"ok"
        assert server.waits == [30.0]
        with pytest.raises(NetworkFailure) as raised:
            server.client().fetch(MIRROR)
    assert raised.value.kind is NetworkFailureKind.RATE_LIMITED
    assert not raised.value.is_answer
    assert server.hits[MIRROR] == 1 and len(server.waits) == 1


def client_raising(error: Exception, log: list[str]) -> HttpClient:
    def transport(request: urllib.request.Request, *, timeout: float) -> OpenedResponse:
        del request, timeout
        raise urllib.error.URLError(error)

    return HttpClient(transport, lambda _secs: None, log=log.append)


def test_a_rejected_certificate_is_fatal_at_once_but_not_an_answer() -> None:
    log: list[str] = []
    with pytest.raises(NetworkFailure) as raised:
        client_raising(ssl.SSLCertVerificationError(), log).fetch(URL)
    assert raised.value.kind is NetworkFailureKind.TLS
    assert raised.value.record.attempts == 1 and len(log) == 1
    assert not raised.value.is_answer and not raised.value.record.retryable

    with pytest.raises(NetworkFailure) as raised:
        client_raising(ssl.SSLError(), log).fetch(URL, policy=RetryPolicy(attempts=3))
    assert raised.value.kind is NetworkFailureKind.TLS
    assert raised.value.record.attempts == 3


@pytest.mark.parametrize(
    ("error", "cause"),
    [
        (OSError(errno.ENETUNREACH, SECRET), "(OSError ENETUNREACH)"),
        (OSError(errno.EHOSTUNREACH, SECRET), "(OSError EHOSTUNREACH)"),
        (OSError(SECRET), "(OSError)"),
        # These carry library codes that only look like an errno.
        (ssl.SSLError(1, SECRET), "(SSLError)"),
        (socket.gaierror(8, SECRET), "(gaierror)"),
    ],
)
def test_the_symbolic_errno_is_logged_but_never_the_message(
    error: Exception, cause: str
) -> None:
    log: list[str] = []
    with pytest.raises(NetworkFailure):
        client_raising(error, log).fetch(URL, policy=RetryPolicy(attempts=2))
    assert len(log) == 2 and all(cause in line for line in log)
    assert SECRET not in "".join(log)


class FakeTime:
    """A clock that only `sleep` and timed-out connections advance."""

    def __init__(self) -> None:
        self.now = 0.0
        self.timeouts: list[float] = []

    def sleep(self, seconds: float) -> None:
        self.now += seconds

    def hang(
        self, request: urllib.request.Request, *, timeout: float
    ) -> OpenedResponse:
        del request
        self.timeouts.append(timeout)
        self.now += timeout
        raise TimeoutError

    def client(self, log: list[str]) -> HttpClient:
        return HttpClient(
            self.hang, self.sleep, lambda: self.now, lambda: 1.0, log.append
        )


def test_failover_and_retry_share_one_budget() -> None:
    clock, log = FakeTime(), []
    policy = RetryPolicy(attempts=5, timeout_secs=30, budget_secs=100)
    with pytest.raises(NetworkFailure) as raised:
        clock.client(log).fetch_first([URL, MIRROR], policy=policy)
    # Unbounded, this would be 2 URLs x 5 attempts x 30 s plus the waits.
    assert clock.now <= 100
    assert raised.value.kind is NetworkFailureKind.TIMEOUT
    assert raised.value.record.host == "two.invalid"
    assert any("one.invalid" in line for line in log)


def test_a_spent_deadline_opens_no_connection() -> None:
    clock = FakeTime()
    with pytest.raises(NetworkFailure) as raised:
        clock.client([]).fetch(URL, deadline=0.0)
    assert raised.value.record.attempts == 0 and not clock.timeouts


def test_fetch_first_uses_the_next_url_after_a_404() -> None:
    with FaultServer({MIRROR: [Reply(b"mirror")]}) as server:
        response = server.client().fetch_first([URL, MIRROR])
    assert (response.url, response.body) == (MIRROR, b"mirror")
    assert server.hits[URL] == 1 and not server.waits


def test_head_has_a_length_but_no_body() -> None:
    with FaultServer(
        {URL: [Reply(headers=HttpHeaders({"Content-Length": "9"}))]}
    ) as server:
        response = server.client().fetch(HttpRequest(URL, HttpMethod.HEAD))
    assert response.headers["content-length"] == "9" and response.body == b""


def test_a_single_attempt_needs_a_reason() -> None:
    with pytest.raises(ValueError, match="must say why"):
        RetryPolicy(attempts=1)
    with pytest.raises(ValueError, match="must say why"):
        RetryPolicy.once(" ", timeout_secs=5)
    assert RetryPolicy.once("fail-fast probe", timeout_secs=5).budget_secs == 5


@pytest.mark.parametrize(
    ("target", "kept"),
    [("https://one.invalid/next", True), ("https://storage.invalid/blob", False)],
)
def test_a_redirect_to_another_host_drops_the_token(target: str, kept: bool) -> None:
    request = urllib.request.Request(URL, headers={"Authorization": SECRET})
    redirected = SafeRedirectHandler().redirect_request(
        request, io.BytesIO(), 302, "Found", Message(), target
    )
    assert redirected is not None
    assert redirected.has_header("Authorization") is kept


# --- Downloads, bounded reads and refused bodies (soldr#6006) ---------------

FILE_URL = "https://example.com/file"
DOWNLOAD = RetryPolicy(attempts=3)


def test_download_starts_over_when_the_server_refuses_the_range(
    tmp_path: Path,
) -> None:
    script = Script(
        {FILE_URL: [Fault.RESET_MID_BODY, Reply(http_status=416), Reply(b"whole")]}
    )
    with FaultServer(script) as server:
        server.client().download(FILE_URL, tmp_path / "out", policy=DOWNLOAD)
    assert (tmp_path / "out").read_bytes() == b"whole"
    assert "range:" not in server.request_heads[2].lower()


def test_download_treats_a_short_file_as_a_network_failure(tmp_path: Path) -> None:
    with FaultServer(Script({FILE_URL: [Reply(b"short")]})) as server:
        with pytest.raises(NetworkFailure) as raised:
            server.client().download(
                FILE_URL, tmp_path / "out", policy=DOWNLOAD, expected_bytes=50
            )
    assert raised.value.kind is NetworkFailureKind.TRUNCATED_BODY


def test_download_never_retries_a_disk_error(tmp_path: Path) -> None:
    with FaultServer(Script({FILE_URL: [Reply(b"x")]})) as server:
        with pytest.raises(FileNotFoundError):
            server.client().download(
                FILE_URL, tmp_path / "missing" / "out", policy=DOWNLOAD
            )
    assert server.hits[FILE_URL] == 1


def test_a_long_body_is_cut_on_request_without_an_error() -> None:
    with FaultServer(Script({FILE_URL: [Reply(b"0123456789")]})) as server:
        request = HttpRequest(FILE_URL, keep_body_bytes=4)
        assert server.client().fetch(request).body == b"0123"


def test_a_refusal_keeps_its_body_out_of_the_message() -> None:
    with FaultServer(Script({FILE_URL: [Reply(b"why not", 404)]})) as server:
        with pytest.raises(NetworkFailure) as raised:
            server.client().fetch(FILE_URL)
    assert raised.value.answer_body == b"why not"
    assert "why not" not in str(raised.value)


def test_within_does_not_wait_twice_for_a_server_that_hangs() -> None:
    now = [0.0]
    sent: list[float] = []

    def hang(request: urllib.request.Request, *, timeout: float) -> OpenedResponse:
        del request
        sent.append(timeout)
        now[0] += timeout
        raise TimeoutError

    client = HttpClient(transport=hang, sleep=lambda _s: None, monotonic=lambda: now[0])
    with pytest.raises(NetworkFailure):
        client.fetch(FILE_URL, policy=RetryPolicy.within(20))
    assert sent == [20]
    assert now == [20]

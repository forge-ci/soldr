"""CI scripts survive one network error and stay honest in an outage (soldr#6006).

One reset must not change an answer. A lasting outage keeps each script's
fallback and says what failed. Above all, no answer never counts as a yes.
"""

from __future__ import annotations

import hashlib
import json
import ssl
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType
from typing import Callable, NoReturn

import pytest
from conftest import load_script_module
from network_faults import (
    Fault,
    FaultServer,
    HttpClient,
    NetworkFailure,
    Reply,
    Sent,
    canned_client,
)

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / ".github" / "scripts"
ACTION = ROOT / ".github" / "actions" / "setup-soldr"
REPO = "forge-ci/soldr"
API = f"https://api.github.com/repos/{REPO}"
SHA = "a" * 40


def _load(name: str) -> ModuleType:
    return load_script_module(SCRIPTS / f"{name}.py", f"reads_{name}")


mode = _load("ci_mode")
summary = _load("ci_summary")
reasons = _load("ci_failure_reasons")
budget = _load("check_cache_budget")
audit = _load("settings_audit")
signer = _load("sign_pr_attestation")
pin = _load("verify_setup_soldr_pin")
cancel = _load("cancel_superseded")
catalogue = _load("catalogue_http")
query = _load("toolchain_asset_query")
installer = _load("install_catalogued_tools")
route = _load("forge_route")
env_probe = _load("forge_env")
verifier = _load("verify_owner_attestation")
external = _load("owner_external_attestation")
transfer = _load("forge_artifact_transfer")
action_network = load_script_module(ACTION / "_network.py", "_network")
s3 = load_script_module(ACTION / "s3_cache.py", "reads_s3_cache")
resolve = load_script_module(ACTION / "resolve_setup.py", "reads_resolve_setup")
rustup = load_script_module(ACTION / "ensure_rust_toolchain.py", "reads_rustup")

EVENT = {
    "number": 12,
    "pull_request": {
        "head": {"sha": SHA},
        "base": {"repo": {"full_name": REPO}},
        "user": {"login": "writer"},
        "labels": [],
    },
}
PERMISSION_URL = f"{API}/collaborators/writer/permission"


def _json(value: object) -> Reply:
    return Reply(json.dumps(value).encode())


GRANTED = _json({"permission": "write", "user": {"login": "writer"}})


@dataclass(frozen=True)
class Read:
    """One network read, and what its caller sees when the network is down."""

    module: ModuleType
    url: str
    reply: Reply
    call: Callable[[HttpClient], object]
    answer: object
    outage: object
    """A fallback value, or the exception type that reaches the caller."""


READS = [
    Read(
        mode,
        PERMISSION_URL,
        GRANTED,
        lambda http: mode.lookup_author_permission(EVENT, REPO, "t", http=http),
        "write",
        None,
    ),
    Read(
        mode,
        f"{API}/pulls/12",
        _json({**EVENT["pull_request"], "number": 12, "state": "open"}),
        lambda http: (
            mode.lookup_current_pull_request(EVENT, REPO, "t", http=http) is not None
        ),
        True,
        False,
    ),
    Read(
        summary,
        f"{API}/actions/runs/1/attempts/1/jobs",
        _json({"jobs": []}),
        lambda http: summary.list_run_attempt_jobs(REPO, "1", "1", "t", http=http),
        [],
        NetworkFailure,
    ),
    Read(
        reasons,
        f"{API}/actions/jobs/1/logs",
        Reply(b"the log"),
        lambda http: reasons.fetch_log(REPO, 1, "t", http=http),
        "the log",
        NetworkFailure,
    ),
    Read(
        budget,
        f"{API}/actions/caches",
        Reply(b"{}"),
        lambda http: budget._github_api_request(
            "GET", f"{API}/actions/caches", "t", http=http
        ),
        "{}",
        NetworkFailure,
    ),
    Read(
        audit,
        API,
        _json({"id": 1}),
        lambda http: audit.http_fetch("t", http=http)(f"/repos/{REPO}"),
        {"id": 1},
        audit.Unreadable,
    ),
    Read(
        signer,
        f"{API}/pulls/12",
        _json({"id": 1}),
        lambda http: signer.github_api_fetch(f"{API}/pulls/12", "t", http=http),
        signer.ApiResponse(200, {"id": 1}),
        signer.ApiResponse(0, {}),
    ),
    Read(
        pin,
        f"{API}/issues",
        _json([]),
        lambda http: pin.github_api("GET", f"/repos/{REPO}/issues", "t", http=http),
        [],
        RuntimeError,
    ),
    Read(
        cancel,
        f"{API}/actions/runs/1",
        _json({"id": 1}),
        lambda http: cancel.api(f"repos/{REPO}/actions/runs/1", http=http),
        {"id": 1},
        NetworkFailure,
    ),
    Read(
        catalogue,
        catalogue.DEFAULT_TOOLCHAIN_REDIRECT_URL,
        _json({"schema_version": 1, "toolchain": {"origins": ["https://a.example"]}}),
        lambda http: catalogue.fetch_redirect_origins(
            catalogue.DEFAULT_TOOLCHAIN_REDIRECT_URL, http=http
        ),
        ["https://a.example"],
        None,
    ),
    Read(
        query,
        "https://a.example/m.json",
        Reply(b"{}"),
        lambda http: query.fetch_bytes("https://a.example/m.json", http=http),
        b"{}",
        query.NetworkFetchError,
    ),
    Read(
        installer,
        "https://a.example/m.json",
        Reply(b"{}"),
        lambda http: installer.fetch_bytes(
            "https://a.example/m.json", label="m", http=http
        ),
        b"{}",
        installer.OriginFetchError,
    ),
]
each_read = pytest.mark.parametrize(
    "read", READS, ids=lambda read: f"{read.module.__name__}:{read.url[8:60]}"
)


@pytest.fixture(autouse=True)
def _token(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("GH_TOKEN", "t")


@each_read
@pytest.mark.parametrize("fault", [Fault.RESET, Reply(http_status=502)])
def test_one_failure_does_not_change_the_answer(
    read: Read, fault: Fault | Reply
) -> None:
    with FaultServer({read.url: [fault, read.reply]}) as server:
        assert read.call(server.client()) == read.answer
    assert server.hits[read.url] == 2


def test_replies_are_as_old_as_the_request_and_not_the_import() -> None:
    """In a long suite this runs minutes after GRANTED was built (PR #6014)."""
    late = time.time() + 120
    with FaultServer({PERMISSION_URL: [GRANTED]}, now=lambda: late) as server:
        permission = mode.lookup_author_permission(
            EVENT, REPO, "t", http=server.client()
        )
    assert permission == "write"


@each_read
def test_an_outage_keeps_the_fallback_and_says_why(read: Read) -> None:
    with FaultServer({read.url: [Fault.RESET]}) as server:
        http = server.client()
        if isinstance(read.outage, type):
            with pytest.raises(read.outage):
                read.call(http)
        else:
            assert read.call(http) == read.outage
    last = server.log[-1]
    host = read.url.split("/")[2]
    assert host in last and "kind=reset" in last and "attempt=3/3" in last


@pytest.mark.parametrize("url", [PERMISSION_URL])
@pytest.mark.parametrize("fault", [Fault.RESET, Reply(http_status=502), Fault.TRUNCATE])
def test_an_unanswered_permission_check_never_grants_trust(
    url: str, fault: Fault | Reply
) -> None:
    with FaultServer({url: [fault]}) as server:
        permission = mode.lookup_author_permission(
            EVENT, REPO, "t", http=server.client()
        )
    assert permission is None
    chosen = mode.select_mode("pull_request", EVENT, "", author_permission=permission)
    assert chosen.mode is mode.CiMode.FULL
    trust = verifier.classify_contributor_trust(permission or "unknown")
    assert trust is verifier.ContributorTrust.EXTERNAL


WRITES = [
    (
        f"{API}/actions/runs/1/cancel",
        lambda http: cancel.api(
            f"repos/{REPO}/actions/runs/1/cancel", "POST", http=http
        ),
    ),
    (
        f"{API}/actions/runs/1/force-cancel",
        lambda http: summary.force_cancel_run(REPO, "1", "t", http=http),
    ),
    (
        f"{API}/issues",
        lambda http: pin.github_api(
            "POST", f"/repos/{REPO}/issues", "t", {"title": "x"}, http=http
        ),
    ),
]


@pytest.mark.parametrize(
    ("url", "call"), WRITES, ids=["cancel", "force-cancel", "issue"]
)
def test_writes_are_sent_once(
    url: str,
    call: Callable[[HttpClient], object],
) -> None:
    with FaultServer({url: [Fault.RESET]}) as server:
        with pytest.raises((NetworkFailure, RuntimeError)):
            call(server.client())
    assert server.hits[url] == 1


def test_the_route_probe_asks_once() -> None:
    with FaultServer({route.STATUS_URL: [Fault.RESET]}) as server:
        with pytest.raises(NetworkFailure):
            route.fetch_pool_status("forge-ci", http=server.client())
    assert server.hits[route.STATUS_URL] == 1


@pytest.mark.parametrize(
    ("result", "healthy"),
    [
        (Reply(), True),
        (Reply(http_status=404), True),
        (Reply(http_status=503), False),
        (ConnectionResetError(), False),
    ],
)
def test_the_mirror_probe_asks_once(result: Reply | Exception, healthy: bool) -> None:
    sent: list[Sent] = []
    http = canned_client(result, sent=sent)
    url = "http://10.0.0.1:8080/index/"
    assert env_probe._probe_mirror_url(url, http=http) is healthy
    assert len(sent) == 1


# --- Self-contained copies of the rules -------------------------------------


def _verifier_network(server: FaultServer) -> object:
    return external.ApiNetwork(
        server.urlopen, sleep=lambda _seconds: None, monotonic=lambda: 0.0
    )


def _action_network(server: FaultServer) -> object:
    return action_network.Network(
        server.urlopen, sleep=lambda _seconds: None, monotonic=lambda: 0.0
    )


@pytest.mark.parametrize("fault", [Fault.RESET, Reply(http_status=502)])
def test_isolated_verifier_retries_within_its_timeout(fault: Fault | Reply) -> None:
    with FaultServer({API: [fault, _json({"id": 1})]}) as server:
        assert external.github_api_fetch(
            API, "t", network=_verifier_network(server)
        ) == (200, {"id": 1})


@pytest.mark.parametrize(
    ("fault", "status", "hits"),
    [
        (Fault.RESET, 0, 3),
        (Fault.TRUNCATE, 0, 3),
        (Reply(http_status=502), 502, 3),
        (Reply(b"not json"), 0, 1),
        (Reply(http_status=404), 404, 1),
    ],
)
def test_isolated_verifier_never_turns_no_answer_into_a_yes(
    fault: Fault | Reply,
    status: int,
    hits: int,
    capsys: pytest.CaptureFixture[str],
) -> None:
    with FaultServer({API: [fault]}) as server:
        assert external.github_api_fetch(
            f"{API}?secret=1", "tok", network=_verifier_network(server)
        ) == (status, {})
    assert server.hits[API] == hits
    err = capsys.readouterr().err
    assert "secret" not in err and "tok" not in err
    if hits == 3:
        assert "api.github.com" in err and "attempt=3/3" in err


def _certificate_error() -> ssl.SSLCertVerificationError:
    # OpenSSL fills in `reason` like this; it is a string, not an exception.
    error = ssl.SSLCertVerificationError(1, "certificate verify failed")
    error.reason = "CERTIFICATE_VERIFY_FAILED"
    return error


@pytest.mark.parametrize("wrapped", [True, False])
def test_isolated_verifier_tries_a_bad_certificate_once(
    wrapped: bool, capsys: pytest.CaptureFixture[str]
) -> None:
    error = _certificate_error()
    timeouts: list[float] = []

    def refuse(_request: urllib.request.Request, /, *, timeout: float) -> NoReturn:
        timeouts.append(timeout)
        raise urllib.error.URLError(error) if wrapped else error

    network = external.ApiNetwork(
        refuse, sleep=lambda _seconds: None, monotonic=lambda: 0.0
    )
    assert external.github_api_fetch(API, "t", network=network) == (0, {})
    assert len(timeouts) == 1
    assert "failed: SSLCertVerificationError attempt=1/3" in capsys.readouterr().err


S3_URL = "https://s3.example/bucket/key"


@pytest.mark.parametrize("fault", [Fault.RESET, Fault.TRUNCATE, Reply(http_status=503)])
def test_s3_reads_are_repeated(fault: Fault | Reply) -> None:
    with FaultServer({S3_URL: [fault, Reply(b"archive")]}) as server:
        reply = s3.urllib_transport(
            "GET", S3_URL, s3.HeaderMap(), None, network=_action_network(server)
        )
    assert (reply.status, reply.body) == (200, b"archive")


def test_s3_statuses_are_returned_and_writes_are_sent_once() -> None:
    with FaultServer({S3_URL: [Reply(http_status=404)]}) as server:
        assert (
            s3.urllib_transport(
                "GET", S3_URL, s3.HeaderMap(), None, network=_action_network(server)
            ).status
            == 404
        )
        assert server.hits[S3_URL] == 1
    with FaultServer({S3_URL: [Reply(http_status=503)]}) as server:
        assert (
            s3.urllib_transport(
                "GET", S3_URL, s3.HeaderMap(), None, network=_action_network(server)
            ).status
            == 503
        )
        assert server.hits[S3_URL] == 3
        assert (
            s3.urllib_transport(
                "PUT", S3_URL, s3.HeaderMap(), b"x", network=_action_network(server)
            ).status
            == 503
        )
        assert server.hits[S3_URL] == 4
    with FaultServer({S3_URL: [Fault.RESET]}) as server:
        with pytest.raises(OSError):
            s3.urllib_transport(
                "PUT", S3_URL, s3.HeaderMap(), b"x", network=_action_network(server)
            )
        assert server.hits[S3_URL] == 1


@pytest.mark.parametrize("fault", [Fault.RESET, Fault.TRUNCATE])
def test_rustup_download_is_repeated_and_never_left_partial(
    fault: Fault, tmp_path: Path
) -> None:
    url = rustup.rustup_init_url()
    with FaultServer({url: [fault, Reply(b"rustup")]}) as server:
        assert (
            rustup.download_rustup_init(
                tmp_path, network=_action_network(server)
            ).read_bytes()
            == b"rustup"
        )
    out = tmp_path / "second"
    out.mkdir()
    with FaultServer({url: [fault]}) as server:
        with pytest.raises(RuntimeError, match="attempt=3/3"):
            rustup.download_rustup_init(out, network=_action_network(server))
    assert list(out.iterdir()) == []


def test_latest_release_lookup_keeps_its_fallback(
    capsys: pytest.CaptureFixture[str],
) -> None:
    url = f"{API}/releases/latest"
    with FaultServer({url: [Fault.RESET, _json({"tag_name": "v1.2.3"})]}) as server:
        assert (
            resolve.resolve_latest_soldr_release(REPO, network=_action_network(server))
            == "1.2.3"
        )
    with FaultServer({url: [Fault.RESET]}) as server:
        assert (
            resolve.resolve_latest_soldr_release(REPO, network=_action_network(server))
            == ""
        )
    err = capsys.readouterr().err
    assert "kind=reset" in err and "api.github.com" in err and "attempt=3/3" in err


def test_action_reads_do_not_start_again_after_their_timeout() -> None:
    clock = iter([0.0, 31.0])
    network = action_network.Network(monotonic=lambda: next(clock))
    calls: list[int] = []

    def hang() -> None:
        calls.append(1)
        raise TimeoutError

    with pytest.raises(action_network.NetworkError):
        action_network.read(API, hang, window_secs=30, network=network)
    assert len(calls) == 1


def test_transfer_script_names_the_kind_without_the_signed_url(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    url = "https://r2.example/blob"
    with FaultServer({url: [Fault.RESET, Reply(b"data")]}) as server:
        result = transfer._download_plain(
            f"{url}?sig=secret",
            tmp_path / "out",
            urlopen=server.urlopen,
            wait=lambda _seconds: None,
        )
    assert result.sha256 == hashlib.sha256(b"data").hexdigest()
    err = capsys.readouterr().err
    assert "kind=reset" in err and "secret" not in err

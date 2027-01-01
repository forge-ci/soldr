"""CI scripts survive one network error and stay honest in an outage (soldr#6006).

One reset must not change an answer. A lasting outage keeps each script's
fallback and says what failed. Above all, no answer never counts as a yes.
"""

from __future__ import annotations

import hashlib
import json
import time
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType
from typing import Callable

import pytest
from conftest import load_script_module
from network_faults import (
    Fault,
    FaultServer,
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
    call: Callable[[], object]
    answer: object
    outage: object
    """A fallback value, or the exception type that reaches the caller."""


READS = [
    Read(
        mode,
        PERMISSION_URL,
        GRANTED,
        lambda: mode.lookup_author_permission(EVENT, REPO, "t"),
        "write",
        None,
    ),
    Read(
        mode,
        f"{API}/pulls/12",
        _json({**EVENT["pull_request"], "number": 12, "state": "open"}),
        lambda: mode.lookup_current_pull_request(EVENT, REPO, "t") is not None,
        True,
        False,
    ),
    Read(
        summary,
        f"{API}/actions/runs/1/attempts/1/jobs",
        _json({"jobs": []}),
        lambda: summary.list_run_attempt_jobs(REPO, "1", "1", "t"),
        [],
        NetworkFailure,
    ),
    Read(
        reasons,
        f"{API}/actions/jobs/1/logs",
        Reply(b"the log"),
        lambda: reasons.fetch_log(REPO, 1, "t"),
        "the log",
        NetworkFailure,
    ),
    Read(
        budget,
        f"{API}/actions/caches",
        Reply(b"{}"),
        lambda: budget._github_api_request("GET", f"{API}/actions/caches", "t"),
        "{}",
        NetworkFailure,
    ),
    Read(
        audit,
        API,
        _json({"id": 1}),
        lambda: audit.http_fetch("t")(f"/repos/{REPO}"),
        {"id": 1},
        audit.Unreadable,
    ),
    Read(
        signer,
        f"{API}/pulls/12",
        _json({"id": 1}),
        lambda: signer.github_api_fetch(f"{API}/pulls/12", "t"),
        signer.ApiResponse(200, {"id": 1}),
        signer.ApiResponse(0, {}),
    ),
    Read(
        pin,
        f"{API}/issues",
        _json([]),
        lambda: pin.github_api("GET", f"/repos/{REPO}/issues", "t"),
        [],
        RuntimeError,
    ),
    Read(
        cancel,
        f"{API}/actions/runs/1",
        _json({"id": 1}),
        lambda: cancel.api(f"repos/{REPO}/actions/runs/1"),
        {"id": 1},
        NetworkFailure,
    ),
    Read(
        catalogue,
        catalogue.DEFAULT_TOOLCHAIN_REDIRECT_URL,
        _json({"schema_version": 1, "toolchain": {"origins": ["https://a.example"]}}),
        lambda: catalogue.fetch_redirect_origins(
            catalogue.DEFAULT_TOOLCHAIN_REDIRECT_URL
        ),
        ["https://a.example"],
        None,
    ),
    Read(
        query,
        "https://a.example/m.json",
        Reply(b"{}"),
        lambda: query.fetch_bytes("https://a.example/m.json"),
        b"{}",
        query.NetworkFetchError,
    ),
    Read(
        installer,
        "https://a.example/m.json",
        Reply(b"{}"),
        lambda: installer.fetch_bytes("https://a.example/m.json", label="m"),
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
    read: Read, fault: Fault | Reply, monkeypatch: pytest.MonkeyPatch
) -> None:
    with FaultServer({read.url: [fault, read.reply]}) as server:
        monkeypatch.setattr(read.module, "HTTP", server.client())
        assert read.call() == read.answer
    assert server.hits[read.url] == 2


def test_replies_are_as_old_as_the_request_and_not_the_import(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """In a long suite this runs minutes after GRANTED was built (PR #6014)."""
    late = time.time() + 120
    monkeypatch.setattr(time, "time", lambda: late)
    with FaultServer({PERMISSION_URL: [GRANTED]}) as server:
        monkeypatch.setattr(mode, "HTTP", server.client())
        assert mode.lookup_author_permission(EVENT, REPO, "t") == "write"


@each_read
def test_an_outage_keeps_the_fallback_and_says_why(
    read: Read, monkeypatch: pytest.MonkeyPatch
) -> None:
    with FaultServer({read.url: [Fault.RESET]}) as server:
        monkeypatch.setattr(read.module, "HTTP", server.client())
        if isinstance(read.outage, type):
            with pytest.raises(read.outage):
                read.call()
        else:
            assert read.call() == read.outage
    last = server.log[-1]
    host = read.url.split("/")[2]
    assert host in last and "kind=reset" in last and "attempt=3/3" in last


@pytest.mark.parametrize("url", [PERMISSION_URL])
@pytest.mark.parametrize("fault", [Fault.RESET, Reply(http_status=502), Fault.TRUNCATE])
def test_an_unanswered_permission_check_never_grants_trust(
    url: str, fault: Fault | Reply, monkeypatch: pytest.MonkeyPatch
) -> None:
    with FaultServer({url: [fault]}) as server:
        monkeypatch.setattr(mode, "HTTP", server.client())
        permission = mode.lookup_author_permission(EVENT, REPO, "t")
    assert permission is None
    chosen = mode.select_mode("pull_request", EVENT, "", author_permission=permission)
    assert chosen.mode is mode.CiMode.FULL
    trust = verifier.classify_contributor_trust(permission or "unknown")
    assert trust is verifier.ContributorTrust.EXTERNAL


WRITES = [
    (
        cancel,
        f"{API}/actions/runs/1/cancel",
        lambda: cancel.api(f"repos/{REPO}/actions/runs/1/cancel", "POST"),
    ),
    (
        summary,
        f"{API}/actions/runs/1/force-cancel",
        lambda: summary.force_cancel_run(REPO, "1", "t"),
    ),
    (
        pin,
        f"{API}/issues",
        lambda: pin.github_api("POST", f"/repos/{REPO}/issues", "t", {"title": "x"}),
    ),
]


@pytest.mark.parametrize(
    ("module", "url", "call"), WRITES, ids=["cancel", "force-cancel", "issue"]
)
def test_writes_are_sent_once(
    module: ModuleType,
    url: str,
    call: Callable[[], object],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with FaultServer({url: [Fault.RESET]}) as server:
        monkeypatch.setattr(module, "HTTP", server.client())
        with pytest.raises((NetworkFailure, RuntimeError)):
            call()
    assert server.hits[url] == 1


def test_the_route_probe_asks_once(monkeypatch: pytest.MonkeyPatch) -> None:
    with FaultServer({route.STATUS_URL: [Fault.RESET]}) as server:
        monkeypatch.setattr(route, "HTTP", server.client())
        with pytest.raises(NetworkFailure):
            route.fetch_pool_status("forge-ci")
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
def test_the_mirror_probe_asks_once(
    result: Reply | Exception, healthy: bool, monkeypatch: pytest.MonkeyPatch
) -> None:
    sent: list[Sent] = []
    monkeypatch.setattr(env_probe, "MIRROR_HTTP", canned_client(result, sent=sent))
    assert env_probe._probe_mirror_url("http://10.0.0.1:8080/index/") is healthy
    assert len(sent) == 1


# --- Self-contained copies of the rules -------------------------------------


def _use_server(server: FaultServer, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(urllib.request, "urlopen", server.urlopen)
    monkeypatch.setattr(time, "sleep", lambda _seconds: None)
    # These scripts read the clock themselves; a slow machine spends no budget.
    monkeypatch.setattr(time, "monotonic", lambda: 0.0)


@pytest.mark.parametrize("fault", [Fault.RESET, Reply(http_status=502)])
def test_isolated_verifier_retries_within_its_timeout(
    fault: Fault | Reply, monkeypatch: pytest.MonkeyPatch
) -> None:
    with FaultServer({API: [fault, _json({"id": 1})]}) as server:
        _use_server(server, monkeypatch)
        assert verifier.github_api_fetch(API, "t") == (200, {"id": 1})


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
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    with FaultServer({API: [fault]}) as server:
        _use_server(server, monkeypatch)
        assert verifier.github_api_fetch(f"{API}?secret=1", "tok") == (status, {})
    assert server.hits[API] == hits
    err = capsys.readouterr().err
    assert "secret" not in err and "tok" not in err
    if hits == 3:
        assert "api.github.com" in err and "attempt=3/3" in err


S3_URL = "https://s3.example/bucket/key"


@pytest.mark.parametrize("fault", [Fault.RESET, Fault.TRUNCATE, Reply(http_status=503)])
def test_s3_reads_are_repeated(
    fault: Fault | Reply, monkeypatch: pytest.MonkeyPatch
) -> None:
    with FaultServer({S3_URL: [fault, Reply(b"archive")]}) as server:
        _use_server(server, monkeypatch)
        reply = s3.urllib_transport("GET", S3_URL, s3.HeaderMap(), None)
    assert (reply.status, reply.body) == (200, b"archive")


def test_s3_statuses_are_returned_and_writes_are_sent_once(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with FaultServer({S3_URL: [Reply(http_status=404)]}) as server:
        _use_server(server, monkeypatch)
        assert s3.urllib_transport("GET", S3_URL, s3.HeaderMap(), None).status == 404
        assert server.hits[S3_URL] == 1
    with FaultServer({S3_URL: [Reply(http_status=503)]}) as server:
        _use_server(server, monkeypatch)
        assert s3.urllib_transport("GET", S3_URL, s3.HeaderMap(), None).status == 503
        assert server.hits[S3_URL] == 3
        assert s3.urllib_transport("PUT", S3_URL, s3.HeaderMap(), b"x").status == 503
        assert server.hits[S3_URL] == 4
    with FaultServer({S3_URL: [Fault.RESET]}) as server:
        _use_server(server, monkeypatch)
        with pytest.raises(OSError):
            s3.urllib_transport("PUT", S3_URL, s3.HeaderMap(), b"x")
        assert server.hits[S3_URL] == 1


@pytest.mark.parametrize("fault", [Fault.RESET, Fault.TRUNCATE])
def test_rustup_download_is_repeated_and_never_left_partial(
    fault: Fault, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    url = rustup.rustup_init_url()
    with FaultServer({url: [fault, Reply(b"rustup")]}) as server:
        _use_server(server, monkeypatch)
        assert rustup.download_rustup_init(tmp_path).read_bytes() == b"rustup"
    out = tmp_path / "second"
    out.mkdir()
    with FaultServer({url: [fault]}) as server:
        _use_server(server, monkeypatch)
        with pytest.raises(RuntimeError, match="attempt=3/3"):
            rustup.download_rustup_init(out)
    assert list(out.iterdir()) == []


def test_latest_release_lookup_keeps_its_fallback(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    url = f"{API}/releases/latest"
    with FaultServer({url: [Fault.RESET, _json({"tag_name": "v1.2.3"})]}) as server:
        _use_server(server, monkeypatch)
        assert resolve.resolve_latest_soldr_release(REPO) == "1.2.3"
    with FaultServer({url: [Fault.RESET]}) as server:
        _use_server(server, monkeypatch)
        assert resolve.resolve_latest_soldr_release(REPO) == ""
    err = capsys.readouterr().err
    assert "kind=reset" in err and "api.github.com" in err and "attempt=3/3" in err


def test_action_reads_do_not_start_again_after_their_timeout(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = iter([0.0, 31.0])
    monkeypatch.setattr(action_network.time, "monotonic", lambda: next(clock))
    calls: list[int] = []

    def hang() -> None:
        calls.append(1)
        raise TimeoutError

    with pytest.raises(action_network.NetworkError):
        action_network.read(API, hang, window_secs=30)
    assert len(calls) == 1


def test_transfer_script_names_the_kind_without_the_signed_url(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    url = "https://r2.example/blob"
    with FaultServer({url: [Fault.RESET, Reply(b"data")]}) as server:
        _use_server(server, monkeypatch)
        result = transfer._download_plain(f"{url}?sig=secret", tmp_path / "out")
    assert result.sha256 == hashlib.sha256(b"data").hexdigest()
    err = capsys.readouterr().err
    assert "kind=reset" in err and "secret" not in err

"""NET-001: raw network calls in Python are rejected (soldr#6007)."""

from __future__ import annotations

from dataclasses import replace
from pathlib import Path

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
LINT = load_script_module(
    ROOT / ".github" / "scripts" / "network_access_lint.py", "network_access_lint"
)
RawCall = LINT.RawCall

# From fetch_release_support_binaries.py at d7dfbb442: the single attempt that
# failed Auto Release run 53147378239. `open_url` came through another module.
ESCAPED = """
import urllib.request
from catalogue_http import (
    open_url,
    validate_https_url,
)

def read_url(url: str, timeout: int) -> bytes:
    request = urllib.request.Request(url, headers={"Accept-Encoding": "identity"})
    with open_url(request, timeout=timeout) as response:
        return response.read()
"""
ONE_CALL = "import urllib.request\nurllib.request.urlopen(u)\n"


def calls(source: str) -> list[object]:
    return [site.call for site in LINT.find_sites(source)]


def test_the_call_that_failed_the_release_is_reported() -> None:
    imported, problem = LINT.check({"ci/x.py": ESCAPED}, allowed=())
    assert imported.startswith("ci/x.py:3: NET-001")
    assert problem.startswith("ci/x.py:10: NET-001 raw network call")
    assert "HttpClient().fetch(url)" in problem
    assert "\n" not in problem


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        ("import urllib.request as r\nr.urlopen(u)", [RawCall.URLOPEN]),
        ("from urllib import request\nrequest.urlretrieve(u)", [RawCall.URLRETRIEVE]),
        ("import urllib.request\nr = urllib.request\nr.urlopen(u)", [RawCall.URLOPEN]),
        (
            "from urllib.request import urlopen as get\nget(u)",
            [RawCall.URLOPEN, RawCall.URLOPEN],
        ),
        ("from urllib.request import *\nbuild_opener()", [RawCall.BUILD_OPENER]),
        (
            "import urllib.request\nf = urllib.request.urlopen\nf(u)",
            [RawCall.URLOPEN, RawCall.URLOPEN],
        ),
        (
            "import urllib.request\ndef g(f=urllib.request.urlopen): f(u)",
            [RawCall.URLOPEN],
        ),
        (
            "def g():\n    import http.client\n    http.client.HTTPSConnection(h)",
            [RawCall.HTTPS_CONNECTION],
        ),
        (
            "from http.client import HTTPConnection\nclass C(HTTPConnection): ...",
            [RawCall.HTTP_CONNECTION, RawCall.HTTP_CONNECTION],
        ),
        ("import socket as s\ns.create_connection(a)", [RawCall.CREATE_CONNECTION]),
        ("import requests\nrequests.get(u)\nrequests.post(u)", [RawCall.REQUESTS]),
        ("from requests.sessions import Session", [RawCall.REQUESTS]),
        ("import httpx", [RawCall.HTTPX]),
        ("from network_client import open_url", [RawCall.OPEN_URL]),
        ("import network_client as n\nn.open_lan_url(r)", [RawCall.OPEN_LAN_URL]),
        (
            "import network_client\nnetwork_client.SAFE_URL_OPENER.open(u)",
            [RawCall.SAFE_URL_OPENER],
        ),
    ],
)
def test_imports_aliases_and_bound_names_are_resolved(
    source: str, expected: list[object]
) -> None:
    assert calls(source) == expected


@pytest.mark.parametrize(
    "source",
    [
        "from network_client import HttpClient\nHttpClient().fetch(u)",
        "import urllib.request\nr = urllib.request.Request(u)",
        "import http.client\ntry: ...\nexcept http.client.HTTPException: ...",
        "import http.client\ndef f() -> http.client.HTTPConnection: ...",
        "import http.server\nhttp.server.HTTPServer(a, h)",
        "import socket\ns = socket.socket(socket.AF_UNIX)\ns.connect(p)",
        "import socket\nsocket.create_server(('127.0.0.1', 0))",
        "requests = [1]\nrequests.append(2)",
        "def urlopen(u): ...\nurlopen(u)",
        "x = 'urllib.request.urlopen(u)'  # urlopen(u)",
    ],
)
def test_local_ipc_servers_types_and_text_are_left_alone(source: str) -> None:
    assert calls(source) == []


@pytest.mark.parametrize(
    ("path", "scanned"),
    [
        ("ci/release.py", True),
        ("push", True),
        ("bench/run.py", True),
        ("tests/network_faults.py", False),
        ("crates/soldr-fetch/tests/fixtures/actions_cache_v4.py", False),
        (".github/scripts/test_catalogue_http.py", False),
        ("_vender/zccache/ci/ci_summary.py", False),
        ("README.md", False),
    ],
)
def test_scope(path: str, scanned: bool) -> None:
    assert LINT.is_scanned(path) is scanned


def test_exceptions_are_exact() -> None:
    entry = LINT.Allowed("ci/x.py", RawCall.URLOPEN, 1, "why")
    sources = LINT.Sources({"ci/x.py": ONE_CALL})
    assert LINT.check(sources, [entry]) == []

    extra = LINT.Sources({"ci/x.py": ONE_CALL + "urllib.request.urlopen(u)"})
    problems = LINT.check(extra, [entry])
    assert len(problems) == 2 and "(2 found, 1 allowed)" in problems[0]

    (stale,) = LINT.check(sources, [replace(entry, count=2)])
    assert "allows 2" in stale and "found 1" in stale
    (gone,) = LINT.check(LINT.Sources(), [entry])
    assert "found 0" in gone
    unused = LINT.Allowed("ci/x.py", RawCall.HTTPX, 1, "why")
    assert len(LINT.check(sources, [entry, unused])) == 1
    assert LINT.check(sources, [entry, entry])


def test_a_file_that_does_not_parse_fails() -> None:
    (problem,) = LINT.check({"ci/x.py": "create_connection\ndef"}, allowed=())
    assert "cannot parse" in problem


def test_the_tree_passes_and_every_exception_has_a_reason(
    capsys: pytest.CaptureFixture[str],
) -> None:
    assert LINT.main([]) == 0, capsys.readouterr().err
    assert all(len(entry.why) > 20 for entry in LINT.ALLOWED)

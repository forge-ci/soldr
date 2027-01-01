"""Release gates and registry reads survive one network error (soldr#6005).

A dropped connection or a 502 is no verdict about a release, so each read is
repeated. A server's "no" is a verdict, so it is taken at the first answer.
"""

from __future__ import annotations

import hashlib
import itertools
import json
import sys
from dataclasses import dataclass, replace
from pathlib import Path
from types import ModuleType
from typing import Callable

import pytest
from conftest import load_script_module
from network_faults import Fault, FaultServer, HttpClient, Reply, Script

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / ".github" / "scripts"
SHA = "a" * 40
REPO = "forge-ci/soldr"
API = f"https://api.github.com/repos/{REPO}"
PAYLOAD = b'{"versions": {}, "urls": []}'
NETWORK = "which is a network problem and not a verdict"
ANSWER = "the server answered no, which is not a network problem"


def _load(path: Path) -> ModuleType:
    return load_script_module(path, f"gates_{path.stem}")


full_ci = _load(SCRIPTS / "release_full_ci_gate.py")
promotion = _load(SCRIPTS / "release_promotion_gate.py")
preflight = _load(SCRIPTS / "pypi_preflight.py")
npm_recovery = _load(SCRIPTS / "validate_npm_release_recovery.py")
pypi_wheels = _load(SCRIPTS / "verify_pypi_wheels.py")
signing = _load(SCRIPTS / "sign_windows_release.py")
dev_gate = _load(SCRIPTS / "dev_build_gate.py")
candidate = _load(SCRIPTS / "ci_candidate.py")
detect = _load(SCRIPTS / "release_detect.py")
# release_detect reads through the `release_completeness` it imported.
completeness = sys.modules["release_completeness"]
front_door = _load(ROOT / "ci" / "release.py")
dylint_smoke = _load(ROOT / "ci" / "smoke_published_dylint.py")
artifact_smoke = _load(ROOT / "ci" / "smoke_release_artifacts.py")
guest_probe = _load(ROOT / "ci" / "windows_guest_probe.py")


@dataclass(frozen=True)
class Read:
    """One network read: where it goes and how the script makes it."""

    module: ModuleType
    url: str
    call: Callable[[HttpClient, Path], object]


DIGEST = hashlib.sha256(PAYLOAD).hexdigest()
URL = f"{API}/actions/runs/1"
READS = [
    Read(full_ci, URL, lambda http, _: full_ci.get_json(URL, "t", http=http)),
    Read(promotion, URL, lambda http, _: promotion.get_json(URL, "t", http=http)),
    Read(completeness, URL, lambda http, _: completeness.fetch_json(URL, http=http)),
    Read(
        npm_recovery, URL, lambda http, _: npm_recovery.fetch_json(URL, "t", http=http)
    ),
    Read(
        dev_gate,
        URL,
        lambda http, _: dev_gate._api(f"repos/{REPO}/actions/runs/1", http=http),
    ),
    Read(
        candidate,
        URL,
        lambda http, _: candidate.github_get(REPO, "actions/runs/1", "t", http=http),
    ),
    Read(
        preflight,
        "https://pypi.org/pypi/soldr/json",
        lambda http, _: preflight.fetch_project("soldr", http=http),
    ),
    Read(
        front_door,
        "https://registry.npmjs.org/soldr",
        lambda http, _: front_door.fetch_npm_versions("soldr", http=http),
    ),
    Read(
        dylint_smoke,
        dylint_smoke.PYPI_JSON,
        lambda http, _: dylint_smoke.fetch_pypi_bytes(
            dylint_smoke.PYPI_JSON, http=http
        ),
    ),
    Read(
        signing,
        signing.JSIGN_URL,
        lambda http, tmp: signing.fetch_jsign(tmp, expected_sha256=DIGEST, http=http),
    ),
    Read(
        artifact_smoke,
        "https://example.com/python.tar.gz",
        lambda http, tmp: artifact_smoke.download_verified(
            "https://example.com/python.tar.gz", tmp / "python", DIGEST, http=http
        ),
    ),
    Read(
        guest_probe,
        guest_probe.MINGIT_URL,
        lambda http, tmp: guest_probe._fetch_mingit(
            tmp, expected_sha256=DIGEST, http=http
        ),
    ),
]
each_read = pytest.mark.parametrize("read", READS, ids=lambda r: r.module.__name__)


@pytest.fixture(autouse=True)
def _environment(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("GH_TOKEN", "test-token")


@each_read
def test_a_502_and_a_reset_are_survived(read: Read, tmp_path: Path) -> None:
    actions = [Reply(http_status=502), Fault.RESET, Reply(PAYLOAD)]
    with FaultServer({read.url: actions}) as server:
        read.call(server.client(), tmp_path)
    assert server.hits[read.url] == 3


@each_read
def test_a_lasting_outage_fails_as_a_network_problem(
    read: Read, tmp_path: Path
) -> None:
    with FaultServer({read.url: [Fault.RESET]}) as server:
        with pytest.raises((Exception, SystemExit), match=NETWORK) as caught:
            read.call(server.client(), tmp_path)
    assert "kind=reset" in str(caught.value)
    assert server.hits[read.url] == 5


@each_read
def test_a_404_is_an_answer_and_is_not_repeated(read: Read, tmp_path: Path) -> None:
    with FaultServer({}) as server:
        with pytest.raises((Exception, SystemExit), match=ANSWER) as caught:
            read.call(server.client(), tmp_path)
    assert "HTTP 404" in str(caught.value)
    assert server.hits[read.url] == 1


# --- The full-CI gate end to end (the 2026-12-02 failure) -------------------

RUN = json.dumps(
    {
        "event": "workflow_dispatch",
        "path": ".github/workflows/ci.yml",
        "head_branch": "main",
        "repository": {"full_name": REPO},
        "display_title": f"CI full {SHA}",
        "status": "completed",
        "conclusion": "success",
        "html_url": "https://example.com/run",
    }
).encode()


def _jobs(*names: str, conclusion: str = "success") -> Reply:
    rows = [
        {"name": name, "status": "completed", "conclusion": conclusion}
        for name in names
    ]
    return Reply(json.dumps({"jobs": rows}).encode())


PROVEN = _jobs("CI mode", "Full coverage")


def _run_full_ci_gate(http: HttpClient, sha: str = SHA) -> int:
    argv = ["--candidate-sha", sha, "--ci-run-id", "1", "--repository", REPO]
    return full_ci.main(argv, http=http)


@pytest.mark.parametrize("fault", [Reply(http_status=502), Fault.RESET], ids=str)
@pytest.mark.parametrize("where", ["run", "jobs"])
def test_full_ci_gate_survives_one_fault(fault: Reply | Fault, where: str) -> None:
    script = Script({URL: [Reply(RUN)], f"{URL}/jobs": [PROVEN]})
    faulty = URL if where == "run" else f"{URL}/jobs"
    script[faulty] = [fault, *script[faulty]]
    with FaultServer(script) as server:
        assert _run_full_ci_gate(server.client()) == 0
    assert server.hits[faulty] == 2


def test_full_ci_gate_reads_every_page_through_a_fault() -> None:
    first = _jobs(*(f"job {n}" for n in range(100)))
    pages = [first, Reply(http_status=502), PROVEN]
    with FaultServer({URL: [Reply(RUN)], f"{URL}/jobs": pages}) as server:
        assert _run_full_ci_gate(server.client()) == 0
    assert "page=2" in server.request_heads[-1]


def test_full_ci_gate_does_not_repeat_a_real_refusal() -> None:
    failed = _jobs("CI mode", "Full coverage", conclusion="failure")
    with FaultServer({URL: [Reply(RUN)], f"{URL}/jobs": [failed]}) as server:
        with pytest.raises(full_ci.GateError) as caught:
            _run_full_ci_gate(server.client())
        with pytest.raises(full_ci.GateError):
            _run_full_ci_gate(server.client(), sha="b" * 40)
    assert "network" not in str(caught.value)
    assert server.hits == {URL: 2, f"{URL}/jobs": 2}


def test_full_ci_gate_pages_share_one_budget() -> None:
    """A listing that never ends stops at the gate's budget, not at the job's."""
    full_page = _jobs(*(f"job {n}" for n in range(100)))
    with FaultServer({URL: [Reply(RUN)], f"{URL}/jobs": [full_page]}) as server:
        # Every look at the clock takes one second.
        client = replace(server.client(), monotonic=itertools.count().__next__)
        with pytest.raises(OSError, match="kind=timeout"):
            _run_full_ci_gate(client)
    assert 1 < server.hits[f"{URL}/jobs"] < full_ci.PROOF_BUDGET_SECS


# --- Handled answers and messages -------------------------------------------


def test_promotion_gate_reports_an_outage_instead_of_a_traceback(
    capsys: pytest.CaptureFixture[str],
) -> None:
    argv = ["--run-id", "1", "--candidate-sha", SHA]
    argv += ["--repository", REPO, "--build-matrix", "[]"]
    with FaultServer({URL: [Fault.RESET]}) as server:
        assert promotion.main(argv, http=server.client()) == 1
    assert NETWORK in capsys.readouterr().err


def test_release_detect_reads_404_as_no_release_yet() -> None:
    with FaultServer({}) as server:
        assert detect.fetch_release_json("v1.2.3", http=server.client()) is None
    assert server.hits.total() == 1


def test_release_detect_never_reads_an_outage_as_no_release(
    capsys: pytest.CaptureFixture[str],
) -> None:
    url = f"https://api.github.com/repos/{detect.GITHUB_REPO}/releases/tags/v1.2.3"
    with FaultServer({url: [Reply(http_status=502)]}) as server:
        with pytest.raises(OSError, match=NETWORK):
            detect.fetch_release_json("v1.2.3", http=server.client())
        # PyPI answers 404 here, so the whole detection must stop cleanly.
        assert detect.main([], http=server.client()) == 1
    assert "HTTP 404" in capsys.readouterr().err


def test_visibility_probe_is_sent_once_because_the_poll_repeats_it() -> None:
    url = pypi_wheels.PYPI_JSON.format(version="1.2.3")
    with FaultServer({url: [Fault.RESET, Reply(PAYLOAD)]}) as server:
        first = pypi_wheels.fetch_published("1.2.3", http=server.client())
        assert server.hits[url] == 1
        second = pypi_wheels.fetch_published("1.2.3", http=server.client())
    assert first.error.kind is pypi_wheels.ProbeErrorKind.CONNECTION_ERROR
    assert second.status is pypi_wheels.ProbeStatus.OBSERVED


# --- Pinned downloads stay strict -------------------------------------------


def test_a_wrong_jsign_digest_is_fatal_at_once(tmp_path: Path) -> None:
    with FaultServer({signing.JSIGN_URL: [Reply(b"other"), Reply(PAYLOAD)]}) as server:
        with pytest.raises(signing.SigningError, match="sha256 mismatch"):
            signing.fetch_jsign(tmp_path, expected_sha256=DIGEST, http=server.client())
    assert server.hits[signing.JSIGN_URL] == 1
    assert not list(tmp_path.iterdir())


def test_an_oversize_guest_tool_is_refused_at_once(tmp_path: Path) -> None:
    with FaultServer({guest_probe.MINGIT_URL: [Reply(PAYLOAD)]}) as server:
        with pytest.raises(OSError, match="exceeds size limit"):
            guest_probe._fetch_mingit(
                tmp_path,
                expected_sha256=DIGEST,
                max_bytes=len(PAYLOAD) - 1,
                http=server.client(),
            )
    assert server.hits[guest_probe.MINGIT_URL] == 1
    assert not list(tmp_path.iterdir())

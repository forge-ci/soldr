"""soldr#2469 step 2.2: the PyPI wheel-visibility gate, out of YAML.

The inline block this replaces compared `len(urls)` against a literal `8`.
These tests pin the two things that changes: the expected set is derived from
the target contract, and the check is by filename rather than by count.
"""

from __future__ import annotations

import email.message
import importlib.util
import io
import json
import sys
import urllib.error
import urllib.request
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "verify_pypi_wheels.py"


def load_module():
    spec = importlib.util.spec_from_file_location("verify_pypi_wheels", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["verify_pypi_wheels"] = module
    spec.loader.exec_module(module)
    return module


MODULE = load_module()


def test_expected_wheels_come_from_the_contract() -> None:
    files = MODULE.expected_wheels("v1.2.3")
    contract_triples = MODULE.RELEASE_COMPLETENESS.included_triples()
    wheels = [name for name in files if name.endswith(".whl")]
    sdists = [name for name in files if name.endswith(".tar.gz")]
    assert len(wheels) == len(contract_triples)
    assert all(name.startswith("soldr-1.2.3-py3-none-") for name in wheels)
    assert sdists == ["soldr-1.2.3.tar.gz"]


def test_version_is_accepted_with_or_without_the_v_prefix() -> None:
    assert MODULE.expected_wheels("v1.2.3") == MODULE.expected_wheels("1.2.3")


def test_a_complete_set_reports_nothing_missing() -> None:
    assert MODULE.missing_wheels("v1.2.3", MODULE.expected_wheels("v1.2.3")) == []


def test_a_missing_wheel_is_named() -> None:
    expected = MODULE.expected_wheels("v1.2.3")
    missing = MODULE.missing_wheels("v1.2.3", expected[1:])
    assert missing == [expected[0]]


def test_the_right_count_of_wrong_wheels_does_not_satisfy_the_gate() -> None:
    """The 0.9.0 failure class: counts agreed while the set was wrong.

    The inline block asserted `count >= 8`, so eight files of any names
    passed. Checking by name is the whole point of the extraction.
    """
    expected = MODULE.expected_wheels("v1.2.3")
    decoys = [
        f"soldr-1.2.3-py3-none-bogus_{index}.whl" for index in range(len(expected))
    ]
    assert len(decoys) == len(expected)
    assert MODULE.missing_wheels("v1.2.3", decoys) == expected


def test_extra_unexpected_files_do_not_mask_a_missing_wheel() -> None:
    expected = MODULE.expected_wheels("v1.2.3")
    published = [
        *expected[1:],
        "soldr-1.2.3-extra.tar.gz",
        "soldr-1.2.3-py3-none-any.whl",
    ]
    assert MODULE.missing_wheels("v1.2.3", published) == [expected[0]]


def test_published_filenames_tolerates_a_malformed_payload() -> None:
    assert MODULE.published_filenames({}) == []
    assert MODULE.published_filenames({"urls": "not-a-list"}) == []
    assert MODULE.published_filenames({"urls": [{"no_filename": 1}, "junk"]}) == []
    assert MODULE.published_filenames({"urls": [{"filename": "a.whl"}]}) == ["a.whl"]


def test_polling_stops_as_soon_as_the_set_is_complete() -> None:
    expected = MODULE.expected_wheels("v1.2.3")
    calls: list[int] = []
    slept: list[float] = []

    def fetch(version: str) -> list[str]:
        assert version == "1.2.3", version
        calls.append(1)
        # Incomplete on the first look, complete on the second.
        return expected[1:] if len(calls) == 1 else expected

    missing = MODULE.wait_for_wheels(
        "v1.2.3",
        max_attempts=10,
        deadline_seconds=1e9,
        poll_seconds=15.0,
        fetch=fetch,
        sleep=slept.append,
        now=lambda: 0.0,
        log=lambda message: None,
    )
    assert missing == []
    assert len(calls) == 2
    # One sleep between the two attempts, and none after success.
    assert slept == [15.0]


def test_polling_gives_up_at_the_attempt_cap_and_names_what_is_missing() -> None:
    expected = MODULE.expected_wheels("v1.2.3")
    missing = MODULE.wait_for_wheels(
        "v1.2.3",
        max_attempts=3,
        deadline_seconds=1e9,
        poll_seconds=0.0,
        fetch=lambda _version=None: expected[2:],
        sleep=lambda seconds: None,
        now=lambda: 0.0,
        log=lambda message: None,
    )
    assert missing == expected[:2]


def test_polling_gives_up_at_the_wall_clock_deadline() -> None:
    """The attempt cap alone is not enough: a slow index can outlast it."""
    expected = MODULE.expected_wheels("v1.2.3")
    attempts: list[int] = []

    def fetch(version: str) -> list[str]:
        assert version == "1.2.3", version
        attempts.append(1)
        return []

    missing = MODULE.wait_for_wheels(
        "v1.2.3",
        max_attempts=1000,
        deadline_seconds=100.0,
        poll_seconds=0.0,
        fetch=fetch,
        sleep=lambda seconds: None,
        now=lambda: 500.0,
        log=lambda message: None,
    )
    assert missing == expected
    # Deadline already passed, so exactly one attempt was made.
    assert len(attempts) == 1


def test_the_workflow_invokes_the_script_and_keeps_no_inline_wheel_count() -> None:
    workflow = (REPO_ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    assert "verify_pypi_wheels.py" in workflow
    assert "expected=8" not in workflow, (
        "the expected wheel count must come from the target contract "
        "(soldr#2469 step 2.1), not a literal in the workflow"
    )


class _FakeResponse:
    """Minimal context-manager HTTP response for mocking urllib.request.urlopen."""

    def __init__(self, body: bytes) -> None:
        self._stream = io.BytesIO(body)

    def read(self, size: int = -1) -> bytes:
        return self._stream.read(size)

    def __enter__(self) -> _FakeResponse:
        return self

    def __exit__(self, *_exc: object) -> None:
        self._stream.close()


def _pypi_payload(filenames: list[str]) -> bytes:
    return json.dumps({"urls": [{"filename": name} for name in filenames]}).encode(
        "utf-8"
    )


def _http_error(code: int, reason: str) -> urllib.error.HTTPError:
    return urllib.error.HTTPError(
        url="https://pypi.org/pypi/soldr/1.2.3/json",
        code=code,
        msg=reason,
        hdrs=email.message.Message(),
        fp=io.BytesIO(b""),
    )


def test_timeout_is_reported_as_unavailable_not_missing_wheels(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    def fake_urlopen(_url: object, timeout: float = 30) -> object:
        raise TimeoutError("timed out reading pypi.org")

    monkeypatch.setattr(urllib.request, "urlopen", fake_urlopen)
    probe = MODULE.fetch_published("1.2.3")
    assert probe.status is MODULE.ProbeStatus.ERROR
    assert probe.error is not None
    assert probe.error.kind is MODULE.ProbeErrorKind.TIMEOUT

    rc = MODULE.main(
        [
            "--version",
            "v1.2.3",
            "--max-attempts",
            "2",
            "--poll-seconds",
            "0",
        ]
    )
    assert rc == 1
    stderr = capsys.readouterr().err
    assert "soldr==1.2.3" in stderr
    assert "2/2" in stderr
    assert "timeout" in stderr.lower()
    assert "availability" in stderr.lower()
    assert "do not republish" in stderr.lower()
    assert "missing:" not in stderr


def test_connection_error_and_wrapped_timeout_are_unavailable(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _url, timeout=30: (_ for _ in ()).throw(
            urllib.error.URLError(TimeoutError("connect timed out"))
        ),
    )
    wrapped_timeout = MODULE.fetch_published("1.2.3")
    assert wrapped_timeout.status is MODULE.ProbeStatus.ERROR
    assert wrapped_timeout.error is not None
    assert wrapped_timeout.error.kind is MODULE.ProbeErrorKind.TIMEOUT

    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _url, timeout=30: (_ for _ in ()).throw(
            urllib.error.URLError(OSError("temporary failure in name resolution"))
        ),
    )
    conn_probe = MODULE.fetch_published("1.2.3")
    assert conn_probe.status is MODULE.ProbeStatus.ERROR
    assert conn_probe.error is not None
    assert conn_probe.error.kind is MODULE.ProbeErrorKind.CONNECTION_ERROR

    rc = MODULE.main(
        [
            "--version",
            "v1.2.3",
            "--max-attempts",
            "2",
            "--poll-seconds",
            "0",
        ]
    )
    assert rc == 1
    stderr = capsys.readouterr().err
    assert "soldr==1.2.3" in stderr
    assert "2/2" in stderr
    assert "connection error" in stderr.lower()
    assert "availability" in stderr.lower()
    assert "do not republish" in stderr.lower()
    assert "missing:" not in stderr


def test_http_503_is_reported_as_unavailable_not_missing_wheels(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    def fake_urlopen(_url: object, timeout: float = 30) -> object:
        raise _http_error(503, "Service Unavailable")

    monkeypatch.setattr(urllib.request, "urlopen", fake_urlopen)
    probe = MODULE.fetch_published("1.2.3")
    assert probe.status is MODULE.ProbeStatus.ERROR
    assert probe.error is not None
    assert probe.error.kind is MODULE.ProbeErrorKind.HTTP_ERROR
    assert probe.error.http_status == 503

    rc = MODULE.main(
        [
            "--version",
            "v1.2.3",
            "--max-attempts",
            "2",
            "--poll-seconds",
            "0",
        ]
    )
    assert rc == 1
    stderr = capsys.readouterr().err
    assert "soldr==1.2.3" in stderr
    assert "2/2" in stderr
    assert "503" in stderr
    assert "availability" in stderr.lower()
    assert "do not republish" in stderr.lower()
    assert "missing:" not in stderr


def test_http_404_reports_not_found_and_wait_for_indexing(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    def fake_urlopen(_url: object, timeout: float = 30) -> object:
        raise _http_error(404, "Not Found")

    monkeypatch.setattr(urllib.request, "urlopen", fake_urlopen)
    probe = MODULE.fetch_published("1.2.3")
    assert probe.status is MODULE.ProbeStatus.ERROR
    assert probe.error is not None
    assert probe.error.kind is MODULE.ProbeErrorKind.NOT_FOUND
    assert probe.error.http_status == 404

    rc = MODULE.main(
        [
            "--version",
            "v1.2.3",
            "--max-attempts",
            "2",
            "--poll-seconds",
            "0",
        ]
    )
    assert rc == 1
    stderr = capsys.readouterr().err
    assert "soldr==1.2.3" in stderr
    assert "2/2" in stderr
    assert "404" in stderr
    assert "indexing" in stderr.lower()
    assert "do not republish" in stderr.lower()
    assert "missing:" not in stderr


def test_invalid_json_and_malformed_payload_are_reported_as_unavailable(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _url, timeout=30: _FakeResponse(b"<html>502 Bad Gateway</html>"),
    )
    probe = MODULE.fetch_published("1.2.3")
    assert probe.status is MODULE.ProbeStatus.ERROR
    assert probe.error is not None
    assert probe.error.kind is MODULE.ProbeErrorKind.INVALID_JSON

    rc = MODULE.main(
        [
            "--version",
            "v1.2.3",
            "--max-attempts",
            "2",
            "--poll-seconds",
            "0",
        ]
    )
    assert rc == 1
    stderr = capsys.readouterr().err
    assert "soldr==1.2.3" in stderr
    assert "2/2" in stderr
    assert "invalid json" in stderr.lower()
    assert "availability" in stderr.lower()
    assert "do not republish" in stderr.lower()
    assert "missing:" not in stderr

    # Valid JSON syntax, but malformed PyPI payload (non-list urls).
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _url, timeout=30: _FakeResponse(b'{"urls": "not-a-list"}'),
    )
    malformed = MODULE.fetch_published("1.2.3")
    assert malformed.status is MODULE.ProbeStatus.ERROR
    assert malformed.error is not None
    assert malformed.error.kind is MODULE.ProbeErrorKind.INVALID_PAYLOAD


def test_successful_empty_inventory_reports_observed_empty_set_and_guidance(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    expected = MODULE.expected_wheels("v1.2.3")
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _url, timeout=30: _FakeResponse(_pypi_payload([])),
    )
    probe = MODULE.fetch_published("1.2.3")
    assert probe.status is MODULE.ProbeStatus.OBSERVED
    assert probe.filenames == ()
    assert probe.error is None

    rc = MODULE.main(
        [
            "--version",
            "v1.2.3",
            "--max-attempts",
            "2",
            "--poll-seconds",
            "0",
        ]
    )
    assert rc == 1
    stderr = capsys.readouterr().err
    assert "soldr==1.2.3" in stderr
    assert "2/2" in stderr
    assert f"0/{len(expected)}" in stderr
    assert "empty" in stderr.lower()
    assert "investigate publication" in stderr.lower()
    for name in expected:
        assert f"missing: {name}" in stderr


def test_partial_availability_reports_only_missing_files(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    expected = MODULE.expected_wheels("v1.2.3")
    present = expected[2:]
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _url, timeout=30: _FakeResponse(_pypi_payload(present)),
    )
    rc = MODULE.main(
        [
            "--version",
            "v1.2.3",
            "--max-attempts",
            "2",
            "--poll-seconds",
            "0",
        ]
    )
    assert rc == 1
    stderr = capsys.readouterr().err
    assert "soldr==1.2.3" in stderr
    assert "2/2" in stderr
    assert f"{len(present)}/{len(expected)}" in stderr
    assert f"missing: {expected[0]}" in stderr
    assert f"missing: {expected[1]}" in stderr
    for name in present:
        assert f"missing: {name}" not in stderr
    assert "investigate publication" in stderr.lower()


def test_last_successful_inventory_is_preserved_alongside_later_probe_error() -> None:
    expected = MODULE.expected_wheels("v1.2.3")
    responses = iter(
        [
            MODULE.PypiProbeResult(
                status=MODULE.ProbeStatus.OBSERVED,
                filenames=tuple(expected[1:]),
                error=None,
            ),
            MODULE.PypiProbeResult(
                status=MODULE.ProbeStatus.ERROR,
                filenames=(),
                error=MODULE.ProbeError(
                    attempt=0,
                    kind=MODULE.ProbeErrorKind.HTTP_ERROR,
                    http_status=503,
                    detail="HTTP 503 Service Unavailable",
                ),
            ),
            MODULE.PypiProbeResult(
                status=MODULE.ProbeStatus.ERROR,
                filenames=(),
                error=MODULE.ProbeError(
                    attempt=0,
                    kind=MODULE.ProbeErrorKind.TIMEOUT,
                    http_status=None,
                    detail="request timed out",
                ),
            ),
        ]
    )
    outcome = MODULE.poll_pypi_wheels(
        "v1.2.3",
        max_attempts=3,
        deadline_seconds=1e9,
        poll_seconds=0.0,
        probe=lambda _version: next(responses),
        sleep=lambda _seconds: None,
        now=lambda: 0.0,
        log=lambda _message: None,
    )
    assert outcome.outcome is MODULE.WaitOutcomeKind.UNAVAILABLE
    assert outcome.attempts == 3
    assert outcome.last_inventory is not None
    assert outcome.last_inventory.attempt == 1
    assert outcome.last_inventory.missing == (expected[0],)
    assert outcome.last_error is not None
    assert outcome.last_error.attempt == 3
    assert outcome.last_error.kind is MODULE.ProbeErrorKind.TIMEOUT

    report = MODULE.format_wait_report(outcome)
    assert "soldr==1.2.3" in report
    assert "3/3" in report
    assert "attempt 1" in report.lower()
    assert expected[0] in report
    assert "attempt 3" in report.lower()
    assert "timeout" in report.lower()
    assert "do not republish" in report.lower()


def test_transient_outage_followed_by_complete_inventory_succeeds() -> None:
    expected = MODULE.expected_wheels("v1.2.3")
    responses = iter(
        [
            MODULE.PypiProbeResult(
                status=MODULE.ProbeStatus.ERROR,
                filenames=(),
                error=MODULE.ProbeError(
                    attempt=0,
                    kind=MODULE.ProbeErrorKind.HTTP_ERROR,
                    http_status=503,
                    detail="HTTP 503 Service Unavailable",
                ),
            ),
            MODULE.PypiProbeResult(
                status=MODULE.ProbeStatus.OBSERVED,
                filenames=tuple(expected),
                error=None,
            ),
        ]
    )
    outcome = MODULE.poll_pypi_wheels(
        "v1.2.3",
        max_attempts=3,
        deadline_seconds=1e9,
        poll_seconds=0.0,
        probe=lambda _version: next(responses),
        sleep=lambda _seconds: None,
        now=lambda: 0.0,
        log=lambda _message: None,
    )
    assert outcome.outcome is MODULE.WaitOutcomeKind.COMPLETE
    assert outcome.attempts == 2
    assert outcome.last_inventory is not None
    assert outcome.last_inventory.missing == ()
    assert outcome.last_error is not None
    assert outcome.last_error.kind is MODULE.ProbeErrorKind.HTTP_ERROR

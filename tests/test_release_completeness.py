"""Tests for .github/scripts/release_completeness.py (soldr#2469 step 1.1).

The RED case reproduces the 0.9.0 incident exactly: the immutable GitHub
Release holds only 7 of 17 assets while PyPI and npm look healthy — the
verifier must fail loudly, naming every missing asset.
"""

from __future__ import annotations

import email.message
import io
import json
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).parents[1]


def load_module():
    path = REPO_ROOT / ".github" / "scripts" / "release_completeness.py"
    return load_script_module(path, "release_completeness")


release_completeness = load_module()


def contract_triples() -> list[str]:
    data = json.loads(
        (REPO_ROOT / "ci" / "canonical-targets.json").read_text(encoding="utf-8")
    )
    return [
        entry["triple"]
        for entry in data["targets"]
        if entry["release"]["status"] == "included"
    ]


# The exact asset set present on the live, immutable v0.9.0 release.
V090_PRESENT = [
    "soldr-0.9.0-py3-none-macosx_11_0_arm64.whl",
    "soldr-0.9.0-py3-none-musllinux_1_2_x86_64.whl",
    "soldr-0.9.0-py3-none-win_amd64.whl",
    "soldr-v0.9.0-SHA256SUMS.txt",
    "soldr-v0.9.0-aarch64-apple-darwin.tar.zst",
    "soldr-v0.9.0-x86_64-pc-windows-msvc.tar.zst",
    "soldr-v0.9.0-x86_64-unknown-linux-musl.tar.zst",
]


@dataclass(frozen=True)
class Surfaces:
    """A release's expected GitHub assets, PyPI files, and npm versions."""

    github: list[str]
    pypi: list[str]
    npm: list[str]


def full_surface(tag: str) -> Surfaces:
    triples = contract_triples()
    github = release_completeness.expected_github_assets(tag, triples)
    pypi = release_completeness.expected_pypi_files(tag, triples)
    return Surfaces(github, pypi, [tag.lstrip("v")])


def test_wheel_tag_table_covers_exactly_the_contract() -> None:
    assert set(release_completeness.WHEEL_TAGS) == set(contract_triples())


def test_expected_github_assets_are_eighteen_for_eight_targets() -> None:
    triples = contract_triples()
    assets = release_completeness.expected_github_assets("v0.9.1", triples)
    assert len(assets) == 2 * len(triples) + 3 == 19
    assert "soldr-v0.9.1-x86_64-unknown-linux-gnu.tar.zst" in assets
    assert "soldr-0.9.1-py3-none-win_arm64.whl" in assets
    assert "soldr-0.9.1.tar.gz" in assets
    assert "soldr-v0.9.1-SHA256SUMS.txt" in assets
    assert "soldr-v0.9.1-info.json" in assets  # soldr#3343


def test_the_0_9_0_incident_fails_the_gate() -> None:
    # PyPI and npm complete, GitHub Release missing 10 of 17: the state
    # that concluded green in run 31487675391 must fail here. (0.9.0 also
    # predates info.json, soldr#3343, the eleventh gap.)
    triples = contract_triples()
    surface = full_surface("v0.9.0")
    pypi, npm = surface.pypi, surface.npm
    failures = release_completeness.verify_surfaces(
        "v0.9.0", triples, V090_PRESENT, pypi, npm
    )
    assert len(failures) == 12, failures
    assert all(f.startswith("github-release missing asset:") for f in failures)
    assert any("x86_64-unknown-linux-gnu.tar.zst" in f for f in failures)
    assert any("win_arm64.whl" in f for f in failures)


def test_a_complete_release_passes() -> None:
    triples = contract_triples()
    surface = full_surface("v0.9.1")
    github, pypi, npm = surface.github, surface.pypi, surface.npm
    assert (
        release_completeness.verify_surfaces("v0.9.1", triples, github, pypi, npm) == []
    )
    # Extra assets (e.g. debug sidecars) never count against completeness.
    assert (
        release_completeness.verify_surfaces(
            "v0.9.1", triples, [*github, "extra.dwp"], pypi, npm
        )
        == []
    )


def test_missing_pypi_wheel_and_npm_version_are_named() -> None:
    triples = contract_triples()
    surface = full_surface("v0.9.1")
    github, pypi = surface.github, surface.pypi
    failures = release_completeness.verify_surfaces(
        "v0.9.1", triples, github, pypi[:-1], ["0.9.0"]
    )
    assert any(f.startswith("pypi missing file:") for f in failures)
    assert any("npm" in f and "0.9.1" in f for f in failures)


def test_list_mode_prints_contract_assets_and_touches_no_network(capsys) -> None:
    rc = release_completeness.main(
        ["--version", "v0.9.1", "--list-expected-github-assets"]
    )
    assert rc == 0
    lines = capsys.readouterr().out.strip().splitlines()
    assert lines == release_completeness.expected_github_assets(
        "v0.9.1", contract_triples()
    )
    assert len(lines) == 19


def test_soldr_has_no_publishable_crates_and_says_why() -> None:
    """soldr#3343: crates.io is accounted for, not silently absent."""
    crates = release_completeness.publishable_crates()
    assert crates == []
    assert "skipped" in release_completeness.crates_io_plan(crates)


def test_a_crate_without_publish_false_joins_the_gate(tmp_path: Path) -> None:
    (tmp_path / "a").mkdir()
    (tmp_path / "b").mkdir()
    (tmp_path / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["a", "b"]\n', encoding="utf-8"
    )
    (tmp_path / "a" / "Cargo.toml").write_text(
        '[package]\nname = "a"\npublish = false\n', encoding="utf-8"
    )
    (tmp_path / "b" / "Cargo.toml").write_text(
        '[package]\nname = "b"\n', encoding="utf-8"
    )
    crates = release_completeness.publishable_crates(tmp_path)
    assert crates == ["b"]
    assert release_completeness.crates_io_plan(crates) == "crates.io: gated on b"
    assert release_completeness.crates_io_failures("1.0.0", {"b": ["0.9.0"]}) == [
        "crates.io b missing version: 1.0.0"
    ]
    assert release_completeness.crates_io_failures("1.0.0", {"b": ["1.0.0"]}) == []


class _FakeHttpResponse:
    """Minimal context-manager HTTP response for mocking urllib.request.urlopen."""

    def __init__(self, body: bytes) -> None:
        self._stream = io.BytesIO(body)

    def read(self, size: int = -1) -> bytes:
        return self._stream.read(size)

    def __enter__(self) -> _FakeHttpResponse:
        return self

    def __exit__(self, *_exc: object) -> None:
        self._stream.close()


def _http_error(url: str, code: int, reason: str) -> urllib.error.HTTPError:
    return urllib.error.HTTPError(
        url=url,
        code=code,
        msg=reason,
        hdrs=email.message.Message(),
        fp=io.BytesIO(b""),
    )


def test_mixed_four_surface_failure_reports_all_four_in_one_red_report(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5458: GitHub timeout + missing PyPI sdist + missing npm + crates.io outage."""
    tag = "v0.9.99"
    version = "0.9.99"
    triples = contract_triples()
    expected_sdist = release_completeness.expected_pypi_sdist(tag)
    pypi_without_sdist = release_completeness.expected_pypi_wheels(tag, triples)

    def fail_if_live_network(_request: object, timeout: float = 30) -> object:
        raise AssertionError("live registry contacted during unit test")

    monkeypatch.setattr(urllib.request, "urlopen", fail_if_live_network)
    monkeypatch.setattr(
        release_completeness,
        "fetch_github_assets",
        lambda _tag: (_ for _ in ()).throw(TimeoutError("GitHub API timed out")),
    )
    monkeypatch.setattr(
        release_completeness,
        "fetch_pypi_files",
        lambda _ver: pypi_without_sdist,
    )
    monkeypatch.setattr(
        release_completeness,
        "fetch_npm_versions",
        lambda: ["0.9.98"],
    )
    monkeypatch.setattr(
        release_completeness,
        "publishable_crates",
        lambda: ["soldr-core"],
    )
    monkeypatch.setattr(
        release_completeness,
        "fetch_crate_versions",
        lambda crate: (_ for _ in ()).throw(
            _http_error(
                f"https://crates.io/api/v1/crates/{crate}",
                503,
                "Service Unavailable",
            )
        ),
    )

    rc = release_completeness.main(["--version", tag])
    assert rc == 1
    stderr = capsys.readouterr().err
    # All four surfaces must appear in one single red report.
    assert "github-release" in stderr
    assert "timeout" in stderr.lower()
    assert "pypi" in stderr
    assert f"pypi missing file: {expected_sdist}" in stderr
    assert "npm" in stderr
    assert (
        f"npm {release_completeness.NPM_PACKAGE} missing version: {version}" in stderr
    )
    assert "crates.io" in stderr
    assert "soldr-core" in stderr
    assert "503" in stderr
    # Surface-specific guidance must be present and unavailable probes must not recommend republishing.
    assert "do not republish" in stderr.lower()
    assert "publish-pypi" in stderr
    assert "publish-npm" in stderr


def test_crates_io_exception_does_not_suppress_earlier_surface_gaps(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    tag = "v0.9.99"
    surface = full_surface(tag)
    monkeypatch.setattr(
        release_completeness,
        "fetch_github_assets",
        lambda _tag: surface.github[1:],
    )
    monkeypatch.setattr(
        release_completeness,
        "fetch_pypi_files",
        lambda _ver: surface.pypi,
    )
    monkeypatch.setattr(
        release_completeness,
        "fetch_npm_versions",
        lambda: [],
    )
    monkeypatch.setattr(
        release_completeness,
        "publishable_crates",
        lambda: ["soldr-core"],
    )
    monkeypatch.setattr(
        release_completeness,
        "fetch_crate_versions",
        lambda _crate: (_ for _ in ()).throw(
            urllib.error.URLError("DNS lookup failed")
        ),
    )

    rc = release_completeness.main(["--version", tag])
    assert rc == 1
    stderr = capsys.readouterr().err
    assert f"github-release missing asset: {surface.github[0]}" in stderr
    assert "npm @zackees/soldr missing version: 0.9.99" in stderr
    assert "crates.io" in stderr
    assert "DNS lookup failed" in stderr


def test_registry_outages_and_malformed_json_are_unverifiable_not_missing(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    tag = "v0.9.99"
    triples = contract_triples()

    # 1. Timeout
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _req, timeout=30: (_ for _ in ()).throw(
            TimeoutError("connect timed out")
        ),
    )
    gh_timeout = release_completeness.evaluate_github_surface(tag, triples)
    assert gh_timeout.status is release_completeness.SurfaceStatus.UNVERIFIABLE
    assert gh_timeout.gaps == ()
    assert gh_timeout.errors[0].kind is release_completeness.RegistryErrorKind.TIMEOUT

    # 2. HTTP 503
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _req, timeout=30: (_ for _ in ()).throw(
            _http_error(
                "https://pypi.org/pypi/soldr/0.9.99/json", 503, "Service Unavailable"
            )
        ),
    )
    pypi_503 = release_completeness.evaluate_pypi_surface(tag, triples)
    assert pypi_503.status is release_completeness.SurfaceStatus.UNVERIFIABLE
    assert pypi_503.gaps == ()
    assert pypi_503.errors[0].kind is release_completeness.RegistryErrorKind.HTTP_ERROR
    assert pypi_503.errors[0].http_status == 503

    # 3. Invalid JSON
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _req, timeout=30: _FakeHttpResponse(b"not-valid-json"),
    )
    npm_bad_json = release_completeness.evaluate_npm_surface("0.9.99")
    assert npm_bad_json.status is release_completeness.SurfaceStatus.UNVERIFIABLE
    assert npm_bad_json.gaps == ()
    assert (
        npm_bad_json.errors[0].kind
        is release_completeness.RegistryErrorKind.INVALID_JSON
    )

    # 4. Malformed JSON schema (urls is not a list)
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _req, timeout=30: _FakeHttpResponse(b'{"urls": "broken"}'),
    )
    pypi_malformed = release_completeness.evaluate_pypi_surface(tag, triples)
    assert pypi_malformed.status is release_completeness.SurfaceStatus.UNVERIFIABLE
    assert pypi_malformed.gaps == ()
    assert (
        pypi_malformed.errors[0].kind
        is release_completeness.RegistryErrorKind.INVALID_PAYLOAD
    )

    # 5. Successful empty inventory -> INCOMPLETE with every expected file named.
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _req, timeout=30: _FakeHttpResponse(b'{"urls": []}'),
    )
    pypi_empty = release_completeness.evaluate_pypi_surface(tag, triples)
    assert pypi_empty.status is release_completeness.SurfaceStatus.INCOMPLETE
    assert len(pypi_empty.gaps) == len(
        release_completeness.expected_pypi_files(tag, triples)
    )

    # 6. Partial availability -> INCOMPLETE naming only the absent file.
    expected_pypi = release_completeness.expected_pypi_files(tag, triples)
    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda _req, timeout=30: _FakeHttpResponse(
            json.dumps({"urls": [{"filename": f} for f in expected_pypi[1:]]}).encode(
                "utf-8"
            )
        ),
    )
    pypi_partial = release_completeness.evaluate_pypi_surface(tag, triples)
    assert pypi_partial.status is release_completeness.SurfaceStatus.INCOMPLETE
    assert pypi_partial.gaps == (f"pypi missing file: {expected_pypi[0]}",)


def test_complete_all_surfaces_returns_zero(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    tag = "v0.9.99"
    surface = full_surface(tag)
    monkeypatch.setattr(
        release_completeness, "fetch_github_assets", lambda _tag: surface.github
    )
    monkeypatch.setattr(
        release_completeness, "fetch_pypi_files", lambda _ver: surface.pypi
    )
    monkeypatch.setattr(release_completeness, "fetch_npm_versions", lambda: surface.npm)
    monkeypatch.setattr(release_completeness, "publishable_crates", lambda: [])

    rc = release_completeness.main(["--version", tag])
    assert rc == 0
    stdout = capsys.readouterr().out
    assert f"release {tag} complete" in stdout
    assert "crates.io: skipped" in stdout

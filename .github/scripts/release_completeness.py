#!/usr/bin/env python3
"""Terminal release-surface completeness gate (soldr#2469 step 1.1).

The 0.9.0 incident: run 31487675391 concluded green while the immutable
GitHub Release was missing 10 of its 17 assets, because the asset-verify
job was skipped (release already immutable) and skipped jobs do not fail
a run. This script is the terminal truth check: a normal release run must
hard-fail unless EVERY public surface is complete for the release ref —

  1. GitHub Release: all archives + wheels + SHA256SUMS derived from
     ci/canonical-targets.json (never a hand-maintained list),
  2. PyPI: every expected wheel filename present for the version,
  3. npm: the version exists for the package,
  4. crates.io: every publishable workspace crate's version exists, or an
     explicit skip reason when every crate is `publish = false` (soldr#3343).

Verification logic is pure (lists in, failure strings out) so tests
reproduce the 0.9.0 false-green without any network. Network fetchers use
stdlib urllib only.

Usage (CI):
    python3 .github/scripts/release_completeness.py --version v0.9.1
"""

# pyright: strict

from __future__ import annotations

import argparse
import json
import re
import sys
import tomllib
from dataclasses import asdict, dataclass
from enum import Enum
from functools import partial
from pathlib import Path
from typing import Any, Callable, NamedTuple, cast

_BOOT_ROOT = Path(__file__).resolve().parents[2]
_SRC_DIR = _BOOT_ROOT / "src"
for _p in (Path(__file__).resolve().parent, _SRC_DIR):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpHeaders,
    HttpRequest,
    NetworkFailure,
    NetworkFailureKind,
    RetryPolicy,
    parse_json_body,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


class JsonDict(dict[str, Any]):
    """Typed JSON object boundary (PY-002)."""


STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"release_completeness.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

REPO_ROOT = Path(__file__).resolve().parents[2]
CONTRACT = REPO_ROOT / "ci" / "canonical-targets.json"
CI_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"
RELEASE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "auto-release.yml"
HTTP = HttpClient()
# Callers read up to three surfaces one after another in a 5-minute job, and a
# job timeout would lose the report.
REGISTRY_POLICY = RetryPolicy(budget_secs=60)
NPM_PACKAGE = "@zackees/soldr"
PYPI_PROJECT = "soldr"
GITHUB_REPO = _env.get(EnvKey.GITHUB_REPOSITORY, "forge-ci/soldr")

# Wheel platform tag per canonical triple. Parity with the contract's
# included targets is unit-tested; a new target must extend this table
# explicitly (the same reviewed-decision property as soldr#2469 step 2.1).
# Keep this script independent of ci/_tools so auto-release.yml's sparse
# checkouts (release-completeness / release_execution_contract) import cleanly.
WHEEL_TAGS: dict[str, str] = {
    "x86_64-pc-windows-msvc": "win_amd64",
    "aarch64-pc-windows-msvc": "win_arm64",
    "x86_64-apple-darwin": "macosx_10_12_x86_64",
    "aarch64-apple-darwin": "macosx_11_0_arm64",
    "x86_64-unknown-linux-gnu": "manylinux_2_17_x86_64.manylinux2014_x86_64",
    "aarch64-unknown-linux-gnu": "manylinux_2_17_aarch64.manylinux2014_aarch64",
    "x86_64-unknown-linux-musl": "musllinux_1_2_x86_64",
    "aarch64-unknown-linux-musl": "musllinux_1_2_aarch64",
}


class _ReleaseStatus(Enum):
    INCLUDED = "included"
    OTHER = "other"


class _ExecutionStatus(Enum):
    NOT_EXECUTED = "not-executed"
    REQUIRED_BEFORE_PUBLICATION = "required-before-publication"
    OTHER = "other"


class _ArtifactKind(Enum):
    ARCHIVE = "archive"
    WHEEL = "wheel"


class _ArtifactStatuses(dict[_ArtifactKind, object]):
    """Artifact kind -> raw status map (PY-002)."""


class DistributionSurface(Enum):
    """Public distribution surfaces checked by the release completeness gate."""

    GITHUB_RELEASE = "github-release"
    PYPI = "pypi"
    NPM = "npm"
    CRATES_IO = "crates.io"


class SurfaceStatus(Enum):
    """Independent completeness status for one distribution surface."""

    COMPLETE = "complete"
    INCOMPLETE = "incomplete"
    UNVERIFIABLE = "unverifiable"
    SKIPPED = "skipped"


class RegistryErrorKind(Enum):
    """Structured failure class for one registry API lookup."""

    NOT_FOUND = "not_found"
    HTTP_ERROR = "http_error"
    TIMEOUT = "timeout"
    CONNECTION_ERROR = "connection_error"
    INVALID_JSON = "invalid_json"
    INVALID_PAYLOAD = "invalid_payload"
    UNEXPECTED_ERROR = "unexpected_error"


class MalformedRegistryPayloadError(ValueError):
    """Raised when a registry returned valid JSON with an unexpected schema."""


@dataclass(frozen=True)
class FetchError:
    """One registry probe failure preserved independently of observed gaps."""

    kind: RegistryErrorKind
    detail: str
    http_status: int | None = None
    subject: str = ""


@dataclass(frozen=True)
class SurfaceOutcome:
    """Independent verification outcome for one public distribution surface."""

    surface: DistributionSurface
    status: SurfaceStatus
    summary: str
    gaps: tuple[str, ...] = ()
    errors: tuple[FetchError, ...] = ()
    guidance: str = ""


@dataclass(frozen=True)
class ReleaseCompletenessReport:
    """Aggregated terminal release completeness report across all surfaces."""

    tag: str
    version: str
    outcomes: tuple[SurfaceOutcome, ...]

    @property
    def is_complete(self) -> bool:
        return all(
            outcome.status in (SurfaceStatus.COMPLETE, SurfaceStatus.SKIPPED)
            for outcome in self.outcomes
        )


# stringly: edge
def _surface_label(surface: DistributionSurface) -> str:
    return surface.value


# stringly: edge
def _status_label(status: SurfaceStatus) -> str:
    return status.value.upper()


def parse_release_status(raw: object) -> _ReleaseStatus:
    return _ReleaseStatus.INCLUDED if raw == "included" else _ReleaseStatus.OTHER


def parse_execution_status(raw: object) -> _ExecutionStatus:
    if raw == "not-executed":
        return _ExecutionStatus.NOT_EXECUTED
    if raw == "required-before-publication":
        return _ExecutionStatus.REQUIRED_BEFORE_PUBLICATION
    return _ExecutionStatus.OTHER


# stringly: edge
def _artifact_wire(kind: _ArtifactKind) -> str:
    return kind.value


def included_triples(contract_path: Path = CONTRACT) -> list[str]:
    data = json.loads(contract_path.read_text(encoding="utf-8"))
    return [
        entry["triple"]
        for entry in data["targets"]
        if parse_release_status(entry["release"]["status"]) is _ReleaseStatus.INCLUDED
    ]


def _workflow_job(workflow: str, name: str) -> str | None:
    match = re.search(
        rf"^  {re.escape(name)}:\s*$(.*?)(?=^  [\w-]+:\s*$|\Z)",
        workflow,
        re.MULTILINE | re.DOTALL,
    )
    return match.group(1) if match else None


def _job_needs_list(job: str) -> list[str]:
    scalar_or_inline = re.search(
        r"^[ \t]+needs:[ \t]*(\S.*?)[ \t]*$", job, re.MULTILINE
    )
    if scalar_or_inline:
        value = scalar_or_inline.group(1).strip()
        if value.startswith("[") and value.endswith("]"):
            return [
                item.strip().strip("'\"")
                for item in value[1:-1].split(",")
                if item.strip()
            ]
        return [value.strip("'\"")]
    block = re.search(
        r"^[ \t]+needs:[ \t]*$\n(?P<items>(?:[ \t]+-[ \t]+[^\n]+\n?)*)",
        job,
        re.MULTILINE,
    )
    if not block:
        return []
    return [
        line.split("-", 1)[1].strip().strip("'\"")
        for line in block.group("items").splitlines()
        if line.strip()
    ]


def _job_needs(job: str, dependency: str) -> bool:
    return dependency in _job_needs_list(job)


def _job_requires_success(job: str, dependency: str) -> bool:
    """Whether a job's condition explicitly requires a dependency to succeed."""
    dotted = f"needs.{dependency}.result == 'success'"
    bracketed = f"needs['{dependency}'].result == 'success'"
    return dotted in job or bracketed in job


def _job_gated_via_release_plan(
    release_workflow: str, publisher: str, release_gate: str
) -> bool:
    """Whether a publisher is gated by a `release_plan.py gate` chain over `release_gate`.

    In the two-stage typed gate architecture (soldr#5404), publishers consume a
    single boolean output (`needs.<gate>.outputs.allow_<...> == 'true'`) from a
    typed gate job (`pre_publish_gate` / `post_verify_gate` / `post_pypi_gate`)
    whose upstream gate chain depends on `release_gate` and requires it to
    succeed inside `.github/scripts/release_plan.py`.
    """
    direct_gates = [
        dep
        for dep in _job_needs_list(publisher)
        if re.search(
            rf"(?:needs\.{re.escape(dep)}\.outputs\.allow_[A-Za-z0-9_]+\s*==\s*'true'"
            rf"|fromJSON\(needs\.{re.escape(dep)}\.outputs\.plan\)\.allow_[A-Za-z0-9_]+)",
            publisher,
        )
    ]
    if not direct_gates:
        return False
    seen: set[str] = set()
    stack = list(direct_gates)
    while stack:
        gate_name = stack.pop()
        if gate_name in seen:
            continue
        seen.add(gate_name)
        gate_body = _workflow_job(release_workflow, gate_name)
        if gate_body is None or "release_plan.py gate" not in gate_body:
            continue
        gate_deps = _job_needs_list(gate_body)
        if release_gate in gate_deps:
            return True
        stack.extend(gate_deps)
    return False


def release_execution_failures(  # noqa: C901
    contract_path: Path = CONTRACT,
    ci_workflow_path: Path = CI_WORKFLOW,
    release_workflow_path: Path = RELEASE_WORKFLOW,
) -> list[str]:
    """Return release-blocking canonical targets that still lack execution."""

    data = cast(JsonDict, json.loads(contract_path.read_text(encoding="utf-8")))
    failures: list[str] = []
    for entry in cast(list[JsonDict], data["targets"]):
        release = cast(JsonDict, entry["release"])
        gate_obj: object = release.get("execution_gate")
        if parse_release_status(
            release["status"]
        ) is not _ReleaseStatus.INCLUDED or not isinstance(gate_obj, dict):
            continue
        gate = cast(JsonDict, gate_obj)
        if gate.get("required") is not True:
            continue
        run_job: object = cast(JsonDict, entry["ci"]).get("run_job")
        provenance_obj: object = release.get("artifact_provenance")
        execution_obj: object = (
            cast(JsonDict, provenance_obj).get("execution")
            if isinstance(provenance_obj, dict)
            else None
        )
        execution = (
            cast(JsonDict, execution_obj) if isinstance(execution_obj, dict) else None
        )
        statuses = _ArtifactStatuses()
        for artifact in (_ArtifactKind.ARCHIVE, _ArtifactKind.WHEEL):
            art_val: object = (
                execution.get(_artifact_wire(artifact))
                if execution is not None
                else None
            )
            statuses[artifact] = (
                cast(JsonDict, art_val).get("status")
                if isinstance(art_val, dict)
                else None
            )
        prefix = f"{entry['triple']}: release execution required by soldr#{gate.get('issue')}"
        if not isinstance(run_job, str) or not run_job.strip():
            failures.append(f"{prefix} but ci.run_job is missing")
            for artifact, status in statuses.items():
                if parse_execution_status(status) is not _ExecutionStatus.NOT_EXECUTED:
                    failures.append(
                        f"{prefix} and has no run job, but manifest provenance "
                        f"claims {_artifact_wire(artifact)} status {status!r} instead of 'not-executed'"
                    )
            continue
        workflow = ci_workflow_path.read_text(encoding="utf-8")
        job = _workflow_job(workflow, run_job)
        if job is None:
            failures.append(f"{prefix} but ci.run_job {run_job!r} does not exist")
            continue
        build_job = entry["ci"].get("build_job")
        if (
            entry["triple"] not in job
            or "./.github/workflows/_ci-target-run.yml" not in job
            or not isinstance(build_job, str)
            or not _job_needs(job, build_job)
        ):
            failures.append(
                f"{prefix} but ci.run_job {run_job!r} is not a target-matched "
                "replay attached to its build job"
            )
            continue
        release_workflow = release_workflow_path.read_text(encoding="utf-8")
        publishers = {
            name: _workflow_job(release_workflow, name)
            for name in ("publish", "publish-pypi", "publish-npm")
        }
        for artifact, status in statuses.items():
            artifact_label = _artifact_wire(artifact)
            parsed_status = parse_execution_status(status)
            if parsed_status is _ExecutionStatus.NOT_EXECUTED:
                failures.append(
                    f"{prefix} has ci.run_job {run_job!r}, but manifest provenance "
                    f"still records {artifact_label} as 'not-executed'"
                )
                continue
            record_obj: object = (
                execution.get(artifact_label) if execution is not None else None
            )
            release_gate: object = (
                cast(JsonDict, record_obj).get("gate_job")
                if isinstance(record_obj, dict)
                else None
            )
            gate_job = (
                _workflow_job(release_workflow, release_gate)
                if isinstance(release_gate, str) and release_gate
                else None
            )
            if (
                parsed_status is not _ExecutionStatus.REQUIRED_BEFORE_PUBLICATION
                or not isinstance(release_gate, str)
                or gate_job is None
            ):
                failures.append(
                    f"{prefix} has no real release gate for the shipped {artifact_label}; "
                    f"provenance status={status!r}, gate_job={release_gate!r}"
                )
                continue
            if entry["triple"] not in gate_job:
                failures.append(
                    f"{prefix} release gate {release_gate!r} is not target-matched "
                    f"to the shipped {artifact_label}"
                )
            artifact_name = (
                f"release-soldr-{entry['triple']}"
                if artifact is _ArtifactKind.ARCHIVE
                else f"pypi-soldr-{entry['triple']}"
            )
            if (
                "actions/download-artifact@" not in gate_job
                or artifact_name not in gate_job
            ):
                failures.append(
                    f"{prefix} release gate {release_gate!r} does not download "
                    f"the shipped {artifact_label} artifact {artifact_name!r}"
                )
            required_smoke_tokens = ["ci/smoke_release_artifacts.py"]
            if artifact is _ArtifactKind.WHEEL:
                required_smoke_tokens.append("--require-wheel-import")
            else:
                required_smoke_tokens.append("--require-daemon-cache-smoke")
            missing_tokens = [
                token for token in required_smoke_tokens if token not in gate_job
            ]
            if missing_tokens:
                failures.append(
                    f"{prefix} release gate {release_gate!r} does not prove the "
                    f"shipped {artifact_label}; missing {', '.join(missing_tokens)}"
                )
            for publisher_name, publisher in publishers.items():
                if publisher is None:
                    failures.append(
                        f"{prefix} release gate {release_gate!r} for the shipped "
                        f"{artifact_label} is not a {publisher_name} dependency"
                    )
                    continue
                if _job_gated_via_release_plan(
                    release_workflow, publisher, release_gate
                ):
                    continue
                if not _job_needs(publisher, release_gate):
                    failures.append(
                        f"{prefix} release gate {release_gate!r} for the shipped "
                        f"{artifact_label} is not a {publisher_name} dependency"
                    )
                elif not _job_requires_success(publisher, release_gate):
                    failures.append(
                        f"{prefix} {publisher_name} does not require successful "
                        f"completion of release gate {release_gate!r} for the "
                        f"shipped {artifact_label}"
                    )
    return failures


@dataclass(frozen=True)
class BuildMatrixRow:
    """One `strategy.matrix.include` row; field order is the JSON key order."""

    name: str
    runner: str
    target: str
    setup_target: str
    binary: str


def build_matrix(contract_path: Path = CONTRACT) -> list[BuildMatrixRow]:
    """Contract-generated release build matrix (soldr#2469 step 2.1).

    Returns the `strategy.matrix.include` list for auto-release.yml's build
    job, derived from each included target's `release.build` block — the
    workflow's hand-inlined matrix this replaces is exactly what let PR
    #2455 shrink the matrix and the contract together with nothing failing.
    """
    data = json.loads(contract_path.read_text(encoding="utf-8"))
    matrix: list[BuildMatrixRow] = []
    for entry in data["targets"]:
        if (
            parse_release_status(entry["release"]["status"])
            is not _ReleaseStatus.INCLUDED
        ):
            continue
        build = entry["release"]["build"]
        matrix.append(
            BuildMatrixRow(
                name=build["name"],
                runner=build["runner"],
                target=entry["triple"],
                setup_target=build["setup_target"],
                binary=build["binary"],
            )
        )
    return matrix


def expected_github_assets(tag: str, triples: list[str]) -> list[str]:
    assets = [f"soldr-{tag}-{triple}.tar.zst" for triple in triples]
    assets += expected_pypi_files(tag, triples)
    assets.append(f"soldr-{tag}-SHA256SUMS.txt")
    # soldr#3343: the release-level record of the artifact set.
    assets.append(f"soldr-{tag}-info.json")
    return assets


def expected_pypi_wheels(tag: str, triples: list[str]) -> list[str]:
    version = tag.lstrip("v")
    return [wheel_filename(version, triple) for triple in triples]


def wheel_filename(version: str, triple: str) -> str:
    return f"{PYPI_PROJECT}-{version}-py3-none-{WHEEL_TAGS[triple]}.whl"


def expected_pypi_sdist(tag: str) -> str:
    version = tag.lstrip("v")
    return f"soldr-{version}.tar.gz"


def expected_pypi_files(tag: str, triples: list[str]) -> list[str]:
    """Every file a release must publish to PyPI: all platform wheels + sdist (soldr#4202)."""
    return [*expected_pypi_wheels(tag, triples), expected_pypi_sdist(tag)]


def verify_surfaces(
    tag: str,
    triples: list[str],
    github_assets: list[str],
    pypi_files: list[str],
    npm_versions: list[str],
) -> list[str]:
    """Pure completeness check. Returns one failure line per gap."""
    failures: list[str] = []
    github_present = set(github_assets)
    for asset in expected_github_assets(tag, triples):
        if asset not in github_present:
            failures.append(f"github-release missing asset: {asset}")
    pypi_present = set(pypi_files)
    for wheel in expected_pypi_files(tag, triples):
        if wheel not in pypi_present:
            failures.append(f"pypi missing file: {wheel}")
    version = tag.lstrip("v")
    if version not in npm_versions:
        failures.append(f"npm {NPM_PACKAGE} missing version: {version}")
    return failures


def publishable_crates(root: Path = REPO_ROOT) -> list[str]:
    """Workspace member crates that crates.io would accept (soldr#3343).

    A member is publishable unless its manifest says `publish = false` (or an
    empty registry list). Detected from the manifests, never hand-listed, so
    a crate that drops `publish = false` immediately joins the release gate.
    """
    workspace = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    names: list[str] = []
    for member in workspace.get("workspace", {}).get("members", []):
        manifest = tomllib.loads(
            (root / member / "Cargo.toml").read_text(encoding="utf-8")
        )
        package = manifest.get("package", {})
        if package.get("publish", True) in (False, []):
            continue
        names.append(str(package["name"]))
    return sorted(names)


def crates_io_plan(crates: list[str]) -> str:
    """The crates.io line of the release summary: what is gated, or why not."""
    if not crates:
        return "crates.io: skipped -- every workspace crate is `publish = false`"
    return f"crates.io: gated on {', '.join(crates)}"


def crates_io_failures(version: str, published: dict[str, list[str]]) -> list[str]:
    """One failure per publishable crate whose `version` is not on crates.io."""
    return [
        f"crates.io {crate} missing version: {version}"
        for crate, versions in sorted(published.items())
        if version not in versions
    ]


def fetch_crate_versions(crate: str, *, http: HttpClient = HTTP) -> list[str]:
    url = f"https://crates.io/api/v1/crates/{crate}"
    data = fetch_json(
        url,
        HttpHeaders({"User-Agent": f"{GITHUB_REPO} release-completeness"}),
        http=http,
    )
    versions_obj: object = data.get("versions")
    if not isinstance(versions_obj, list):
        raise MalformedRegistryPayloadError(
            f"crates.io payload from {url} is missing a list 'versions' field"
        )
    result: list[str] = []
    for index, entry_obj in enumerate(cast(list[object], versions_obj)):
        if not isinstance(entry_obj, dict):
            raise MalformedRegistryPayloadError(
                f"crates.io payload from {url} has malformed versions[{index}] entry"
            )
        num = cast(JsonDict, entry_obj).get("num")
        if not isinstance(num, str):
            raise MalformedRegistryPayloadError(
                f"crates.io payload from {url} has malformed versions[{index}] entry"
            )
        result.append(num)
    return result


def fetch_json(
    url: str, headers: HttpHeaders | None = None, *, http: HttpClient = HTTP
) -> JsonDict:
    request = HttpRequest(url, headers=headers or HttpHeaders())
    decoded = parse_json_body(http.fetch(request, policy=REGISTRY_POLICY).body).value
    if not isinstance(decoded, dict):
        raise MalformedRegistryPayloadError(
            f"registry response from {url} is not a JSON object"
        )
    return cast(JsonDict, decoded)


def fetch_github_assets(tag: str, *, http: HttpClient = HTTP) -> list[str]:
    headers = HttpHeaders({"Accept": "application/vnd.github+json"})
    token = _env.get(EnvKey.GH_TOKEN) or _env.get(EnvKey.GITHUB_TOKEN)
    if token:
        headers["Authorization"] = f"Bearer {token}"
    url = f"https://api.github.com/repos/{GITHUB_REPO}/releases/tags/{tag}"
    data = fetch_json(url, headers, http=http)
    assets_obj: object = data.get("assets")
    if not isinstance(assets_obj, list):
        raise MalformedRegistryPayloadError(
            f"GitHub Release payload from {url} is missing a list 'assets' field"
        )
    result: list[str] = []
    for index, asset_obj in enumerate(cast(list[object], assets_obj)):
        if not isinstance(asset_obj, dict):
            raise MalformedRegistryPayloadError(
                f"GitHub Release payload from {url} has malformed assets[{index}] entry"
            )
        name = cast(JsonDict, asset_obj).get("name")
        if not isinstance(name, str):
            raise MalformedRegistryPayloadError(
                f"GitHub Release payload from {url} has malformed assets[{index}] entry"
            )
        result.append(name)
    return result


def fetch_pypi_files(version: str, *, http: HttpClient = HTTP) -> list[str]:
    url = f"https://pypi.org/pypi/{PYPI_PROJECT}/{version}/json"
    data = fetch_json(url, http=http)
    urls_obj: object = data.get("urls")
    if not isinstance(urls_obj, list):
        raise MalformedRegistryPayloadError(
            f"PyPI payload from {url} is missing a list 'urls' field"
        )
    result: list[str] = []
    for index, entry_obj in enumerate(cast(list[object], urls_obj)):
        if not isinstance(entry_obj, dict):
            raise MalformedRegistryPayloadError(
                f"PyPI payload from {url} has malformed urls[{index}] entry"
            )
        filename = cast(JsonDict, entry_obj).get("filename")
        if not isinstance(filename, str):
            raise MalformedRegistryPayloadError(
                f"PyPI payload from {url} has malformed urls[{index}] entry"
            )
        result.append(filename)
    return result


def fetch_npm_versions(*, http: HttpClient = HTTP) -> list[str]:
    quoted = NPM_PACKAGE.replace("/", "%2F")
    url = f"https://registry.npmjs.org/{quoted}"
    data = fetch_json(url, http=http)
    versions_obj: object = data.get("versions")
    if not isinstance(versions_obj, dict):
        raise MalformedRegistryPayloadError(
            f"npm payload from {url} is missing an object 'versions' field"
        )
    return [str(key) for key in cast(dict[object, object], versions_obj)]


def _registry_error_kind(failure: NetworkFailure) -> RegistryErrorKind:
    if failure.http_status == 404:
        return RegistryErrorKind.NOT_FOUND
    if failure.http_status is not None:
        return RegistryErrorKind.HTTP_ERROR
    if failure.kind is NetworkFailureKind.TIMEOUT:
        return RegistryErrorKind.TIMEOUT
    return RegistryErrorKind.CONNECTION_ERROR


def _classify_fetch_error(exc: Exception, subject: str = "") -> FetchError:
    if isinstance(exc, NetworkFailure):
        return FetchError(
            kind=_registry_error_kind(exc),
            detail=str(exc),
            http_status=exc.http_status,
            subject=subject,
        )
    if isinstance(exc, TimeoutError):
        return FetchError(
            kind=RegistryErrorKind.TIMEOUT,
            detail=f"timeout: {exc}",
            subject=subject,
        )
    if isinstance(exc, (json.JSONDecodeError, UnicodeDecodeError)):
        return FetchError(
            kind=RegistryErrorKind.INVALID_JSON,
            detail=f"invalid JSON: {exc}",
            subject=subject,
        )
    if isinstance(exc, MalformedRegistryPayloadError):
        return FetchError(
            kind=RegistryErrorKind.INVALID_PAYLOAD,
            detail=str(exc),
            subject=subject,
        )
    if isinstance(exc, OSError):
        return FetchError(
            kind=RegistryErrorKind.CONNECTION_ERROR,
            detail=f"I/O error: {exc}",
            subject=subject,
        )
    return FetchError(
        kind=RegistryErrorKind.UNEXPECTED_ERROR,
        detail=f"{type(exc).__name__}: {exc}",
        subject=subject,
    )


def _error_kind_label(error: FetchError) -> str:
    match error.kind:
        case RegistryErrorKind.NOT_FOUND:
            return "HTTP 404 not found"
        case RegistryErrorKind.HTTP_ERROR:
            return (
                f"HTTP {error.http_status}"
                if error.http_status is not None
                else "HTTP error"
            )
        case RegistryErrorKind.TIMEOUT:
            return "timeout"
        case RegistryErrorKind.CONNECTION_ERROR:
            return "connection error"
        case RegistryErrorKind.INVALID_JSON:
            return "invalid JSON"
        case RegistryErrorKind.INVALID_PAYLOAD:
            return "malformed JSON payload"
        case RegistryErrorKind.UNEXPECTED_ERROR:
            return "unexpected error"


def _guidance_for_surface_error(
    surface: DistributionSurface, tag: str, version: str, error: FetchError
) -> str:
    match surface:
        case DistributionSurface.GITHUB_RELEASE:
            if error.kind is RegistryErrorKind.NOT_FOUND:
                return (
                    f"Confirm GitHub Release {tag} was published (not left as a draft) "
                    "and check GH_TOKEN permissions, then re-run completeness "
                    "verification. Do not republish until release state is confirmed."
                )
            return (
                f"Check GitHub API availability/connectivity and re-run "
                f"`release_completeness.py --version {tag}`. Do not republish or "
                "recreate the GitHub Release based on an unavailable probe."
            )
        case DistributionSurface.PYPI:
            if error.kind is RegistryErrorKind.NOT_FOUND:
                return (
                    f"Wait for PyPI indexing for soldr=={version} and inspect "
                    "publish-pypi job logs before retrying verification. Do not "
                    "republish until publication status is confirmed."
                )
            return (
                f"Check PyPI availability (status.python.org) and re-run "
                f"verification for soldr=={version}. Do not republish based on "
                "an unavailable probe."
            )
        case DistributionSurface.NPM:
            return (
                f"Check npm registry availability (registry.npmjs.org) and re-run "
                f"verification for {NPM_PACKAGE}@{version}. Do not republish based "
                "on an unavailable probe."
            )
        case DistributionSurface.CRATES_IO:
            return (
                "Check crates.io availability (status.crates.io) and re-run "
                f"verification for version {version}. Do not republish to crates.io "
                "based on an unavailable probe."
            )


def evaluate_github_surface(
    tag: str,
    triples: list[str],
    *,
    fetch: Callable[[str], list[str]] | None = None,
    http: HttpClient = HTTP,
) -> SurfaceOutcome:
    """Independently probe and evaluate the GitHub Release distribution surface."""
    fetcher = partial(fetch_github_assets, http=http) if fetch is None else fetch
    expected = expected_github_assets(tag, triples)
    try:
        present = fetcher(tag)
    except Exception as exc:
        err = _classify_fetch_error(exc, subject=tag)
        return SurfaceOutcome(
            surface=DistributionSurface.GITHUB_RELEASE,
            status=SurfaceStatus.UNVERIFIABLE,
            summary=f"unverifiable ({_error_kind_label(err)})",
            errors=(err,),
            guidance=_guidance_for_surface_error(
                DistributionSurface.GITHUB_RELEASE, tag, tag.lstrip("v"), err
            ),
        )
    present_set = set(present)
    gaps = tuple(
        f"github-release missing asset: {asset}"
        for asset in expected
        if asset not in present_set
    )
    if gaps:
        return SurfaceOutcome(
            surface=DistributionSurface.GITHUB_RELEASE,
            status=SurfaceStatus.INCOMPLETE,
            summary=(
                f"{len(expected) - len(gaps)}/{len(expected)} expected assets present "
                f"({len(gaps)} missing)"
            ),
            gaps=gaps,
            guidance=(
                f"Inspect the `build` and `publish` jobs for {tag} to see why the "
                "missing archive/wheel/checksum/info.json assets were not uploaded "
                "(immutable GitHub Releases cannot be edited in place; follow the "
                "release recovery runbook if already published)."
            ),
        )
    return SurfaceOutcome(
        surface=DistributionSurface.GITHUB_RELEASE,
        status=SurfaceStatus.COMPLETE,
        summary=f"{len(expected)}/{len(expected)} expected assets verified",
    )


def evaluate_pypi_surface(
    tag: str,
    triples: list[str],
    *,
    fetch: Callable[[str], list[str]] | None = None,
    http: HttpClient = HTTP,
) -> SurfaceOutcome:
    """Independently probe and evaluate the PyPI distribution surface."""
    fetcher = partial(fetch_pypi_files, http=http) if fetch is None else fetch
    version = tag.lstrip("v")
    expected = expected_pypi_files(tag, triples)
    try:
        present = fetcher(version)
    except Exception as exc:
        err = _classify_fetch_error(exc, subject=f"{PYPI_PROJECT}=={version}")
        return SurfaceOutcome(
            surface=DistributionSurface.PYPI,
            status=SurfaceStatus.UNVERIFIABLE,
            summary=f"unverifiable ({_error_kind_label(err)})",
            errors=(err,),
            guidance=_guidance_for_surface_error(
                DistributionSurface.PYPI, tag, version, err
            ),
        )
    present_set = set(present)
    gaps = tuple(
        f"pypi missing file: {filename}"
        for filename in expected
        if filename not in present_set
    )
    if gaps:
        return SurfaceOutcome(
            surface=DistributionSurface.PYPI,
            status=SurfaceStatus.INCOMPLETE,
            summary=(
                f"{len(expected) - len(gaps)}/{len(expected)} expected files present "
                f"({len(gaps)} missing)"
            ),
            gaps=gaps,
            guidance=(
                f"Inspect `publish-pypi` job logs and dist/ artifacts for "
                f"{PYPI_PROJECT}=={version} (or wait for PyPI indexing if uploads "
                "just finished) to resolve the missing wheel/sdist file(s)."
            ),
        )
    return SurfaceOutcome(
        surface=DistributionSurface.PYPI,
        status=SurfaceStatus.COMPLETE,
        summary=f"{len(expected)}/{len(expected)} expected files verified",
    )


def evaluate_npm_surface(
    version: str,
    *,
    tag: str | None = None,
    fetch: Callable[[], list[str]] | None = None,
    http: HttpClient = HTTP,
) -> SurfaceOutcome:
    """Independently probe and evaluate the npm distribution surface."""
    fetcher = partial(fetch_npm_versions, http=http) if fetch is None else fetch
    resolved_tag = tag if tag is not None else f"v{version.lstrip('v')}"
    normalized = version.lstrip("v")
    try:
        versions = fetcher()
    except Exception as exc:
        err = _classify_fetch_error(exc, subject=f"{NPM_PACKAGE}@{normalized}")
        return SurfaceOutcome(
            surface=DistributionSurface.NPM,
            status=SurfaceStatus.UNVERIFIABLE,
            summary=f"unverifiable ({_error_kind_label(err)})",
            errors=(err,),
            guidance=_guidance_for_surface_error(
                DistributionSurface.NPM, resolved_tag, normalized, err
            ),
        )
    if normalized not in versions:
        return SurfaceOutcome(
            surface=DistributionSurface.NPM,
            status=SurfaceStatus.INCOMPLETE,
            summary=f"{NPM_PACKAGE}@{normalized} missing",
            gaps=(f"npm {NPM_PACKAGE} missing version: {normalized}",),
            guidance=(
                f"Inspect `publish-npm` job logs for {NPM_PACKAGE}@{normalized}; "
                f"if GitHub Release and PyPI are complete, run the immutable npm "
                f"recovery dispatch with npm_release_ref={resolved_tag}."
            ),
        )
    return SurfaceOutcome(
        surface=DistributionSurface.NPM,
        status=SurfaceStatus.COMPLETE,
        summary=f"{NPM_PACKAGE}@{normalized} verified",
    )


def evaluate_crates_io_surface(
    version: str,
    crates: list[str],
    *,
    tag: str | None = None,
    fetch: Callable[[str], list[str]] | None = None,
    http: HttpClient = HTTP,
) -> SurfaceOutcome:
    """Independently probe and evaluate every publishable crate on crates.io."""
    if not crates:
        return SurfaceOutcome(
            surface=DistributionSurface.CRATES_IO,
            status=SurfaceStatus.SKIPPED,
            summary=crates_io_plan(crates),
        )
    fetcher = partial(fetch_crate_versions, http=http) if fetch is None else fetch
    resolved_tag = tag if tag is not None else f"v{version.lstrip('v')}"
    normalized = version.lstrip("v")
    gaps: list[str] = []
    errors: list[FetchError] = []
    for crate in sorted(crates):
        try:
            versions = fetcher(crate)
        except Exception as exc:
            errors.append(_classify_fetch_error(exc, subject=crate))
            continue
        if normalized not in versions:
            gaps.append(f"crates.io {crate} missing version: {normalized}")

    if gaps or errors:
        status = (
            SurfaceStatus.INCOMPLETE
            if gaps and not errors
            else SurfaceStatus.UNVERIFIABLE
        )
        parts: list[str] = []
        if gaps:
            parts.append(f"{len(gaps)} missing")
        if errors:
            parts.append(f"{len(errors)} lookup failed")
        guidance_parts: list[str] = []
        if errors:
            guidance_parts.append(
                _guidance_for_surface_error(
                    DistributionSurface.CRATES_IO, resolved_tag, normalized, errors[0]
                )
            )
        if gaps:
            guidance_parts.append(
                f"Inspect crates.io publish logs and Cargo.toml publish metadata "
                f"for the missing crate version(s) ({normalized})."
            )
        return SurfaceOutcome(
            surface=DistributionSurface.CRATES_IO,
            status=status,
            summary=f"{len(crates)} gated crate(s): {', '.join(parts)}",
            gaps=tuple(gaps),
            errors=tuple(errors),
            guidance=" ".join(guidance_parts),
        )
    return SurfaceOutcome(
        surface=DistributionSurface.CRATES_IO,
        status=SurfaceStatus.COMPLETE,
        summary=f"{len(crates)} gated crate(s) verified ({', '.join(sorted(crates))})",
    )


def collect_release_completeness(
    tag: str,
    triples: list[str],
    crates: list[str],
    *,
    http: HttpClient = HTTP,
) -> ReleaseCompletenessReport:
    """Probe every distribution surface independently and return one full report."""
    version = tag.lstrip("v")
    outcomes = (
        evaluate_github_surface(tag, triples, http=http),
        evaluate_pypi_surface(tag, triples, http=http),
        evaluate_npm_surface(version, tag=tag, http=http),
        evaluate_crates_io_surface(version, crates, tag=tag, http=http),
    )
    return ReleaseCompletenessReport(tag=tag, version=version, outcomes=outcomes)


def format_completeness_report(report: ReleaseCompletenessReport) -> str:
    """Render every distribution surface's gaps, probe errors, and guidance."""
    incomplete = sum(
        1 for item in report.outcomes if item.status is SurfaceStatus.INCOMPLETE
    )
    unverifiable = sum(
        1 for item in report.outcomes if item.status is SurfaceStatus.UNVERIFIABLE
    )
    total_gaps = sum(len(item.gaps) for item in report.outcomes)
    total_errors = sum(len(item.errors) for item in report.outcomes)
    lines = [
        (
            f"release {report.tag} failed completeness verification "
            f"({incomplete} incomplete surface(s), {unverifiable} unverifiable "
            f"surface(s), {total_gaps} gap(s), {total_errors} probe error(s)):"
        )
    ]
    for item in report.outcomes:
        label = _surface_label(item.surface)
        status = _status_label(item.status)
        lines.append(f"  [{status}] {label}: {item.summary}")
        for gap in item.gaps:
            lines.append(f"    - {gap}")
        for err in item.errors:
            prefix = f"{label} {err.subject}" if err.subject else label
            lines.append(
                f"    - {prefix} lookup failed ({_error_kind_label(err)}): {err.detail}"
            )
        if item.guidance:
            lines.append(f"    guidance ({label}): {item.guidance}")
    lines.append(
        "A green run must mean a complete public release surface "
        "(soldr#2469 step 1.1). Recovery-only dispatches must be named "
        "and reported as recovery, never as a normal release result."
    )
    return "\n".join(lines)


class CliArgs(NamedTuple):
    version: str | None
    list_expected_github_assets: bool
    build_matrix: bool
    verify_execution_contract: bool


def parse_cli(parser: argparse.ArgumentParser, argv: list[str] | None) -> CliArgs:
    raw = parser.parse_args(argv)
    return CliArgs(
        version=raw.version,
        list_expected_github_assets=raw.list_expected_github_assets,
        build_matrix=raw.build_matrix,
        verify_execution_contract=raw.verify_execution_contract,
    )


def main(
    argv: list[str] | None = None,
    *,
    http: HttpClient = HTTP,
    publishable: Callable[[], list[str]] = publishable_crates,
) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", help="release tag, e.g. v0.9.1")
    parser.add_argument(
        "--list-expected-github-assets",
        action="store_true",
        help="print the contract-derived GitHub asset names (one per line) "
        "and exit without any network access — the single source the "
        "workflow's inline asset lists were replaced by (soldr#2469 "
        "step 2.2)",
    )
    parser.add_argument(
        "--build-matrix",
        action="store_true",
        help="print the contract-derived release build matrix as a JSON "
        "array for `strategy.matrix.include`, no network access "
        "(soldr#2469 step 2.1)",
    )
    parser.add_argument(
        "--verify-execution-contract",
        action="store_true",
        help="fail when a release-blocking target still has no execution job",
    )
    opts = parse_cli(parser, argv)
    if opts.build_matrix:
        print(
            json.dumps([asdict(row) for row in build_matrix()], separators=(",", ":"))
        )
        return 0
    if opts.verify_execution_contract:
        failures = release_execution_failures()
        if failures:
            print("release execution contract is BLOCKED:", file=sys.stderr)
            for failure in failures:
                print(f"  - {failure}", file=sys.stderr)
            return 1
        print("release execution contract complete")
        return 0
    if not opts.version:
        parser.error("--version is required except with --build-matrix")
    tag = opts.version if opts.version.startswith("v") else f"v{opts.version}"

    triples = included_triples()
    if opts.list_expected_github_assets:
        for asset in expected_github_assets(tag, triples):
            print(asset)
        return 0
    crates = publishable()
    print(crates_io_plan(crates))
    report = collect_release_completeness(tag, triples, crates, http=http)
    if not report.is_complete:
        print(format_completeness_report(report), file=sys.stderr)
        return 1
    total = len(expected_github_assets(tag, triples))
    print(
        f"release {tag} complete: {total} GitHub assets, "
        f"{len(expected_pypi_files(tag, triples))} PyPI files, npm published"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())

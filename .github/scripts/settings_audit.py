#!/usr/bin/env python3
"""Audit live GitHub repository settings against ci/repo-settings.json.

soldr#2469 6.2 & soldr#5460: the settings the release and merge model depend
on -- immutable releases, SHA-pinned actions, read-only default workflow token,
merge methods, whether ``main`` is protected -- live outside the git tree.
This audit reads each configured control, classifies every outcome explicitly,
and publishes verified/required coverage counts, affected controls, and
read-only credential recovery guidance in the first annotation and summary.

Coverage policy contract:

* **Required mode** (``--coverage-policy required``, default):
  fails closed (exit 1) on confirmed drift, partial required coverage (any
  unverified required control), or zero verified required controls. Exits 0
  only when every required control is verified with zero drift (documented
  optional controls may be unavailable without failing).
* **Advisory mode** (``--coverage-policy advisory``):
  explicitly advisory for *partial* required coverage (warns and exits 0 when
  at least one required control is verified and zero drifted), while STILL
  failing closed (exit 1) on confirmed drift or **zero verified required
  controls** (``0/N`` verified is never described as a pass).

    python3 .github/scripts/settings_audit.py [--repo owner/name] \
        [--baseline ci/repo-settings.json] [--coverage-policy required|advisory]
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import json
import re
import sys
import urllib.error
import urllib.request
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, cast

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"settings_audit.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

ROOT = Path(__file__).resolve().parents[2]
BASELINE = ROOT / "ci" / "repo-settings.json"

Fetch = Callable[[str], object]

_TOKEN_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]+\b"),
    re.compile(r"\bgh[pousr]_[A-Za-z0-9_]+\b"),
    re.compile(r"\bBearer\s+[A-Za-z0-9._~+/=-]+", re.IGNORECASE),
)
_NEXT_LINK_RE = re.compile(r'<([^>]+)>;\s*rel="next"')
_MAX_PAGINATED_PAGES = 20


class BaselineSection(Enum):
    """Supported top-level control groups in ci/repo-settings.json."""

    REPOSITORY = "repository"
    IMMUTABLE_RELEASES = "immutable_releases"
    ACTIONS_PERMISSIONS = "actions_permissions"
    WORKFLOW_PERMISSIONS = "workflow_permissions"
    BRANCH_PROTECTED = "branch_protected"
    FORBIDDEN_LABELS = "forbidden_labels"


class ControlRequirement(Enum):
    """Whether a control is required for a clean audit or documented optional."""

    REQUIRED = "required"
    OPTIONAL = "optional"


class FetchFailureKind(Enum):
    """Typed classification for an endpoint read failure."""

    ACCESS_DENIED = "access_denied"
    MISSING_CONFIG = "missing_config"
    SERVICE_OUTAGE = "service_outage"


class ControlOutcome(Enum):
    """Per-control evaluation outcome distinguishing all failure classes."""

    VERIFIED = "verified"
    DRIFT = "drift"
    ACCESS_DENIED = "access_denied"
    MISSING_CONFIG = "missing_config"
    SERVICE_OUTAGE = "service_outage"


class FindingKind(Enum):
    """Coarse compatibility classification for non-verified controls."""

    DRIFT = "drift"
    UNVERIFIED = "unverified"


class AuditVerdict(Enum):
    """Top-level settings audit verdict (four distinct states)."""

    CLEAN = "clean"
    PARTIAL_COVERAGE = "partial_coverage"
    ZERO_COVERAGE = "zero_coverage"
    DRIFT = "drift"


class CoveragePolicy(Enum):
    """Policy governing whether partial required coverage fails or warns."""

    REQUIRED = "required"
    ADVISORY = "advisory"


class CredentialSource(Enum):
    """Name of the credential source used to query GitHub (never its value)."""

    SETTINGS_AUDIT_TOKEN = "SOLDR_SETTINGS_AUDIT_TOKEN"
    WORKFLOW_GITHUB_TOKEN = "GH_TOKEN (workflow github.token)"
    NONE = "none"


class AnnotationLevel(Enum):
    """GitHub Actions workflow annotation severity."""

    NOTICE = "notice"
    WARNING = "warning"
    ERROR = "error"


class Unreadable(Exception):
    """An endpoint could not be verified."""

    def __init__(
        self,
        message: str,
        *,
        kind: FetchFailureKind = FetchFailureKind.ACCESS_DENIED,
        status_code: int | None = None,
    ) -> None:
        super().__init__(message)
        self.kind = kind
        self.status_code = status_code


class BaselineConfigError(Exception):
    """Baseline configuration is missing, unreadable, or malformed."""


@dataclass(frozen=True)
class BaselineControl:
    """One baseline control expanded to its leaf setting name."""

    name: str
    section: BaselineSection
    field: str | None
    expected: object
    requirement: ControlRequirement


@dataclass(frozen=True)
class BaselineSpec:
    """Typed baseline parsed once at the JSON edge."""

    default_branch: str
    controls: tuple[BaselineControl, ...]


@dataclass(frozen=True)
class ControlCheck:
    """Evaluation result for a single leaf control."""

    control: str
    section: BaselineSection
    requirement: ControlRequirement
    outcome: ControlOutcome
    expected: str
    actual: str
    endpoint: str
    detail: str


@dataclass(frozen=True)
class Finding:
    """Non-verified control finding (drift or unverified with exact outcome)."""

    setting: str
    expected: str
    actual: str
    kind: FindingKind
    outcome: ControlOutcome = ControlOutcome.ACCESS_DENIED
    requirement: ControlRequirement = ControlRequirement.REQUIRED


@dataclass(frozen=True)
class CoverageCounts:
    """Verified, drifted, and unverifiable counts split by requirement."""

    verified_required: int
    total_required: int
    drift_required: int
    access_denied_required: int
    missing_config_required: int
    service_outage_required: int
    verified_optional: int
    total_optional: int
    drift_optional: int
    unverified_optional: int


@dataclass(frozen=True)
class AuditReport:
    """Complete typed settings audit verdict, coverage counts, and guidance."""

    repo: str
    verdict: AuditVerdict
    policy: CoveragePolicy
    credential: CredentialSource
    counts: CoverageCounts
    checks: tuple[ControlCheck, ...]
    next_steps: tuple[str, ...]
    annotation_level: AnnotationLevel
    annotation_title: str
    annotation_body: str
    exit_code: int


@dataclass(frozen=True)
class ResolvedCredential:
    """Resolved credential source and secret value (kept out of logs)."""

    source: CredentialSource
    token: str
    secrets: tuple[str, ...]


# stringly: edge
def _wire(member: Enum) -> str:
    return str(member.value)


# stringly: edge
def parse_coverage_policy(raw: str) -> CoveragePolicy:
    normalized = raw.strip().lower()
    for policy in CoveragePolicy:
        if policy.value == normalized:
            return policy
    raise ValueError(f"unsupported coverage policy: {raw!r}")


def redact_secrets(text: str, secrets: Sequence[str] = ()) -> str:
    """Replace raw token values and GitHub token shapes with `[REDACTED]`."""
    cleaned = text
    for secret in secrets:
        if secret:
            cleaned = cleaned.replace(secret, "[REDACTED]")
    for pattern in _TOKEN_PATTERNS:
        cleaned = pattern.sub("[REDACTED]", cleaned)
    return cleaned


def _escape_annotation(text: str) -> str:
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", " ")


def _endpoint_for(section: BaselineSection, repo: str, default_branch: str) -> str:
    match section:
        case BaselineSection.REPOSITORY:
            return f"/repos/{repo}"
        case BaselineSection.IMMUTABLE_RELEASES:
            return f"/repos/{repo}/immutable-releases"
        case BaselineSection.ACTIONS_PERMISSIONS:
            return f"/repos/{repo}/actions/permissions"
        case BaselineSection.WORKFLOW_PERMISSIONS:
            return f"/repos/{repo}/actions/permissions/workflow"
        case BaselineSection.BRANCH_PROTECTED:
            return f"/repos/{repo}/branches/{default_branch}/protection"
        case BaselineSection.FORBIDDEN_LABELS:
            return f"/repos/{repo}/labels?per_page=100"


def _failure_to_outcome(kind: FetchFailureKind) -> ControlOutcome:
    match kind:
        case FetchFailureKind.ACCESS_DENIED:
            return ControlOutcome.ACCESS_DENIED
        case FetchFailureKind.MISSING_CONFIG:
            return ControlOutcome.MISSING_CONFIG
        case FetchFailureKind.SERVICE_OUTAGE:
            return ControlOutcome.SERVICE_OUTAGE


def _parse_optional_set(raw: object) -> frozenset[str]:
    if raw is None:
        return frozenset()
    if not isinstance(raw, list):
        raise BaselineConfigError("optional_controls must be a JSON array of strings")
    items = cast(list[object], raw)
    result: set[str] = set()
    for entry in items:
        if not isinstance(entry, str) or not entry.strip():
            raise BaselineConfigError("optional_controls entries must be non-empty")
        result.add(entry.strip())
    return frozenset(result)


def _requirement_for(
    section: BaselineSection, control_name: str, optional_names: frozenset[str]
) -> ControlRequirement:
    section_wire = _wire(section)
    if control_name in optional_names or section_wire in optional_names:
        return ControlRequirement.OPTIONAL
    return ControlRequirement.REQUIRED


def _parse_forbidden_label_controls(
    value: object,
    optional_names: frozenset[str],
) -> list[BaselineControl]:
    if not isinstance(value, list):
        raise BaselineConfigError(
            "forbidden_labels must be a JSON array of non-empty strings"
        )
    section = BaselineSection.FORBIDDEN_LABELS
    section_wire = _wire(section)
    seen_lower: set[str] = set()
    label_controls: list[BaselineControl] = []
    for entry in cast(list[object], value):
        if not isinstance(entry, str) or not entry.strip():
            raise BaselineConfigError(
                "forbidden_labels entries must be non-empty strings"
            )
        label = entry.strip()
        lowered = label.lower()
        if lowered in seen_lower:
            continue
        seen_lower.add(lowered)
        control_name = f"{section_wire}.{label}"
        label_controls.append(
            BaselineControl(
                name=control_name,
                section=section,
                field=label,
                expected="absent",
                requirement=_requirement_for(section, control_name, optional_names),
            )
        )
    return label_controls


def _parse_section_controls(
    section: BaselineSection,
    value: object,
    optional_names: frozenset[str],
) -> list[BaselineControl]:
    section_wire = _wire(section)
    if section is BaselineSection.BRANCH_PROTECTED:
        if not isinstance(value, bool):
            raise BaselineConfigError("branch_protected baseline value must be boolean")
        return [
            BaselineControl(
                name=section_wire,
                section=section,
                field=None,
                expected=value,
                requirement=_requirement_for(section, section_wire, optional_names),
            )
        ]
    if section is BaselineSection.FORBIDDEN_LABELS:
        return _parse_forbidden_label_controls(value, optional_names)
    if not isinstance(value, Mapping):
        raise BaselineConfigError(
            f"{section_wire}: baseline section must be a JSON object"
        )
    mapping = cast(Mapping[object, object], value)
    controls: list[BaselineControl] = []
    for raw_key, expected in mapping.items():
        if not isinstance(raw_key, str) or not raw_key:
            raise BaselineConfigError(f"{section_wire}: baseline keys must be strings")
        control_name = f"{section_wire}.{raw_key}"
        controls.append(
            BaselineControl(
                name=control_name,
                section=section,
                field=raw_key,
                expected=expected,
                requirement=_requirement_for(section, control_name, optional_names),
            )
        )
    return controls


def parse_baseline(raw: object) -> BaselineSpec:
    """Parse raw baseline JSON into a typed ``BaselineSpec``."""
    if not isinstance(raw, Mapping):
        raise BaselineConfigError("baseline root must be a JSON object")
    root_map = cast(Mapping[object, object], raw)
    optional_names = _parse_optional_set(root_map.get("optional_controls"))
    default_branch = "main"
    repo_obj = root_map.get("repository")
    if isinstance(repo_obj, Mapping):
        branch_val = cast(Mapping[object, object], repo_obj).get("default_branch")
        if isinstance(branch_val, str) and branch_val.strip():
            default_branch = branch_val.strip()

    controls: list[BaselineControl] = []
    for section in BaselineSection:
        key = _wire(section)
        if key not in root_map:
            continue
        controls.extend(_parse_section_controls(section, root_map[key], optional_names))
    if not controls:
        raise BaselineConfigError("baseline defines zero auditable controls")
    return BaselineSpec(default_branch=default_branch, controls=tuple(controls))


# stringly: edge
def _is_branch_not_protected_404(raw_body: str) -> bool:
    try:
        payload: object = json.loads(raw_body)
    except ValueError:
        return False
    if not isinstance(payload, Mapping):
        return False
    message = cast(Mapping[object, object], payload).get("message")
    return (
        isinstance(message, str) and message.strip().lower() == "branch not protected"
    )


def _classify_http_error(path: str, error: urllib.error.HTTPError) -> Unreadable:
    code = int(error.code)
    try:
        error.close()
    except Exception:
        pass
    if code in (401, 403):
        return Unreadable(
            f"{path}: HTTP {code}",
            kind=FetchFailureKind.ACCESS_DENIED,
            status_code=code,
        )
    if code == 404:
        return Unreadable(
            f"{path}: HTTP 404",
            kind=FetchFailureKind.MISSING_CONFIG,
            status_code=404,
        )
    return Unreadable(
        f"{path}: HTTP {code}",
        kind=FetchFailureKind.SERVICE_OUTAGE,
        status_code=code,
    )


def _classify_fetch_error(
    path: str, error: Exception, secrets: Sequence[str] = ()
) -> Unreadable:
    if isinstance(error, Unreadable):
        return Unreadable(
            redact_secrets(str(error), secrets),
            kind=error.kind,
            status_code=error.status_code,
        )
    if isinstance(error, urllib.error.HTTPError):
        return _classify_http_error(path, error)
    if isinstance(
        error,
        (
            urllib.error.URLError,
            TimeoutError,
            OSError,
            json.JSONDecodeError,
            UnicodeDecodeError,
        ),
    ):
        msg = redact_secrets(f"{path}: {type(error).__name__}: {error}", secrets)
        return Unreadable(msg, kind=FetchFailureKind.SERVICE_OUTAGE)
    msg = redact_secrets(f"{path}: {type(error).__name__}: {error}", secrets)
    return Unreadable(msg, kind=FetchFailureKind.SERVICE_OUTAGE)


def _next_link_url(headers: object) -> str | None:
    get_header = getattr(headers, "get", None)
    if not callable(get_header):
        return None
    link_val = get_header("Link")
    if not isinstance(link_val, str):
        return None
    match = _NEXT_LINK_RE.search(link_val)
    if match is None:
        return None
    candidate = match.group(1)
    if not candidate.startswith("https://api.github.com/"):
        return None
    return candidate


@dataclass(frozen=True)
class _HttpJsonPage:
    """Single decoded GitHub REST API page and optional pagination link."""

    payload: object
    next_url: str | None


def parse_http_json_page(raw_body: str, next_url: str | None) -> _HttpJsonPage:
    """Decode one JSON response page at the HTTP wire boundary."""
    return _HttpJsonPage(payload=json.loads(raw_body), next_url=next_url)


def _fetch_http_page(
    url: str,
    path: str,
    headers: Mapping[str, str],
    secrets: Sequence[str],
) -> _HttpJsonPage:
    request = urllib.request.Request(url, headers=dict(headers))
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            raw_body = response.read().decode("utf-8")
            follow = _next_link_url(getattr(response, "headers", None))
            return parse_http_json_page(raw_body, follow)
    except urllib.error.HTTPError as error:
        if error.code == 404 and path.endswith("/protection"):
            try:
                raw_bytes = error.read()
            except (AttributeError, OSError):
                raw_bytes = b""
            finally:
                error.close()
            raw_body = raw_bytes.decode("utf-8", errors="replace")
            if _is_branch_not_protected_404(raw_body):
                return _HttpJsonPage(payload=None, next_url=None)
        raise _classify_http_error(path, error) from error
    except Exception as error:
        raise _classify_fetch_error(path, error, secrets) from error


def http_fetch(token: str) -> Fetch:
    """Create a read-only GitHub REST API fetcher with typed error mapping."""
    secrets = (token,) if token else ()
    headers = {
        "Accept": "application/vnd.github+json",
        **({"Authorization": f"Bearer {token}"} if token else {}),
    }

    def fetch(path: str) -> object:
        next_url: str | None = f"https://api.github.com{path}"
        aggregated: list[object] | None = None
        pages = 0
        while next_url is not None and pages < _MAX_PAGINATED_PAGES:
            pages += 1
            page = _fetch_http_page(next_url, path, headers, secrets)
            if isinstance(page.payload, list):
                page_list = cast(list[object], page.payload)
                if aggregated is None:
                    if page.next_url is None:
                        return page_list
                    aggregated = list(page_list)
                else:
                    aggregated.extend(page_list)
                next_url = page.next_url
                continue
            return page.payload
        return aggregated if aggregated is not None else []

    return fetch


def _evaluate_forbidden_labels(
    controls: Sequence[BaselineControl],
    endpoint: str,
    live_value: object,
    secrets: Sequence[str],
) -> list[ControlCheck]:
    if not isinstance(live_value, list):
        detail = redact_secrets(
            f"{endpoint}: expected JSON array, got {type(live_value).__name__}",
            secrets,
        )
        return [
            ControlCheck(
                control=control.name,
                section=BaselineSection.FORBIDDEN_LABELS,
                requirement=control.requirement,
                outcome=ControlOutcome.SERVICE_OUTAGE,
                expected="absent",
                actual=detail,
                endpoint=endpoint,
                detail=detail,
            )
            for control in controls
        ]

    live_by_lower: dict[str, str] = {}
    for entry in cast(list[object], live_value):
        if not isinstance(entry, Mapping):
            detail = redact_secrets(
                f"{endpoint}: label entry is not a JSON object "
                f"({type(entry).__name__})",
                secrets,
            )
            return [
                ControlCheck(
                    control=control.name,
                    section=BaselineSection.FORBIDDEN_LABELS,
                    requirement=control.requirement,
                    outcome=ControlOutcome.SERVICE_OUTAGE,
                    expected="absent",
                    actual=detail,
                    endpoint=endpoint,
                    detail=detail,
                )
                for control in controls
            ]
        raw_name = cast(Mapping[object, object], entry).get("name")
        if isinstance(raw_name, str) and raw_name.strip():
            cleaned = raw_name.strip()
            live_by_lower[cleaned.lower()] = cleaned

    results: list[ControlCheck] = []
    for control in controls:
        assert control.field is not None
        matched = live_by_lower.get(control.field.lower())
        if matched is not None:
            actual_text = (
                "present" if matched == control.field else f"present ({matched})"
            )
            results.append(
                ControlCheck(
                    control=control.name,
                    section=BaselineSection.FORBIDDEN_LABELS,
                    requirement=control.requirement,
                    outcome=ControlOutcome.DRIFT,
                    expected="absent",
                    actual=redact_secrets(actual_text, secrets),
                    endpoint=endpoint,
                    detail=redact_secrets(
                        f"forbidden label '{matched}' exists on repository", secrets
                    ),
                )
            )
        else:
            results.append(
                ControlCheck(
                    control=control.name,
                    section=BaselineSection.FORBIDDEN_LABELS,
                    requirement=control.requirement,
                    outcome=ControlOutcome.VERIFIED,
                    expected="absent",
                    actual="absent",
                    endpoint=endpoint,
                    detail="forbidden label absent",
                )
            )
    return results


def _evaluate_section_controls(
    section: BaselineSection,
    controls: Sequence[BaselineControl],
    endpoint: str,
    live_value: object,
    secrets: Sequence[str],
) -> list[ControlCheck]:
    if section is BaselineSection.FORBIDDEN_LABELS:
        return _evaluate_forbidden_labels(controls, endpoint, live_value, secrets)
    if section is BaselineSection.BRANCH_PROTECTED:
        control = controls[0]
        protected = live_value is not None
        expected_json = json.dumps(control.expected)
        actual_json = json.dumps(protected)
        outcome = (
            ControlOutcome.VERIFIED
            if protected == control.expected
            else ControlOutcome.DRIFT
        )
        return [
            ControlCheck(
                control=control.name,
                section=section,
                requirement=control.requirement,
                outcome=outcome,
                expected=expected_json,
                actual=actual_json,
                endpoint=endpoint,
                detail="matched baseline"
                if outcome is ControlOutcome.VERIFIED
                else "value drifted from baseline",
            )
        ]

    if not isinstance(live_value, Mapping):
        detail = redact_secrets(
            f"{endpoint}: expected JSON object, got {type(live_value).__name__}",
            secrets,
        )
        return [
            ControlCheck(
                control=control.name,
                section=section,
                requirement=control.requirement,
                outcome=ControlOutcome.SERVICE_OUTAGE,
                expected=json.dumps(control.expected),
                actual=detail,
                endpoint=endpoint,
                detail=detail,
            )
            for control in controls
        ]

    live_map = cast(Mapping[object, object], live_value)
    results: list[ControlCheck] = []
    for control in controls:
        assert control.field is not None
        expected_json = json.dumps(control.expected)
        if control.field not in live_map:
            # GitHub omits admin-gated fields (e.g. allow_* merge methods) when
            # the token lacks repository administration read permission.
            results.append(
                ControlCheck(
                    control=control.name,
                    section=section,
                    requirement=control.requirement,
                    outcome=ControlOutcome.ACCESS_DENIED,
                    expected=expected_json,
                    actual="field not returned",
                    endpoint=endpoint,
                    detail="field omitted by GitHub API (token lacks read permission)",
                )
            )
            continue
        got = live_map[control.field]
        actual_json = redact_secrets(json.dumps(got), secrets)
        if got == control.expected:
            results.append(
                ControlCheck(
                    control=control.name,
                    section=section,
                    requirement=control.requirement,
                    outcome=ControlOutcome.VERIFIED,
                    expected=expected_json,
                    actual=actual_json,
                    endpoint=endpoint,
                    detail="matched baseline",
                )
            )
        else:
            results.append(
                ControlCheck(
                    control=control.name,
                    section=section,
                    requirement=control.requirement,
                    outcome=ControlOutcome.DRIFT,
                    expected=expected_json,
                    actual=actual_json,
                    endpoint=endpoint,
                    detail="value drifted from baseline",
                )
            )
    return results


def _evaluate_section(
    repo: str,
    default_branch: str,
    section: BaselineSection,
    controls: Sequence[BaselineControl],
    fetch: Fetch,
    secrets: Sequence[str],
) -> list[ControlCheck]:
    endpoint = _endpoint_for(section, repo, default_branch)
    try:
        live_value = fetch(endpoint)
    except Exception as raw_error:
        classified = _classify_fetch_error(endpoint, raw_error, secrets)
        outcome = _failure_to_outcome(classified.kind)
        detail = redact_secrets(str(classified), secrets)
        return [
            ControlCheck(
                control=control.name,
                section=section,
                requirement=control.requirement,
                outcome=outcome,
                expected=json.dumps(control.expected),
                actual=detail,
                endpoint=endpoint,
                detail=detail,
            )
            for control in controls
        ]
    return _evaluate_section_controls(section, controls, endpoint, live_value, secrets)


def _count_coverage(checks: Sequence[ControlCheck]) -> CoverageCounts:
    req = [c for c in checks if c.requirement is ControlRequirement.REQUIRED]
    opt = [c for c in checks if c.requirement is ControlRequirement.OPTIONAL]
    return CoverageCounts(
        verified_required=sum(c.outcome is ControlOutcome.VERIFIED for c in req),
        total_required=len(req),
        drift_required=sum(c.outcome is ControlOutcome.DRIFT for c in req),
        access_denied_required=sum(
            c.outcome is ControlOutcome.ACCESS_DENIED for c in req
        ),
        missing_config_required=sum(
            c.outcome is ControlOutcome.MISSING_CONFIG for c in req
        ),
        service_outage_required=sum(
            c.outcome is ControlOutcome.SERVICE_OUTAGE for c in req
        ),
        verified_optional=sum(c.outcome is ControlOutcome.VERIFIED for c in opt),
        total_optional=len(opt),
        drift_optional=sum(c.outcome is ControlOutcome.DRIFT for c in opt),
        unverified_optional=sum(
            c.outcome not in (ControlOutcome.VERIFIED, ControlOutcome.DRIFT)
            for c in opt
        ),
    )


def _compute_verdict(counts: CoverageCounts) -> AuditVerdict:
    if counts.drift_required > 0 or counts.drift_optional > 0:
        return AuditVerdict.DRIFT
    if counts.total_required == 0 or counts.verified_required == 0:
        return AuditVerdict.ZERO_COVERAGE
    if counts.verified_required < counts.total_required:
        return AuditVerdict.PARTIAL_COVERAGE
    return AuditVerdict.CLEAN


def _compute_exit_code(verdict: AuditVerdict, policy: CoveragePolicy) -> int:
    match verdict:
        case AuditVerdict.CLEAN:
            return 0
        case AuditVerdict.DRIFT | AuditVerdict.ZERO_COVERAGE:
            return 1
        case AuditVerdict.PARTIAL_COVERAGE:
            return 0 if policy is CoveragePolicy.ADVISORY else 1


def _compute_annotation_level(
    verdict: AuditVerdict, policy: CoveragePolicy
) -> AnnotationLevel:
    match verdict:
        case AuditVerdict.CLEAN:
            return AnnotationLevel.NOTICE
        case AuditVerdict.DRIFT | AuditVerdict.ZERO_COVERAGE:
            return AnnotationLevel.ERROR
        case AuditVerdict.PARTIAL_COVERAGE:
            return (
                AnnotationLevel.WARNING
                if policy is CoveragePolicy.ADVISORY
                else AnnotationLevel.ERROR
            )


def _access_recovery_step(credential: CredentialSource, affected: Sequence[str]) -> str:
    names = ", ".join(affected)
    if credential is CredentialSource.SETTINGS_AUDIT_TOKEN:
        return (
            f"Access denied for {names}: verify the configured GitHub App "
            "installation or fine-grained token stored in secret "
            "SOLDR_SETTINGS_AUDIT_TOKEN is active, targets this repository, "
            "and has Metadata: Read-only and Administration: Read-only "
            "permissions (do not grant write access)."
        )
    return (
        f"Access denied for {names}: the active credential ({_wire(credential)}) "
        "cannot read repository administration settings. Configure repository "
        "secret SOLDR_SETTINGS_AUDIT_TOKEN with a GitHub App installation token "
        "or fine-grained token granting Metadata: Read-only and "
        "Administration: Read-only permissions only (do not grant write access)."
    )


def _build_next_steps(
    repo: str,
    verdict: AuditVerdict,
    policy: CoveragePolicy,
    credential: CredentialSource,
    checks: Sequence[ControlCheck],
) -> tuple[str, ...]:
    steps: list[str] = []
    drifted_labels = [
        c.control
        for c in checks
        if c.outcome is ControlOutcome.DRIFT
        and c.section is BaselineSection.FORBIDDEN_LABELS
    ]
    drifted_settings = [
        c.control
        for c in checks
        if c.outcome is ControlOutcome.DRIFT
        and c.section is not BaselineSection.FORBIDDEN_LABELS
    ]
    denied = [
        c.control
        for c in checks
        if c.requirement is ControlRequirement.REQUIRED
        and c.outcome is ControlOutcome.ACCESS_DENIED
    ]
    missing = [
        c.control
        for c in checks
        if c.requirement is ControlRequirement.REQUIRED
        and c.outcome is ControlOutcome.MISSING_CONFIG
    ]
    outage = [
        c.control
        for c in checks
        if c.requirement is ControlRequirement.REQUIRED
        and c.outcome is ControlOutcome.SERVICE_OUTAGE
    ]
    if drifted_labels:
        steps.append(
            f"Forbidden label(s) present ({', '.join(drifted_labels)}): delete "
            f"the forbidden label(s) from {repo} (e.g. via `gh label delete`), "
            "or update forbidden_labels in ci/repo-settings.json in a reviewed PR."
        )
    if drifted_settings:
        steps.append(
            f"Observed drift on {', '.join(drifted_settings)}: restore live repository "
            f"settings on {repo} to match ci/repo-settings.json, or update "
            "ci/repo-settings.json in a reviewed PR if the change was intentional."
        )
    if denied:
        steps.append(_access_recovery_step(credential, denied))
    if missing:
        steps.append(
            f"Missing configuration (HTTP 404 or baseline error) for "
            f"{', '.join(missing)}: verify ci/repo-settings.json, --repo {repo}, "
            "and that the referenced GitHub settings endpoints exist."
        )
    if outage:
        steps.append(
            f"GitHub API service outage or transport error for {', '.join(outage)}: "
            "check GitHub Status and rerun the Settings audit workflow after recovery."
        )
    if verdict is AuditVerdict.PARTIAL_COVERAGE and policy is CoveragePolicy.ADVISORY:
        steps.append(
            "Policy note: this run used --coverage-policy advisory (partial "
            "coverage warns without failing). Required-mode contract "
            "(--coverage-policy required) fails closed on any unverified required "
            "control; zero verified required controls (0/N) fails closed in all modes."
        )
    if not steps:
        steps.append(
            "No action required: all required repository settings match "
            "ci/repo-settings.json."
        )
    return tuple(steps)


def _affected_required_controls(checks: Sequence[ControlCheck]) -> list[str]:
    return [
        c.control
        for c in checks
        if c.outcome is ControlOutcome.DRIFT
        or (
            c.requirement is ControlRequirement.REQUIRED
            and c.outcome is not ControlOutcome.VERIFIED
        )
    ]


def _annotation_title(verdict: AuditVerdict, counts: CoverageCounts) -> str:
    ratio = f"{counts.verified_required}/{counts.total_required}"
    match verdict:
        case AuditVerdict.CLEAN:
            return f"Settings audit: clean ({ratio} required controls verified)"
        case AuditVerdict.DRIFT:
            total_drift = counts.drift_required + counts.drift_optional
            return (
                f"Settings audit: drift detected "
                f"({ratio} required verified, {total_drift} drifted)"
            )
        case AuditVerdict.PARTIAL_COVERAGE:
            return (
                f"Settings audit: partial coverage ({ratio} required controls verified)"
            )
        case AuditVerdict.ZERO_COVERAGE:
            return f"Settings audit: zero required controls verified ({ratio})"


def _annotation_body(
    verdict: AuditVerdict,
    policy: CoveragePolicy,
    credential: CredentialSource,
    counts: CoverageCounts,
    checks: Sequence[ControlCheck],
    next_steps: Sequence[str],
) -> str:
    parts = [
        f"verdict={_wire(verdict)}",
        f"policy={_wire(policy)}",
        f"verified={counts.verified_required}/{counts.total_required} required controls",
        f"credential={_wire(credential)}",
    ]
    if counts.total_optional > 0:
        parts.append(
            f"optional={counts.verified_optional}/{counts.total_optional} verified"
        )
    affected = _affected_required_controls(checks)
    if affected:
        parts.append(f"affected={', '.join(affected)}")
    if next_steps:
        parts.append(f"next={next_steps[0]}")
    return "; ".join(parts)


def _build_report(
    *,
    repo: str,
    policy: CoveragePolicy,
    credential: CredentialSource,
    checks: Sequence[ControlCheck],
    secrets: Sequence[str] = (),
) -> AuditReport:
    counts = _count_coverage(checks)
    verdict = _compute_verdict(counts)
    next_steps = tuple(
        redact_secrets(step, secrets)
        for step in _build_next_steps(repo, verdict, policy, credential, checks)
    )
    title = redact_secrets(_annotation_title(verdict, counts), secrets)
    body = redact_secrets(
        _annotation_body(verdict, policy, credential, counts, checks, next_steps),
        secrets,
    )
    return AuditReport(
        repo=repo,
        verdict=verdict,
        policy=policy,
        credential=credential,
        counts=counts,
        checks=tuple(checks),
        next_steps=next_steps,
        annotation_level=_compute_annotation_level(verdict, policy),
        annotation_title=title,
        annotation_body=body,
        exit_code=_compute_exit_code(verdict, policy),
    )


def evaluate_audit(
    repo: str,
    baseline: BaselineSpec,
    fetch: Fetch,
    *,
    policy: CoveragePolicy = CoveragePolicy.REQUIRED,
    credential: CredentialSource = CredentialSource.NONE,
    secrets: Sequence[str] = (),
) -> AuditReport:
    """Run the settings audit and return a complete typed ``AuditReport``."""
    checks: list[ControlCheck] = []
    for section in BaselineSection:
        section_controls = [c for c in baseline.controls if c.section is section]
        if not section_controls:
            continue
        checks.extend(
            _evaluate_section(
                repo,
                baseline.default_branch,
                section,
                section_controls,
                fetch,
                secrets,
            )
        )
    return _build_report(
        repo=repo,
        policy=policy,
        credential=credential,
        checks=checks,
        secrets=secrets,
    )


def build_missing_config_report(
    repo: str,
    detail: str,
    *,
    policy: CoveragePolicy = CoveragePolicy.REQUIRED,
    credential: CredentialSource = CredentialSource.NONE,
    secrets: Sequence[str] = (),
) -> AuditReport:
    """Produce a fail-closed ZERO_COVERAGE report when baseline config is invalid."""
    safe_detail = redact_secrets(detail, secrets)
    check = ControlCheck(
        control="baseline",
        section=BaselineSection.REPOSITORY,
        requirement=ControlRequirement.REQUIRED,
        outcome=ControlOutcome.MISSING_CONFIG,
        expected="valid ci/repo-settings.json",
        actual=safe_detail,
        endpoint=str(BASELINE.name),
        detail=safe_detail,
    )
    counts = CoverageCounts(
        verified_required=0,
        total_required=0,
        drift_required=0,
        access_denied_required=0,
        missing_config_required=1,
        service_outage_required=0,
        verified_optional=0,
        total_optional=0,
        drift_optional=0,
        unverified_optional=0,
    )
    next_steps = (
        redact_secrets(
            f"Missing configuration ({safe_detail}): verify ci/repo-settings.json "
            "exists, is included in sparse-checkout, is valid JSON, and defines "
            "required controls.",
            secrets,
        ),
    )
    verdict = AuditVerdict.ZERO_COVERAGE
    title = redact_secrets(_annotation_title(verdict, counts), secrets)
    body = redact_secrets(
        _annotation_body(verdict, policy, credential, counts, (check,), next_steps),
        secrets,
    )
    return AuditReport(
        repo=repo,
        verdict=verdict,
        policy=policy,
        credential=credential,
        counts=counts,
        checks=(check,),
        next_steps=next_steps,
        annotation_level=AnnotationLevel.ERROR,
        annotation_title=title,
        annotation_body=body,
        exit_code=1,
    )


def findings_from_report(report: AuditReport) -> list[Finding]:
    """Convert non-verified controls from an ``AuditReport`` into ``Finding`` items."""
    findings: list[Finding] = []
    for check in report.checks:
        if check.outcome is ControlOutcome.VERIFIED:
            continue
        kind = (
            FindingKind.DRIFT
            if check.outcome is ControlOutcome.DRIFT
            else FindingKind.UNVERIFIED
        )
        findings.append(
            Finding(
                setting=check.control,
                expected=check.expected,
                actual=check.actual,
                kind=kind,
                outcome=check.outcome,
                requirement=check.requirement,
            )
        )
    return findings


def audit(
    repo: str,
    baseline: BaselineSpec,
    fetch: Fetch,
) -> list[Finding]:
    """Evaluate baseline controls against ``fetch`` and return non-verified findings."""
    report = evaluate_audit(repo, baseline, fetch)
    return findings_from_report(report)


def format_annotation(report: AuditReport) -> str:
    """Format the first GitHub Actions annotation line for ``report``."""
    level = _wire(report.annotation_level)
    title = _escape_annotation(report.annotation_title)
    body = _escape_annotation(report.annotation_body)
    return f"::{level} title={title}::{body}"


def render(findings: Sequence[Finding]) -> str:
    """Render a compact plain-text list of findings (compatibility helper)."""
    if not findings:
        return "repository settings match ci/repo-settings.json"
    return "\n".join(
        f"{_wire(f.kind)} ({_wire(f.outcome)}, {_wire(f.requirement)}): "
        f"{f.setting}: expected {f.expected}, live {f.actual}"
        for f in findings
    )


def render_report(report: AuditReport) -> str:
    """Render full console diagnostics starting with the first annotation."""
    c = report.counts
    lines = [
        format_annotation(report),
        f"verdict: {_wire(report.verdict)}",
        f"policy: {_wire(report.policy)}",
        f"credential_source: {_wire(report.credential)}",
        (
            f"required_controls: {c.verified_required}/{c.total_required} verified "
            f"(drift={c.drift_required}, access_denied={c.access_denied_required}, "
            f"missing_config={c.missing_config_required}, "
            f"service_outage={c.service_outage_required})"
        ),
    ]
    if c.total_optional > 0:
        lines.append(
            f"optional_controls: {c.verified_optional}/{c.total_optional} verified "
            f"(drift={c.drift_optional}, unverified={c.unverified_optional})"
        )
    for check in report.checks:
        if check.outcome is ControlOutcome.VERIFIED:
            continue
        lines.append(
            f"{_wire(check.outcome)} [{_wire(check.requirement)}]: "
            f"{check.control}: expected {check.expected}, live {check.actual}"
        )
    lines.append("next_steps:")
    for step in report.next_steps:
        lines.append(f"  - {step}")
    return "\n".join(lines)


def _md_cell(value: str) -> str:
    return value.replace("|", "\\|").replace("\n", " ")


def render_summary(report: AuditReport) -> str:
    """Render Markdown summary for ``GITHUB_STEP_SUMMARY``."""
    c = report.counts
    lines = [
        "### Repository settings audit",
        "",
        f"- **Repository:** `{report.repo}`",
        f"- **Verdict:** `{_wire(report.verdict)}`",
        f"- **Coverage policy:** `{_wire(report.policy)}`",
        f"- **Credential source:** `{_wire(report.credential)}`",
        (
            f"- **Required controls:** `{c.verified_required}/{c.total_required}` "
            f"verified (`drift={c.drift_required}`, "
            f"`access_denied={c.access_denied_required}`, "
            f"`missing_config={c.missing_config_required}`, "
            f"`service_outage={c.service_outage_required}`)"
        ),
        (
            f"- **Documented optional controls:** "
            f"`{c.verified_optional}/{c.total_optional}` verified "
            f"(`drift={c.drift_optional}`, `unverified={c.unverified_optional}`)"
        ),
        "",
        (
            "**Coverage policy contract:** Zero verified required controls "
            "(`0/N`) is never a pass and fails closed (`exit 1`) in every mode. "
            "In `required`-mode (`--coverage-policy required`), any unverified "
            "required control or drift fails closed (`exit 1`). In `advisory` "
            "mode (`--coverage-policy advisory`), partial coverage warns (`exit 0`) "
            "when at least one required control is verified and none drifted."
        ),
        "",
        "#### Control results",
        "",
        "| Control | Requirement | Outcome | Expected | Live / Detail |",
        "| --- | --- | --- | --- | --- |",
    ]
    for check in report.checks:
        lines.append(
            f"| `{_md_cell(check.control)}` | `{_wire(check.requirement)}` "
            f"| `{_wire(check.outcome)}` | `{_md_cell(check.expected)}` "
            f"| `{_md_cell(check.actual)}` |"
        )
    lines.extend(["", "#### Next steps", ""])
    for step in report.next_steps:
        lines.append(f"- {step}")
    lines.append("")
    return "\n".join(lines)


def _resolve_credential() -> ResolvedCredential:
    audit_token = (_env.get(EnvKey.SOLDR_SETTINGS_AUDIT_TOKEN) or "").strip()
    gh_token = (_env.get(EnvKey.GH_TOKEN) or "").strip()
    github_token = (_env.get(EnvKey.GITHUB_TOKEN) or "").strip()
    secrets = tuple(tok for tok in (audit_token, gh_token, github_token) if tok)
    if audit_token:
        return ResolvedCredential(
            source=CredentialSource.SETTINGS_AUDIT_TOKEN,
            token=audit_token,
            secrets=secrets,
        )
    fallback = gh_token or github_token
    if fallback:
        return ResolvedCredential(
            source=CredentialSource.WORKFLOW_GITHUB_TOKEN,
            token=fallback,
            secrets=secrets,
        )
    return ResolvedCredential(
        source=CredentialSource.NONE,
        token="",
        secrets=secrets,
    )


def _load_baseline_spec(path: Path) -> BaselineSpec:
    try:
        raw_text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise BaselineConfigError(f"cannot read baseline {path}: {error}") from error
    try:
        parsed: object = json.loads(raw_text)
    except json.JSONDecodeError as error:
        raise BaselineConfigError(
            f"invalid JSON in baseline {path}: {error}"
        ) from error
    return parse_baseline(parsed)


class _CliArgs(NamedTuple):
    repo: str
    baseline: Path
    coverage_policy: CoveragePolicy


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        repo=raw.repo,
        baseline=raw.baseline,
        coverage_policy=parse_coverage_policy(raw.coverage_policy),
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo",
        default=_env.get(EnvKey.GITHUB_REPOSITORY, "forge-ci/soldr"),
    )
    parser.add_argument("--baseline", type=Path, default=BASELINE)
    parser.add_argument(
        "--coverage-policy",
        choices=("required", "advisory"),
        default="required",
        help=(
            "required (default): fail on any unverified required control or drift; "
            "advisory: warn on partial coverage while still failing on drift or "
            "zero verified required controls"
        ),
    )
    args = parse_cli_args(parser, argv)
    policy = args.coverage_policy
    cred = _resolve_credential()

    try:
        spec = _load_baseline_spec(args.baseline)
    except BaselineConfigError as error:
        report = build_missing_config_report(
            args.repo,
            str(error),
            policy=policy,
            credential=cred.source,
            secrets=cred.secrets,
        )
    else:
        report = evaluate_audit(
            args.repo,
            spec,
            http_fetch(cred.token),
            policy=policy,
            credential=cred.source,
            secrets=cred.secrets,
        )

    console_output = redact_secrets(render_report(report), cred.secrets)
    print(console_output)
    summary_path = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if summary_path:
        summary_md = redact_secrets(render_summary(report), cred.secrets)
        with open(summary_path, "a", encoding="utf-8") as handle:
            handle.write(summary_md)
    return report.exit_code


if __name__ == "__main__":
    sys.exit(main())

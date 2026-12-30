#!/usr/bin/env python3
"""Wait for a release's full wheel set to become visible on PyPI.

The PyPI half of the release completeness gate, extracted from
auto-release.yml (soldr#2469 step 2.2). PyPI's JSON index is
read-through-cached and lags an upload by seconds to minutes, so npm must not
publish until the wheels are actually resolvable -- otherwise a user's first
`pip install soldr==X.Y.Z` can miss its platform wheel and a resolver caches
the "no compatible wheel" result.

Two things change in the move out of YAML.

**The expected set comes from the contract, not a literal.** The inline block
carried `expected=8` with a comment explaining which matrix rows it counted.
Step 2.1's whole point is that the target contract is the single source, so
this asks `release_completeness` instead; adding or removing a target updates
the gate for free.

**Filenames are checked, not just the count.** The inline block compared
`len(urls)` against 8, so eight *wrong* wheels satisfied it. That is the
0.9.0 failure class -- PR #2455 shrank the matrix, the canonical targets, the
npm selector, and the tests together, and nothing noticed five targets
vanishing because every consumer agreed with the smaller number. Comparing
names against the contract is what makes the gate independent of the thing it
is checking.

**Registry outages stay distinct from missing files (soldr#5458).** HTTP
failures, timeouts, connection errors, and malformed JSON responses never
collapse into an empty inventory `[]`. The poller preserves the last
successful inventory separately from the last probe error so operators get
accurate availability, indexing, or publication guidance and are never told
to republish based on an unavailable probe.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, Callable, NamedTuple, NoReturn, cast

PYPI_JSON = "https://pypi.org/pypi/soldr/{version}/json"


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unexpected value: {value!r}")


class ProbeStatus(Enum):
    """Whether a single PyPI JSON index probe yielded an inventory or an error."""

    OBSERVED = "observed"
    ERROR = "error"


class ProbeErrorKind(Enum):
    """Structured failure class for one PyPI JSON index probe."""

    NOT_FOUND = "not_found"
    HTTP_ERROR = "http_error"
    TIMEOUT = "timeout"
    CONNECTION_ERROR = "connection_error"
    INVALID_JSON = "invalid_json"
    INVALID_PAYLOAD = "invalid_payload"


class WaitOutcomeKind(Enum):
    """Terminal classification of a PyPI wheel-visibility polling run."""

    COMPLETE = "complete"
    EMPTY_INVENTORY = "empty_inventory"
    PARTIAL_INVENTORY = "partial_inventory"
    NOT_FOUND = "not_found"
    UNAVAILABLE = "unavailable"


@dataclass(frozen=True)
class ProbeError:
    """One failed PyPI probe observation."""

    attempt: int
    kind: ProbeErrorKind
    http_status: int | None
    detail: str


@dataclass(frozen=True)
class ObservedInventory:
    """One successful HTTP 200 PyPI inventory observation."""

    attempt: int
    published: tuple[str, ...]
    missing: tuple[str, ...]


@dataclass(frozen=True)
class PypiProbeResult:
    """Typed outcome of a single PyPI JSON index fetch."""

    status: ProbeStatus
    filenames: tuple[str, ...] = ()
    error: ProbeError | None = None


@dataclass(frozen=True)
class WaitOutcome:
    """Full diagnostic outcome of polling PyPI for a release version."""

    version: str
    expected: tuple[str, ...]
    attempts: int
    max_attempts: int
    outcome: WaitOutcomeKind
    last_inventory: ObservedInventory | None
    last_error: ProbeError | None
    reached_deadline: bool


def load_release_completeness() -> Any:
    """Load the sibling helper in direct-exec and file-loaded test modes."""
    path = Path(__file__).with_name("release_completeness.py")
    spec = importlib.util.spec_from_file_location("release_completeness", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"could not load release completeness helper: {path}")
    module = importlib.util.module_from_spec(spec)
    # Registered before exec so the helper's @dataclass classes can resolve
    # their own module namespace.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return cast(Any, module)


RELEASE_COMPLETENESS = load_release_completeness()


def expected_wheels(version: str) -> list[str]:
    """Contract-derived wheel filenames for `version` (with or without `v`)."""
    tag = version if version.startswith("v") else f"v{version}"
    return RELEASE_COMPLETENESS.expected_pypi_files(
        tag, RELEASE_COMPLETENESS.included_triples()
    )


def missing_wheels(version: str, published: list[str]) -> list[str]:
    """Contract wheels absent from `published`, in contract order.

    Pure so the gate's decision can be driven from fixtures rather than from
    a live PyPI response.
    """
    present = set(published)
    return [name for name in expected_wheels(version) if name not in present]


def published_filenames(payload: object) -> list[str]:
    """Filenames from a decoded PyPI project-version JSON payload."""
    if not isinstance(payload, dict):
        return []
    urls = payload.get("urls")
    if not isinstance(urls, list):
        return []
    return [
        entry["filename"]
        for entry in urls
        if isinstance(entry, dict) and isinstance(entry.get("filename"), str)
    ]


def parse_pypi_payload(payload: object, url: str) -> PypiProbeResult:
    """Validate a decoded PyPI JSON payload without hiding schema errors."""
    if not isinstance(payload, dict):
        return PypiProbeResult(
            status=ProbeStatus.ERROR,
            error=ProbeError(
                attempt=0,
                kind=ProbeErrorKind.INVALID_PAYLOAD,
                http_status=None,
                detail=f"PyPI payload from {url} is not a JSON object",
            ),
        )
    urls = payload.get("urls")
    if not isinstance(urls, list):
        return PypiProbeResult(
            status=ProbeStatus.ERROR,
            error=ProbeError(
                attempt=0,
                kind=ProbeErrorKind.INVALID_PAYLOAD,
                http_status=None,
                detail=f"PyPI payload from {url} is missing a list 'urls' field",
            ),
        )
    names: list[str] = []
    for index, entry in enumerate(urls):
        if not isinstance(entry, dict) or not isinstance(entry.get("filename"), str):
            return PypiProbeResult(
                status=ProbeStatus.ERROR,
                error=ProbeError(
                    attempt=0,
                    kind=ProbeErrorKind.INVALID_PAYLOAD,
                    http_status=None,
                    detail=(
                        f"PyPI payload from {url} has malformed urls[{index}] entry "
                        "without a string 'filename'"
                    ),
                ),
            )
        names.append(entry["filename"])
    return PypiProbeResult(status=ProbeStatus.OBSERVED, filenames=tuple(names))


def _probe_error_from_exception(exc: Exception, url: str) -> ProbeError:
    if isinstance(exc, urllib.error.HTTPError):
        code = exc.code
        reason = str(exc.reason)
        exc.close()
        if code == 404:
            return ProbeError(
                attempt=0,
                kind=ProbeErrorKind.NOT_FOUND,
                http_status=code,
                detail=f"HTTP 404 {reason} for {url}",
            )
        return ProbeError(
            attempt=0,
            kind=ProbeErrorKind.HTTP_ERROR,
            http_status=code,
            detail=f"HTTP {code} {reason} for {url}",
        )
    if isinstance(exc, TimeoutError):
        return ProbeError(
            attempt=0,
            kind=ProbeErrorKind.TIMEOUT,
            http_status=None,
            detail=f"request timeout contacting {url}: {exc}",
        )
    if isinstance(exc, urllib.error.URLError):
        if isinstance(exc.reason, TimeoutError):
            return ProbeError(
                attempt=0,
                kind=ProbeErrorKind.TIMEOUT,
                http_status=None,
                detail=f"request timeout contacting {url}: {exc.reason}",
            )
        return ProbeError(
            attempt=0,
            kind=ProbeErrorKind.CONNECTION_ERROR,
            http_status=None,
            detail=f"connection error contacting {url}: {exc.reason}",
        )
    if isinstance(exc, (json.JSONDecodeError, UnicodeDecodeError)):
        return ProbeError(
            attempt=0,
            kind=ProbeErrorKind.INVALID_JSON,
            http_status=None,
            detail=f"invalid JSON from {url}: {exc}",
        )
    return ProbeError(
        attempt=0,
        kind=ProbeErrorKind.CONNECTION_ERROR,
        http_status=None,
        detail=f"I/O error contacting {url}: {exc}",
    )


def fetch_published(version: str) -> PypiProbeResult:
    """Probe the version's PyPI JSON endpoint and preserve errors explicitly.

    A 404 is common while PyPI's read-through cache catches up, and transient
    HTTP 5xx/timeouts can occur mid-poll. Both remain retries inside the
    poller without collapsing into an observed empty inventory `[]`.
    """
    url = PYPI_JSON.format(version=version)
    try:
        with urllib.request.urlopen(url, timeout=30) as response:
            raw_body = response.read()
        payload = json.loads(raw_body.decode("utf-8"))
    except (
        urllib.error.HTTPError,
        urllib.error.URLError,
        json.JSONDecodeError,
        UnicodeDecodeError,
        TimeoutError,
        OSError,
    ) as exc:
        return PypiProbeResult(
            status=ProbeStatus.ERROR,
            error=_probe_error_from_exception(exc, url),
        )
    return parse_pypi_payload(payload, url)


def _classify_terminal_outcome(
    last_inventory: ObservedInventory | None,
    last_error: ProbeError | None,
    expected_count: int,
) -> WaitOutcomeKind:
    latest_probe_failed = last_error is not None and (
        last_inventory is None or last_error.attempt > last_inventory.attempt
    )
    if latest_probe_failed and last_error is not None:
        if last_error.kind is ProbeErrorKind.NOT_FOUND and last_inventory is None:
            return WaitOutcomeKind.NOT_FOUND
        return WaitOutcomeKind.UNAVAILABLE
    if last_inventory is None:
        return WaitOutcomeKind.UNAVAILABLE
    if not last_inventory.missing:
        return WaitOutcomeKind.COMPLETE
    if len(last_inventory.missing) == expected_count and not last_inventory.published:
        return WaitOutcomeKind.EMPTY_INVENTORY
    return WaitOutcomeKind.PARTIAL_INVENTORY


def _record_probe_error(attempt: int, result: PypiProbeResult) -> ProbeError:
    if result.error is not None:
        return ProbeError(
            attempt=attempt,
            kind=result.error.kind,
            http_status=result.error.http_status,
            detail=result.error.detail,
        )
    return ProbeError(
        attempt=attempt,
        kind=ProbeErrorKind.CONNECTION_ERROR,
        http_status=None,
        detail="PyPI probe returned an unspecified error",
    )


def poll_pypi_wheels(
    version: str,
    *,
    max_attempts: int,
    deadline_seconds: float,
    poll_seconds: float,
    probe: Callable[[str], PypiProbeResult] = fetch_published,
    sleep: Callable[[float], None] = time.sleep,
    now: Callable[[], float] = time.monotonic,
    log: Callable[[str], None] = print,
) -> WaitOutcome:
    """Poll until every contract wheel is visible; preserve inventory & error."""
    normalized = version.lstrip("v")
    expected = tuple(expected_wheels(version))
    last_inventory: ObservedInventory | None = None
    last_error: ProbeError | None = None
    attempts_made = 0
    reached_deadline = False

    for attempt in range(1, max_attempts + 1):
        attempts_made = attempt
        result = probe(normalized)
        if result.status is ProbeStatus.OBSERVED:
            missing = tuple(missing_wheels(version, list(result.filenames)))
            last_inventory = ObservedInventory(
                attempt=attempt,
                published=result.filenames,
                missing=missing,
            )
            log(
                f"PyPI reports {len(expected) - len(missing)}/{len(expected)} expected "
                f"files for soldr=={normalized} (attempt {attempt}/{max_attempts})"
            )
            if not missing:
                return WaitOutcome(
                    version=normalized,
                    expected=expected,
                    attempts=attempts_made,
                    max_attempts=max_attempts,
                    outcome=WaitOutcomeKind.COMPLETE,
                    last_inventory=last_inventory,
                    last_error=last_error,
                    reached_deadline=False,
                )
        else:
            last_error = _record_probe_error(attempt, result)
            log(
                f"PyPI probe failed for soldr=={normalized} "
                f"(attempt {attempt}/{max_attempts}): {last_error.detail}"
            )

        if attempt >= max_attempts:
            break
        if now() >= deadline_seconds:
            reached_deadline = True
            break
        sleep(poll_seconds)

    terminal = _classify_terminal_outcome(last_inventory, last_error, len(expected))
    return WaitOutcome(
        version=normalized,
        expected=expected,
        attempts=attempts_made,
        max_attempts=max_attempts,
        outcome=terminal,
        last_inventory=last_inventory,
        last_error=last_error,
        reached_deadline=reached_deadline,
    )


def wait_for_wheels(
    version: str,
    *,
    max_attempts: int,
    deadline_seconds: float,
    poll_seconds: float,
    fetch: Callable[[str], PypiProbeResult | list[str]] = fetch_published,
    sleep: Callable[[float], None] = time.sleep,
    now: Callable[[], float] = time.monotonic,
    log: Callable[[str], None] = print,
) -> list[str]:
    """Compatibility wrapper returning missing filenames (empty when complete)."""

    def _adapter(normalized: str) -> PypiProbeResult:
        raw = fetch(normalized)
        if isinstance(raw, PypiProbeResult):
            return raw
        return PypiProbeResult(status=ProbeStatus.OBSERVED, filenames=tuple(raw))

    outcome = poll_pypi_wheels(
        version,
        max_attempts=max_attempts,
        deadline_seconds=deadline_seconds,
        poll_seconds=poll_seconds,
        probe=_adapter,
        sleep=sleep,
        now=now,
        log=log,
    )
    if outcome.outcome is WaitOutcomeKind.COMPLETE:
        return []
    if outcome.last_inventory is not None:
        return list(outcome.last_inventory.missing)
    return list(outcome.expected)


def _error_kind_label(kind: ProbeErrorKind, http_status: int | None) -> str:
    match kind:
        case ProbeErrorKind.NOT_FOUND:
            return "HTTP 404 not found"
        case ProbeErrorKind.HTTP_ERROR:
            return f"HTTP {http_status}" if http_status is not None else "HTTP error"
        case ProbeErrorKind.TIMEOUT:
            return "timeout"
        case ProbeErrorKind.CONNECTION_ERROR:
            return "connection error"
        case ProbeErrorKind.INVALID_JSON:
            return "invalid JSON"
        case ProbeErrorKind.INVALID_PAYLOAD:
            return "malformed JSON payload"
        case _ as unreachable:
            _assert_never(unreachable)


def _guidance_for_outcome(outcome: WaitOutcomeKind) -> str:
    match outcome:
        case WaitOutcomeKind.COMPLETE:
            return ""
        case WaitOutcomeKind.UNAVAILABLE:
            return (
                "Next step: check PyPI availability and network connectivity, "
                "then re-run verification. Do not republish based on an "
                "unavailable probe."
            )
        case WaitOutcomeKind.NOT_FOUND:
            return (
                "Next step: wait for PyPI indexing to propagate and inspect "
                "publish-pypi job logs before retrying verification. Do not "
                "republish until publication status is confirmed."
            )
        case WaitOutcomeKind.EMPTY_INVENTORY:
            return (
                "Next step: wait for PyPI indexing if uploads just finished, "
                "or investigate publication (inspect publish-pypi job logs and "
                "uploaded dist/ artifacts) — PyPI returned an empty file "
                "inventory for this version."
            )
        case WaitOutcomeKind.PARTIAL_INVENTORY:
            return (
                "Next step: wait for PyPI indexing for the remaining file(s), "
                "or investigate publication (inspect publish-pypi job logs and "
                "uploaded dist/ artifacts) for the missing file(s)."
            )
        case _ as unreachable:
            _assert_never(unreachable)


def _format_failure_headline(outcome: WaitOutcome) -> str:
    stop_reason = (
        "wall-clock deadline reached"
        if outcome.reached_deadline
        else "attempts exhausted"
    )
    attempt_summary = (
        f"after {outcome.attempts}/{outcome.max_attempts} attempts ({stop_reason})"
    )
    match outcome.outcome:
        case WaitOutcomeKind.COMPLETE:
            return (
                f"All {len(outcome.expected)} expected files visible on PyPI for "
                f"soldr=={outcome.version}; verification complete."
            )
        case WaitOutcomeKind.UNAVAILABLE:
            return (
                f"PyPI verification unavailable for soldr=={outcome.version} "
                f"{attempt_summary}: could not confirm release inventory."
            )
        case WaitOutcomeKind.NOT_FOUND:
            return (
                f"PyPI has not indexed soldr=={outcome.version} yet "
                f"{attempt_summary}: index returned HTTP 404 Not Found."
            )
        case WaitOutcomeKind.EMPTY_INVENTORY:
            return (
                f"PyPI returned an empty file inventory (0/{len(outcome.expected)} "
                f"expected files) for soldr=={outcome.version} {attempt_summary}:"
            )
        case WaitOutcomeKind.PARTIAL_INVENTORY:
            observed = (
                len(outcome.expected) - len(outcome.last_inventory.missing)
                if outcome.last_inventory is not None
                else 0
            )
            return (
                f"PyPI reported partial inventory ({observed}/{len(outcome.expected)} "
                f"expected files) for soldr=={outcome.version} {attempt_summary}:"
            )
        case _ as unreachable:
            _assert_never(unreachable)


def format_wait_report(outcome: WaitOutcome) -> str:
    """Render an actionable, accurate report distinguishing outages from gaps."""
    lines = [_format_failure_headline(outcome)]
    if outcome.outcome is WaitOutcomeKind.COMPLETE:
        return lines[0]

    if outcome.last_error is not None:
        label = _error_kind_label(
            outcome.last_error.kind, outcome.last_error.http_status
        )
        lines.append(
            f"  last probe error (attempt {outcome.last_error.attempt}): "
            f"{label} — {outcome.last_error.detail}"
        )

    if outcome.last_inventory is None:
        lines.append(
            "  last successful inventory: none (no valid HTTP 200 PyPI inventory "
            "was observed; wheels are NOT confirmed missing)"
        )
    else:
        observed = len(outcome.expected) - len(outcome.last_inventory.missing)
        lines.append(
            f"  last successful inventory (attempt {outcome.last_inventory.attempt}): "
            f"{observed}/{len(outcome.expected)} expected files observed"
        )
        for name in outcome.last_inventory.missing:
            lines.append(f"  missing: {name}")

    lines.append(_guidance_for_outcome(outcome.outcome))
    return "\n".join(lines)


class _CliArgs(NamedTuple):
    version: str
    max_attempts: int
    timeout_seconds: float
    poll_seconds: float


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.version, str)
        or not isinstance(raw.max_attempts, int)
        or not isinstance(raw.timeout_seconds, float)
        or not isinstance(raw.poll_seconds, float)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        version=raw.version,
        max_attempts=raw.max_attempts,
        timeout_seconds=raw.timeout_seconds,
        poll_seconds=raw.poll_seconds,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="release version, e.g. v0.9.1")
    parser.add_argument("--max-attempts", type=int, default=60)
    parser.add_argument("--timeout-seconds", type=float, default=1800.0)
    parser.add_argument("--poll-seconds", type=float, default=15.0)
    args = _parse_cli_args(parser, argv)

    outcome = poll_pypi_wheels(
        args.version,
        max_attempts=args.max_attempts,
        deadline_seconds=time.monotonic() + args.timeout_seconds,
        poll_seconds=args.poll_seconds,
    )
    report = format_wait_report(outcome)
    if outcome.outcome is not WaitOutcomeKind.COMPLETE:
        print(report, file=sys.stderr)
        return 1
    print(report)
    return 0


if __name__ == "__main__":
    sys.exit(main())

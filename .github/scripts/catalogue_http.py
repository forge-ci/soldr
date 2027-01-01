#!/usr/bin/env python3
"""Shared fail-closed HTTP policy and origin list for soldr-toolchain consumers."""

# pyright: strict

from __future__ import annotations

import json
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Mapping, TextIO, TypeVar, cast
from urllib.parse import urlsplit

_SCRIPT_DIR = Path(__file__).resolve().parent
for _p in (_SCRIPT_DIR.parents[1] / "src", _SCRIPT_DIR):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

# The URL policy lives with the client; it is re-exported for existing callers.
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpRequest,
    NetworkFailure,
    RetryPolicy,
    display_url,
    validate_https_url,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

# --- Toolchain origin list (redirect manifest + failover) -------------------
#
# Mirrors crates/soldr-fetch/src/fetch/toolchain_origin.rs; setup-soldr
# implements the same rules. Explicit origins skip the redirect manifest;
# otherwise the manifest (short timeout) names preferred origins, the
# built-in list is appended, and a fetch moves to the next origin only on a
# network error, timeout, HTTP 404 or 5xx. Content errors never fail over.

FORGE_CI_TOOLCHAIN_ORIGIN = "https://forge-ci.github.io/soldr-toolchain"
LEGACY_TOOLCHAIN_ORIGIN = "https://zackees.github.io/soldr-toolchain"
BUILTIN_TOOLCHAIN_ORIGINS = (FORGE_CI_TOOLCHAIN_ORIGIN, LEGACY_TOOLCHAIN_ORIGIN)
DEFAULT_TOOLCHAIN_ORIGIN = BUILTIN_TOOLCHAIN_ORIGINS[0]
DEFAULT_TOOLCHAIN_REDIRECT_URL = "https://forge-ci.github.io/soldr-redirect.v1.json"
TOOLCHAIN_ORIGIN_ENV_VAR = EnvKey.SOLDR_TOOLCHAIN_ORIGIN.value
TOOLCHAIN_REDIRECT_URL_ENV_VAR = EnvKey.SOLDR_TOOLCHAIN_REDIRECT_URL.value
TOOLCHAIN_REDIRECT_ENV_VAR = EnvKey.SOLDR_TOOLCHAIN_REDIRECT.value


@dataclass(frozen=True)
class RedirectLimits:
    timeout_secs: int = 5
    max_body_bytes: int = 64 * 1024
    max_origins: int = 16


REDIRECT = RedirectLimits()
HTTP = HttpClient()


T = TypeVar("T")


class OriginFetchError(SystemExit):
    """A toolchain fetch failed; ``failover`` says another origin may work."""

    def __init__(self, message: str, *, failover: bool) -> None:
        super().__init__(message)
        self.failover = failover


def status_fails_over(status: int) -> bool:
    """HTTP 404 and 5xx mean "this origin cannot serve it, another might"."""
    return status == 404 or 500 <= status <= 599


def is_failover_error(error: BaseException) -> bool:
    """Whether ``error`` is an unavailable origin rather than bad content."""
    if isinstance(error, OriginFetchError):
        return error.failover
    if isinstance(error, NetworkFailure):
        status = error.http_status
        return status is None or status_fails_over(status)
    return isinstance(error, (TimeoutError, ConnectionError))


def parse_redirect_manifest(raw: bytes) -> list[str] | None:
    """Return the manifest's origins, or None when it is not acceptable."""
    if len(raw) > REDIRECT.max_body_bytes:
        return None
    try:
        raw_payload: object = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    if not isinstance(raw_payload, dict):
        return None
    payload = cast(dict[str, object], raw_payload)
    schema = payload.get("schema_version")
    if isinstance(schema, bool) or schema != 1:
        return None
    toolchain_obj = payload.get("toolchain")
    origins_obj = (
        cast(dict[str, object], toolchain_obj).get("origins")
        if isinstance(toolchain_obj, dict)
        else None
    )
    if not isinstance(origins_obj, list) or not origins_obj:
        return None
    origins = cast(list[object], origins_obj)
    if len(origins) > REDIRECT.max_origins:
        return None
    accepted: list[str] = []
    for origin_obj in origins:
        try:
            origin = validate_https_url(origin_obj, label="redirect origin")
        except SystemExit:
            return None
        parsed = urlsplit(origin)
        if parsed.query or parsed.fragment:
            return None
        accepted.append(origin.rstrip("/"))
    return accepted


def effective_origins(manifest_origins: list[str]) -> list[str]:
    """Manifest origins, then the built-ins, de-duplicated in order."""
    result: list[str] = []
    for origin in [*manifest_origins, *BUILTIN_TOOLCHAIN_ORIGINS]:
        origin = origin.strip().rstrip("/")
        if origin not in result:
            result.append(origin)
    return result


def fetch_redirect_origins(url: str, *, http: HttpClient = HTTP) -> list[str] | None:
    """Fetch the redirect manifest within a short limit; never raises.

    None means "use the built-in origins". The client logs a network failure.
    """
    request = HttpRequest(url, max_body_bytes=REDIRECT.max_body_bytes)
    try:
        response = http.fetch(request, policy=RetryPolicy.within(REDIRECT.timeout_secs))
    except (SystemExit, OSError, ValueError):
        return None
    return parse_redirect_manifest(response.body)


def toolchain_origins(
    explicit: str | None = None,
    *,
    environ: Mapping[str, str] | None = None,
    fetch: Callable[[str], list[str] | None] = fetch_redirect_origins,
) -> list[str]:
    """Ordered origins to try for a soldr-toolchain file.

    ``explicit`` (a ``--origin`` argument) or ``SOLDR_TOOLCHAIN_ORIGIN`` wins
    and skips the redirect manifest. ``SOLDR_TOOLCHAIN_REDIRECT=0`` uses only
    the built-in list. Otherwise the manifest at ``SOLDR_TOOLCHAIN_REDIRECT_URL``
    (default ``DEFAULT_TOOLCHAIN_REDIRECT_URL``) is consulted; an unreachable
    or invalid manifest falls back to the built-in list.
    """
    env = _env.snapshot() if environ is None else environ
    chosen = (explicit or env.get(TOOLCHAIN_ORIGIN_ENV_VAR, "")).strip()
    if chosen:
        return [chosen.rstrip("/")]
    if _env.is_off_value(env.get(TOOLCHAIN_REDIRECT_ENV_VAR, "")):
        return effective_origins([])
    url = env.get(TOOLCHAIN_REDIRECT_URL_ENV_VAR, "").strip()
    return effective_origins(fetch(url or DEFAULT_TOOLCHAIN_REDIRECT_URL) or [])


def with_origin_failover(
    origins: list[str],
    action: Callable[[str], T],
    *,
    label: str,
    stderr: TextIO | None = None,
) -> T:
    """Run ``action(origin)`` for each origin until one is not unavailable."""
    if not origins:
        raise SystemExit(f"no soldr-toolchain origin configured for {label}")
    for index, origin in enumerate(origins):
        try:
            return action(origin)
        except (SystemExit, OSError) as error:
            if index == len(origins) - 1 or not is_failover_error(error):
                raise
            print(
                f"{label} unavailable at {display_url(origin)}; "
                f"trying {display_url(origins[index + 1])}",
                file=stderr or sys.stderr,
            )
    raise AssertionError("origin loop exhausted without returning or raising")

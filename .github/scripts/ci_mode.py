#!/usr/bin/env python3
"""Select routine or complete CI coverage and pin the source commit."""

from __future__ import annotations

import argparse
import asyncio
import json
import re
import sys
import urllib.parse
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from email.utils import parsedate_to_datetime
from enum import Enum
from pathlib import Path
from typing import NamedTuple

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"ci_mode.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

# Resolve the adapter from the same reviewed checkout as this policy.
_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    Revision,
)
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpHeaders,
    HttpRequest,
    HttpResponse,
    RetryPolicy,
    parse_json_body,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

HTTP = HttpClient()
SELECTOR_SCHEMA = "fleet-ci-mode/v1"


_ALIAS_TARGETS = frozenset({"ci-test"})
BANNED_PR_LABELS = frozenset({"ci-full"})


class BannedPrLabelError(ValueError):
    """Raised when a pull request carries a banned CI label such as `ci-full`."""


@dataclass(frozen=True)
class LabelAlias:
    """One reviewed legacy label and the literal fleet label it maps onto."""

    legacy: str
    target: str

    def __post_init__(self) -> None:
        legacy_folded = (
            self.legacy.strip().casefold() if isinstance(self.legacy, str) else ""
        )
        if (
            not isinstance(self.legacy, str)
            or not self.legacy.strip()
            or legacy_folded in _ALIAS_TARGETS
            or legacy_folded in BANNED_PR_LABELS
            or not isinstance(self.target, str)
            or self.target not in _ALIAS_TARGETS
        ):
            raise ValueError(
                "label aliases must map legacy names to ci-test "
                "(ci-full is banned on pull requests)"
            )


@dataclass(frozen=True)
class LabelAliases:
    """Validated legacy-label aliases; resolving never downgrades a label."""

    entries: tuple[LabelAlias, ...] = ()

    def resolve(self, name: str) -> str:
        for entry in self.entries:
            if entry.legacy == name:
                return entry.target
        return name


class CiMode(Enum):
    MINIMAL = "minimal"
    TEST = "test"
    FULL = "full"


def parse_ci_mode(raw: CiMode | str) -> CiMode:
    if isinstance(raw, CiMode):
        return raw
    for member in CiMode:
        if member.value == raw:
            return member
    raise ValueError(f"missing or unknown CI mode: {raw!r}")


@dataclass(frozen=True)
class ModeSelection:
    """The selected CI tier and the lowercase commit it is pinned to."""

    mode: CiMode
    checkout_sha: str


class JsonPayload(dict[str, object]):
    """Typed JSON object wrapper at the wire boundary (PY-002)."""


def label_aliases_from_adapter(adapter: object) -> LabelAliases:
    """Map reviewed legacy controls onto literal fleet labels, never downgrade."""
    if not isinstance(adapter, Mapping):
        raise ValueError(
            "selector adapter requires integer schema_version 1 and label_aliases"
        )
    schema = adapter.get("schema_version")
    aliases = adapter.get("label_aliases")
    if (
        not isinstance(schema, int)
        or isinstance(schema, bool)
        or schema != 1
        or not isinstance(aliases, dict)
    ):
        raise ValueError(
            "selector adapter requires integer schema_version 1 and label_aliases"
        )
    return LabelAliases(
        tuple(LabelAlias(alias, target) for alias, target in aliases.items())
    )


class _GitHubEvent(Enum):
    PULL_REQUEST = "pull_request"
    PUSH = "push"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    MERGE_GROUP = "merge_group"
    SCHEDULE = "schedule"
    OTHER = "other"


class _AuthorPermission(Enum):
    ADMIN = "admin"
    MAINTAIN = "maintain"
    WRITE = "write"
    READ = "read"
    NONE = "none"
    UNKNOWN = "unknown"


class _PrLabel(Enum):
    CI_TEST = "ci-test"


_WRITER_PERMISSIONS = frozenset(
    {_AuthorPermission.WRITE, _AuthorPermission.MAINTAIN, _AuthorPermission.ADMIN}
)
_VALID_API_PERMISSIONS = frozenset(
    {
        _AuthorPermission.ADMIN,
        _AuthorPermission.WRITE,
        _AuthorPermission.READ,
        _AuthorPermission.NONE,
    }
)


def parse_github_event(raw: object) -> _GitHubEvent:
    if isinstance(raw, _GitHubEvent):
        return raw
    if isinstance(raw, str):
        for member in _GitHubEvent:
            if member is not _GitHubEvent.OTHER and member.value == raw:
                return member
    return _GitHubEvent.OTHER


def parse_author_permission(raw: object) -> _AuthorPermission:
    if isinstance(raw, _AuthorPermission):
        return raw
    if isinstance(raw, str):
        for member in _AuthorPermission:
            if member is not _AuthorPermission.UNKNOWN and member.value == raw:
                return member
    return _AuthorPermission.UNKNOWN


def parse_pr_labels(names: set[str]) -> set[_PrLabel]:
    found: set[_PrLabel] = set()
    for member in _PrLabel:
        if member.value in names:
            found.add(member)
    return found


def _find_banned_pr_labels(raw_names: list[str], aliases: LabelAliases) -> list[str]:
    banned: set[str] = set()
    for raw in raw_names:
        folded = raw.strip().casefold()
        if folded in BANNED_PR_LABELS:
            banned.add(folded)
        resolved = aliases.resolve(raw).strip().casefold()
        if resolved in BANNED_PR_LABELS:
            banned.add(resolved)
    return sorted(banned)


# stringly: edge
def _pr_is_open(data: dict) -> bool:
    return data.get("state") == "open"


@dataclass(frozen=True)
class _ParsedPullRequest:
    """Typed boundary projection of a GitHub `pull_request` webhook payload."""

    head_sha: str
    label_names: tuple[str, ...]


def _parse_pull_request_event(event: object) -> _ParsedPullRequest:
    event_map = event if isinstance(event, Mapping) else {}
    pr = event_map.get("pull_request")
    if not isinstance(pr, dict):
        raise ValueError("pull_request payload is missing")
    head = pr.get("head")
    sha = head.get("sha") if isinstance(head, dict) else None
    if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-fA-F]{40}", sha):
        raise ValueError("pull_request head SHA is missing or invalid")
    raw_labels = pr.get("labels")
    names: list[str] = []
    if isinstance(raw_labels, list):
        for label in raw_labels:
            if isinstance(label, dict):
                raw_name = label.get("name")
                if isinstance(raw_name, str):
                    names.append(raw_name)
    return _ParsedPullRequest(head_sha=sha.lower(), label_names=tuple(names))


def _select_pull_request_mode(
    event: object,
    aliases: LabelAliases,
    author_permission: str | None,
) -> ModeSelection:
    pr = _parse_pull_request_event(event)
    banned = _find_banned_pr_labels(list(pr.label_names), aliases)
    if banned:
        joined = ", ".join(banned)
        raise BannedPrLabelError(
            f"banned PR label(s) [{joined}]: `ci-full` is retired and banned on "
            "pull requests (soldr#5819/#5821). Remove the `ci-full` label and "
            "use local proofing (`./push`), deterministic path-scoped target "
            "lanes, `.github/workflows/target-replay.yml` for single-target "
            "ad-hoc replay, or `CI` `workflow_dispatch` (`CI full <sha>`) / "
            "`ci/release.py` for exact-SHA release validation."
        )
    names = {aliases.resolve(name) for name in pr.label_names}
    parsed_labels = parse_pr_labels(names)
    parsed_perm = parse_author_permission(author_permission)
    mode = (
        CiMode.FULL
        if parsed_perm not in _WRITER_PERMISSIONS
        else CiMode.TEST
        if _PrLabel.CI_TEST in parsed_labels
        else CiMode.MINIMAL
    )
    return ModeSelection(mode, pr.head_sha)


def select_mode(
    event_name: str,
    event: object,
    candidate_sha: str,
    *,
    author_permission: str | None = None,
    label_aliases: LabelAliases | None = None,
) -> ModeSelection:
    event_map = event if isinstance(event, Mapping) else {}
    aliases = label_aliases or LabelAliases()
    parsed_event = parse_github_event(event_name)
    if parsed_event in (_GitHubEvent.WORKFLOW_DISPATCH, _GitHubEvent.SCHEDULE):
        # Nightly (schedule) is the deferred full matrix; main() passes
        # GITHUB_SHA as its candidate so both events bind one exact commit.
        if not re.fullmatch(r"[0-9a-fA-F]{40}", candidate_sha):
            raise ValueError(f"{event_name} requires a full 40-character candidate SHA")
        return ModeSelection(CiMode.FULL, candidate_sha.lower())
    if parsed_event is _GitHubEvent.MERGE_GROUP:
        group = event_map.get("merge_group")
        sha = group.get("head_sha") if isinstance(group, dict) else None
        if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-fA-F]{40}", sha):
            raise ValueError("merge_group head SHA is missing or invalid")
        # Fast queue: the merge group validates the linux x64 host lane only
        # (lint + build-linux-x64). The full matrix is deferred to the nightly
        # schedule and exact-SHA candidate dispatch, never deleted.
        return ModeSelection(CiMode.MINIMAL, sha.lower())
    if parsed_event is _GitHubEvent.PULL_REQUEST:
        return _select_pull_request_mode(event, aliases, author_permission)
    if parsed_event is _GitHubEvent.PUSH:
        sha = event_map.get("after")
        if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-fA-F]{40}", sha):
            raise ValueError("push commit SHA is missing or invalid")
        # Post-merge Linux-only test tier. A full matrix per merge queued the
        # org's scarce hosted macOS/windows-11-arm runners (other repos'
        # release smoke jobs waited behind it). The full matrix runs on the
        # nightly schedule and exact-SHA candidate dispatch (the only run
        # release_full_ci_gate.py accepts).
        return ModeSelection(CiMode.TEST, sha.lower())
    raise ValueError(f"unsupported CI event: {event_name}")


def permission_from_response(
    data: dict, *, login: str, response_date: str, now: float
) -> str | None:
    """Bind a fresh permission response to the queried author, never association."""
    try:
        age = now - parsedate_to_datetime(response_date).timestamp()
    except (ValueError, TypeError, OverflowError):
        return None
    user = data.get("user")
    if (
        not 0 <= age <= 60
        or not isinstance(user, dict)
        or str(user.get("login", "")).casefold() != login.casefold()
    ):
        return None
    permission = data.get("permission")
    return (
        permission
        if isinstance(permission, str)
        and parse_author_permission(permission) in _VALID_API_PERMISSIONS
        else None
    )


def _fetch_fresh(
    url: str, token: str, timeout: float, *, http: HttpClient = HTTP
) -> HttpResponse:
    """Read the live answer. The client logs why, if there is none."""
    headers = HttpHeaders(
        {
            "Authorization": f"Bearer {token}",
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "Cache-Control": "no-cache",
        }
    )
    return http.fetch(
        HttpRequest(url, headers=headers), policy=RetryPolicy.within(timeout)
    )


def lookup_author_permission(
    event: object,
    repository: str,
    token: str,
    *,
    timeout: float = 20.0,
    http: HttpClient = HTTP,
) -> str | None:
    """Read effective base-repo permission anew on every run, including reruns."""
    if not isinstance(event, Mapping):
        return None
    pr = event.get("pull_request")
    if not isinstance(pr, dict):
        return None
    base = pr.get("base")
    base = base.get("repo") if isinstance(base, dict) else None
    user = pr.get("user")
    login = user.get("login") if isinstance(user, dict) else None
    if (
        not token
        or not re.fullmatch(r"[\w.-]+/[\w.-]+", repository)
        or not isinstance(base, dict)
        or base.get("full_name") != repository
        or not isinstance(login, str)
        or not login
    ):
        return None
    author = urllib.parse.quote(login, safe="")
    url = f"https://api.github.com/repos/{repository}/collaborators/{author}/permission"
    try:
        response = _fetch_fresh(url, token, timeout, http=http)
        data = parse_json_body(response.body).value
    except (OSError, ValueError):
        # None is "unknown", which every caller treats as no permission.
        return None
    if not isinstance(data, dict):
        return None
    return permission_from_response(
        data,
        login=login,
        response_date=response.headers.get("Date", ""),
        now=http.now(),
    )


# pyrighter: edge
def lookup_current_pull_request(
    event: object,
    repository: str,
    token: str,
    *,
    timeout: float = 20.0,
    http: HttpClient = HTTP,
) -> JsonPayload | None:
    """Fetch current labels and head, scoped to the original base and PR number."""
    if not isinstance(event, Mapping):
        return None
    pr = event.get("pull_request")
    number = event.get("number")
    base = pr.get("base") if isinstance(pr, dict) else None
    base = base.get("repo") if isinstance(base, dict) else None
    if (
        not token
        or not re.fullmatch(r"[\w.-]+/[\w.-]+", repository)
        or not isinstance(number, int)
        or isinstance(number, bool)
        or number <= 0
        or not isinstance(base, dict)
        or base.get("full_name") != repository
    ):
        return None
    url = f"https://api.github.com/repos/{repository}/pulls/{number}"
    try:
        response = _fetch_fresh(url, token, timeout, http=http)
        data = parse_json_body(response.body).value
        age = (
            http.now()
            - parsedate_to_datetime(response.headers.get("Date", "")).timestamp()
        )
        if not isinstance(data, dict) or not 0 <= age <= 60:
            return None
        current_base = data.get("base")
        current_base = (
            current_base.get("repo") if isinstance(current_base, dict) else None
        )
        labels = data.get("labels")
        if (
            data.get("number") != number
            or not isinstance(current_base, dict)
            or current_base.get("full_name") != repository
            or not _pr_is_open(data)
            or not isinstance(labels, list)
            or any(
                not isinstance(label, dict) or not isinstance(label.get("name"), str)
                for label in labels
            )
        ):
            return None
        current_event = JsonPayload({"number": number, "pull_request": data})
        try:
            select_mode("pull_request", current_event, "")
        except BannedPrLabelError:
            return current_event
        return current_event
    except (OSError, ValueError, TypeError, OverflowError):
        return None


def verify_checkout(expected_sha: str, checked_out_sha: str) -> None:
    if checked_out_sha.lower() != expected_sha:
        raise ValueError(f"checked out {checked_out_sha}, expected {expected_sha}")


class CliArgs(NamedTuple):
    event_name: str
    event_path: str
    candidate_sha: str
    adapter: Path | None
    checked_out_sha: str
    github_output: str


def parse_cli(argv: Sequence[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", default=_env.get(EnvKey.GITHUB_EVENT_NAME, ""))
    parser.add_argument("--event-path", default=_env.get(EnvKey.GITHUB_EVENT_PATH, ""))
    parser.add_argument("--candidate-sha", default="")
    parser.add_argument("--adapter", type=Path)
    parser.add_argument("--checked-out-sha", default="")
    parser.add_argument("--github-output", default=_env.get(EnvKey.GITHUB_OUTPUT, ""))
    raw = parser.parse_args(argv)
    return CliArgs(
        event_name=raw.event_name,
        event_path=raw.event_path,
        candidate_sha=raw.candidate_sha,
        adapter=raw.adapter,
        checked_out_sha=raw.checked_out_sha,
        github_output=raw.github_output,
    )


def resolve_candidate_sha(event_name: str, requested: str, github_sha: str) -> str:
    """A nightly run has no candidate input, so it tests the workflow's commit.

    A dispatch without a candidate stays empty: select_mode() refuses it.
    """
    if requested:
        return requested
    nightly = parse_github_event(event_name) is _GitHubEvent.SCHEDULE
    return github_sha if nightly else ""


# The lookup is read at call time, so a caller may pass a typed fake. CI passes none.
AuthorPermissionLookup = Callable[[object, str, str], str | None]


def main(
    argv: Sequence[str] | None = None,
    *,
    lookup_permission: AuthorPermissionLookup | None = None,
) -> int:
    args = parse_cli(argv)
    lookup = (
        lookup_author_permission if lookup_permission is None else lookup_permission
    )
    checked_out_sha = args.checked_out_sha
    if not checked_out_sha:
        checked_out_sha = asyncio.run(
            AsyncGitClient(Path.cwd()).resolve_commit(Revision("HEAD"))
        ).value
    event = json.loads(Path(args.event_path).read_text(encoding="utf-8"))
    permission = (
        lookup(
            event,
            _env.get(EnvKey.GITHUB_REPOSITORY, ""),
            _env.get(EnvKey.GITHUB_TOKEN, ""),
        )
        if args.event_name == "pull_request"
        else None
    )
    adapter = (
        json.loads(args.adapter.read_text(encoding="utf-8")) if args.adapter else None
    )
    if args.adapter and not isinstance(adapter, dict):
        raise ValueError("selector adapter must be an object")
    try:
        selection = select_mode(
            args.event_name,
            event,
            resolve_candidate_sha(
                args.event_name,
                args.candidate_sha,
                _env.get(EnvKey.GITHUB_SHA, ""),
            ),
            author_permission=permission,
            label_aliases=(
                label_aliases_from_adapter(adapter) if adapter is not None else None
            ),
        )
    except BannedPrLabelError as exc:
        print(f"::error::{exc}", file=sys.stderr)
        return 1
    mode, sha = selection.mode.value, selection.checkout_sha
    verify_checkout(sha, checked_out_sha)
    if not args.github_output:
        raise ValueError("GITHUB_OUTPUT is required")
    with Path(args.github_output).open("a", encoding="utf-8") as output:
        output.write(f"mode={mode}\ncheckout_sha={sha}\n")
        output.write(f"selector_schema={SELECTOR_SCHEMA}\n")
        output.write(f"author_permission={permission or 'unknown'}\n")
    print(
        f"CI mode: {mode}; checked out SHA: {sha}; author permission: {permission or 'unknown'}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

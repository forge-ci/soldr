#!/usr/bin/env python3
"""Create the release tag and the draft GitHub Release, idempotently.

The two mutating steps of the publish job, extracted from auto-release.yml
(soldr#2469 step 2.2). Both were inline bash: check-then-act, with a
`GITHUB_STEP_SUMMARY` block emitting copy-pasteable recovery commands when the
token cannot perform the mutation (soldr#1252).

Behavior is preserved exactly, including the check-first idempotency that makes
a rerun after a partial success safe -- an existing tag is a skip, and an
existing draft keeps every file that already matches. Only missing, partial or
wrong files are sent, one `gh` call per file, so a slow or dropped connection
costs the files in flight and not the whole release.

One thing genuinely changes. The inline steps passed `dist/*` to `gh`, relying
on the shell to expand it; here the glob is expanded in Python. That closes a
real hole: with no matches, bash passes the literal string `dist/*` through and
`gh` fails with a confusing "path not found" deep inside the upload, so an
empty `dist/` looked like a `gh` problem. `release_assets()` raises a named
error instead, and it is tested.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import random
import re
import subprocess
import sys
import time
from collections.abc import Awaitable, Callable, Sequence
from dataclasses import asdict, dataclass, field, replace
from enum import Enum
from pathlib import Path
from typing import NamedTuple, Protocol, cast

sys.path.insert(0, str(Path(__file__).resolve().parent))
# pylint: disable-next=wrong-import-position
import release_completeness  # noqa: E402 -- script-relative import

# Use regular-file capture without an installed Python dependency.
_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandOutcome,
    AsyncCommandTransport,
    AsyncGhOptions,
    AsyncGitHubError,
    AsyncGitHubMutationClient,
    AsyncGitHubReadClient,
    AsyncInvocationPlan,
    CleanupState,
    GitRef,
    MutationOutcome,
    PartialOutputStatus,
    PipeDrainState,
    ReleaseViewRecord,
    RepoSlug,
    TagName,
    TerminationReason,
    UploadDeadline,
    default_async_transport,
    parse_tag_ref_commit,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

Runner = Callable[[Sequence[str]], subprocess.CompletedProcess[str]]

BLOCKED_NOTE = (
    "Registry publishes are blocked until the GitHub release tag/assets "
    "can be created. See soldr#1252."
)


def _runner_to_transport(run: Runner) -> AsyncCommandTransport:
    async def _transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        completed = run(plan.argv)
        return AsyncCommandOutcome(
            reason=TerminationReason.COMPLETED,
            returncode=completed.returncode,
            stdout=(completed.stdout or "").encode("utf-8"),
            stderr=(completed.stderr or "").encode("utf-8"),
            partial=PartialOutputStatus(
                stdout=PipeDrainState.COMPLETE,
                stderr=PipeDrainState.COMPLETE,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=0.0,
        )

    return _transport


EXCERPT_CHARS = 500


def gh_output_excerpt(
    completed: subprocess.CompletedProcess[str] | MutationOutcome,
) -> str:
    """One-line excerpt of a gh call's stderr (else stdout) for `::error::`.

    soldr#3385: the canned annotation used to drop gh's real reason
    (permission / rate limit / API error). Mirrors
    `stage_release_binaries.run_tool`, which folds output into its error.
    """
    text = (completed.stderr or "").strip() or (completed.stdout or "").strip()
    flat = " ".join(text.split())
    return flat[:EXCERPT_CHARS] if flat else "<no output>"


def gh_output_block(
    completed: subprocess.CompletedProcess[str] | MutationOutcome,
) -> str:
    """Markdown block with gh's full captured output for the step summary."""
    return "\n".join(
        [
            f"gh exited with {completed.returncode}:",
            "```",
            (completed.stdout or "").rstrip(),
            (completed.stderr or "").rstrip(),
            "```",
            "",
        ]
    )


def forward_stderr(
    args: Sequence[str], completed: subprocess.CompletedProcess[str]
) -> None:
    """Always forward gh's stderr, prefixed, on success too (soldr#3389)."""
    prefix = " ".join(list(args)[:3])
    for line in (completed.stderr or "").splitlines():
        if line.strip():
            print(f"{prefix}: {line}", file=sys.stderr)


def logged(run: Runner) -> Runner:
    """Wrap a runner so every call's stderr is forwarded to our stderr."""

    def wrapper(args: Sequence[str]) -> subprocess.CompletedProcess[str]:
        completed = run(args)
        forward_stderr(args, completed)
        return completed

    return wrapper


# soldr#3343: transient GitHub API / upload failures are retried; anything
# else (auth, permission, 404 probes, immutable-release 422, conflicts) is
# returned at once, so it fails fast instead of burning ten attempts.
RETRY_ATTEMPTS = 10
TRANSIENT = re.compile(
    r"HTTP 5\d\d|HTTP 429|rate limit|timed? ?out|timeout|connection reset"
    r"|connection refused|EOF|temporar(il)?y unavailable|bad gateway"
    r"|service unavailable|gateway time-?out",
    re.IGNORECASE,
)


# An upload may also fail because the connection dropped. GitHub answers 408
# when a body stops arriving, and "already exists" when `gh` repeats a request
# whose first try left a partial file; the next call replaces that file.
UPLOAD_TRANSIENT = re.compile(
    TRANSIENT.pattern + r"|HTTP 408|broken pipe|connection (was )?(lost|closed|aborted)"
    r"|closed network connection|network is unreachable|no route to host"
    r"|no such host|error connecting to|stream error|already.exists",
    re.IGNORECASE,
)


def is_transient(
    completed: subprocess.CompletedProcess[str] | MutationOutcome,
    pattern: re.Pattern[str] = TRANSIENT,
) -> bool:
    text = f"{completed.stderr or ''}\n{completed.stdout or ''}"
    return completed.returncode != 0 and pattern.search(text) is not None


def backoff_delay(attempt: int) -> float:
    """Bounded exponential backoff with full jitter: <= min(60, 2**attempt) s."""
    return random.uniform(0, min(60.0, 2.0**attempt))


# pyrighter: edge
def _termination_reason_wire(reason: TerminationReason) -> str:
    return reason.value


def _outcome_to_completed(
    argv: Sequence[str], outcome: AsyncCommandOutcome
) -> subprocess.CompletedProcess[str]:
    rc = outcome.returncode if outcome.returncode is not None else 1
    stdout = outcome.stdout.decode("utf-8", errors="replace")
    stderr = outcome.stderr.decode("utf-8", errors="replace")
    if outcome.reason is not TerminationReason.COMPLETED and not stderr:
        stderr = outcome.spawn_error or _termination_reason_wire(outcome.reason)
    return subprocess.CompletedProcess(
        args=list(argv), returncode=rc, stdout=stdout, stderr=stderr
    )


def _logged_transport(transport: AsyncCommandTransport) -> AsyncCommandTransport:
    async def _wrapper(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        outcome = await transport(plan)
        forward_stderr(plan.argv, _outcome_to_completed(plan.argv, outcome))
        return outcome

    return _wrapper


def _retrying_transport(
    transport: AsyncCommandTransport,
    *,
    attempts: int = RETRY_ATTEMPTS,
    sleep: Callable[[float], Awaitable[None]] | None = None,
) -> AsyncCommandTransport:
    async def _wrapper(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        outcome = await transport(plan)
        for attempt in range(1, attempts):
            completed = _outcome_to_completed(plan.argv, outcome)
            if not is_transient(completed):
                return outcome
            delay = backoff_delay(attempt)
            print(
                f"transient failure ({gh_output_excerpt(completed)}); "
                f"attempt {attempt + 1}/{attempts} of `{' '.join(list(plan.argv)[:3])}` "
                f"in {delay:.1f}s",
                file=sys.stderr,
            )
            if sleep is not None:
                await sleep(delay)
            else:
                await asyncio.sleep(delay)
            outcome = await transport(plan)
        return outcome

    return _wrapper


def retrying(
    run: Runner,
    *,
    attempts: int = RETRY_ATTEMPTS,
    sleep: Callable[[float], None] | None = None,
) -> Runner:
    """Retry a call while it fails transiently, logging every attempt."""
    import time as _time  # pylint: disable=import-outside-toplevel

    def wrapper(args: Sequence[str]) -> subprocess.CompletedProcess[str]:
        completed = run(args)
        for attempt in range(1, attempts):
            if not is_transient(completed):
                return completed
            delay = backoff_delay(attempt)
            print(
                f"transient failure ({gh_output_excerpt(completed)}); "
                f"attempt {attempt + 1}/{attempts} of `{' '.join(list(args)[:3])}` "
                f"in {delay:.1f}s",
                file=sys.stderr,
            )
            (sleep or _time.sleep)(delay)
            completed = run(args)
        return completed

    return wrapper


def release_assets(dist: Path) -> list[str]:
    """Files to upload, sorted for a deterministic command line.

    Raises when empty: the inline `dist/*` silently degraded to a literal
    argument here, which surfaced as an unrelated-looking `gh` error.
    """
    if not dist.is_dir():
        raise FileNotFoundError(f"release asset directory does not exist: {dist}")
    files = sorted(str(path) for path in dist.iterdir() if path.is_file())
    if not files:
        raise FileNotFoundError(f"no release assets found in {dist}")
    return files


def tag_recovery_summary(repo: str, tag: str, sha: str) -> str:
    """Copy-pasteable recovery for a tag the token could not create."""
    return "\n".join(
        [
            "## Manual release recovery needed (tag)",
            "```",
            f"gh api repos/{repo}/git/refs -X POST -f ref=refs/tags/{tag} -f sha={sha}",
            "```",
            "",
        ]
    )


def release_recovery_summary(repo: str, tag: str, sha: str, run_id: str) -> str:
    """Copy-pasteable recovery for a release the token could not create."""
    return "\n".join(
        [
            "## Manual release recovery needed (GitHub release)",
            "```",
            f"gh run download {run_id} --repo {repo} --pattern 'release-soldr-*' --dir dist",
            # A failed upload leaves its draft behind, and GitHub accepts a second.
            f"if gh release view {tag} --repo {repo}; then",
            f"  gh release upload {tag} dist/* --repo {repo} --clobber",
            "else",
            f"  gh release create {tag} dist/* --repo {repo} --draft "
            f"--generate-notes --target {sha} --title {tag}",
            "fi",
            "```",
            "Or start the release again for the same commit: it keeps the files "
            "that are complete and sends the others.",
            "",
        ]
    )


def append_summary(text: str) -> None:
    """Append to the job summary when GitHub provides one."""
    path = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if not path:
        return
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(text)


def write_output(name: str, value: str) -> None:
    """Set a step output when GitHub provides the file."""
    path = _env.get(EnvKey.GITHUB_OUTPUT)
    if not path:
        return
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(f"{name}={value}\n")


# Creating a draft makes GitHub write the release notes, so it gets more than
# the limit of a short API call.
CREATE_DEADLINE_SECS = 120.0


@dataclass(frozen=True)
class UploadRetry:
    """Bounds for uploading the release assets, one `gh` call per file.

    The upload goes on while rounds complete files. It stops after
    `idle_rounds` rounds in a row that completed none, or when `budget_secs`
    is used up. The budget must leave the publish job time for its other steps,
    which took under six minutes in runs 53239545176 and 53249046772.

    Releases v0.9.70 and v0.9.72 sent five files at a time at about 0.8 MB/s
    together, so a healthy file can be as slow as 0.14 MB/s.
    """

    idle_rounds: int = 4
    parallel: int = 5
    budget_secs: float = 3000.0
    deadline: UploadDeadline = field(
        default_factory=lambda: UploadDeadline(
            floor_secs=CREATE_DEADLINE_SECS,
            cap_secs=1800.0,
            slowest_bytes_per_sec=96 * 1024,
        )
    )
    clock: Callable[[], float] = time.monotonic
    sleep: Callable[[float], Awaitable[None]] = asyncio.sleep


@dataclass(frozen=True)
class _GhClients:
    """`mutate` retries by itself. `once` does not, and is for uploads only.

    Repeating `gh release create` would leave a second draft, so a failed
    create has to look for the draft again before its next attempt.
    """

    read: AsyncGitHubReadClient
    mutate: AsyncGitHubMutationClient
    once: Callable[[UploadDeadline], AsyncGitHubMutationClient]


def _gh_clients(
    repo: str,
    run: Runner | None = None,
    *,
    transport: AsyncCommandTransport | None = None,
    sleep: Callable[[float], None] | None = None,
) -> _GhClients:
    options = AsyncGhOptions(repo=RepoSlug.parse(repo))
    base_transport: AsyncCommandTransport
    single: AsyncCommandTransport
    if transport is not None:
        base_transport = single = transport
    elif run is not None:
        base_transport = _runner_to_transport(retrying(logged(run), sleep=sleep))
        single = _runner_to_transport(logged(run))
    else:
        single = _logged_transport(default_async_transport)
        base_transport = _retrying_transport(single)

    def once(deadline: UploadDeadline) -> AsyncGitHubMutationClient:
        return AsyncGitHubMutationClient(
            replace(
                options, deadline_secs=CREATE_DEADLINE_SECS, upload_deadline=deadline
            ),
            transport=single,
        )

    return _GhClients(
        read=AsyncGitHubReadClient(options, transport=base_transport),
        mutate=AsyncGitHubMutationClient(options, transport=base_transport),
        once=once,
    )


async def _settled(call: Awaitable[MutationOutcome]) -> MutationOutcome:
    """Turn a timeout or spawn failure into a failed outcome.

    The client raises those, and a traceback skipped the recovery summary.
    """
    try:
        return await call
    except AsyncGitHubError as error:
        return MutationOutcome(
            ok=False, returncode=error.returncode or 1, stdout="", stderr=str(error)
        )


async def ensure_tag(
    repo: str,
    tag: str,
    sha: str,
    run: Runner | None = None,
    *,
    transport: AsyncCommandTransport | None = None,
    sleep: Callable[[float], None] | None = None,
) -> int:
    """Create `tag` at `sha`, or accept it if it already points there.

    `sleep` waits between retries of a `run` callable; None is `time.sleep`.
    """
    clients = _gh_clients(repo, run, transport=transport, sleep=sleep)
    typed_tag = TagName(tag)
    try:
        probe = await clients.read.probe_tag_ref(typed_tag)
        existing = (
            parse_tag_ref_commit(probe.stdout, typed_tag) if probe.exists else None
        )
    except AsyncGitHubError as error:
        print(f"::error::cannot check tag {tag}: {error}")
        return 1
    if existing is not None:
        if existing.value != sha.lower():
            print(
                f"::error::tag {tag} already exists at commit {existing.value}, but "
                f"this release is built from {sha}. Nothing was created. Release "
                "from the tagged commit, or use a new version."
            )
            return 1
        print(f"tag {tag} already exists at {sha} - skipping create")
        return 0
    if not probe.not_found:
        print(
            f"::error::cannot check tag {tag}: {(probe.stderr or probe.stdout).strip()}"
        )
        return 1
    created = await _settled(clients.mutate.create_tag_ref(typed_tag, GitRef(sha)))
    if created.ok:
        return 0
    print(
        f"::error::GITHUB_TOKEN could not create tag {tag} via /git/refs. "
        f"{BLOCKED_NOTE} gh output: {gh_output_excerpt(created)}"
    )
    append_summary(tag_recovery_summary(repo, tag, sha) + gh_output_block(created))
    return 1


@dataclass(frozen=True)
class _LocalAsset:
    """A file to release, with what GitHub must report once it has all of it."""

    path: Path
    size: int
    sha256: str

    @classmethod
    def read(cls, path: Path) -> _LocalAsset:
        with path.open("rb") as handle:
            digest = hashlib.file_digest(handle, "sha256").hexdigest()
        return cls(path=path, size=path.stat().st_size, sha256=digest)

    def is_on(self, release: ReleaseViewRecord) -> bool:
        return any(
            asset.complete and asset.size == self.size and asset.sha256 == self.sha256
            for asset in release.assets
            if asset.name == self.path.name
        )


def _failed(reason: str) -> MutationOutcome:
    return MutationOutcome(ok=False, returncode=1, stdout="", stderr=reason)


def _say(text: str) -> None:
    print(text, flush=True)


@dataclass(frozen=True)
class _Round:
    """How many files GitHub lacked at the start of a round, and how it ended."""

    missing: int
    outcome: MutationOutcome


@dataclass
class _DraftUpload:
    """Brings the draft release for `tag` to hold exactly the local files."""

    clients: _GhClients
    tag: TagName
    sha: str
    assets: tuple[_LocalAsset, ...]
    retry: UploadRetry
    created: bool = False
    ends: float = 0.0

    def _client(self) -> AsyncGitHubMutationClient | None:
        """A client for one call that ends within the budget, if time is left."""
        left = self.ends - self.retry.clock()
        limit = self.retry.deadline
        if left < limit.floor_secs:
            return None
        return self.clients.once(replace(limit, cap_secs=min(limit.cap_secs, left)))

    async def _round(self) -> _Round:
        """Look at the draft, then create it or send the files that it lacks.

        A look at GitHub decides what is missing, never the answer to an upload:
        an answer can get lost after the file has arrived.
        """
        everything = len(self.assets)
        try:
            release = await self.clients.read.find_release(self.tag)
        except AsyncGitHubError as error:
            return _Round(everything, _failed(str(error)))
        if release is None:
            client = self._client()
            if client is None:
                return _Round(everything, _failed("no time left to create the draft"))
            if self.created:
                # A second create would leave a second draft.
                return _Round(
                    everything,
                    _failed(f"draft {self.tag.value} is temporarily unavailable"),
                )
            outcome = await _settled(
                client.create_release(
                    self.tag,
                    title=self.tag.value,
                    target_sha=GitRef(self.sha),
                    assets=(),
                    draft=True,
                    generate_notes=True,
                )
            )
            self.created = outcome.ok
            return _Round(everything, outcome)
        if not release.is_draft:
            return _Round(
                everything,
                _failed(
                    f"release {self.tag.value} is already published; "
                    "nothing was uploaded"
                ),
            )
        missing = [asset for asset in self.assets if not asset.is_on(release)]
        total = sum(asset.size for asset in missing)
        _say(
            f"draft {self.tag.value} has {len(self.assets) - len(missing)} of "
            f"{len(self.assets)} files; {total / 1e6:.1f} MB left to send"
        )
        if missing and self._client() is None:
            return _Round(
                len(missing),
                _failed(
                    f"no time left to upload {len(missing)} files of {self.tag.value}"
                ),
            )
        return _Round(len(missing), await self._send(missing))

    async def _send(self, missing: Sequence[_LocalAsset]) -> MutationOutcome:
        """Send files side by side; a dropped one does not stop the others."""
        slots = asyncio.Semaphore(self.retry.parallel)
        failures: list[MutationOutcome] = []
        refused: list[MutationOutcome] = []

        async def send(asset: _LocalAsset) -> None:
            async with slots:
                client = None if refused else self._client()
                if client is None:
                    return
                started = self.retry.clock()
                outcome = await _settled(
                    client.upload_release_assets(self.tag, (asset.path,), clobber=True)
                )
                secs = max(self.retry.clock() - started, 0.001)
                size = asset.size / 1e6
                if outcome.ok:
                    _say(
                        f"sent {asset.path.name}: {size:.1f} MB in {secs:.0f} s "
                        f"({size / secs:.2f} MB/s)"
                    )
                    return
                _say(
                    f"failed {asset.path.name} ({size:.1f} MB) after {secs:.0f} s: "
                    f"{gh_output_excerpt(outcome)}"
                )
                failures.append(outcome)
                if not is_transient(outcome, UPLOAD_TRANSIENT):
                    refused.append(outcome)

        # Large files first, so that the last ones do not wait for a big one.
        ordered = sorted(missing, key=lambda asset: asset.size, reverse=True)
        await asyncio.gather(*(send(asset) for asset in ordered))
        for outcome in (*refused, *failures):
            return outcome
        return MutationOutcome(ok=True, returncode=0, stdout="", stderr="")

    async def run(self) -> MutationOutcome:
        self.ends = self.retry.clock() + self.retry.budget_secs
        fewest = len(self.assets) + 1
        idle = 0
        last = _failed(f"GitHub does not hold all files of {self.tag.value}")
        while True:
            created = self.created
            result = await self._round()
            outcome = result.outcome
            if result.missing == 0:
                return outcome
            progress = result.missing < fewest or self.created != created
            fewest = min(fewest, result.missing)
            idle = 0 if progress else idle + 1
            if not outcome.ok:
                last = outcome
                if not is_transient(outcome, UPLOAD_TRANSIENT):
                    return outcome
            if idle >= self.retry.idle_rounds:
                _say(f"no file arrived in {idle} rounds; giving up")
                return last
            if outcome.ok and progress:
                continue
            delay = backoff_delay(idle + 1)
            _say(f"next look at {self.tag.value} in {delay:.1f} s")
            await self.retry.sleep(delay)


async def create_draft_release(
    repo: str,
    tag: str,
    sha: str,
    *,
    run_id: str,
    dist: Path,
    run: Runner | None = None,
    transport: AsyncCommandTransport | None = None,
    retry: UploadRetry | None = None,
) -> int:
    """Create the draft release if needed and send the files that it lacks."""
    outcome = await _DraftUpload(
        clients=_gh_clients(repo, run, transport=transport),
        tag=TagName(tag),
        sha=sha,
        assets=tuple(_LocalAsset.read(Path(item)) for item in release_assets(dist)),
        retry=retry or UploadRetry(),
    ).run()
    if outcome.ok:
        write_output("created", "true")
        return 0
    write_output("created", "false")
    print(
        "::error::could not create the GitHub release or upload its assets for "
        f"{tag}. {BLOCKED_NOTE} gh output: {gh_output_excerpt(outcome)}"
    )
    append_summary(
        release_recovery_summary(repo, tag, sha, run_id) + gh_output_block(outcome)
    )
    return 1


class ReleasePayload(dict[str, object]):
    """Typed GitHub release JSON payload at the verification boundary (PY-002)."""


class _VerifyAssetsModule(Protocol):
    async def fetch_release(self, tag: str, repo: str) -> ReleasePayload: ...

    def verify_release_assets(
        self, tag: str, release: object, *, draft: bool = False
    ) -> list[str]: ...


def _verify_module() -> _VerifyAssetsModule:
    """The sibling asset gate, loaded on demand (it imports this directory)."""
    # pylint: disable-next=import-outside-toplevel
    import verify_github_release_assets

    return cast(_VerifyAssetsModule, verify_github_release_assets)


async def publish_release(
    repo: str,
    tag: str,
    run: Runner | None = None,
    fetch: Callable[[str, str], Awaitable[object] | object] | None = None,
    *,
    transport: AsyncCommandTransport | None = None,
) -> int:
    """Verify the draft's full asset set, then make it public (soldr#2469 4.2).

    A published immutable release can no longer gain assets, so an incomplete
    draft must never be published.
    """
    verify = _verify_module()
    if fetch is None:
        release_obj: object = await verify.fetch_release(tag, repo)
    else:
        raw_release: object = fetch(tag, repo)
        if isinstance(raw_release, Awaitable):
            release_obj = cast(object, await raw_release)
        else:
            release_obj = raw_release
    failures = verify.verify_release_assets(tag, release_obj, draft=True)
    if failures:
        print(f"::error::draft {tag} is incomplete; not publishing it")
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    clients = _gh_clients(repo, run, transport=transport)
    published = await _settled(clients.mutate.publish_release(TagName(tag)))
    if published.ok:
        return 0
    print(
        f"::error::could not publish the draft GitHub release {tag}. "
        f"gh output: {gh_output_excerpt(published)}"
    )
    append_summary(gh_output_block(published))
    return 1


INFO_SCHEMA = 1


@dataclass(frozen=True)
class ReleaseFile:
    name: str
    bytes: int
    sha256: str


@dataclass(frozen=True)
class ReleaseInfo:
    """The release-level record of the artifact set (soldr#3343).

    One document naming the version, candidate SHA, immutable tag, the
    target-contract revision, and every artifact's size and SHA-256. It
    complements the per-archive manifest.json and SHA256SUMS; a resumed or
    re-uploaded release must match it byte for byte.
    """

    schema_version: int
    version: str
    tag: str
    commit_sha: str
    run_id: str
    target_contract_sha256: str
    targets: list[str]
    files: list[ReleaseFile]


def release_info(
    dist: Path,
    *,
    version: str,
    sha: str,
    contract: Path,
    triples: list[str],
    run_id: str,
) -> ReleaseInfo:
    files = [
        ReleaseFile(
            name=Path(name).name,
            bytes=Path(name).stat().st_size,
            sha256=hashlib.sha256(Path(name).read_bytes()).hexdigest(),
        )
        for name in release_assets(dist)
    ]
    return ReleaseInfo(
        schema_version=INFO_SCHEMA,
        version=version,
        tag=version if version.startswith("v") else f"v{version}",
        commit_sha=sha,
        run_id=run_id,
        target_contract_sha256=hashlib.sha256(contract.read_bytes()).hexdigest(),
        targets=triples,
        files=files,
    )


def info_name(version: str) -> str:
    return f"soldr-{version}-info.json"


class _PublishCommand(Enum):
    ENSURE_TAG = "ensure-tag"
    CREATE_DRAFT = "create-draft"
    WRITE_INFO = "write-info"
    PUBLISH = "publish"


class _CliArgs(NamedTuple):
    command: _PublishCommand
    tag: str
    sha: str
    repo: str
    dist: str
    run_id: str


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        command=_PublishCommand(raw.command),
        tag=raw.tag,
        sha=raw.sha,
        repo=raw.repo,
        dist=raw.dist,
        run_id=raw.run_id,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "command", choices=["ensure-tag", "create-draft", "write-info", "publish"]
    )
    parser.add_argument("--tag", required=True)
    parser.add_argument("--sha", required=True)
    parser.add_argument(
        "--repo", default=_env.get(EnvKey.GITHUB_REPOSITORY, "forge-ci/soldr")
    )
    parser.add_argument("--dist", default="dist")
    parser.add_argument("--run-id", default=_env.get(EnvKey.GITHUB_RUN_ID, ""))
    args = parse_cli_args(parser, argv)

    if args.command is _PublishCommand.WRITE_INFO:
        dist = Path(args.dist)
        info = release_info(
            dist,
            version=args.tag,
            sha=args.sha,
            contract=release_completeness.CONTRACT,
            triples=release_completeness.included_triples(),
            run_id=args.run_id,
        )
        target = dist / info_name(args.tag)
        target.write_text(json.dumps(asdict(info), indent=2) + "\n", encoding="utf-8")
        print(f"wrote {target} ({len(info.files)} files)")
        return 0
    if args.command is _PublishCommand.PUBLISH:
        return asyncio.run(publish_release(args.repo, args.tag))
    if args.command is _PublishCommand.ENSURE_TAG:
        return asyncio.run(ensure_tag(args.repo, args.tag, args.sha))
    try:
        return asyncio.run(
            create_draft_release(
                args.repo,
                args.tag,
                args.sha,
                run_id=args.run_id,
                dist=Path(args.dist),
            )
        )
    except FileNotFoundError as error:
        print(f"::error::{error}", file=sys.stderr)
        write_output("created", "false")
        return 1


if __name__ == "__main__":
    sys.exit(main())

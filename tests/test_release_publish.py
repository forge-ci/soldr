"""soldr#2469 step 2.2: the tag + draft-release mutations, out of YAML.

These two steps create the release tag and the draft GitHub Release. They were
inline bash, so their idempotency and their soldr#1252 recovery guidance could
only be exercised by attempting a real release. A fake runner makes both
testable.
"""

from __future__ import annotations

import asyncio
import hashlib
import importlib.util
import json
import subprocess
import sys
from collections.abc import Sequence
from dataclasses import dataclass, field, replace
from enum import Enum
from pathlib import Path

import pytest
import yaml

REPO_ROOT = Path(__file__).parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "release_publish.py"

REPO = "zackees/soldr"
TAG = "v1.2.3"
SHA = "0123456789abcdef0123456789abcdef01234567"
OTHER_SHA = "f" * 40
RUN_ID = "42"


def load_module():
    spec = importlib.util.spec_from_file_location("release_publish", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["release_publish"] = module
    spec.loader.exec_module(module)
    return module


MODULE = load_module()
# Loading the script puts `ci` and `src` on the import path.
from _tools import (  # noqa: E402
    AsyncCommandOutcome,
    AsyncGhOptions,
    AsyncGitHubManifest,
    AsyncInvocationPlan,
    CleanupState,
    PartialOutputStatus,
    PipeDrainState,
    RepoSlug,
    TagName,
    TerminationReason,
    UploadDeadline,
)
from _tools.async_github_types import UploadReleaseAssetsRequest  # noqa: E402


@dataclass(frozen=True)
class Reply:
    """One scripted gh result."""

    code: int
    stderr: str = ""
    stdout: str = ""


NO_TAG = Reply(1, "gh: Not Found (HTTP 404)")
NO_RELEASE = Reply(1, "release not found")


def tag_at(sha: str, kind: str = "commit") -> Reply:
    """What GitHub answers for a tag ref."""
    ref = {"ref": f"refs/tags/{TAG}", "object": {"type": kind, "sha": sha}}
    return Reply(0, stdout=json.dumps(ref))


@dataclass
class FakeGh:
    """A runner replaying scripted gh results and recording every call."""

    replies: list[Reply]
    calls: list[list[str]] = field(default_factory=list)

    def __call__(self, args: Sequence[str]) -> subprocess.CompletedProcess:
        self.calls.append(list(args))
        reply = self.replies.pop(0) if self.replies else Reply(0)
        return subprocess.CompletedProcess(
            list(args), reply.code, reply.stdout, reply.stderr
        )


def fake_runner(codes: list[int]) -> FakeGh:
    """A runner replaying scripted exit codes with empty output."""
    return FakeGh([Reply(code) for code in codes])


def make_dist(tmp_path: Path, names=("a.tar.zst", "b.whl")) -> Path:
    dist = tmp_path / "dist"
    dist.mkdir()
    for name in names:
        (dist / name).write_text("x", encoding="utf-8")
    return dist


# --- asset globbing -------------------------------------------------------


def test_assets_are_sorted_for_a_deterministic_command_line(tmp_path: Path) -> None:
    dist = make_dist(tmp_path, ("z.whl", "a.tar.zst", "m.txt"))
    assets = MODULE.release_assets(dist)
    assert [Path(p).name for p in assets] == ["a.tar.zst", "m.txt", "z.whl"]


def test_an_empty_dist_is_a_named_error_not_a_literal_glob(tmp_path: Path) -> None:
    """The inline `dist/*` degraded to a literal argument and confused gh."""
    dist = tmp_path / "dist"
    dist.mkdir()
    try:
        MODULE.release_assets(dist)
    except FileNotFoundError as error:
        assert "no release assets found" in str(error)
    else:  # pragma: no cover - the assertion above is the contract
        raise AssertionError("an empty dist must raise")


def test_a_missing_dist_is_a_named_error(tmp_path: Path) -> None:
    try:
        MODULE.release_assets(tmp_path / "nope")
    except FileNotFoundError as error:
        assert "does not exist" in str(error)
    else:  # pragma: no cover
        raise AssertionError("a missing dist must raise")


def test_directories_inside_dist_are_not_uploaded(tmp_path: Path) -> None:
    dist = make_dist(tmp_path)
    (dist / "subdir").mkdir()
    assert [Path(p).name for p in MODULE.release_assets(dist)] == ["a.tar.zst", "b.whl"]


# --- ensure-tag -----------------------------------------------------------


def test_an_existing_tag_is_a_skip_not_a_failure() -> None:
    run = FakeGh([tag_at(SHA)])
    calls = run.calls
    assert asyncio.run(MODULE.ensure_tag(REPO, TAG, SHA, run)) == 0
    assert len(calls) == 1, "an existing tag must not attempt a create"


def test_a_missing_tag_is_created_at_the_requested_sha() -> None:
    run = FakeGh([NO_TAG, Reply(0)])
    calls = run.calls
    assert asyncio.run(MODULE.ensure_tag(REPO, TAG, SHA, run)) == 0
    create = calls[1]
    assert f"ref=refs/tags/{TAG}" in create
    assert f"sha={SHA}" in create
    assert "POST" in create


def test_a_tag_create_failure_exits_one(monkeypatch, tmp_path: Path) -> None:
    summary = tmp_path / "summary.md"
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    run = FakeGh([NO_TAG, Reply(1)])
    assert asyncio.run(MODULE.ensure_tag(REPO, TAG, SHA, run)) == 1
    text = summary.read_text(encoding="utf-8")
    assert "Manual release recovery needed (tag)" in text
    # The recovery block must be runnable as-is (soldr#1252).
    assert f"gh api repos/{REPO}/git/refs -X POST -f ref=refs/tags/{TAG}" in text
    assert f"sha={SHA}" in text


# --- create-draft ---------------------------------------------------------


@dataclass(frozen=True)
class Stored:
    """A file as GitHub holds it."""

    size: int
    sha256: str
    complete: bool = True


def stored(path: Path) -> Stored:
    data = path.read_bytes()
    return Stored(len(data), hashlib.sha256(data).hexdigest())


@dataclass
class FakeClock:
    """Uploads and sleeps cost time here; nothing waits for real."""

    now: float = 0.0

    def __call__(self) -> float:
        return self.now

    async def sleep(self, secs: float) -> None:
        self.now += secs


class Fault(Enum):
    """How one upload ends when it does not simply work."""

    DROPPED = "the connection drops midway and a partial file stays"
    LOST_ANSWER = "the file arrives but the answer does not"
    TIMED_OUT = "our own deadline ends the call"
    REFUSED = "GitHub does not allow it"
    WRONG = "GitHub accepts it but holds something else"


@dataclass(frozen=True)
class Failing:
    """The next upload of the file `name` ends with `fault`."""

    name: str
    fault: Fault


@dataclass
class FakeGitHub:
    """One release, and the `gh release` commands that act on it."""

    draft: bool | None = None  # None: there is no release
    held: dict[str, Stored] = field(default_factory=dict)
    faults: list[Failing] = field(default_factory=list)
    views: list[Reply] = field(default_factory=list)  # answers before the real one
    creates: list[Reply | Fault] = field(default_factory=list)
    clock: FakeClock = field(default_factory=FakeClock)
    upload_secs: float = 0.0
    plans: list[AsyncInvocationPlan] = field(default_factory=list)

    async def __call__(self, plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        self.plans.append(plan)
        answer = self.answer(plan.argv)
        ended = answer if isinstance(answer, TerminationReason) else None
        reply = answer if isinstance(answer, Reply) else Reply(0)
        return AsyncCommandOutcome(
            reason=ended or TerminationReason.COMPLETED,
            returncode=None if ended else reply.code,
            stdout=reply.stdout.encode(),
            stderr=reply.stderr.encode(),
            partial=PartialOutputStatus(
                stdout=PipeDrainState.COMPLETE,
                stderr=PipeDrainState.COMPLETE,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=0.0,
        )

    def answer(self, argv: Sequence[str]) -> Reply | TerminationReason:
        match argv[2]:
            case "view":
                return self._view()
            case "create":
                return self._create()
            case "upload":
                return self._upload(Path(argv[-1]))
            case verb:
                raise AssertionError(f"unexpected gh release {verb}")

    def _view(self) -> Reply:
        if self.views:
            return self.views.pop(0)
        if self.draft is None:
            return NO_RELEASE
        assets = [
            {
                "name": name,
                "size": file.size,
                "digest": f"sha256:{file.sha256}",
                "state": "uploaded" if file.complete else "starter",
            }
            for name, file in self.held.items()
        ]
        return Reply(0, stdout=json.dumps({"isDraft": self.draft, "assets": assets}))

    def _create(self) -> Reply | TerminationReason:
        assert self.draft is None, "a second create would leave a second draft"
        step = self.creates.pop(0) if self.creates else Reply(0)
        if step is Fault.TIMED_OUT:
            self.draft = True
            return TerminationReason.TIMED_OUT
        assert isinstance(step, Reply)
        self.draft = True if step.code == 0 else None
        return step

    def _upload(self, path: Path) -> Reply | TerminationReason:
        assert self.draft is True, "only a draft may be changed"
        self.clock.now += self.upload_secs
        failing = next((item for item in self.faults if item.name == path.name), None)
        if failing is not None:
            self.faults.remove(failing)
        fault = failing.fault if failing else None
        whole = stored(path)
        match fault:
            case None:
                self.held[path.name] = whole
                return Reply(0)
            case Fault.LOST_ANSWER:
                self.held[path.name] = whole
                return Reply(1, "read: connection reset by peer")
            case Fault.DROPPED:
                self.held[path.name] = replace(whole, size=0, sha256="", complete=False)
                return Reply(1, "write: broken pipe")
            case Fault.TIMED_OUT:
                self.held.pop(path.name, None)
                return TerminationReason.TIMED_OUT
            case Fault.REFUSED:
                return Reply(1, "HTTP 403: Resource not accessible")
            case Fault.WRONG:
                self.held[path.name] = replace(whole, sha256="0" * 64)
                return Reply(0)

    def verbs(self) -> list[str]:
        return [plan.argv[2] for plan in self.plans]

    def sent(self) -> list[str]:
        return [Path(p.argv[-1]).name for p in self.plans if p.argv[2] == "upload"]


def draft(dist: Path, github: FakeGitHub) -> int:
    return asyncio.run(
        MODULE.create_draft_release(
            REPO,
            TAG,
            SHA,
            run_id=RUN_ID,
            dist=dist,
            transport=github,
            retry=MODULE.UploadRetry(clock=github.clock, sleep=github.clock.sleep),
        )
    )


def assert_holds(github: FakeGitHub, dist: Path) -> None:
    for path in dist.iterdir():
        assert github.held[path.name] == stored(path), path.name


@pytest.fixture(name="output")
def _output(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Path:
    path = tmp_path / "out.txt"
    monkeypatch.setenv("GITHUB_OUTPUT", str(path))
    return path


@pytest.fixture(name="summary")
def _summary(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Path:
    path = tmp_path / "summary.md"
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(path))
    return path


def test_a_new_release_is_created_as_a_draft(output: Path, tmp_path: Path) -> None:
    dist = make_dist(tmp_path, ("one.whl", "two.whl", "three.tar.zst"))
    github = FakeGitHub()
    assert draft(dist, github) == 0
    create = next(plan.argv for plan in github.plans if plan.argv[2] == "create")
    # Draft is the whole point: soldr#2469 step 4.2 verifies the asset set
    # before publication, which is impossible once a release is immutable.
    assert "--draft" in create
    assert "--generate-notes" in create
    assert create[create.index("--target") + 1] == SHA
    assert create[-1] == TAG, "files are sent one by one, after the draft exists"
    assert_holds(github, dist)
    assert output.read_text(encoding="utf-8").strip() == "created=true"


def test_a_failed_upload_does_not_report_success(
    output: Path, summary: Path, tmp_path: Path
) -> None:
    """A partial asset set that reports success is the 0.9.0 wound."""
    github = FakeGitHub(draft=True, faults=[Failing("b.whl", Fault.REFUSED)])
    assert draft(make_dist(tmp_path), github) == 1
    assert github.verbs().count("upload") <= 2, "a refusal is not retried"
    assert output.read_text(encoding="utf-8").strip() == "created=false"
    assert "Manual release recovery needed" in summary.read_text(encoding="utf-8")


def test_a_failed_create_sets_created_false_and_emits_recovery(
    output: Path, summary: Path, tmp_path: Path
) -> None:
    github = FakeGitHub(creates=[Reply(1)])
    assert draft(make_dist(tmp_path), github) == 1
    assert github.verbs() == ["view", "create"]
    assert output.read_text(encoding="utf-8").strip() == "created=false"
    text = summary.read_text(encoding="utf-8")
    assert f"gh run download {RUN_ID} --repo {REPO}" in text
    assert "--pattern 'release-soldr-*'" in text
    # The draft may be there, so the advice must not create a second one.
    assert f"gh release upload {TAG} dist/* --repo {REPO} --clobber" in text


# --- workflow wiring ------------------------------------------------------


def test_the_workflow_invokes_the_script_for_both_mutations() -> None:
    workflow = (REPO_ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    assert "release_publish.py ensure-tag" in workflow
    assert "release_publish.py create-draft" in workflow
    # The inline implementations must be gone, not merely bypassed. Match on
    # strings unique to those blocks rather than on the command names: a
    # comment explaining why `gh release create --target <sha>` creates the
    # tag implicitly is worth keeping, and should not fail this test.
    assert "already exists; uploading/replacing assets" not in workflow
    assert 'echo "created=true" >> "$GITHUB_OUTPUT"' not in workflow
    assert "Manual release recovery needed" not in workflow


def failing_gh(marker: str, fail_from: int) -> FakeGh:
    """Fake gh: calls before `fail_from` exit 1 quietly (the "exists?" probe
    misses); every later call exits 1 writing `marker` to stderr."""
    return FakeGh(
        [Reply(1, "Not Found")] * (fail_from - 1)
        + [Reply(1, f"HTTP 403: {marker}\n")] * 4
    )


def test_ensure_tag_failure_prints_gh_stderr(tmp_path, monkeypatch, capsys):
    """soldr#3385: the ::error:: line and summary carry gh's own stderr."""
    summary = tmp_path / "summary.md"
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    run = failing_gh("MARKER_TAG_3385", fail_from=2)
    assert asyncio.run(MODULE.ensure_tag(REPO, TAG, SHA, run)) == 1
    out = capsys.readouterr()
    error_line = next(ln for ln in out.out.splitlines() if ln.startswith("::error::"))
    assert "MARKER_TAG_3385" in error_line
    assert "MARKER_TAG_3385" in summary.read_text(encoding="utf-8")
    assert "MARKER_TAG_3385" in out.err


def test_create_draft_release_failure_prints_gh_stderr(tmp_path, monkeypatch, capsys):
    """soldr#3385: release create failure surfaces gh's stderr."""
    summary = tmp_path / "summary.md"
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    monkeypatch.delenv("GITHUB_OUTPUT", raising=False)
    run = failing_gh("MARKER_RELEASE_3385", fail_from=2)
    rc = asyncio.run(
        MODULE.create_draft_release(
            REPO, TAG, SHA, run_id=RUN_ID, dist=make_dist(tmp_path), run=run
        )
    )
    assert rc == 1
    out = capsys.readouterr()
    error_line = next(ln for ln in out.out.splitlines() if ln.startswith("::error::"))
    assert "MARKER_RELEASE_3385" in error_line
    assert "MARKER_RELEASE_3385" in summary.read_text(encoding="utf-8")


def test_gh_stderr_forwarded_on_success(capsys):
    """soldr#3389 contract: gh stderr is forwarded even when gh succeeds."""

    def run(args: Sequence[str]) -> subprocess.CompletedProcess:
        return subprocess.CompletedProcess(
            list(args), 0, tag_at(SHA).stdout, "MARKER_OK_3389\n"
        )

    assert asyncio.run(MODULE.ensure_tag(REPO, TAG, SHA, run)) == 0
    assert "gh api repos/zackees/soldr/git/ref/tags/v1.2.3: MARKER_OK_3389" in (
        capsys.readouterr().err
    )


# --- soldr#3343: transient retry -----------------------------------------


def test_a_transient_failure_is_retried_until_success() -> None:
    run = FakeGh([Reply(1, "HTTP 502: Bad Gateway"), Reply(1, "HTTP 503"), Reply(0)])
    calls = run.calls
    sleeps: list[float] = []
    result = MODULE.retrying(run, sleep=sleeps.append)(["gh", "release", "upload"])
    assert result.returncode == 0
    assert len(calls) == 3 and len(sleeps) == 2
    assert all(0 <= s <= 60 for s in sleeps)


def test_transient_retries_stop_after_ten_attempts() -> None:
    run = FakeGh([Reply(1, "connection reset by peer")] * 20)
    calls = run.calls
    result = MODULE.retrying(run, sleep=lambda _s: None)(["gh", "api", "x"])
    assert result.returncode == 1
    assert len(calls) == MODULE.RETRY_ATTEMPTS == 10


def test_permanent_failures_are_not_retried() -> None:
    for stderr in ("HTTP 403: Resource not accessible", "HTTP 422: immutable", ""):
        run = FakeGh([Reply(1, stderr), Reply(0)])
        calls = run.calls
        result = MODULE.retrying(run, sleep=lambda _s: None)(["gh", "api", "x"])
        assert result.returncode == 1 and len(calls) == 1, stderr


def test_ensure_tag_retries_a_transient_create() -> None:
    run = FakeGh([Reply(1, "HTTP 404"), Reply(1, "HTTP 500"), Reply(0)])
    calls = run.calls
    assert (
        asyncio.run(MODULE.ensure_tag(REPO, TAG, SHA, run, sleep=lambda _s: None)) == 0
    )
    assert len(calls) == 3


# --- uploads: run 53209297544 sent 1 GB under a 30 s limit -----------------


@dataclass
class ScriptedGh:
    """A transport that replays outcomes and records every plan."""

    outcomes: list[Reply | TerminationReason]
    plans: list[AsyncInvocationPlan] = field(default_factory=list)

    async def __call__(self, plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        self.plans.append(plan)
        step = self.outcomes.pop(0)
        reply = step if isinstance(step, Reply) else Reply(0)
        ended = step if isinstance(step, TerminationReason) else None
        return AsyncCommandOutcome(
            reason=ended or TerminationReason.COMPLETED,
            returncode=None if ended else reply.code,
            stdout=reply.stdout.encode(),
            stderr=reply.stderr.encode(),
            partial=PartialOutputStatus(
                stdout=PipeDrainState.COMPLETE,
                stderr=PipeDrainState.COMPLETE,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=0.0,
        )

    def verbs(self) -> list[str]:
        return [plan.argv[2] for plan in self.plans]


def test_a_resumed_draft_gets_only_the_files_it_lacks(tmp_path: Path) -> None:
    """Three 0.9.72 attempts each sent all 25 files again, and none finished."""
    dist = make_dist(tmp_path, ("good", "missing", "partial", "wrong-size", "wrong"))
    good = stored(dist / "good")
    github = FakeGitHub(
        draft=True,
        held={
            "good": good,
            "partial": replace(good, complete=False),
            "wrong-size": replace(good, size=good.size + 1),
            "wrong": replace(good, sha256="0" * 64),
        },
    )
    assert draft(dist, github) == 0
    assert sorted(github.sent()) == ["missing", "partial", "wrong", "wrong-size"]
    assert_holds(github, dist)


def test_a_complete_draft_is_left_as_it_is(tmp_path: Path) -> None:
    dist = make_dist(tmp_path)
    github = FakeGitHub(draft=True, held={p.name: stored(p) for p in dist.iterdir()})
    assert draft(dist, github) == 0
    assert github.verbs() == ["view"]


def test_a_published_release_is_never_changed(output: Path, tmp_path: Path) -> None:
    github = FakeGitHub(draft=False)
    assert draft(make_dist(tmp_path), github) == 1
    assert github.verbs() == ["view"]
    assert output.read_text("utf-8").strip() == "created=false"


@pytest.mark.parametrize("fault", [Fault.DROPPED, Fault.TIMED_OUT])
def test_a_dropped_connection_costs_only_its_own_file(
    tmp_path: Path, fault: Fault
) -> None:
    dist = make_dist(tmp_path, ("a", "b", "c", "d", "e", "f", "g"))
    github = FakeGitHub(faults=[Failing("c", fault)] * 2)
    assert draft(dist, github) == 0
    assert sorted(github.sent()) == ["a", "b", "c", "c", "c", "d", "e", "f", "g"]
    assert_holds(github, dist)


def test_a_file_whose_answer_got_lost_is_not_sent_again(tmp_path: Path) -> None:
    dist = make_dist(tmp_path)
    github = FakeGitHub(draft=True, faults=[Failing("b.whl", Fault.LOST_ANSWER)])
    assert draft(dist, github) == 0
    assert sorted(github.sent()) == ["a.tar.zst", "b.whl"]


def test_a_stuck_upload_stops_but_keeps_the_other_files(
    tmp_path: Path, output: Path
) -> None:
    dist = make_dist(tmp_path)
    github = FakeGitHub(draft=True, faults=[Failing("b.whl", Fault.DROPPED)] * 50)
    assert draft(dist, github) == 1
    # Two rounds count as progress: the first one, and the one that sees a.tar.zst.
    assert github.sent().count("b.whl") == 2 + MODULE.UploadRetry().idle_rounds
    assert github.sent().count("a.tar.zst") == 1
    assert output.read_text("utf-8").strip() == "created=false"
    # The next release attempt goes on where this one stopped.
    github.faults.clear()
    github.plans.clear()
    assert draft(dist, github) == 0
    assert github.sent() == ["b.whl"]


def test_a_file_that_never_matches_is_a_failure(tmp_path: Path) -> None:
    github = FakeGitHub(draft=True, faults=[Failing("b.whl", Fault.WRONG)] * 50)
    assert draft(make_dist(tmp_path), github) == 1


def test_slow_progress_does_not_use_up_the_attempts(tmp_path: Path) -> None:
    """Every round completes one more file, so none of them counts as stuck."""
    names = tuple(f"f{index}" for index in range(12))
    dist = make_dist(tmp_path, names)
    faults = [
        Failing(name, Fault.DROPPED)
        for index, name in enumerate(names)
        for _ in range(index)
    ]
    github = FakeGitHub(faults=faults)
    assert draft(dist, github) == 0
    assert_holds(github, dist)


def test_uploads_stop_within_the_budget(tmp_path: Path, output: Path) -> None:
    retry = MODULE.UploadRetry()
    github = FakeGitHub(draft=True, upload_secs=retry.budget_secs / 3)
    assert draft(make_dist(tmp_path, ("a", "b", "c", "d", "e")), github) == 1
    assert output.read_text("utf-8").strip() == "created=false"
    uploads = [plan for plan in github.plans if plan.argv[2] == "upload"]
    assert len(uploads) == 3
    assert github.clock.now <= retry.budget_secs + 60


def test_a_last_file_that_used_up_the_time_still_counts(tmp_path: Path) -> None:
    github = FakeGitHub(draft=True, upload_secs=MODULE.UploadRetry().budget_secs - 1)
    assert draft(make_dist(tmp_path, ("a",)), github) == 0


def test_a_call_gets_no_more_than_the_time_that_is_left(tmp_path: Path) -> None:
    dist = make_dist(tmp_path, ("a",))
    with (dist / "a").open("wb") as handle:
        handle.truncate(110_582_945)  # the largest file of v0.9.72
    github = FakeGitHub(
        draft=True, faults=[Failing("a", Fault.TIMED_OUT)], upload_secs=2500.0
    )
    assert draft(dist, github) == 0
    first, second = (p for p in github.plans if p.argv[2] == "upload")
    # Five files at a time shared 0.71 MB/s in the slowest stretch of v0.9.70.
    assert first.policy.deadline_secs > 110_582_945 / (0.71e6 / 5)
    assert 400 <= second.policy.deadline_secs <= 500


def test_small_files_and_the_create_get_short_limits(tmp_path: Path) -> None:
    github = FakeGitHub()
    assert draft(make_dist(tmp_path), github) == 0
    limits = {plan.argv[2]: plan.policy.deadline_secs for plan in github.plans}
    assert limits == {"view": 30.0, "create": 120.0, "upload": 120.0}


def test_the_speed_of_every_file_is_logged(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    dist = make_dist(tmp_path, ("a",))
    with (dist / "a").open("wb") as handle:
        handle.truncate(20_000_000)
    assert draft(dist, FakeGitHub(draft=True, upload_secs=100.0)) == 0
    assert "sent a: 20.0 MB in 100 s (0.20 MB/s)" in capsys.readouterr().out


def test_the_upload_deadline_grows_with_the_files(tmp_path: Path) -> None:
    """v0.9.70 has 1,074,008,290 bytes of assets."""
    limit = UploadDeadline()
    assert limit.for_bytes(0) == limit.floor_secs
    release = limit.for_bytes(1_074_008_290)
    assert limit.floor_secs < release < limit.cap_secs
    assert limit.for_bytes(10**12) == limit.cap_secs
    big = tmp_path / "big.bin"
    with big.open("wb") as handle:
        handle.truncate(1_074_008_290)  # sparse: no data is written
    plan = AsyncGitHubManifest(AsyncGhOptions(repo=RepoSlug.parse(REPO)))
    request = UploadReleaseAssetsRequest(TagName(TAG), (big,))
    assert plan.render_mutation(request).policy.deadline_secs == release


def test_the_whole_upload_fits_in_the_publish_job() -> None:
    workflow = yaml.safe_load(
        (REPO_ROOT / ".github" / "workflows" / "auto-release.yml").read_text("utf-8")
    )
    job_secs = workflow["jobs"]["publish"]["timeout-minutes"] * 60
    retry = MODULE.UploadRetry()
    assert retry.deadline.cap_secs <= retry.budget_secs
    # The other steps took under six minutes in runs 53239545176 and 53249046772.
    assert retry.budget_secs <= job_secs - 8 * 60
    # v0.9.70 sent its files at 0.82 MB/s. Keep room for a link that is slower.
    assert 1_105_000_000 / retry.budget_secs < 0.5e6


def test_a_timed_out_create_resumes_into_the_draft_it_left(tmp_path: Path) -> None:
    """Running `gh release create` again would leave a second draft."""
    github = FakeGitHub(creates=[Fault.TIMED_OUT])
    assert draft(make_dist(tmp_path), github) == 0
    assert github.verbs().count("create") == 1


def test_a_transient_create_failure_looks_for_the_draft_again(tmp_path: Path) -> None:
    github = FakeGitHub(creates=[Reply(1, "HTTP 502")])
    assert draft(make_dist(tmp_path), github) == 0
    assert github.verbs()[:4] == ["view", "create", "view", "create"]


def test_a_draft_that_is_not_visible_yet_is_not_created_twice(tmp_path: Path) -> None:
    github = FakeGitHub(views=[NO_RELEASE, NO_RELEASE])
    assert draft(make_dist(tmp_path), github) == 0
    assert github.verbs()[:4] == ["view", "create", "view", "view"]


def test_the_default_client_does_not_repeat_a_create_by_itself(tmp_path: Path) -> None:
    github = FakeGitHub(creates=[Reply(1, "HTTP 502")])
    calls: list[str] = []

    def run(args: Sequence[str]) -> subprocess.CompletedProcess[str]:
        calls.append(args[2])
        reply = github.answer(args)
        assert isinstance(reply, Reply)
        return subprocess.CompletedProcess(
            list(args), reply.code, reply.stdout, reply.stderr
        )

    clock = FakeClock()
    code = asyncio.run(
        MODULE.create_draft_release(
            REPO,
            TAG,
            SHA,
            run_id=RUN_ID,
            dist=make_dist(tmp_path),
            run=run,
            retry=MODULE.UploadRetry(clock=clock, sleep=clock.sleep),
        )
    )
    assert code == 0
    assert calls[:4] == ["view", "create", "view", "create"]


def test_an_unclear_answer_about_the_release_creates_nothing(tmp_path: Path) -> None:
    github = FakeGitHub(views=[Reply(1, "HTTP 403: Resource not accessible")])
    assert draft(make_dist(tmp_path), github) == 1
    assert github.verbs() == ["view"]


# --- a tag must name the commit that is released --------------------------


@pytest.mark.parametrize("command", [SHA, SHA.upper()])
def test_a_tag_at_the_released_commit_is_accepted(command: str) -> None:
    run = FakeGh([tag_at(SHA)])
    assert asyncio.run(MODULE.ensure_tag(REPO, TAG, command, run)) == 0


def test_a_tag_at_another_commit_fails_and_names_both(capsys) -> None:
    run = FakeGh([tag_at(OTHER_SHA)])
    assert asyncio.run(MODULE.ensure_tag(REPO, TAG, SHA, run)) == 1
    assert len(run.calls) == 1, "a wrong tag must not be created, moved or deleted"
    error = capsys.readouterr().out
    assert error.startswith("::error::")
    assert OTHER_SHA in error and SHA in error


@pytest.mark.parametrize(
    "answer",
    [
        tag_at(SHA, kind="tag"),
        Reply(0, stdout="{}"),
        Reply(1, "HTTP 403: Resource not accessible"),
    ],
)
def test_an_unclear_tag_fails_without_a_create(answer: Reply, capsys) -> None:
    run = FakeGh([answer])
    assert asyncio.run(MODULE.ensure_tag(REPO, TAG, SHA, run)) == 1
    assert len(run.calls) == 1
    assert "::error::cannot check tag" in capsys.readouterr().out


def test_a_timed_out_tag_create_reports_the_recovery_summary(
    monkeypatch, tmp_path: Path
) -> None:
    summary = tmp_path / "summary.md"
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    gh = ScriptedGh([NO_TAG, TerminationReason.TIMED_OUT])
    assert asyncio.run(MODULE.ensure_tag(REPO, TAG, SHA, transport=gh)) == 1
    assert "Manual release recovery needed (tag)" in summary.read_text("utf-8")


# --- soldr#3343: release-level info.json ----------------------------------


def test_release_info_records_every_file_with_size_and_hash(tmp_path: Path) -> None:
    dist = make_dist(tmp_path, names=("soldr-v1.2.3-x.tar.zst", "soldr-1.2.3.whl"))
    contract = tmp_path / "contract.json"
    contract.write_text("{}", encoding="utf-8")
    info = MODULE.release_info(
        dist,
        version=TAG,
        sha=SHA,
        contract=contract,
        triples=["x86_64-unknown-linux-gnu"],
        run_id=RUN_ID,
    )
    assert info.tag == TAG and info.commit_sha == SHA
    assert info.targets == ["x86_64-unknown-linux-gnu"]
    assert [f.name for f in info.files] == ["soldr-1.2.3.whl", "soldr-v1.2.3-x.tar.zst"]
    assert all(f.bytes == 1 and len(f.sha256) == 64 for f in info.files)
    assert MODULE.info_name(TAG) == "soldr-v1.2.3-info.json"


def test_info_json_is_an_expected_release_asset_and_written_by_the_workflow() -> None:
    assert (
        "soldr-v1.2.3-info.json"
        in MODULE.release_completeness.expected_github_assets(TAG, [])
    )
    workflow = (REPO_ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    write = workflow.index("release_publish.py write-info")
    assert workflow.index("SHA256SUMS.txt") < write < workflow.index("ensure-tag")


def complete_draft(tag: str, _repo: str) -> dict:
    gate = MODULE.release_completeness
    names = gate.expected_github_assets(tag, gate.included_triples())
    return {"isDraft": True, "assets": [{"name": n, "size": 1} for n in names]}


def test_publish_makes_a_complete_draft_public() -> None:
    run = fake_runner([0])
    assert asyncio.run(MODULE.publish_release(REPO, TAG, run, complete_draft)) == 0
    assert run.calls == [
        ["gh", "release", "edit", TAG, "--repo", REPO, "--draft=false"]
    ]


def test_a_failed_publish_exits_one() -> None:
    assert (
        asyncio.run(MODULE.publish_release(REPO, TAG, fake_runner([1]), complete_draft))
        == 1
    )


def test_an_incomplete_draft_is_never_published() -> None:
    run = fake_runner([0])

    def empty(_tag: str, _repo: str) -> dict:
        return {"isDraft": True, "assets": []}

    assert asyncio.run(MODULE.publish_release(REPO, TAG, run, empty)) == 1
    assert not run.calls


def test_publish_job_downloads_sdist_before_checksums() -> None:
    workflow = (REPO_ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    publish_job = workflow.split("\n  publish:\n", 1)[1].split(
        "\n  verify_github_release:\n", 1
    )[0]
    assert "name: pypi-sdist-soldr" in publish_job
    assert publish_job.index("name: pypi-sdist-soldr") < publish_job.index(
        "- name: Generate release checksums"
    )

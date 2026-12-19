"""One pinned action SHA must carry one version comment.

Every `uses: owner/repo@<40-hex>` in this repo is followed by a `# vN` comment.
That comment is the only human-readable statement of what is pinned -- nobody
recognises `043fb46d1a93...` on sight -- and Dependabot reads it to decide what
an update would be. When it disagrees with the SHA it is worse than absent,
because it reads as verified.

It did disagree. `actions/upload-artifact@043fb46d1a93` is v7 (the `v7` and
`v7.0.1` tags both point at it; `v4` is a different commit entirely), and 23
call sites said `# v7` while `benchmark-stats.yml` said `# v4`. A reviewer
auditing artifact-action majors there would have concluded that workflow was a
major version behind, and "fixing" it means changing a SHA that was already
correct.

The check is deliberately *internal consistency*, not "does this comment match
the upstream tag". The latter cannot work: pinning a specific patch
(`actions/cache@0400d5f644dc # v4.2.4`) is correct and good practice, yet the
floating `v4` tag has since moved past it, so a naive comparison flags every
well-behaved pin in the repo. Asking instead that the same bytes are described
the same way everywhere is exact, needs no network, and catches the real
defect.
"""

from __future__ import annotations

import itertools
import re
from dataclasses import dataclass
from pathlib import Path

WORKFLOWS = sorted(
    (Path(__file__).resolve().parents[1] / ".github" / "workflows").glob("*.y*ml")
)

PIN = re.compile(
    r"uses:\s*(?P<repo>[A-Za-z0-9._-]+/[A-Za-z0-9._/-]+)"
    r"@(?P<sha>[0-9a-f]{40})\s*#\s*(?P<version>\S+)"
)


@dataclass(frozen=True)
class PinUse:
    """One SHA-pinned `uses:` line: what is pinned, how it is labelled, where."""

    repo: str
    sha: str
    version: str
    workflow: str


def _pins() -> list[PinUse]:
    """Every pinned `uses:` occurrence across the workflows."""
    found: list[PinUse] = []
    for workflow in WORKFLOWS:
        for match in PIN.finditer(workflow.read_text(encoding="utf-8")):
            # Sub-action paths (owner/repo/sub) ship from the same commit as
            # their parent, so key on the repository root.
            repo = "/".join(match.group("repo").split("/")[:2])
            found.append(
                PinUse(repo, match.group("sha"), match.group("version"), workflow.name)
            )
    return found


def test_a_pinned_sha_has_one_version_comment() -> None:
    conflicts = []
    uses = sorted(_pins(), key=lambda use: (use.repo, use.sha, use.version))
    for (repo, sha), group in itertools.groupby(uses, key=lambda u: (u.repo, u.sha)):
        by_version = [
            (version, sorted(use.workflow for use in same))
            for version, same in itertools.groupby(group, key=lambda u: u.version)
        ]
        if len(by_version) > 1:
            detail = "; ".join(f"{v} in {', '.join(files)}" for v, files in by_version)
            conflicts.append(f"{repo}@{sha[:12]} is described as {detail}")
    assert not conflicts, (
        "the same pinned commit is labelled inconsistently:\n  "
        + "\n  ".join(conflicts)
    )


def test_a_version_comment_names_one_sha() -> None:
    """The converse: one action, one version label, one commit (soldr#5166).

    `ci.yml`'s signed-lint job pinned `astral-sh/setup-uv@...5e6a6b8df081 # v5`
    while 34 other `# v5` pins used `...5e5a6b8df081`. One hex digit off, the
    SHA does not exist upstream, so the job could only fail when it ran -- and
    it runs on `main` pushes alone, so no PR ever exercised it. Requiring every
    use of the same label to pin the same bytes catches a typo in any one copy.
    """
    conflicts = []
    uses = sorted(_pins(), key=lambda use: (use.repo, use.version, use.sha))
    for (repo, version), group in itertools.groupby(
        uses, key=lambda u: (u.repo, u.version)
    ):
        by_sha = [
            (sha, sorted({use.workflow for use in same}))
            for sha, same in itertools.groupby(group, key=lambda u: u.sha)
        ]
        if len(by_sha) > 1:
            detail = "; ".join(f"{sha} in {', '.join(files)}" for sha, files in by_sha)
            conflicts.append(f"{repo} {version} is pinned as {detail}")
    assert not conflicts, (
        "the same version label is pinned to different commits:\n  "
        + "\n  ".join(conflicts)
    )


def test_the_scan_finds_the_pins() -> None:
    # Without this, a regex that stopped matching would make the assertion
    # above vacuously true -- the failure mode the check exists to catch.
    pins = _pins()
    distinct = {(use.repo, use.sha) for use in pins}
    assert len(distinct) >= 15, (
        f"expected many SHA-pinned actions, found {len(distinct)}"
    )
    assert any(use.repo == "actions/checkout" for use in pins)


# Deliberately NOT asserted here: that every SHA-pinned action carries a
# version comment at all. The 14 `zackees/setup-soldr` pins do not, by
# existing convention -- they have their own dedicated check in
# `tests/test_setup_soldr_pins.py`, which resolves them against the live `v0`
# tag. Adding that assertion would fail on main today, which makes it a new
# policy rather than a regression guard, and that is not this test's job.


# soldr#5192 follow-up: `e58605a9b6da...` is the *annotated tag object* behind
# setup-uv's `v5` tag, not a commit. Actions happened to peel it, but a tag
# object is not a commit pin, and a one-digit-off typo of it (soldr#5166)
# failed CI. Pin the peeled commit (`d4b2f3b6ecc6...`, v5.4.2) instead.
SETUP_UV_V5_TAG_OBJECT = "e58605a9b6da7c637471fab8847a5e5a6b8df081"


def test_setup_uv_is_pinned_to_a_commit_not_a_tag_object() -> None:
    offenders = sorted(
        use.workflow
        for use in _pins()
        if use.repo == "astral-sh/setup-uv" and use.sha == SETUP_UV_V5_TAG_OBJECT
    )
    assert not offenders, f"setup-uv pinned to the v5 tag object in {offenders}"

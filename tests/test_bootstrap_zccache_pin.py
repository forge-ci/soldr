"""The quick gate's bootstrap soldr must embed the workspace's zccache (soldr#3458, #4443).

`_build-and-test.yml` builds the ci-test driver with setup-soldr's pinned
release against the Tier-2 zccache object store that the source-built soldr
saves. zccache keeps one store tree per version, so a bootstrap embedding a
different zccache gets zero hits: 0.9.52 (zccache 1.15.12) against a 1.15.25
store compiled all 554 units on every run (#4443). Nothing fails when that
happens -- the step just runs uncached -- so this guard makes the drift loud:
bumping Cargo.toml's zccache pin fails here until the bootstrap pin (and its
declared zccache) is moved to a release that embeds it.

The one exception is the bump itself: no soldr release can embed a zccache
before the PR that ingests it has shipped. That PR adds
`# bootstrap-zccache-pending: <new zccache>` beside the declaration; the
follow-up that moves the bootstrap to the first release embedding it removes
the marker. To prevent a pending marker from silently disabling the guard
across many releases (#4443), a pending marker is ONLY accepted when:
  1. `pending == workspace` and `declared != workspace`,
  2. `workspace` is at most one zccache release step ahead of `declared`, AND
  3. no published `v*` release tag in git already embeds `workspace`.
"""

from __future__ import annotations

import importlib.util
import io
import json
import os
import re
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path

import pytest

# Use regular-file capture without an installed Python dependency.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
# pylint: disable-next=wrong-import-position
from soldr._process import (  # noqa: E402 -- source-relative bootstrap precedes this import
    run_captured,
)
# pylint: disable-next=wrong-import-position
from soldr import _env  # noqa: E402
# pylint: disable-next=wrong-import-position
from soldr._env import EnvKey  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "_build-and-test.yml"
CHECK_SCRIPT = REPO_ROOT / ".github" / "scripts" / "check_bootstrap_zccache.py"
# The one zccache pin lives in the root `[workspace.dependencies]`; every member
# inherits it with `workspace = true` (soldr#3604).
WORKSPACE_MANIFEST = "Cargo.toml"
# Releases before the workspace pin declared it in soldr-daemon.
LEGACY_DAEMON_MANIFEST = "crates/soldr-daemon/Cargo.toml"
DECLARATION = re.compile(r"^\s*# bootstrap-embeds-zccache: (\S+)$", re.MULTILINE)
PENDING = re.compile(r"^\s*# bootstrap-zccache-pending: (\S+)$", re.MULTILINE)
SETUP_VERSION = re.compile(
    r"- name: Setup pinned soldr toolchain\n.*?\n\s+version: (\S+)\n", re.DOTALL
)
ZCCACHE_PIN = re.compile(r'^zccache = \{[^}]*version = "=([^"]+)"', re.MULTILINE)
SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")


@dataclass(frozen=True)
class Semver:
    major: int
    minor: int
    patch: int


def parse_semver(version: str) -> Semver:
    match = SEMVER_RE.match(version)
    assert match, f"expected numeric semver X.Y.Z, got {version!r}"
    return Semver(int(match.group(1)), int(match.group(2)), int(match.group(3)))


def is_single_release_lag(declared: str, workspace: str) -> bool:
    """True when `workspace` is at most two patch releases (or one minor/major step) ahead of `declared`.

    Blocks multi-release drift (such as 1.15.0 -> 1.15.26 in soldr#4443) from
    hiding indefinitely behind `# bootstrap-zccache-pending` while still
    allowing soldr to skip an unshipped upstream zccache patch release
    (e.g. 1.15.26 -> 1.15.28 when no soldr release ever embedded 1.15.27).
    """
    d = parse_semver(declared)
    w = parse_semver(workspace)
    if (d.major, d.minor) == (w.major, w.minor):
        return 1 <= w.patch - d.patch <= 2
    if d.major == w.major and w.minor == d.minor + 1 and w.patch == 0:
        return True
    if w.major == d.major + 1 and w.minor == 0 and w.patch == 0:
        return True
    return False


def workspace_zccache(cargo_toml: str) -> str:
    match = ZCCACHE_PIN.search(cargo_toml)
    assert match, f"{WORKSPACE_MANIFEST} has no exact zccache pin"
    return match.group(1)


def declared_bootstrap_zccache(workflow: str) -> str:
    match = DECLARATION.search(workflow)
    assert match, "_build-and-test.yml lost its bootstrap-embeds-zccache declaration"
    return match.group(1)


def pending_bootstrap_zccache(workflow: str) -> str | None:
    match = PENDING.search(workflow)
    return match.group(1) if match else None


def bootstrap_matches_workspace(
    declared: str,
    pending: str | None,
    workspace: str,
    *,
    release_already_embeds_workspace: bool = False,
) -> bool:
    """True when the bootstrap embeds the workspace zccache, or a bounded lag is declared.

    A pending marker is only valid while the declaration lags by a single
    release AND no published release tag already embeds the workspace pin.
    """
    if pending is None:
        return declared == workspace
    if release_already_embeds_workspace:
        return False
    return (
        pending == workspace
        and declared != workspace
        and is_single_release_lag(declared, workspace)
    )


def bootstrap_version(workflow: str) -> str | None:
    """The call site's pinned setup-soldr version, or None for the default."""
    match = SETUP_VERSION.search(workflow)
    return match.group(1) if match else None


def _tag_zccache_version(tag: str) -> str | None:
    for manifest in (WORKSPACE_MANIFEST, LEGACY_DAEMON_MANIFEST):
        shown = run_captured(
            ["git", "show", f"{tag}:{manifest}"],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
            check=False,
        )
        if shown.returncode == 0 and ZCCACHE_PIN.search(shown.stdout):
            return workspace_zccache(shown.stdout)
    return None


def _latest_release_tag() -> str | None:
    listed = run_captured(
        ["git", "tag", "--list", "v*", "--sort=-v:refname"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if listed.returncode != 0:
        return None
    for line in listed.stdout.splitlines():
        tag = line.strip()
        if re.fullmatch(r"v\d+\.\d+\.\d+", tag):
            return tag
    return None


GITHUB_REMOTE_RE = re.compile(
    r"(?:github\.com[:/])([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git)?$"
)


def _github_repo_slug(remote_url: str | None = None) -> str | None:
    """Resolve `owner/repo` from `GITHUB_REPOSITORY` or git `origin`."""
    if remote_url is None:
        env_repo = _env.get(EnvKey.GITHUB_REPOSITORY, "").strip()
        if "/" in env_repo:
            return env_repo
        remote = run_captured(
            ["git", "remote", "get-url", "origin"],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
            check=False,
        )
        if remote.returncode != 0 or not isinstance(remote.stdout, str):
            return None
        remote_url = remote.stdout.strip()
    match = GITHUB_REMOTE_RE.search(remote_url)
    return match.group(1) if match else None


def _is_published_release_tag(
    tag: str,
    *,
    repo: str | None = None,
    token: str | None = None,
) -> bool:
    """Return False only when GitHub confirms `tag` is NOT a published release.

    `release_publish.py ensure-tag` pushes `refs/tags/vX.Y.Z` before creating
    and publishing the draft release. If publishing has not completed yet, the
    tag exists in git while the release is still a draft and cannot be consumed
    by `setup-soldr`. GitHub's `/releases/tags/{tag}` endpoint returns 404 for
    unpublished/draft releases and 200 with `draft: false` once published.
    Any network, auth, or API error fails closed (returns True) so offline or
    degraded runs never silently weaken the `#4443` guard.
    """
    slug = repo if repo is not None else _github_repo_slug()
    if not slug:
        return True
    auth_token = (
        token
        if token is not None
        else (
            _env.get(EnvKey.GITHUB_TOKEN, "").strip()
            or _env.get(EnvKey.GH_TOKEN, "").strip()
        )
    )
    headers = {
        "Accept": "application/vnd.github+json",
        "User-Agent": "soldr-test-bootstrap-zccache-pin",
    }
    if auth_token:
        headers["Authorization"] = f"Bearer {auth_token}"
    req = urllib.request.Request(
        f"https://api.github.com/repos/{slug}/releases/tags/{tag}",
        headers=headers,
    )
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return False
        return True
    except (urllib.error.URLError, TimeoutError, OSError, ValueError):
        return True
    if not isinstance(payload, dict):
        return True
    return not bool(payload.get("draft", False))


def test_bootstrap_declares_the_workspace_zccache() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    cargo = (REPO_ROOT / WORKSPACE_MANIFEST).read_text(encoding="utf-8")
    declared = declared_bootstrap_zccache(workflow)
    pending = pending_bootstrap_zccache(workflow)
    workspace = workspace_zccache(cargo)
    latest_tag = _latest_release_tag()
    latest_tag_zccache = _tag_zccache_version(latest_tag) if latest_tag else None
    already_shipped = (
        latest_tag is not None
        and latest_tag_zccache == workspace
        and (pending is None or _is_published_release_tag(latest_tag))
    )
    assert bootstrap_matches_workspace(
        declared,
        pending,
        workspace,
        release_already_embeds_workspace=already_shipped,
    ), (
        "the workspace zccache pin drifted from _build-and-test.yml: "
        f"declared={declared}, pending={pending}, workspace={workspace}, "
        f"latest_release={latest_tag} (embeds {latest_tag_zccache}). "
        "Update setup-soldr to a release embedding the workspace zccache, set "
        "`# bootstrap-embeds-zccache:` to that version, and remove any expired "
        "`# bootstrap-zccache-pending:` marker (soldr#4443)."
    )


def test_declaration_matches_the_pinned_or_latest_release_when_tag_is_present() -> None:
    """Cross-check the declaration against the pinned (or latest) release tag."""
    workflow = WORKFLOW.read_text(encoding="utf-8")
    version = bootstrap_version(workflow)
    tag = f"v{version}" if version is not None else _latest_release_tag()
    if tag is None:
        pytest.skip("no local release tag is available in this checkout")
    embedded = _tag_zccache_version(tag)
    if embedded is None:
        pytest.skip(f"release tag {tag} has no readable zccache pin in this checkout")
    declared = declared_bootstrap_zccache(workflow)
    pending = pending_bootstrap_zccache(workflow)
    if pending is None:
        assert embedded == declared, (
            f"release tag {tag} embeds zccache {embedded}, "
            f"but _build-and-test.yml declares {declared}"
        )


def test_the_retired_pin_is_detected() -> None:
    """RED fixture: 0.9.16's zccache (1.13.22) is not the workspace's."""
    cargo = (REPO_ROOT / WORKSPACE_MANIFEST).read_text(encoding="utf-8")
    assert workspace_zccache(cargo) != "1.13.22"


def test_pending_marker_cannot_mask_multi_release_drift_or_shipped_release() -> None:
    # Exact match with no pending marker passes.
    assert bootstrap_matches_workspace("1.15.26", None, "1.15.26")
    # Unannounced lag fails.
    assert not bootstrap_matches_workspace("1.15.25", None, "1.15.26")
    # Single-release and bounded 2-patch catch-up lag pass while no release tag embeds the new zccache.
    assert bootstrap_matches_workspace("1.15.25", "1.15.26", "1.15.26")
    assert bootstrap_matches_workspace("1.15.26", "1.15.28", "1.15.28")
    assert not bootstrap_matches_workspace("1.15.25", "1.15.28", "1.15.28")
    assert bootstrap_matches_workspace("1.14.14", "1.15.0", "1.15.0")
    # RED regression for soldr#4443: multi-release drift (1.15.0 -> 1.15.25/26)
    # must NEVER be masked by `# bootstrap-zccache-pending`.
    assert not bootstrap_matches_workspace("1.15.0", "1.15.25", "1.15.25")
    assert not bootstrap_matches_workspace("1.15.0", "1.15.26", "1.15.26")
    # Once a published release embeds the workspace zccache, pending expires.
    assert not bootstrap_matches_workspace(
        "1.15.25",
        "1.15.26",
        "1.15.26",
        release_already_embeds_workspace=True,
    )
    # The marker must name the workspace pin ...
    assert not bootstrap_matches_workspace("1.15.25", "1.15.99", "1.15.26")
    # ... and must be removed once the bootstrap catches up.
    assert not bootstrap_matches_workspace("1.15.26", "1.15.26", "1.15.26")


def _load_check_script():
    spec = importlib.util.spec_from_file_location(
        "check_bootstrap_zccache", CHECK_SCRIPT
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def test_runtime_bootstrap_checker_rejects_version_skew_and_accepts_match(
    tmp_path: Path,
) -> None:
    checker = _load_check_script()
    manifest = tmp_path / "Cargo.toml"
    manifest.write_text(
        '[workspace.dependencies]\nzccache = { version = "=1.15.26" }\n',
        encoding="utf-8",
    )

    out_ok = io.StringIO()
    err_ok = io.StringIO()
    code_ok = checker.run(
        ["check_bootstrap_zccache.py", str(manifest)],
        stdin=io.StringIO(
            json.dumps(
                {
                    "managed_zccache_version": "1.15.26",
                    "zccache": {"binary_source": "embedded"},
                }
            )
        ),
        stdout=out_ok,
        stderr=err_ok,
    )
    assert code_ok == 0
    assert "1.15.26" in out_ok.getvalue()
    assert err_ok.getvalue() == ""

    # Version skew (e.g., bootstrap 1.15.12 vs workspace 1.15.26 in #4443) fails loudly.
    out_skew = io.StringIO()
    err_skew = io.StringIO()
    code_skew = checker.run(
        ["check_bootstrap_zccache.py", str(manifest)],
        stdin=io.StringIO(
            json.dumps(
                {
                    "managed_zccache_version": "1.15.12",
                    "zccache": {"binary_source": "embedded"},
                }
            )
        ),
        stdout=out_skew,
        stderr=err_skew,
    )
    assert code_skew == 1
    assert "1.15.12" in err_skew.getvalue()
    assert "=1.15.26" in err_skew.getvalue()

    # Non-embedded backend also fails.
    err_ext = io.StringIO()
    code_ext = checker.run(
        ["check_bootstrap_zccache.py", str(manifest)],
        stdin=io.StringIO(
            json.dumps(
                {
                    "managed_zccache_version": "1.15.26",
                    "zccache": {"binary_source": "external"},
                }
            )
        ),
        stdout=io.StringIO(),
        stderr=err_ext,
    )
    assert code_ext == 1
    assert "external" in err_ext.getvalue()


def test_github_repo_slug_parses_https_and_ssh_remotes() -> None:
    assert (
        _github_repo_slug("https://github.com/forge-ci/soldr.git") == "forge-ci/soldr"
    )
    assert _github_repo_slug("https://github.com/forge-ci/soldr") == "forge-ci/soldr"
    assert _github_repo_slug("git@github.com:forge-ci/soldr.git") == "forge-ci/soldr"
    assert _github_repo_slug("file:///tmp/local-repo") is None


def test_is_published_release_tag_handles_published_draft_and_errors(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from email.message import Message

    class _FakeResponse:
        def __init__(self, payload: bytes) -> None:
            self._payload = payload

        def read(self) -> bytes:
            return self._payload

        def __enter__(self) -> _FakeResponse:
            return self

        def __exit__(self, *_args: object) -> None:
            return None

    seen_auth: list[str | None] = []

    def fake_published(
        req: urllib.request.Request, timeout: float = 0
    ) -> _FakeResponse:
        assert timeout > 0
        seen_auth.append(req.get_header("Authorization"))
        return _FakeResponse(json.dumps({"draft": False}).encode("utf-8"))

    monkeypatch.setattr(urllib.request, "urlopen", fake_published)
    assert (
        _is_published_release_tag("v0.9.65", repo="forge-ci/soldr", token="tok") is True
    )
    assert seen_auth == ["Bearer tok"]

    def fake_draft(_req: urllib.request.Request, timeout: float = 0) -> _FakeResponse:
        assert timeout > 0
        return _FakeResponse(json.dumps({"draft": True}).encode("utf-8"))

    monkeypatch.setattr(urllib.request, "urlopen", fake_draft)
    assert (
        _is_published_release_tag("v0.9.67", repo="forge-ci/soldr", token="") is False
    )

    def fake_404(req: urllib.request.Request, timeout: float = 0) -> _FakeResponse:
        assert timeout > 0
        raise urllib.error.HTTPError(req.full_url, 404, "Not Found", Message(), None)

    monkeypatch.setattr(urllib.request, "urlopen", fake_404)
    assert (
        _is_published_release_tag("v0.9.67", repo="forge-ci/soldr", token="") is False
    )

    def fake_502(req: urllib.request.Request, timeout: float = 0) -> _FakeResponse:
        assert timeout > 0
        raise urllib.error.HTTPError(req.full_url, 502, "Bad Gateway", Message(), None)

    monkeypatch.setattr(urllib.request, "urlopen", fake_502)
    assert _is_published_release_tag("v0.9.67", repo="forge-ci/soldr", token="") is True

    def fake_network_error(
        _req: urllib.request.Request, timeout: float = 0
    ) -> _FakeResponse:
        assert timeout > 0
        raise urllib.error.URLError("offline")

    monkeypatch.setattr(urllib.request, "urlopen", fake_network_error)
    assert _is_published_release_tag("v0.9.67", repo="forge-ci/soldr", token="") is True

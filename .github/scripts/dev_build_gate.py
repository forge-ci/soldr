#!/usr/bin/env python3
"""Dev-channel soldr builds: gate, publish and prune `dev-<sha>` prereleases.

A dev build is a Linux release archive of one exact merged main commit,
published as a GitHub prerelease so gh-runner can pin soldr by commit hash
without waiting for a full release. The mapping is 1:1 and immutable:

    tag    dev-<40-hex commit>
    asset  soldr-<target>.tar.zst  (+ soldr-<target>.tar.zst.sha256)

Subcommands:

    gate     --candidate-sha SHA [--force]   merged main commit + green main-push CI
    publish  --candidate-sha SHA --dist DIR  create/extend the prerelease, refusing
                                             different bytes for an existing asset
    package  --target T --commit SHA --out D stage, manifest, package and smoke the
                                             release-layout archive, then name it
                                             D/soldr-<target>.tar.zst
    prune    --keep N                        delete all but the newest N dev prereleases

`--force` skips only the CI proof (emergencies); the commit must still be a
merged pull request's merge commit reachable from main. The full hosted
macOS/Windows matrix is deliberately not required: that is release-only.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import re
import subprocess
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from types import MappingProxyType
from typing import Any, NamedTuple, Protocol, cast

_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AssetPattern,
    AsyncCommandOutcome,
    AsyncCommandTransport,
    AsyncGhOptions,
    AsyncGitHubManifest,
    AsyncInvocationPlan,
    CleanupState,
    CommitId,
    PartialOutputStatus,
    PipeDrainState,
    ReleaseJsonField,
    RepoSlug,
    TagName,
    TerminationReason,
    default_async_transport,
)
from _tools.async_github_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    ApiGetTagRefRequest,
    ApiListReleasesNdjsonRequest,
    CreateReleaseRequest,
    CreateTagRefRequest,
    DeleteReleaseRequest,
    DownloadReleaseAssetRequest,
    PublishReleaseRequest,
    UploadReleaseAssetsRequest,
    ViewReleaseRequest,
)
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpHeaders,
    HttpRequest,
    NetworkFailure,
    RetryPolicy,
    parse_json_body,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"dev_build_gate.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

HTTP = HttpClient()
# The gate makes three reads in a 5-minute job.
GITHUB_POLICY = RetryPolicy(budget_secs=60)
SHA_RE = re.compile(r"[0-9a-f]{40}")
TAG_PREFIX = "dev-"
CI_WORKFLOW = ".github/workflows/ci.yml"
ON_MAIN = {"behind", "identical"}
EXCERPT_CHARS = 500
_HTTP_404_RE = re.compile(r"\bHTTP\s+404\b|\"status\"\s*:\s*\"404\"")


class GateError(RuntimeError):
    """The dev build request is not acceptable."""


@dataclass(frozen=True)
class DevGatePlan:
    """Typed dev-channel gate decision for `.github/workflows/auto-release.yml` (soldr#5607)."""

    run_dev: bool

    def to_plan_json(self) -> str:
        return json.dumps(
            {"run_dev": self.run_dev}, separators=(",", ":"), ensure_ascii=True
        )


class TagState(Enum):
    """Outcome of idempotent `ensure_tag` pre-creation."""

    EXISTING = "existing"
    CREATED = "created"


class GhRunner(Protocol):
    """Subprocess runner boundary for `gh` invocations."""

    def __call__(self, args: Sequence[str]) -> subprocess.CompletedProcess[str]: ...


class GitHubObject(Protocol):
    """Read-only structural view of a decoded GitHub JSON object."""

    def get(self, key: str, default: Any = None, /) -> Any: ...

    def __getitem__(self, key: str, /) -> Any: ...


@dataclass(frozen=True)
class ReleaseAsset:
    """One asset entry returned by `gh release view --json assets`."""

    name: str
    size: int


@dataclass(frozen=True)
class ReleaseView:
    """Typed view of an existing GitHub release."""

    is_draft: bool
    assets: tuple[ReleaseAsset, ...]


def require_sha(sha: str) -> str:
    if not SHA_RE.fullmatch(sha or ""):
        raise GateError(
            "candidate_sha must be a full 40-character lowercase commit SHA"
        )
    return sha


def dev_tag(sha: str) -> str:
    return TAG_PREFIX + require_sha(sha)


def asset_name(target: str) -> str:
    return f"soldr-{target}.tar.zst"


MAIN_BRANCH = "main"


# stringly: edge
def _is_green_main_push(run: GitHubObject, sha: str) -> bool:
    return (
        run.get("event") == "push"
        and run.get("head_branch") == MAIN_BRANCH
        and run.get("head_sha") == sha
        and str(run.get("path", "")).split("@", 1)[0] == CI_WORKFLOW
        and run.get("status") == "completed"
        and run.get("conclusion") == "success"
    )


def _ci_green(sha: str, runs: Sequence[GitHubObject]) -> GitHubObject | None:
    for run in runs:
        if _is_green_main_push(run, sha):
            return run
    return None


def evaluate(
    sha: str,
    *,
    compare_status: str,
    pulls: Sequence[GitHubObject],
    runs: Sequence[GitHubObject],
    force: bool = False,
) -> str:
    """Return a proof line, or raise GateError naming the missing condition."""
    require_sha(sha)
    if compare_status not in ON_MAIN:
        raise GateError(f"{sha} is not on main (compare status {compare_status!r})")
    if not any(p.get("merged_at") and p.get("merge_commit_sha") == sha for p in pulls):
        raise GateError(f"{sha} is not the merge commit of a merged pull request")
    if force:
        return f"{sha}: on main, merged; CI proof skipped by force"
    run = _ci_green(sha, runs)
    if run is None:
        raise GateError(f"{sha} has no successful main-push CI run of {CI_WORKFLOW}")
    return f"{sha}: on main, merged, main-push CI green {run.get('html_url', '')}"


def republish_action(existing: Mapping[str, str], name: str, sha256: str) -> str:
    """`upload` a new asset, `skip` identical bytes, refuse different bytes."""
    published = existing.get(name)
    if published is None:
        return "upload"
    if published == sha256:
        return "skip"
    raise GateError(
        f"{name} is already published with different bytes "
        f"({published} != {sha256}); dev builds are immutable"
    )


def prune_plan(releases: Sequence[GitHubObject], *, keep: int) -> list[str]:
    """Tags of dev prereleases beyond the newest `keep`, newest first."""
    if keep < 1:
        raise GateError("keep must be at least 1")
    dev = [
        r
        for r in releases
        if r.get("prerelease")
        and str(r.get("tag_name", "")).startswith(TAG_PREFIX)
        and SHA_RE.fullmatch(str(r["tag_name"])[len(TAG_PREFIX) :])
    ]
    dev.sort(key=lambda r: str(r.get("created_at", "")), reverse=True)
    return [str(r["tag_name"]) for r in dev[keep:]]


# --- GitHub I/O -------------------------------------------------------------


def _api(path: str, *, http: HttpClient = HTTP) -> Any:
    request = HttpRequest(
        f"https://api.github.com/{path}",
        headers=HttpHeaders(
            {
                "Authorization": f"Bearer {_env.require(EnvKey.GH_TOKEN)}",
                "Accept": "application/vnd.github+json",
            }
        ),
    )
    try:
        return parse_json_body(http.fetch(request, policy=GITHUB_POLICY).body).value
    except NetworkFailure as error:
        raise GateError(f"cannot read GitHub: {error}") from error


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


def _runner_to_transport(run: GhRunner) -> AsyncCommandTransport:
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


def gh_output_excerpt(completed: subprocess.CompletedProcess[str]) -> str:
    """One-line excerpt of a gh call's stderr (else stdout) for diagnostics."""
    text = (completed.stderr or "").strip() or (completed.stdout or "").strip()
    flat = " ".join(text.split())
    return flat[:EXCERPT_CHARS] if flat else "<no output>"


def _forward_stderr(
    args: Sequence[str], completed: subprocess.CompletedProcess[str]
) -> None:
    """Forward non-empty gh stderr lines so diagnostics are never swallowed."""
    prefix = " ".join(list(args)[:3])
    for line in (completed.stderr or "").splitlines():
        if line.strip():
            print(f"{prefix}: {line}", file=sys.stderr)


def _is_not_found(completed: subprocess.CompletedProcess[str]) -> bool:
    combined = f"{completed.stderr or ''}\n{completed.stdout or ''}"
    return _HTTP_404_RE.search(combined) is not None


def _parse_release_view(payload: str) -> ReleaseView:
    raw = cast(Mapping[str, Any], json.loads(payload))
    raw_assets = cast(Sequence[Mapping[str, Any]], raw.get("assets", ()))
    assets = tuple(
        ReleaseAsset(
            name=str(entry.get("name", "")),
            size=int(entry.get("size", 0)),
        )
        for entry in raw_assets
    )
    return ReleaseView(is_draft=bool(raw.get("isDraft", False)), assets=assets)


class GhClient:
    """Awaitable typed GitHub CLI client backed by ``AsyncGitHubManifest``."""

    def __init__(
        self,
        run: GhRunner | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        if transport is not None:
            self._transport = transport
        elif run is not None:
            self._transport = _runner_to_transport(run)
        else:
            self._transport = default_async_transport

    def _manifest(self, repo: str) -> AsyncGitHubManifest:
        return AsyncGitHubManifest(AsyncGhOptions(repo=RepoSlug.parse(repo)))

    async def _call_plan(
        self, plan: AsyncInvocationPlan
    ) -> subprocess.CompletedProcess[str]:
        outcome = await self._transport(plan)
        completed = _outcome_to_completed(plan.argv, outcome)
        _forward_stderr(plan.argv, completed)
        return completed

    async def _checked_plan(self, plan: AsyncInvocationPlan, *, context: str) -> str:
        completed = await self._call_plan(plan)
        if completed.returncode != 0:
            raise GateError(f"{context}: {gh_output_excerpt(completed)}")
        return completed.stdout

    async def get_tag_ref(
        self, repo: str, tag: str
    ) -> subprocess.CompletedProcess[str]:
        plan = self._manifest(repo).render_read(ApiGetTagRefRequest(tag=TagName(tag)))
        return await self._call_plan(plan)

    async def create_tag_ref(
        self, repo: str, tag: str, sha: str
    ) -> subprocess.CompletedProcess[str]:
        plan = self._manifest(repo).render_mutation(
            CreateTagRefRequest(tag=TagName(tag), sha=CommitId(sha))
        )
        return await self._call_plan(plan)

    async def view_release(self, repo: str, tag: str) -> ReleaseView | None:
        plan = self._manifest(repo).render_read(
            ViewReleaseRequest(
                tag=TagName(tag),
                json_fields=(ReleaseJsonField.IS_DRAFT, ReleaseJsonField.ASSETS),
            )
        )
        completed = await self._call_plan(plan)
        if completed.returncode != 0:
            return None
        return _parse_release_view(completed.stdout)

    @staticmethod
    def _asset_manifest(repo: str) -> AsyncGitHubManifest:
        # Run 52736518443 timed out after uploading only the checksum files.
        # Leave five minutes of the 15-minute publish job for setup and checks.
        return AsyncGitHubManifest(
            AsyncGhOptions(repo=RepoSlug.parse(repo), deadline_secs=600.0)
        )

    async def download_asset(
        self, repo: str, tag: str, pattern: str, workdir: Path
    ) -> None:
        plan = self._asset_manifest(repo).render_read(
            DownloadReleaseAssetRequest(
                tag=TagName(tag),
                pattern=AssetPattern(pattern),
                dest_dir=workdir,
                clobber=True,
            )
        )
        await self._checked_plan(
            plan,
            context=f"failed to download asset {pattern} from release {tag}",
        )

    async def create_draft_release(
        self,
        repo: str,
        tag: str,
        sha: str,
        files: Sequence[str],
        *,
        built_by: str,
    ) -> None:
        plan = self._asset_manifest(repo).render_mutation(
            CreateReleaseRequest(
                tag=TagName(tag),
                title=f"soldr dev build {sha[:12]}",
                target_sha=CommitId(sha),
                assets=tuple(Path(f) for f in files),
                draft=True,
                generate_notes=False,
                prerelease=True,
                latest=False,
                notes=(
                    f"Dev-channel build of {sha} for commit pins. Not a release: "
                    "not on PyPI, npm or crates.io, never latest.\n\n"
                    f"built_by: {built_by}\n"
                ),
            )
        )
        await self._checked_plan(
            plan,
            context=f"failed to create draft release {tag}",
        )

    async def upload_release_assets(
        self, repo: str, tag: str, files: Sequence[str]
    ) -> None:
        plan = self._asset_manifest(repo).render_mutation(
            UploadReleaseAssetsRequest(
                tag=TagName(tag),
                assets=tuple(Path(f) for f in files),
                clobber=True,
            )
        )
        await self._checked_plan(
            plan,
            context=f"failed to upload assets to draft release {tag}",
        )

    async def publish_release(self, repo: str, tag: str) -> None:
        plan = self._manifest(repo).render_mutation(
            PublishReleaseRequest(
                tag=TagName(tag),
                prerelease=True,
                latest=False,
            )
        )
        await self._checked_plan(
            plan,
            context=f"failed to publish draft release {tag}",
        )

    async def list_releases_ndjson(self, repo: str) -> str:
        plan = self._manifest(repo).render_read(
            ApiListReleasesNdjsonRequest(per_page=100)
        )
        return await self._checked_plan(
            plan,
            context=f"failed to list releases for {repo}",
        )

    async def delete_release(self, repo: str, tag: str) -> None:
        plan = self._manifest(repo).render_mutation(
            DeleteReleaseRequest(tag=TagName(tag), yes=True, cleanup_tag=True)
        )
        await self._checked_plan(
            plan,
            context=f"failed to prune release {tag}",
        )


async def ensure_tag(
    repo: str,
    tag: str,
    sha: str,
    *,
    run: GhRunner | None = None,
    transport: AsyncCommandTransport | None = None,
) -> TagState:
    """Create `refs/tags/<tag>` at `sha` via `/git/refs` unless it already exists."""
    client = GhClient(run, transport=transport)
    probe = await client.get_tag_ref(repo, tag)
    if probe.returncode == 0:
        print(f"tag {tag} already exists - skipping create")
        return TagState.EXISTING
    if not _is_not_found(probe):
        raise GateError(
            f"failed to check tag {tag} via repos/{repo}/git/ref/tags/{tag}: "
            f"{gh_output_excerpt(probe)}"
        )
    created = await client.create_tag_ref(repo, tag, sha)
    if created.returncode != 0:
        raise GateError(
            f"failed to create tag {tag} via repos/{repo}/git/refs: "
            f"{gh_output_excerpt(created)}"
        )
    return TagState.CREATED


class _DevCommand(Enum):
    GATE = "gate"
    PUBLISH = "publish"
    COLLECT = "collect"
    PACKAGE = "package"
    VERSION = "version"
    PRUNE = "prune"


def parse_bool_flag(raw: str) -> bool:
    """A workflow boolean input; empty when the event has no inputs."""
    match raw.strip().lower():
        case "true":
            return True
        case "false" | "":
            return False
        case _:
            raise argparse.ArgumentTypeError(f"expected true or false, got {raw!r}")


class _GateArgs(NamedTuple):
    repository: str
    candidate_sha: str
    force: bool


class _PublishArgs(NamedTuple):
    repository: str
    candidate_sha: str
    dist: str
    built_by: str


class _CollectArgs(NamedTuple):
    repository: str
    dist: str
    out: str
    target: str


class _PackageArgs(NamedTuple):
    repository: str
    target: str
    commit: str
    out: str
    shared_cache: bool


class _VersionArgs(NamedTuple):
    repository: str
    cargo_toml: str


class _PruneArgs(NamedTuple):
    repository: str
    keep: int


def _parse_gate_args(raw: argparse.Namespace) -> _GateArgs:
    if (
        not isinstance(raw.repository, str)
        or not isinstance(raw.candidate_sha, str)
        or not isinstance(raw.force, bool)
    ):
        raise ValueError("Invalid parsed gate arguments")
    return _GateArgs(
        repository=raw.repository,
        candidate_sha=raw.candidate_sha,
        force=raw.force,
    )


def _parse_publish_args(raw: argparse.Namespace) -> _PublishArgs:
    if (
        not isinstance(raw.repository, str)
        or not isinstance(raw.candidate_sha, str)
        or not isinstance(raw.dist, str)
        or not isinstance(raw.built_by, str)
    ):
        raise ValueError("Invalid parsed publish arguments")
    return _PublishArgs(
        repository=raw.repository,
        candidate_sha=raw.candidate_sha,
        dist=raw.dist,
        built_by=raw.built_by,
    )


def _parse_collect_args(raw: argparse.Namespace) -> _CollectArgs:
    if (
        not isinstance(raw.repository, str)
        or not isinstance(raw.dist, str)
        or not isinstance(raw.out, str)
        or not isinstance(raw.target, str)
    ):
        raise ValueError("Invalid parsed collect arguments")
    return _CollectArgs(
        repository=raw.repository,
        dist=raw.dist,
        out=raw.out,
        target=raw.target,
    )


def _parse_package_args(raw: argparse.Namespace) -> _PackageArgs:
    if (
        not isinstance(raw.repository, str)
        or not isinstance(raw.target, str)
        or not isinstance(raw.commit, str)
        or not isinstance(raw.out, str)
        or not isinstance(raw.shared_cache, bool)
    ):
        raise ValueError("Invalid parsed package arguments")
    return _PackageArgs(
        repository=raw.repository,
        target=raw.target,
        commit=raw.commit,
        out=raw.out,
        shared_cache=raw.shared_cache,
    )


def _parse_version_args(raw: argparse.Namespace) -> _VersionArgs:
    if not isinstance(raw.repository, str) or not isinstance(raw.cargo_toml, str):
        raise ValueError("Invalid parsed version arguments")
    return _VersionArgs(repository=raw.repository, cargo_toml=raw.cargo_toml)


def _parse_prune_args(raw: argparse.Namespace) -> _PruneArgs:
    if not isinstance(raw.repository, str) or not isinstance(raw.keep, int):
        raise ValueError("Invalid parsed prune arguments")
    return _PruneArgs(repository=raw.repository, keep=raw.keep)


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _GateArgs | _PublishArgs | _CollectArgs | _PackageArgs | _VersionArgs | _PruneArgs:
    raw = parser.parse_args(argv)
    match _DevCommand(raw.cmd):
        case _DevCommand.GATE:
            return _parse_gate_args(raw)
        case _DevCommand.PUBLISH:
            return _parse_publish_args(raw)
        case _DevCommand.COLLECT:
            return _parse_collect_args(raw)
        case _DevCommand.PACKAGE:
            return _parse_package_args(raw)
        case _DevCommand.VERSION:
            return _parse_version_args(raw)
        case _DevCommand.PRUNE:
            return _parse_prune_args(raw)


def cmd_gate(args: _GateArgs) -> int:
    sha, repo = require_sha(str(args.candidate_sha)), str(args.repository)
    compare = cast(GitHubObject, _api(f"repos/{repo}/compare/main...{sha}"))
    pulls = cast(Sequence[GitHubObject], _api(f"repos/{repo}/commits/{sha}/pulls"))
    runs_payload = cast(
        GitHubObject,
        _api(
            f"repos/{repo}/actions/workflows/ci.yml/runs"
            f"?head_sha={sha}&event=push&per_page=50"
        ),
    )
    runs = cast(Sequence[GitHubObject], runs_payload.get("workflow_runs", ()))
    print(
        evaluate(
            sha,
            compare_status=str(compare.get("status", "")),
            pulls=list(pulls),
            runs=list(runs),
            force=bool(args.force),
        )
    )
    out_path = _env.get(EnvKey.GITHUB_OUTPUT, "").strip()
    if out_path:
        plan = DevGatePlan(run_dev=True)
        with Path(out_path).open("a", encoding="utf-8") as handle:
            handle.write(f"plan={plan.to_plan_json()}\n")
    return 0


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


async def _published_sha256s(
    tag: str,
    repo: str,
    workdir: Path,
    *,
    client: GhClient,
    view: ReleaseView,
) -> MappingProxyType[str, str]:
    names = {asset.name for asset in view.assets}
    found: dict[str, str] = {}
    for name in sorted(names):
        if name.endswith(".sha256") and name[: -len(".sha256")] in names:
            await client.download_asset(repo, tag, name, workdir)
            found[name[: -len(".sha256")]] = (
                (workdir / name).read_text(encoding="utf-8").split()[0]
            )
    return MappingProxyType(found)


def collect_archive(dist: Path, out: Path, target: str) -> Path:
    """Copy `soldr-v<ver>-<target>.tar.zst` to `out/soldr-<target>.tar.zst`."""
    found = sorted(dist.glob(f"soldr-v*-{target}.tar.zst"))
    if len(found) != 1:
        raise GateError(
            f"expected one soldr-v*-{target}.tar.zst under {dist}, got {found}"
        )
    out.mkdir(parents=True, exist_ok=True)
    dest = out / asset_name(target)
    dest.write_bytes(found[0].read_bytes())
    return dest


def workspace_version(cargo_toml: Path) -> str:
    """`v<[workspace.package].version>`, the release scripts' version form."""
    import tomllib  # pylint: disable=import-outside-toplevel

    data = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    return "v" + str(data["workspace"]["package"]["version"])


def cmd_version(args: _VersionArgs) -> int:
    print(workspace_version(Path(str(args.cargo_toml))))
    return 0


def parse_env_file(text: str) -> MappingProxyType[str, str]:
    """`KEY=value` lines as written to GITHUB_ENV by the release scripts."""
    env: dict[str, str] = {}
    for line in text.splitlines():
        key, sep, value = line.partition("=")
        if sep and key.strip():
            env[key.strip()] = value.strip()
    return MappingProxyType(env)


def package_steps(
    target: str, version: str, commit: str, env: Mapping[str, str]
) -> list[list[str]]:
    """The release `build` job's staging chain for one gnu target, in order."""
    scripts = ".github/scripts/"
    return [
        [
            scripts + "stage_release_binaries.py",
            "--target",
            target,
            "--package-dir",
            "dist/package",
            "--symbols-dir",
            "dist/symbols",
        ],
        [
            scripts + "release_manifest.py",
            "--version",
            version,
            "--commit-sha",
            commit,
            "--target",
            target,
            "--package-dir",
            "dist/package",
            "--crgx-source-commit",
            env.get("CRGX_SOURCE_COMMIT", "unknown"),
            "--cargo-chef-source-commit",
            env.get("CARGO_CHEF_SOURCE_COMMIT", "unknown"),
        ],
        [
            scripts + "verify_release_manifest.py",
            "dist/package/manifest.json",
            "--package-dir",
            "dist/package",
        ],
        [
            scripts + "package_release_archive.py",
            "--version",
            version,
            "--target",
            target,
            "--runner-os",
            "Linux",
        ],
        [
            scripts + "release_archive_smoke.py",
            "--version",
            version,
            "--target",
            target,
            "--binary",
            "soldr",
            "--runner-os",
            "Linux",
        ],
    ]


def release_dir_args(target: str, *, shared_cache: bool) -> tuple[str, ...]:
    """The shared-cache build lands in the dev profile directory."""
    return ("--release-dir", f"target/{target}/debug") if shared_cache else ()


def cmd_package(args: _PackageArgs) -> int:
    commit = require_sha(str(args.commit))
    target = str(args.target)
    version = workspace_version(Path("Cargo.toml"))
    run = [sys.executable]
    stage = package_steps(target, version, commit, {})[0]
    stage = [*stage, *release_dir_args(target, shared_cache=args.shared_cache)]
    subprocess.run([*run, *stage], check=True)
    env_file = Path("dist/support.env")
    env_file.parent.mkdir(parents=True, exist_ok=True)
    env_file.touch()
    subprocess.run(
        [
            *run,
            ".github/scripts/fetch_release_support_binaries.py",
            "--target",
            target,
            "--driver",
            "target/release/soldr",
            "--issue-url",
            "https://github.com/zackees/soldr-toolchain/issues/47",
            "--package-dir",
            "dist/package",
            "--github-env",
            str(env_file),
        ],
        check=True,
    )
    env = parse_env_file(env_file.read_text(encoding="utf-8"))
    for step in package_steps(target, version, commit, env)[1:]:
        subprocess.run([*run, *step], check=True)
    print(collect_archive(Path("dist"), Path(str(args.out)), target))
    return 0


def cmd_collect(args: _CollectArgs) -> int:
    print(collect_archive(Path(str(args.dist)), Path(str(args.out)), str(args.target)))
    return 0


_SKIP_ACTION = "skip"


def publish_plan(existing: Mapping[str, str] | None, digests: Mapping[str, str]) -> str:
    """`create` the release with every asset at once, or `skip` an identical one.

    The repository uses GitHub immutable releases: a published release can
    never gain or replace assets, so a dev release is created exactly once,
    carrying every archive and checksum, or not at all.
    """
    if existing is None:
        return "create"
    for name, digest in digests.items():
        if republish_action(existing, name, digest) != _SKIP_ACTION:
            raise GateError(
                f"dev release exists without {name}; immutable releases cannot "
                "gain assets, so this commit cannot be published again"
            )
    return _SKIP_ACTION


def _write_sidecars(archives: Sequence[Path], digests: Mapping[str, str]) -> list[str]:
    files: list[str] = []
    for archive in archives:
        side = archive.with_name(archive.name + ".sha256")
        side.write_text(f"{digests[archive.name]}  {archive.name}\n", encoding="utf-8")
        files.extend((str(archive), str(side)))
    return files


def _verify_draft_assets(
    tag: str, expected_names: Sequence[str], view: ReleaseView | None
) -> None:
    if view is None:
        raise GateError(f"draft release {tag} is incomplete: release not found")
    if not view.is_draft:
        raise GateError(f"draft release {tag} is incomplete: release is not a draft")
    sizes = {asset.name: asset.size for asset in view.assets}
    missing = [name for name in expected_names if sizes.get(name, 0) <= 0]
    if missing:
        raise GateError(
            f"draft release {tag} is incomplete: missing or empty assets {missing}"
        )


async def publish_dev_release(
    *,
    sha: str,
    repo: str,
    dist: Path,
    built_by: str,
    run: GhRunner | None = None,
    transport: AsyncCommandTransport | None = None,
) -> int:
    """Pre-create tag, create/resume draft release, verify assets, then publish."""
    sha = require_sha(sha)
    tag = dev_tag(sha)
    archives = sorted(dist.glob("soldr-*.tar.zst"))
    if not archives:
        raise GateError(f"no soldr-<target>.tar.zst archives under {dist}")
    digests = {archive.name: _sha256(archive) for archive in archives}
    client = GhClient(run, transport=transport)
    existing_view = await client.view_release(repo, tag)
    if existing_view is not None and not existing_view.is_draft:
        existing = await _published_sha256s(
            tag, repo, dist / ".published", client=client, view=existing_view
        )
        action = publish_plan(existing, digests)
        for name, digest in digests.items():
            print(f"{name} {digest} {action}")
        return 0
    action = publish_plan(None, digests)
    for name, digest in digests.items():
        print(f"{name} {digest} {action}")
    files = _write_sidecars(archives, digests)
    await ensure_tag(repo, tag, sha, run=run, transport=transport)
    if existing_view is not None and existing_view.is_draft:
        await client.upload_release_assets(repo, tag, files)
    else:
        await client.create_draft_release(repo, tag, sha, files, built_by=built_by)
    expected_names = [Path(path).name for path in files]
    _verify_draft_assets(tag, expected_names, await client.view_release(repo, tag))
    await client.publish_release(repo, tag)
    return 0


def cmd_publish(args: _PublishArgs) -> int:
    return asyncio.run(
        publish_dev_release(
            sha=str(args.candidate_sha),
            repo=str(args.repository),
            dist=Path(str(args.dist)),
            built_by=str(args.built_by),
        )
    )


async def _cmd_prune_async(args: _PruneArgs) -> int:
    repo = str(args.repository)
    client = GhClient()
    out = await client.list_releases_ndjson(repo)
    releases = [
        cast(GitHubObject, json.loads(line))
        for line in out.splitlines()
        if line.strip()
    ]
    for tag in prune_plan(releases, keep=int(args.keep)):
        print(f"pruning {tag}")
        await client.delete_release(repo, tag)
    return 0


def cmd_prune(args: _PruneArgs) -> int:
    return asyncio.run(_cmd_prune_async(args))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--repository", default=_env.get(EnvKey.GITHUB_REPOSITORY, ""))
    sub = parser.add_subparsers(dest="cmd", required=True)
    gate = sub.add_parser("gate")
    gate.add_argument("--candidate-sha", required=True)
    gate.add_argument(
        "--force", nargs="?", const=True, default=False, type=parse_bool_flag
    )
    publish = sub.add_parser("publish")
    publish.add_argument("--candidate-sha", required=True)
    publish.add_argument("--dist", required=True)
    publish.add_argument(
        "--built-by",
        required=True,
        help="`soldr --version` of the release soldr that built it",
    )
    collect = sub.add_parser("collect")
    collect.add_argument("--dist", required=True)
    collect.add_argument("--out", required=True)
    collect.add_argument("--target", required=True)
    package = sub.add_parser("package")
    package.add_argument("--target", required=True)
    package.add_argument("--commit", required=True)
    package.add_argument("--out", required=True)
    package.add_argument(
        "--shared-cache",
        default=False,
        type=parse_bool_flag,
        help="the soldr was built by main CI's host driver build",
    )
    version = sub.add_parser("version")
    version.add_argument("--cargo-toml", default="Cargo.toml")
    prune = sub.add_parser("prune")
    prune.add_argument("--keep", type=int, default=20)
    args = _parse_cli_args(parser, argv)
    if isinstance(args, _CollectArgs):
        return cmd_collect(args)
    if isinstance(args, _PackageArgs):
        return cmd_package(args)
    if isinstance(args, _VersionArgs):
        return cmd_version(args)
    if not args.repository:
        raise GateError("--repository (or GITHUB_REPOSITORY) is required")
    if isinstance(args, _GateArgs):
        return cmd_gate(args)
    if isinstance(args, _PublishArgs):
        return cmd_publish(args)
    return cmd_prune(args)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except GateError as error:
        print(f"::error::{error}", file=sys.stderr)
        raise SystemExit(1) from None

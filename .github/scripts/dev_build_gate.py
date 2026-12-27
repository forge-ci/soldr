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

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
import urllib.request
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from types import MappingProxyType
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"dev_build_gate.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

SHA_RE = re.compile(r"[0-9a-f]{40}")
TAG_PREFIX = "dev-"
CI_WORKFLOW = ".github/workflows/ci.yml"
ON_MAIN = {"behind", "identical"}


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
def _is_green_main_push(run: dict, sha: str) -> bool:
    return (
        run.get("event") == "push"
        and run.get("head_branch") == MAIN_BRANCH
        and run.get("head_sha") == sha
        and str(run.get("path", "")).split("@", 1)[0] == CI_WORKFLOW
        and run.get("status") == "completed"
        and run.get("conclusion") == "success"
    )


def _ci_green(sha: str, runs: list[dict]) -> dict | None:
    for run in runs:
        if _is_green_main_push(run, sha):
            return run
    return None


def evaluate(
    sha: str,
    *,
    compare_status: str,
    pulls: list[dict],
    runs: list[dict],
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


def prune_plan(releases: list[dict], *, keep: int) -> list[str]:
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
    dev.sort(key=lambda r: r.get("created_at", ""), reverse=True)
    return [r["tag_name"] for r in dev[keep:]]


# --- GitHub I/O -------------------------------------------------------------


def _api(path: str) -> Any:
    request = urllib.request.Request(
        f"https://api.github.com/{path}",
        headers={
            "Authorization": f"Bearer {_env.require(EnvKey.GH_TOKEN)}",
            "Accept": "application/vnd.github+json",
        },
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)


def _gh(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    """Run `gh`, capturing stdout to a temporary file rather than a pipe (PY-003)."""
    with tempfile.TemporaryFile(mode="w+", encoding="utf-8") as out:
        proc = subprocess.run(["gh", *args], text=True, stdout=out, check=check)
        out.seek(0)
        return subprocess.CompletedProcess(proc.args, proc.returncode, out.read())


def cmd_gate(args: argparse.Namespace) -> int:
    sha, repo = require_sha(args.candidate_sha), args.repository
    compare = _api(f"repos/{repo}/compare/main...{sha}")
    pulls = _api(f"repos/{repo}/commits/{sha}/pulls")
    runs = _api(
        f"repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&per_page=50"
    )
    print(
        evaluate(
            sha,
            compare_status=str(compare.get("status", "")),
            pulls=list(pulls),
            runs=list(runs.get("workflow_runs", [])),
            force=args.force,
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


def _published_sha256s(
    tag: str, repo: str, workdir: Path
) -> MappingProxyType[str, str]:
    view = _gh("release", "view", tag, "--repo", repo, "--json", "assets", check=False)
    if view.returncode:
        return MappingProxyType({})
    names = {a["name"] for a in json.loads(view.stdout)["assets"]}
    found = {}
    for name in names:
        if name.endswith(".sha256") and name[: -len(".sha256")] in names:
            _gh(
                "release",
                "download",
                tag,
                "--repo",
                repo,
                "--pattern",
                name,
                "--dir",
                str(workdir),
                "--clobber",
            )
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

    data = tomllib.loads(cargo_toml.read_text())
    return "v" + data["workspace"]["package"]["version"]


def cmd_version(args: argparse.Namespace) -> int:
    print(workspace_version(Path(args.cargo_toml)))
    return 0


def parse_env_file(text: str) -> MappingProxyType[str, str]:
    """`KEY=value` lines as written to GITHUB_ENV by the release scripts."""
    env = {}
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


def cmd_package(args: argparse.Namespace) -> int:
    require_sha(args.commit)
    version = workspace_version(Path("Cargo.toml"))
    run = [sys.executable]
    stage = package_steps(args.target, version, args.commit, {})[0]
    if args.build_dir:
        # The dev x86_64 build lands in the dev profile directory.
        stage = [*stage, "--release-dir", args.build_dir]
    subprocess.run([*run, *stage], check=True)
    env_file = Path("dist/support.env")
    env_file.parent.mkdir(parents=True, exist_ok=True)
    env_file.touch()
    subprocess.run(
        [
            *run,
            ".github/scripts/fetch_release_support_binaries.py",
            "--target",
            args.target,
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
    for step in package_steps(args.target, version, args.commit, env)[1:]:
        subprocess.run([*run, *step], check=True)
    print(collect_archive(Path("dist"), Path(args.out), args.target))
    return 0


def cmd_collect(args: argparse.Namespace) -> int:
    print(collect_archive(Path(args.dist), Path(args.out), args.target))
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


def cmd_publish(args: argparse.Namespace) -> int:
    sha, repo, dist = require_sha(args.candidate_sha), args.repository, Path(args.dist)
    tag = dev_tag(sha)
    archives = sorted(dist.glob("soldr-*.tar.zst"))
    if not archives:
        raise GateError(f"no soldr-<target>.tar.zst archives under {dist}")
    digests = {archive.name: _sha256(archive) for archive in archives}
    exists = _gh("release", "view", tag, "--repo", repo, check=False).returncode == 0
    existing = _published_sha256s(tag, repo, dist / ".published") if exists else None
    action = publish_plan(existing, digests)
    for name, digest in digests.items():
        print(f"{name} {digest} {action}")
    if action == _SKIP_ACTION:
        return 0
    files = []
    for archive in archives:
        side = archive.with_name(archive.name + ".sha256")
        side.write_text(f"{digests[archive.name]}  {archive.name}\n", encoding="utf-8")
        files += [str(archive), str(side)]
    # One call: gh uploads every asset to a draft, then publishes it.
    _gh(
        "release",
        "create",
        tag,
        *files,
        "--repo",
        repo,
        "--target",
        sha,
        "--prerelease",
        "--latest=false",
        "--title",
        f"soldr dev build {sha[:12]}",
        "--notes",
        f"Dev-channel build of {sha} for commit pins. Not a release: "
        "not on PyPI, npm or crates.io, never latest.\n\n"
        f"built_by: {args.built_by}\n",
    )
    return 0


def cmd_prune(args: argparse.Namespace) -> int:
    out = _gh(
        "api",
        "--paginate",
        f"repos/{args.repository}/releases?per_page=100",
        "--jq",
        ".[] | {tag_name, prerelease, created_at}",
    )
    releases = [json.loads(line) for line in out.stdout.splitlines() if line.strip()]
    for tag in prune_plan(releases, keep=args.keep):
        print(f"pruning {tag}")
        _gh(
            "release",
            "delete",
            tag,
            "--repo",
            args.repository,
            "--yes",
            "--cleanup-tag",
        )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--repository", default=_env.get(EnvKey.GITHUB_REPOSITORY, ""))
    sub = parser.add_subparsers(dest="cmd", required=True)
    gate = sub.add_parser("gate")
    gate.add_argument("--candidate-sha", required=True)
    gate.add_argument("--force", action="store_true")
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
        "--build-dir", help="directory holding the built soldr (default: release)"
    )
    version = sub.add_parser("version")
    version.add_argument("--cargo-toml", default="Cargo.toml")
    prune = sub.add_parser("prune")
    prune.add_argument("--keep", type=int, default=20)
    args = parser.parse_args(argv)
    if args.cmd == "collect":
        return cmd_collect(args)
    if args.cmd == "package":
        return cmd_package(args)
    if args.cmd == "version":
        return cmd_version(args)
    if not args.repository:
        raise GateError("--repository (or GITHUB_REPOSITORY) is required")
    return {"gate": cmd_gate, "publish": cmd_publish, "prune": cmd_prune}[args.cmd](
        args
    )


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except GateError as error:
        print(f"::error::{error}", file=sys.stderr)
        raise SystemExit(1) from None

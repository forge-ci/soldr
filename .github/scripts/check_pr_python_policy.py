#!/usr/bin/env python3
"""Diff-scoped PY-002/PY-003 policy check for PR heads inside `ci-mode` (soldr#5798).

Reads ONLY Python files added, copied, modified, renamed, or type-changed in
the PR diff (`base_sha...head_sha`, fail-closed to all tracked `*.py` at
`head_sha` if git diff fails) strictly as data from Git blobs — never executing
PR code and never allowing a baseline override.

Delegates every AST check to the pinned `ci_lint.py_lint` checkout supplied via
`PYTHONPATH`.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import importlib
import subprocess
import sys
import tempfile
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import NamedTuple, Protocol, cast

STDLIB_PYTHON_FLOOR = (3, 11)
_GIT_TIMEOUT_SECS = 60.0


class ScanScope(Enum):
    """Whether the scan evaluated only the PR diff or fell back to the full tree."""

    PR_DIFF = "pr-diff"
    FULL_TREE_FALLBACK = "full-tree-fallback"


# stringly: edge
def _scan_scope_wire(scope: ScanScope) -> str:
    return scope.value


@dataclass(frozen=True)
class CandidatePaths:
    """Resolved Python files to scan for PY-002/PY-003."""

    scope: ScanScope
    paths: tuple[str, ...]


@dataclass(frozen=True)
class TreeBlobEntry:
    """One tracked `.py` blob entry at `head_sha`."""

    path: str
    blob_sha: str


@dataclass(frozen=True)
class BlobPayload:
    """Raw bytes read from `git cat-file --batch` for one blob OID."""

    sha: str
    content: bytes


@dataclass(frozen=True)
class _CapturedBytes:
    """File-backed subprocess result avoiding OS pipes (PY-003)."""

    returncode: int
    stdout: bytes
    stderr: bytes


class _PyFindingLike(Protocol):
    rule: str
    path: str
    line: int
    text: str


class _FileCountLike(Protocol):
    rule: str
    path: str
    count: int


class _RatchetResultLike(Protocol):
    findings: tuple[_PyFindingLike, ...]
    grown: tuple[_FileCountLike, ...]
    loose: tuple[_FileCountLike, ...]


class _RenderRatchet(Protocol):
    def __call__(
        self,
        findings: list[_PyFindingLike],
        result: _RatchetResultLike,
        files: list[_FileCountLike],
        path: Path | None,
        /,
    ) -> None: ...


class _PyLintModule(Protocol):
    DEFAULT_RULES: tuple[str, ...]
    # Optional in the pinned checkout; read inside a try so a missing one falls back.
    _render_ratchet_report: _RenderRatchet

    def scan(
        self, root: Path, rules: tuple[str, ...], paths: list[str]
    ) -> list[_PyFindingLike]: ...

    def ratchet(
        self,
        findings: list[_PyFindingLike],
        baseline: list[_FileCountLike],
        rules: tuple[str, ...],
    ) -> _RatchetResultLike: ...

    def renderer(self) -> _RenderRatchet | None:
        """The pinned renderer, or None when that checkout predates it."""
        try:
            return self._render_ratchet_report
        except AttributeError:
            return None


class _GlobsModule(Protocol):
    def matches_any(self, rel: str, patterns: tuple[str, ...]) -> bool: ...


@dataclass(frozen=True)
class _CiLintModules:
    """Loaded pinned `ci_lint` policy modules."""

    py_lint: _PyLintModule
    globs: _GlobsModule


def _run_git_bytes(
    argv: Sequence[str], *, input_bytes: bytes | None = None
) -> _CapturedBytes:
    """Run a git command capturing stdout/stderr via temporary files (PY-003/PY-004)."""
    with (
        tempfile.TemporaryFile() as out_fh,
        tempfile.TemporaryFile() as err_fh,
        tempfile.TemporaryFile() as in_fh,
    ):
        if input_bytes is not None:
            in_fh.write(input_bytes)
            in_fh.seek(0)
            proc = subprocess.run(
                list(argv),
                stdin=in_fh,
                stdout=out_fh,
                stderr=err_fh,
                timeout=_GIT_TIMEOUT_SECS,
                check=False,
            )
        else:
            proc = subprocess.run(
                list(argv),
                stdin=subprocess.DEVNULL,
                stdout=out_fh,
                stderr=err_fh,
                timeout=_GIT_TIMEOUT_SECS,
                check=False,
            )
        out_fh.seek(0)
        err_fh.seek(0)
        return _CapturedBytes(
            returncode=proc.returncode,
            stdout=out_fh.read(),
            stderr=err_fh.read(),
        )


def _is_safe_repo_rel(rel: str) -> bool:
    if not rel or rel.startswith("/") or "\\" in rel:
        return False
    parts = PurePosixPath(rel).parts
    return not any(part in ("", ".", "..") for part in parts)


def list_changed_python_files(
    repo: Path, base_sha: str, head_sha: str
) -> CandidatePaths:
    """Return PR-changed `.py` files, failing closed to all tracked `.py` at `head_sha`."""
    merge_base_res = _run_git_bytes(
        ["git", "-C", str(repo), "merge-base", base_sha, head_sha]
    )
    merge_base = (
        merge_base_res.stdout.decode("utf-8", errors="replace").strip()
        if merge_base_res.returncode == 0
        else ""
    )
    if merge_base:
        diff = _run_git_bytes(
            [
                "git",
                "-C",
                str(repo),
                "diff",
                "--name-only",
                "-z",
                "--diff-filter=ACMRT",
                "--no-renames",
                merge_base,
                head_sha,
                "--",
                "*.py",
            ]
        )
        if diff.returncode == 0:
            paths = tuple(
                sorted(
                    {
                        p
                        for p in diff.stdout.decode("utf-8", errors="replace").split(
                            "\0"
                        )
                        if p and p.endswith(".py") and _is_safe_repo_rel(p)
                    }
                )
            )
            return CandidatePaths(scope=ScanScope.PR_DIFF, paths=paths)

    listing = _run_git_bytes(
        [
            "git",
            "-C",
            str(repo),
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            head_sha,
        ]
    )
    if listing.returncode != 0:
        err = listing.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"cannot enumerate Python files at {head_sha}: {err}")
    paths = tuple(
        sorted(
            {
                p
                for p in listing.stdout.decode("utf-8", errors="replace").split("\0")
                if p and p.endswith(".py") and _is_safe_repo_rel(p)
            }
        )
    )
    return CandidatePaths(scope=ScanScope.FULL_TREE_FALLBACK, paths=paths)


class _GitObjectKind(Enum):
    """Git object type parsed from `ls-tree` / `cat-file` wire output."""

    BLOB = "blob"
    MISSING = "missing"
    OTHER = "other"


# stringly: edge
def _parse_git_object_kind(raw: str) -> _GitObjectKind:
    for member in _GitObjectKind:
        if member is not _GitObjectKind.OTHER and member.value == raw:
            return member
    return _GitObjectKind.OTHER


def _resolve_blob_entries(
    repo: Path, head_sha: str, paths: Sequence[str]
) -> tuple[TreeBlobEntry, ...]:
    if not paths:
        return ()
    res = _run_git_bytes(
        ["git", "-C", str(repo), "ls-tree", "-r", "-z", head_sha, "--", *paths]
    )
    if res.returncode != 0:
        err = res.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"git ls-tree failed at {head_sha}: {err}")
    entries: list[TreeBlobEntry] = []
    for record in res.stdout.decode("utf-8", errors="replace").split("\0"):
        if "\t" not in record:
            continue
        meta, path = record.split("\t", 1)
        parts = meta.split()
        if (
            len(parts) < 3
            or _parse_git_object_kind(parts[1]) is not _GitObjectKind.BLOB
        ):
            continue
        if _is_safe_repo_rel(path):
            entries.append(TreeBlobEntry(path=path, blob_sha=parts[2]))
    return tuple(sorted(entries, key=lambda item: item.path))


# stringly: edge
def _promisor_remote(repo: Path) -> str | None:
    res = _run_git_bytes(
        [
            "git",
            "-C",
            str(repo),
            "config",
            "--get-regexp",
            r"^(extensions\.partialclone|remote\.[^.]+\.promisor)$",
        ]
    )
    if res.returncode != 0:
        return None
    partial_remote: str | None = None
    promisor_remotes: list[str] = []
    for line in res.stdout.decode("utf-8", errors="replace").splitlines():
        parts = line.strip().split(None, 1)
        if len(parts) != 2:
            continue
        key, val = parts[0], parts[1].strip()
        low = key.lower()
        if low == "extensions.partialclone" and val:
            partial_remote = val
        elif low.startswith("remote.") and low.endswith(".promisor"):
            name = key[len("remote.") : -len(".promisor")]
            if name:
                bool_check = _run_git_bytes(
                    ["git", "-C", str(repo), "config", "--type=bool", "--get", key]
                )
                if (
                    bool_check.returncode == 0
                    and bool_check.stdout.decode("utf-8", errors="replace").strip()
                    == "true"
                ):
                    promisor_remotes.append(name)
    if partial_remote is not None:
        return partial_remote
    if "origin" in promisor_remotes:
        return "origin"
    return promisor_remotes[0] if promisor_remotes else None


def _prefetch_missing_blobs(repo: Path, blob_shas: tuple[str, ...]) -> None:
    if not blob_shas:
        return
    remote = _promisor_remote(repo)
    if remote is None:
        return
    payload = ("\n".join(blob_shas) + "\n").encode("ascii")
    check = _run_git_bytes(
        ["git", "-C", str(repo), "--no-lazy-fetch", "cat-file", "--batch-check"],
        input_bytes=payload,
    )
    if check.returncode != 0:
        return
    missing: list[str] = []
    for line in check.stdout.decode("utf-8", errors="replace").splitlines():
        parts = line.split()
        if (
            len(parts) >= 2
            and _parse_git_object_kind(parts[1]) is _GitObjectKind.MISSING
        ):
            missing.append(parts[0])
    if not missing:
        return
    fetch = _run_git_bytes(
        [
            "git",
            "-C",
            str(repo),
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "fetch.negotiationAlgorithm=noop",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--recurse-submodules=no",
            "--no-auto-maintenance",
            remote,
            "--filter=blob:none",
            "--stdin",
        ],
        input_bytes=("\n".join(missing) + "\n").encode("ascii"),
    )
    if fetch.returncode != 0:
        err = fetch.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"git fetch promisor prefetch failed: {err}")


def _read_blobs_batch(
    repo: Path, blob_shas: tuple[str, ...]
) -> tuple[BlobPayload, ...]:
    if not blob_shas:
        return ()
    _prefetch_missing_blobs(repo, blob_shas)
    stdin_bytes = ("\n".join(blob_shas) + "\n").encode("ascii")
    res = _run_git_bytes(
        ["git", "-C", str(repo), "cat-file", "--batch"],
        input_bytes=stdin_bytes,
    )
    if res.returncode != 0:
        err = res.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"git cat-file --batch failed: {err}")
    raw = res.stdout
    out: list[BlobPayload] = []
    pos = 0
    total = len(raw)
    for expected in blob_shas:
        nl = raw.find(b"\n", pos)
        if nl < 0:
            raise RuntimeError(f"truncated git cat-file header for {expected}")
        header = raw[pos:nl].decode("utf-8", errors="replace").split()
        if (
            len(header) != 3
            or header[0] != expected
            or _parse_git_object_kind(header[1]) is not _GitObjectKind.BLOB
        ):
            raise RuntimeError(
                f"unexpected git cat-file header for {expected}: {header!r}"
            )
        size = int(header[2])
        body_start = nl + 1
        body_end = body_start + size
        if body_end >= total or raw[body_end : body_end + 1] != b"\n":
            raise RuntimeError(f"truncated git cat-file payload for {expected}")
        out.append(BlobPayload(sha=expected, content=raw[body_start:body_end]))
        pos = body_end + 1
    if pos != total:
        raise RuntimeError("unexpected trailing bytes in git cat-file --batch output")
    return tuple(out)


def _load_ci_lint() -> _CiLintModules:
    py_lint = cast(_PyLintModule, importlib.import_module("ci_lint.py_lint"))
    globs = cast(_GlobsModule, importlib.import_module("ci_lint.globs"))
    return _CiLintModules(py_lint=py_lint, globs=globs)


def check_pr_python_policy(
    repo: Path,
    base_sha: str,
    head_sha: str,
    *,
    excludes: Sequence[str] = ("_vender/zccache/**",),
) -> int:
    """Scan changed PR Python blobs strictly as data with pinned `ci_lint.py_lint`."""
    loaded = _load_ci_lint()
    py_lint = loaded.py_lint
    globs = loaded.globs
    exclude_tuple = tuple(excludes)
    candidates = list_changed_python_files(repo, base_sha, head_sha)
    filtered = [
        rel for rel in candidates.paths if not globs.matches_any(rel, exclude_tuple)
    ]
    if not filtered:
        print(
            "ci-lint py lint: 0 changed Python file(s) in PR diff; "
            "0 site(s) total, 0 file(s) over baseline, 0 loose baseline entr(ies)"
        )
        return 0

    entries = _resolve_blob_entries(repo, head_sha, filtered)
    if not entries:
        print(
            "ci-lint py lint: 0 tracked Python blob(s) at PR head; "
            "0 site(s) total, 0 file(s) over baseline, 0 loose baseline entr(ies)"
        )
        return 0

    unique_shas = tuple(sorted({entry.blob_sha for entry in entries}))
    payloads = _read_blobs_batch(repo, unique_shas)
    content_by_sha: dict[str, bytes] = {item.sha: item.content for item in payloads}

    with tempfile.TemporaryDirectory(prefix="soldr-pr-py-policy-") as tmpdir:
        tmp_root = Path(tmpdir)
        rel_paths: list[str] = []
        for entry in entries:
            dest = tmp_root / entry.path
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(content_by_sha[entry.blob_sha])
            rel_paths.append(entry.path)
        findings = py_lint.scan(tmp_root, py_lint.DEFAULT_RULES, rel_paths)

    result = py_lint.ratchet(findings, [], py_lint.DEFAULT_RULES)
    render_fn = _PyLintModule.renderer(py_lint)
    if render_fn is not None:
        render_fn(findings, result, [], None)
    else:
        for finding in result.findings:
            print(f"[{finding.rule}] {finding.path}:{finding.line}: {finding.text}")
        print(
            f"ci-lint py lint: {len(findings)} site(s) total, "
            f"{len(result.grown)} file(s) over baseline, "
            f"{len(result.loose)} loose baseline entr(ies)"
        )
    print(
        f"pr-python-policy: scope={_scan_scope_wire(candidates.scope)}, "
        f"scanned={len(entries)} file(s)"
    )
    return 1 if result.grown or result.loose else 0


class _CliArgs(NamedTuple):
    repo: Path
    base_sha: str
    head_sha: str
    exclude: list[str]


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.repo, Path)
        or not isinstance(raw.base_sha, str)
        or not isinstance(raw.head_sha, str)
        or not all(isinstance(item, str) for item in raw.exclude)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        repo=raw.repo,
        base_sha=raw.base_sha,
        head_sha=raw.head_sha,
        exclude=raw.exclude,
    )


def main(argv: Sequence[str] | None = None) -> int:
    if sys.version_info < STDLIB_PYTHON_FLOOR:
        raise SystemExit("check_pr_python_policy.py requires Python 3.11+")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path.cwd())
    parser.add_argument("--base-sha", required=True)
    parser.add_argument("--head-sha", required=True)
    parser.add_argument(
        "--exclude",
        action="append",
        default=[],
        metavar="GLOB",
        help="skip files matching GLOB (repeatable)",
    )
    args = _parse_cli_args(parser, list(argv) if argv is not None else None)
    excludes: tuple[str, ...] = tuple(args.exclude) if args.exclude else ()
    return check_pr_python_policy(
        args.repo.resolve(),
        args.base_sha,
        args.head_sha,
        excludes=excludes,
    )


if __name__ == "__main__":
    raise SystemExit(main())

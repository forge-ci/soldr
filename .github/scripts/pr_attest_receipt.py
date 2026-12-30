#!/usr/bin/env python3
"""Emit an unprivileged data-only `pr-attest` receipt artifact (soldr#5579).

Runs strictly inside Stage 1 (`ci.yml:pr-attest`) on ephemeral GitHub-hosted
`ubuntu-24.04` with `permissions: { contents: read }` and zero secrets.

Security invariant (SEC-002):
- Verifies that the working tree is completely clean after running lint so a
  fork cannot mutate tracked files during lint and pass silently.
- Emits data-only JSON `{schema_version, head_sha, surface, surfaces, domains,
  passed}` and intentionally omits authoritative `head_tree` / signatures:
  Stage 2 (`sign-pr-attestation.yml` on `main`) ALWAYS derives `head_tree` from
  GitHub API `GET /repos/{slug}/git/commits/{head_sha}` and recomputes domain
  digests against `main`'s `ci-attestations.yml`.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import json
import re
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    Revision,
)

RECEIPT_SCHEMA_VERSION = 1
_SHA40_RE = re.compile(r"^[0-9a-f]{40}$")


class LintSurface(Enum):
    """Declared lint-stage command surfaces that `pr-attest` may prove (GATE-019)."""

    SOLDR_LINT_PYTHON = "soldr-lint-python"
    SOLDR_LINT_GUARDS = "soldr-lint-guards"
    SOLDR_LOCAL_GATE = "soldr-local-gate"


class ReceiptDomain(Enum):
    """Domain IDs matching `ci-attestations.yml` `domains:`."""

    RUST_WORKSPACE = "rust_workspace"
    PYTHON_STATIC = "python_static"
    REPO_ALL = "repo_all"


_SURFACE_DOMAINS: dict[LintSurface, tuple[ReceiptDomain, ...]] = {
    LintSurface.SOLDR_LINT_PYTHON: (ReceiptDomain.PYTHON_STATIC,),
    LintSurface.SOLDR_LINT_GUARDS: (ReceiptDomain.REPO_ALL,),
    LintSurface.SOLDR_LOCAL_GATE: (
        ReceiptDomain.RUST_WORKSPACE,
        ReceiptDomain.PYTHON_STATIC,
        ReceiptDomain.REPO_ALL,
    ),
}


# stringly: edge
def parse_lint_surface(raw: str) -> LintSurface:
    cleaned = raw.strip()
    for member in LintSurface:
        if member.value == cleaned:
            return member
    valid = ", ".join(m.value for m in LintSurface)
    raise ValueError(f"unsupported lint surface {raw!r} (expected one of: {valid})")


# stringly: edge
def surface_wire(surface: LintSurface) -> str:
    return surface.value


# stringly: edge
def domain_wire(domain: ReceiptDomain) -> str:
    return domain.value


class _ReceiptWireMap(dict[str, object]):
    """Canonical wire JSON map for the unprivileged receipt artifact (PY-002)."""


@dataclass(frozen=True)
class PrAttestReceipt:
    """Data-only unprivileged receipt uploaded by `ci.yml:pr-attest`."""

    head_sha: str
    surfaces: tuple[LintSurface, ...]
    domains: tuple[ReceiptDomain, ...]
    passed: bool

    @property
    def primary_surface(self) -> LintSurface:
        return self.surfaces[-1]

    def to_wire_dict(self) -> _ReceiptWireMap:
        return _ReceiptWireMap(
            {
                "schema_version": RECEIPT_SCHEMA_VERSION,
                "head_sha": self.head_sha,
                "surface": surface_wire(self.primary_surface),
                "surfaces": [surface_wire(s) for s in self.surfaces],
                "domains": [domain_wire(d) for d in self.domains],
                "passed": self.passed,
            }
        )

    def to_json(self) -> str:
        return json.dumps(self.to_wire_dict(), sort_keys=True, indent=2) + "\n"


async def assert_clean_worktree(repo: Path) -> None:
    """Fail closed if lint mutated or created any file inside the repository."""
    try:
        dirty = await AsyncGitClient.for_attestation(repo).status_porcelain_paths()
    except AsyncGitError as exc:
        raise ValueError(f"git status --porcelain failed: {exc.detail}") from exc
    if dirty:
        sample = "; ".join(dirty[:5])
        raise ValueError(
            f"pr-attest requires a clean worktree post-lint ({len(dirty)} dirty path(s): {sample})"
        )


async def build_receipt(
    repo: Path,
    *,
    head_sha: str,
    surfaces: Sequence[LintSurface],
    require_clean: bool = True,
) -> PrAttestReceipt:
    """Build a validated data-only receipt for `head_sha` and `surfaces`."""
    normalized_sha = head_sha.strip().lower()
    if not _SHA40_RE.fullmatch(normalized_sha):
        raise ValueError(f"head_sha must be a 40-hex commit SHA, got {head_sha!r}")
    if not surfaces:
        raise ValueError("at least one lint surface must be specified")
    try:
        checked_out = (
            await AsyncGitClient.for_attestation(repo).rev_parse(Revision("HEAD"))
        ).lower()
    except AsyncGitError as exc:
        raise ValueError(f"git rev-parse HEAD failed: {exc.detail}") from exc
    if checked_out != normalized_sha:
        raise ValueError(
            f"checked out HEAD {checked_out[:12]} does not match expected {normalized_sha[:12]}"
        )
    if require_clean:
        await assert_clean_worktree(repo)
    unique_surfaces: list[LintSurface] = []
    domains: list[ReceiptDomain] = []
    for surf in surfaces:
        if surf not in unique_surfaces:
            unique_surfaces.append(surf)
        for dom in _SURFACE_DOMAINS[surf]:
            if dom not in domains:
                domains.append(dom)
    return PrAttestReceipt(
        head_sha=normalized_sha,
        surfaces=tuple(unique_surfaces),
        domains=tuple(domains),
        passed=True,
    )


class _CliArgs(NamedTuple):
    repo: Path
    head_sha: str
    surfaces: list[str]
    out: Path


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: Sequence[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.repo, Path)
        or not isinstance(raw.head_sha, str)
        or not all(isinstance(item, str) for item in raw.surfaces)
        or not isinstance(raw.out, Path)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        repo=raw.repo,
        head_sha=raw.head_sha,
        surfaces=raw.surfaces,
        out=raw.out,
    )


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path.cwd())
    parser.add_argument("--head-sha", required=True)
    parser.add_argument(
        "--surface",
        action="append",
        dest="surfaces",
        required=True,
        help="Declared lint surface proved by this job (may be repeated)",
    )
    parser.add_argument("--out", type=Path, required=True)
    args = _parse_cli_args(parser, argv)
    surfaces = tuple(parse_lint_surface(item) for item in args.surfaces)
    receipt = asyncio.run(
        build_receipt(args.repo, head_sha=args.head_sha, surfaces=surfaces)
    )
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(receipt.to_json(), encoding="utf-8")
    print(
        f"pr-attest receipt written to {args.out} "
        f"(head={receipt.head_sha[:12]}, surfaces={[surface_wire(s) for s in receipt.surfaces]})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

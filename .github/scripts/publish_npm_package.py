#!/usr/bin/env python3
"""Idempotently publish the npm package from a validated release checkout."""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

# Dependency-free capture also works when this script is invoked by absolute path.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)


# Forge-pool runners point npm at a local read-through proxy
# (NPM_CONFIG_REGISTRY=http://172.17.0.1:7879/npm/). That proxy cannot accept
# an OIDC trusted-publishing PUT, so `npm publish` failed with ENEEDAUTH and
# 0.9.66-0.9.68 never reached npm. Always talk to the public registry here.
NPM_REGISTRY = "https://registry.npmjs.org/"


def run_npm(
    arguments: Sequence[str], source_dir: Path
) -> subprocess.CompletedProcess[str]:
    return run_captured(
        ["npm", *arguments, "--registry", NPM_REGISTRY],
        cwd=source_dir,
        check=False,
        capture_output=True,
        text=True,
    )


OIDC_EXCHANGE_MARKERS = ("OIDC token exchange error", "ENEEDAUTH")


@dataclass(frozen=True)
class TrustedPublisherIdentity:
    package: str
    organization: str
    repository: str
    repository_name: str
    workflow_filename: str
    environment: str


def trusted_publisher_identity(
    package_name: str, environment: str
) -> TrustedPublisherIdentity:
    """Claims this job's GitHub OIDC token presents to npm's exchange."""
    repository = _env.get(EnvKey.GITHUB_REPOSITORY, "<unset GITHUB_REPOSITORY>")
    workflow_ref = _env.get(EnvKey.GITHUB_WORKFLOW_REF, "")
    workflow_path = workflow_ref.split("@", 1)[0].split("/", 2)[-1]
    workflow_file = Path(workflow_path).name or "<unset GITHUB_WORKFLOW_REF>"
    owner, _, repo = repository.partition("/")
    return TrustedPublisherIdentity(
        package=package_name,
        organization=owner,
        repository=repository,
        repository_name=repo,
        workflow_filename=workflow_file,
        environment=environment,
    )


def mismatch_summary(identity: TrustedPublisherIdentity) -> str:
    return (
        f"npm trusted publisher for {identity.package} does not match "
        f"{identity.repository} {identity.workflow_filename} "
        f"(environment: {identity.environment})"
    )


def print_identity(identity: TrustedPublisherIdentity) -> None:
    print("npm trusted publisher settings this job requires (npmjs.com ->")
    print(f"{identity.package} -> Settings -> Trusted publishing -> GitHub Actions):")
    print(f"  package: {identity.package}")
    print(f"  organization: {identity.organization}")
    print(f"  repository name: {identity.repository_name}")
    print(f"  workflow filename: {identity.workflow_filename}")
    print(f"  environment: {identity.environment}")


def write_step_summary(text: str) -> None:
    summary = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if summary:
        with open(summary, "a", encoding="utf-8") as handle:
            handle.write(text + "\n")


def publish(source_dir: Path, environment: str = "release") -> bool:
    package = json.loads((source_dir / "package.json").read_text(encoding="utf-8"))
    package_spec = f"{package['name']}@{package['version']}"
    lookup = run_npm(["view", package_spec, "version", "--json"], source_dir)
    if lookup.returncode == 0:
        try:
            published_version = json.loads(lookup.stdout)
        except json.JSONDecodeError:
            published_version = None
        if published_version == package["version"]:
            print(f"{package_spec} is already published; skipping npm publish.")
            return False

    identity = trusted_publisher_identity(package["name"], environment)
    print_identity(identity)
    result = run_npm(["publish"], source_dir)
    if result.stdout:
        print(result.stdout, end="")
    if result.returncode != 0:
        detail = result.stderr.strip() or "npm publish failed without an error message"
        if any(marker in detail for marker in OIDC_EXCHANGE_MARKERS):
            summary = mismatch_summary(identity)
            write_step_summary(f"### npm publish\n\n{summary}\n")
            print_identity(identity)
            detail = f"{detail}\n{summary}"
        raise RuntimeError(detail)
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-dir", type=Path, default=Path.cwd())
    parser.add_argument(
        "--environment",
        default="release",
        help="GitHub environment of the publishing job (npm trusted-publisher claim)",
    )
    args = parser.parse_args()
    publish(args.source_dir.resolve(), args.environment)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, KeyError, TypeError, RuntimeError, json.JSONDecodeError) as exc:
        raise SystemExit(f"npm publication failed: {exc}") from exc

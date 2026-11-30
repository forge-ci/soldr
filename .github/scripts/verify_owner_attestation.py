"""Require tree-bound lint receipts on the owner's PR head."""

from __future__ import annotations

import importlib
import os
import sys
import tomllib
from pathlib import Path

STDLIB_PYTHON_FLOOR = (3, 11)
ERROR = "This PR head is not attested. Run ./push (prooft) to lint and attest it."


def verify(repo: Path, base: str, head: str) -> list[str]:
    attest = importlib.import_module("ci_lint.attestations")
    proc = importlib.import_module("ci_lint.proc")
    python = importlib.import_module("ci_lint.python_attestation")
    python_gates = (
        python.PYTHON_LINT
        if python.python_changed(repo, base, head)
        else (python.PYTHON_UNCHANGED,)
    )
    targets: set[str] = set()
    for rev in (base, head):
        manifest = proc.run_captured(["git", "show", f"{rev}:Cargo.toml"], cwd=repo)
        if not manifest.ok:
            raise ValueError(f"cannot read the Rust lint targets at {rev}")
        declared = tomllib.loads(manifest.stdout)["workspace"]["metadata"]["soldr"][
            "targets"
        ]
        if not declared:
            raise ValueError(f"no Rust lint targets declared at {rev}")
        targets.update(declared)
    gates = (
        *(
            attest.GateDef(f"rust/{target}/{check}", "rust")
            for target in sorted(targets)
            for check in ("clippy", "dylint")
        ),
        attest.GateDef("general/all/lint-policy", "rust"),
        *python_gates,
    )
    definition = attest.Definition(attest.VERSION, gates, (), "soldr owner lint")
    result = attest.verify_commit(repo, head, definition, max_age_hours={})
    required = {gate.path for gate in gates}
    return [
        *result.malformed,
        *(
            f"{status.gate}: {status.state}"
            for status in result.statuses
            if status.gate in required and status.state != attest.VALID
        ),
    ]


def main() -> int:
    if sys.version_info < STDLIB_PYTHON_FLOOR:
        raise SystemExit("owner attestation verification requires Python 3.11+")
    try:
        failures = verify(Path.cwd(), os.environ["BASE_SHA"], os.environ["HEAD_SHA"])
    except (KeyError, ValueError) as exc:
        failures = [str(exc)]
    if failures:
        print("\n".join(failures))
        print(f"::error::{ERROR}")
        return 1
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
        output.write("verified=true\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

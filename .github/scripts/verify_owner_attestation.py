"""Check whether the owner's PR head can reuse local lint receipts."""

from __future__ import annotations

import importlib
import sys
import tomllib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "ci"))
import rust_attestation  # noqa: E402  # pylint: disable=wrong-import-position

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 11)
WARNING = "UNATTESTED: running hosted soldr lint"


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
    sorted_targets = sorted(targets)
    full_rust_gates = tuple(
        attest.GateDef(f"rust/{target}/{check}", "rust")
        for target in sorted_targets
        for check in ("clippy", "dylint")
    )
    rust_gates = full_rust_gates
    if rust_attestation.can_use_rust_unchanged(
        repo,
        base,
        head,
        rules_rev=base,
        targets=sorted_targets,
    ):
        unchanged_gate = attest.GateDef(rust_attestation.RUST_UNCHANGED_GATE, "rust")
        probe_def = attest.Definition(
            attest.VERSION, (unchanged_gate,), (), "soldr owner lint"
        )
        probe = attest.verify_commit(repo, head, probe_def, max_age_hours={})
        if not probe.malformed and any(
            status.gate == rust_attestation.RUST_UNCHANGED_GATE
            and status.state == attest.VALID
            for status in probe.statuses
        ):
            rust_gates = (unchanged_gate,)
    gates = (
        *rust_gates,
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
        failures = verify(
            Path.cwd(), _env.require(EnvKey.BASE_SHA), _env.require(EnvKey.HEAD_SHA)
        )
    except (KeyError, ValueError) as exc:
        failures = [str(exc)]
    if failures:
        for failure in failures:
            print(f"  {failure}")
        print(f"::warning::{WARNING}")
        with Path(_env.require(EnvKey.GITHUB_STEP_SUMMARY)).open(
            "a", encoding="utf-8"
        ) as summary:
            summary.write(f"### {WARNING}\n\n")
    with Path(_env.require(EnvKey.GITHUB_OUTPUT)).open("a", encoding="utf-8") as output:
        output.write(f"verified={'false' if failures else 'true'}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

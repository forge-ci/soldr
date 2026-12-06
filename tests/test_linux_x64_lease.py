"""Linux x64 reserves its Dell slot through Signal's lease ledger (soldr#4623).

gh-runner#427 step 2: a runner minted from a lease carries the lease id, so
the Dell dispatcher attaches the per-ref repo-cache snapshot and the trust
class the ledger derived from the verified event. A job routed on the static
pool labels goes through the legacy ``/v1/dispatch/jit`` path and gets
neither (``missing:zccache``, trust ``internal`` for every event).
"""

from __future__ import annotations

from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
TEMPLATE = ROOT / ".github/workflows/_build-and-test.yml"
CI = ROOT / ".github/workflows/ci.yml"


def _load(path: Path) -> dict:
    return yaml.safe_load(path.read_text(encoding="utf-8"))


def test_template_reserves_a_lease_with_oidc() -> None:
    jobs = _load(TEMPLATE)["jobs"]
    reserve = jobs["reserve"]
    assert reserve["permissions"] == {"id-token": "write"}
    step = next(s for s in reserve["steps"] if "pool-select" in s.get("uses", ""))
    assert step["with"]["source"] == "lease"
    assert step["with"]["lease-class"] == "${{ vars.FORGE_POOL_LEASE_CLASS }}"
    # A selector failure must never fail the run: it falls back to the labels.
    assert reserve["continue-on-error"] is True
    assert "github.event.pull_request.head.repo.full_name == github.repository" in reserve["if"]


def test_build_job_prefers_the_leased_runner() -> None:
    job = _load(TEMPLATE)["jobs"]["build-and-test"]
    assert job["needs"] == "reserve"
    assert job["if"] == "${{ !cancelled() }}"
    runs_on = job["runs-on"]
    assert runs_on.index("needs.reserve.outputs.runs-on") < runs_on.index("vars.FORGE_POOL_LABELS")
    assert runs_on.rstrip(" }").endswith("inputs.runner")


def test_caller_grants_oidc_to_the_template() -> None:
    caller = _load(CI)["jobs"]["build-linux-x64"]
    assert caller["permissions"].get("id-token") == "write"

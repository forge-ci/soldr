"""Static DAG guard against GitHub Actions transitive-skip poisoning (soldr#5522).

In GitHub Actions, every job whose `if:` omits an explicit status override
(`always()`, `cancelled()`, or `failure()`) — including jobs with no `if:` at
all — evaluates an implicit `success()` over its ENTIRE transitive `needs`
ancestor graph, not just its direct `needs:`.

When an intermediate ancestor `B` uses `!cancelled()` / `always()` to bridge
over a conditional ancestor `A` whose `if:` can evaluate to `false` (skip):
  1. `A` concludes `skipped`.
  2. `B` runs and concludes `success`.
  3. Downstream job `C` (with implicit `success()`) sees `A == skipped` in its
     transitive ancestor graph, so `success()` evaluates to `false` and GitHub
     Actions silently skips `C` (the exact `owner-attestation -> ci-mode ->
     python-tests / lint / build-linux-x64` outage in soldr#5522).

This test parses every `.github/workflows/*.yml`, constructs the full typed DAG,
and fails if any workflow introduces a bridge-over-conditional-ancestor hazard
or gives `ci.yml:ci-mode` any `needs:` ancestor.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast

import pytest
import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
ALL_WORKFLOWS: tuple[str, ...] = tuple(
    sorted(path.name for path in WORKFLOWS.glob("*.yml"))
)

_STATUS_OVERRIDE_RE = re.compile(r"\b(?:always|cancelled|failure)\s*\(\s*\)")
_STATUS_ONLY_RE = re.compile(r"!?\s*\b(?:always|cancelled|failure|success)\s*\(\s*\)")


class StatusPolicy(Enum):
    """How a job evaluates upstream `needs` statuses."""

    IMPLICIT_SUCCESS = "implicit-success"
    EXPLICIT_OVERRIDE = "explicit-override"


@dataclass(frozen=True)
class WorkflowJobNode:
    """Typed DAG node for one GitHub Actions workflow job."""

    job_id: str
    needs: tuple[str, ...]
    raw_if: str | None
    can_skip: bool
    status_policy: StatusPolicy


@dataclass(frozen=True)
class TraversalState:
    """DFS state tracking the current job and active status-override bridge."""

    job_id: str
    active_bridge: str | None


@dataclass(frozen=True)
class SerialGateBridge:
    """Documented workflow job that bridges a conditional serial gate."""

    workflow_name: str
    bridge_id: str


@dataclass(frozen=True)
class TransitiveSkipHazard:
    """A job with implicit `success()` sitting downstream of a status-override
    bridge over a conditional (skippable) transitive ancestor."""

    workflow_name: str
    consumer_id: str
    bridge_id: str
    conditional_ancestors: tuple[str, ...]
    consumer_has_if: bool

    def format_message(self) -> str:
        ancestors = ", ".join(self.conditional_ancestors)
        if_kind = (
            "explicit if without status override" if self.consumer_has_if else "no if:"
        )
        return (
            f"{self.workflow_name}:{self.consumer_id} ({if_kind}) inherits "
            f"implicit success() through status-override bridge '{self.bridge_id}' "
            f"over conditional ancestor(s) [{ancestors}]"
        )


def _strip_gha_wrapper(expr: str) -> str:
    text = expr.strip()
    if text.startswith("${{") and text.endswith("}}"):
        return text[3:-2].strip()
    return text


def _can_evaluate_to_skip(condition: object) -> bool:
    """Return True if a job `if:` expression can evaluate to false (skip)."""
    if condition is False:
        return True
    if not isinstance(condition, str):
        return False
    body = _strip_gha_wrapper(condition)
    if not body or body.lower() == "true":
        return False
    reduced = _STATUS_ONLY_RE.sub("", body)
    reduced = re.sub(r"[\s()&|]+", "", reduced)
    return bool(reduced)


def _status_policy(condition: object) -> StatusPolicy:
    if isinstance(condition, str) and _STATUS_OVERRIDE_RE.search(condition) is not None:
        return StatusPolicy.EXPLICIT_OVERRIDE
    return StatusPolicy.IMPLICIT_SUCCESS


def _parse_needs(raw: object) -> tuple[str, ...]:
    if isinstance(raw, str):
        return (raw,)
    if isinstance(raw, list):
        return tuple(str(item) for item in cast(list[object], raw))
    return ()


def build_dag_nodes(doc: object) -> tuple[WorkflowJobNode, ...]:
    """Decode every job in a parsed workflow mapping into typed DAG nodes."""
    if not isinstance(doc, dict):
        return ()
    raw_jobs = cast(dict[str, object], doc).get("jobs")
    if not isinstance(raw_jobs, dict):
        return ()
    nodes: list[WorkflowJobNode] = []
    for jid, raw_job in cast(dict[str, object], raw_jobs).items():
        if not isinstance(raw_job, dict):
            continue
        job = cast(dict[str, object], raw_job)
        raw_if = job.get("if")
        nodes.append(
            WorkflowJobNode(
                job_id=str(jid),
                needs=_parse_needs(job.get("needs")),
                raw_if=raw_if if isinstance(raw_if, str) else None,
                can_skip=_can_evaluate_to_skip(raw_if),
                status_policy=_status_policy(raw_if),
            )
        )
    return tuple(nodes)


def find_transitive_skip_hazards(
    workflow_name: str, nodes: tuple[WorkflowJobNode, ...]
) -> tuple[TransitiveSkipHazard, ...]:
    """Find every implicit-`success()` job that transitively depends on a
    status-override bridge (`!cancelled()`/`always()`/`failure()`) over a
    conditional ancestor whose `if:` can skip."""
    by_id: dict[str, WorkflowJobNode] = {node.job_id: node for node in nodes}
    hazards: list[TransitiveSkipHazard] = []

    for consumer in nodes:
        if consumer.status_policy is StatusPolicy.EXPLICIT_OVERRIDE:
            continue
        # Walk every path from consumer through its transitive ancestors,
        # recording the first status-override bridge encountered along each
        # branch and any conditional ancestors strictly above that bridge.
        bridged_by_bridge: dict[str, set[str]] = {}
        seen: set[TraversalState] = set()
        stack: list[TraversalState] = [
            TraversalState(job_id=dep, active_bridge=None) for dep in consumer.needs
        ]
        while stack:
            state = stack.pop()
            if state in seen or state.job_id == consumer.job_id:
                continue
            seen.add(state)
            node = by_id.get(state.job_id)
            if node is None:
                continue
            if state.active_bridge is not None and node.can_skip:
                bridged_by_bridge.setdefault(state.active_bridge, set()).add(
                    state.job_id
                )
            next_bridge = (
                state.active_bridge
                if state.active_bridge is not None
                else (
                    state.job_id
                    if node.status_policy is StatusPolicy.EXPLICIT_OVERRIDE
                    else None
                )
            )
            for dep in node.needs:
                stack.append(TraversalState(job_id=dep, active_bridge=next_bridge))

        for bridge_id, ancestors in sorted(bridged_by_bridge.items()):
            hazards.append(
                TransitiveSkipHazard(
                    workflow_name=workflow_name,
                    consumer_id=consumer.job_id,
                    bridge_id=bridge_id,
                    conditional_ancestors=tuple(sorted(ancestors)),
                    consumer_has_if=consumer.raw_if is not None,
                )
            )

    return tuple(hazards)


# The single documented serial-gate bridge in `ci.yml`: `build-linux-x64`
# bridges over `lint` via `!cancelled() && needs.lint.result ==
# needs.ci-mode.outputs.expected_lint_result` ONLY when `lint` is skipped on
# attested minimal PRs. Its descendants are strictly gated on `test`/`full`
# tier outputs (`run_test_tier` / `mode == 'full'`), never unconditional jobs.
_ALLOWED_SERIAL_GATE_BRIDGE: frozenset[SerialGateBridge] = frozenset(
    {SerialGateBridge(workflow_name="ci.yml", bridge_id="build-linux-x64")}
)


def _is_documented_test_or_full_descendant(
    hazard: TransitiveSkipHazard, nodes_by_id: dict[str, WorkflowJobNode]
) -> bool:
    if (
        SerialGateBridge(workflow_name=hazard.workflow_name, bridge_id=hazard.bridge_id)
        not in _ALLOWED_SERIAL_GATE_BRIDGE
    ):
        return False
    consumer = nodes_by_id.get(hazard.consumer_id)
    if consumer is None or consumer.raw_if is None:
        return False
    return (
        "needs.ci-mode.outputs.run_test_tier == 'true'" in consumer.raw_if
        or "needs.ci-mode.outputs.mode == 'full'" in consumer.raw_if
    )


@pytest.mark.parametrize("workflow_name", ALL_WORKFLOWS)
def test_no_workflow_has_transitive_skip_bridge_hazards(workflow_name: str) -> None:
    doc: object = yaml.safe_load(
        (WORKFLOWS / workflow_name).read_text(encoding="utf-8")
    )
    nodes = build_dag_nodes(doc)
    by_id = {node.job_id: node for node in nodes}
    hazards = find_transitive_skip_hazards(workflow_name, nodes)
    unexpected = [
        hazard
        for hazard in hazards
        if not _is_documented_test_or_full_descendant(hazard, by_id)
    ]
    assert not unexpected, (
        "Transitive-skip bridge hazard(s) detected (soldr#5522):\n"
        + "\n".join(h.format_message() for h in unexpected)
    )


def test_ci_mode_is_a_root_job_with_no_upstream_needs() -> None:
    """soldr#5522: ci-mode must never depend on another job, so no skipped
    upstream job can ever transitively poison downstream CI lanes."""
    doc: object = yaml.safe_load((WORKFLOWS / "ci.yml").read_text(encoding="utf-8"))
    nodes = {node.job_id: node for node in build_dag_nodes(doc)}
    ci_mode = nodes["ci-mode"]
    assert ci_mode.needs == ()
    assert ci_mode.status_policy is StatusPolicy.IMPLICIT_SUCCESS


def test_detector_catches_exact_5522_owner_attestation_bridge_regression() -> None:
    """Prove the static DAG detector would have caught soldr#5522."""
    broken_ci = yaml.safe_load(
        """
jobs:
  owner-attestation:
    if: ${{ github.event_name == 'pull_request' && github.event.action != 'closed' }}
  ci-mode:
    needs: owner-attestation
    if: ${{ !cancelled() && needs.owner-attestation.result != 'failure' }}
  python-tests:
    needs: [ci-mode]
  lint-pool:
    needs: [ci-mode]
    if: ${{ needs.ci-mode.outputs.run_lint == 'true' }}
  lint:
    needs: [ci-mode, lint-pool]
    if: ${{ needs.ci-mode.outputs.run_lint == 'true' && needs.ci-mode.outputs.skip_lint != 'true' }}
  build-linux-x64-mq:
    needs: [ci-mode]
    if: ${{ needs.ci-mode.outputs.run_build_linux_x64_mq == 'true' }}
  ci-summary:
    needs: [ci-mode, owner-attestation, python-tests, lint, build-linux-x64-mq]
    if: ${{ always() && github.event.action != 'closed' }}
"""
    )
    hazards = find_transitive_skip_hazards("ci.yml", build_dag_nodes(broken_ci))
    flagged = {h.consumer_id: h for h in hazards}
    assert set(flagged) == {"python-tests", "lint-pool", "lint", "build-linux-x64-mq"}
    assert "ci-summary" not in flagged
    for consumer_id, hazard in flagged.items():
        assert hazard.bridge_id == "ci-mode", consumer_id
        assert hazard.conditional_ancestors == ("owner-attestation",), consumer_id
    assert flagged["python-tests"].consumer_has_if is False
    assert flagged["lint-pool"].consumer_has_if is True


def test_detector_catches_multi_hop_bridge_and_allows_clean_root_or_always_consumer() -> (
    None
):
    doc = yaml.safe_load(
        """
jobs:
  cond-root:
    if: ${{ github.event_name == 'pull_request' }}
  mid-a:
    needs: cond-root
  bridge:
    needs: mid-a
    if: ${{ always() && !cancelled() }}
  mid-b:
    needs: bridge
    if: ${{ always() && !cancelled() }}
  victim:
    needs: mid-b
  safe-consumer:
    needs: mid-b
    if: ${{ always() && !cancelled() && needs.mid-b.outputs.go == 'true' }}
  clean-root:
    if: ${{ github.event.action != 'closed' }}
  clean-child:
    needs: clean-root
"""
    )
    hazards = find_transitive_skip_hazards("sample.yml", build_dag_nodes(doc))
    assert len(hazards) == 1
    assert hazards[0].consumer_id == "victim"
    assert hazards[0].bridge_id == "mid-b"
    assert hazards[0].conditional_ancestors == ("cond-root",)

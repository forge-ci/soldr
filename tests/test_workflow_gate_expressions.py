"""Workflow gate complexity guard (GEN-043a..d / EXPR-001..004, soldr#5404).

Enforces the two-stage typed workflow decision budget on migrated workflows:
- EXPR-001 (`max_ops <= 3`): every job/step `if:` gate has at most 3 logical
  boolean operators (`&&` / `||`).
- EXPR-002 (no mixed `&&`/`||`): no gate mixes `&&` and `||` in the same
  expression (no precedence ambiguity).
- EXPR-003 (no unguarded multi-`needs` `always()`): a job with >= 2 `needs:`
  and `always()` must not be an unguarded consumer — only explicit typed
  aggregators/sentinels that serialize `toJSON(needs)` or check a single gate
  output may combine `always()` with multiple `needs:`.
- EXPR-004 (no duplicated multi-op gates): no workflow repeats the same
  multi-operator (`>= 2` boolean ops) job `if:` expression across multiple jobs.
"""

from __future__ import annotations

import re
from collections import Counter
from dataclasses import dataclass
from pathlib import Path

import pytest
import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"

MAX_BOOL_OPS = 3

# Workflows fully migrated to the two-stage typed gate architecture (#5404).
MIGRATED_WORKFLOWS: tuple[str, ...] = (
    "auto-release.yml",
    "ci-pre.yml",
    "cache-budget.yml",
    "_build-and-test.yml",
    "release-watchdog.yml",
)

# Migrated gate jobs in ci.yml.
MIGRATED_CI_JOBS: frozenset[str] = frozenset(
    {
        "ci-pre",
        "owner-attestation",
        "cancel-superseded",
        "ci-mode",
        "path-selection",
        "lint-docs",
        "lint-pool",
        "lint",
        "signed-lint",
        "build-linux-x64",
        "build-linux-x64-mq",
    }
)

_TOKEN_RE = re.compile(
    r"'(?:''|[^'])*'"  # single-quoted GHA string literal
    r"|(?P<and>&&)"
    r"|(?P<or>\|\|)"
    r"|(?P<always>\balways\s*\(\s*\))"
    r"|(?P<fn>[A-Za-z_][A-Za-z0-9_]*\s*\()"
)

# GEN-043e canonical Stage-2 gate consumer: safely consumes a single Stage-1
# typed gate output even when upstream optional legs were skipped.
_CANONICAL_STAGE2_GATE_RE = re.compile(
    r"^always\(\)\s*&&\s*!cancelled\(\)\s*&&\s*"
    r"needs\.[A-Za-z0-9_-]+\.outputs\.[A-Za-z0-9_-]+\s*==\s*'true'$"
)


def is_canonical_stage2_gate(raw: object) -> bool:
    if not isinstance(raw, str):
        return False
    return _CANONICAL_STAGE2_GATE_RE.fullmatch(strip_gha_wrapper(raw)) is not None


@dataclass(frozen=True)
class ExprMetrics:
    and_count: int
    or_count: int
    has_always: bool
    normalized: str

    @property
    def bool_ops(self) -> int:
        return self.and_count + self.or_count

    @property
    def mixes_and_or(self) -> bool:
        return self.and_count > 0 and self.or_count > 0


def strip_gha_wrapper(expr: str) -> str:
    text = expr.strip()
    if text.startswith("${{") and text.endswith("}}"):
        return text[3:-2].strip()
    return text


def analyze_expression(raw: object) -> ExprMetrics:
    if not isinstance(raw, str):
        return ExprMetrics(0, 0, False, "")
    body = strip_gha_wrapper(raw)
    and_count = 0
    or_count = 0
    has_always = False
    for match in _TOKEN_RE.finditer(body):
        if match.group("and") is not None:
            and_count += 1
        elif match.group("or") is not None:
            or_count += 1
        elif match.group("always") is not None:
            has_always = True
    normalized = " ".join(body.split())
    return ExprMetrics(
        and_count=and_count,
        or_count=or_count,
        has_always=has_always,
        normalized=normalized,
    )


def _needs_list(job: dict) -> list[str]:
    needs = job.get("needs")
    if isinstance(needs, str):
        return [needs]
    if isinstance(needs, list):
        return [str(item) for item in needs]
    return []


def _uses_needs_json(job: dict) -> bool:
    return "toJSON(needs)" in yaml.safe_dump(job)


def _audit_job(workflow_name: str, job_id: str, job: dict) -> list[str]:
    violations: list[str] = []
    cond = job.get("if")
    if isinstance(cond, str):
        metrics = analyze_expression(cond)
        if metrics.bool_ops > MAX_BOOL_OPS:
            violations.append(
                f"EXPR-001 {workflow_name}:{job_id}.if has {metrics.bool_ops} boolean ops "
                f"(max {MAX_BOOL_OPS}): {cond!r}"
            )
        if metrics.mixes_and_or:
            violations.append(
                f"EXPR-002 {workflow_name}:{job_id}.if mixes && and ||: {cond!r}"
            )
        if (
            metrics.has_always
            and len(_needs_list(job)) >= 2
            and not _uses_needs_json(job)
            and not is_canonical_stage2_gate(cond)
        ):
            violations.append(
                f"EXPR-003 {workflow_name}:{job_id}.if uses always() with "
                f"{len(_needs_list(job))} needs without toJSON(needs) or "
                f"canonical Stage-2 gate expression: {cond!r}"
            )
    for idx, step in enumerate(job.get("steps") or []):
        if not isinstance(step, dict):
            continue
        step_cond = step.get("if")
        if not isinstance(step_cond, str):
            continue
        step_metrics = analyze_expression(step_cond)
        step_label = step.get("name") or step.get("id") or f"steps[{idx}]"
        if step_metrics.bool_ops > MAX_BOOL_OPS:
            violations.append(
                f"EXPR-001 {workflow_name}:{job_id}/{step_label}.if has "
                f"{step_metrics.bool_ops} boolean ops (max {MAX_BOOL_OPS}): {step_cond!r}"
            )
        # Allow the standard `(failure() || cancelled()) && steps.*.outcome == 'success'`
        # diagnostic log upload guard; reject all other mixed step expressions.
        if step_metrics.mixes_and_or and "failure() || cancelled()" not in step_cond:
            violations.append(
                f"EXPR-002 {workflow_name}:{job_id}/{step_label}.if mixes && and ||: "
                f"{step_cond!r}"
            )
    return violations


@pytest.mark.parametrize("workflow_name", MIGRATED_WORKFLOWS)
def test_migrated_workflow_gates_meet_complexity_budget(workflow_name: str) -> None:
    doc = yaml.safe_load((WORKFLOWS / workflow_name).read_text(encoding="utf-8"))
    jobs = doc.get("jobs") or {}
    violations: list[str] = []
    multi_op_job_ifs: Counter[str] = Counter()

    for job_id, job in jobs.items():
        if not isinstance(job, dict):
            continue
        violations.extend(_audit_job(workflow_name, job_id, job))
        cond = job.get("if")
        if isinstance(cond, str) and not is_canonical_stage2_gate(cond):
            metrics = analyze_expression(cond)
            if metrics.bool_ops >= 2:
                multi_op_job_ifs[metrics.normalized] += 1

    for expr, count in sorted(multi_op_job_ifs.items()):
        if count > 1:
            violations.append(
                f"EXPR-004 {workflow_name}: multi-op job `if:` duplicated {count}x: {expr!r}"
            )

    assert not violations, "\n".join(violations)


def test_migrated_ci_yml_gates_meet_complexity_budget() -> None:
    doc = yaml.safe_load((WORKFLOWS / "ci.yml").read_text(encoding="utf-8"))
    jobs = doc.get("jobs") or {}
    violations: list[str] = []
    multi_op_job_ifs: Counter[str] = Counter()

    for job_id in sorted(MIGRATED_CI_JOBS):
        job = jobs[job_id]
        violations.extend(_audit_job("ci.yml", job_id, job))
        cond = job.get("if")
        if isinstance(cond, str) and not is_canonical_stage2_gate(cond):
            metrics = analyze_expression(cond)
            if metrics.bool_ops >= 2:
                multi_op_job_ifs[metrics.normalized] += 1

    for expr, count in sorted(multi_op_job_ifs.items()):
        if count > 1:
            violations.append(
                f"EXPR-004 ci.yml: multi-op job `if:` duplicated {count}x: {expr!r}"
            )

    assert not violations, "\n".join(violations)


def test_tokenizer_ignores_operators_inside_string_literals_and_catches_real_ones() -> (
    None
):
    quoted = analyze_expression("${{ inputs.msg == 'a && b || c' }}")
    assert quoted.bool_ops == 0
    assert not quoted.mixes_and_or

    mixed = analyze_expression("${{ a && (b || c) }}")
    assert mixed.bool_ops == 2
    assert mixed.mixes_and_or

    over = analyze_expression("${{ a && b && c && d && e }}")
    assert over.bool_ops == 4
    assert not over.mixes_and_or


@pytest.mark.parametrize("workflow_name", MIGRATED_WORKFLOWS)
def test_stage2_gate_consumers_carry_canonical_gen043e_guard(
    workflow_name: str,
) -> None:
    """GEN-043e (soldr#5465): every Stage-2 job consuming a toJSON(needs) gate
    output must carry `always() && !cancelled()` so skipped optional upstream
    legs cannot transitively skip the consumer."""
    doc = yaml.safe_load((WORKFLOWS / workflow_name).read_text(encoding="utf-8"))
    jobs = doc.get("jobs") or {}
    stage1_gates = {
        jid
        for jid, job in jobs.items()
        if isinstance(job, dict) and _uses_needs_json(job)
    }
    violations: list[str] = []
    for job_id, job in jobs.items():
        if not isinstance(job, dict) or job_id in stage1_gates:
            continue
        cond = job.get("if")
        if not isinstance(cond, str):
            continue
        consumed_gates = [
            gate for gate in stage1_gates if f"needs.{gate}.outputs." in cond
        ]
        if consumed_gates and not is_canonical_stage2_gate(cond):
            violations.append(
                f"GEN-043e {workflow_name}:{job_id} consumes Stage-1 gate(s) "
                f"{consumed_gates} without canonical `always() && !cancelled() && "
                f"needs.<gate>.outputs.<flag> == 'true'`: {cond!r}"
            )
    assert not violations, "\n".join(violations)

"""Workflow gate complexity guard (GEN-043 / EXPR-001..009, soldr#5404, #5418, #5798).

Enforces the two-stage typed workflow decision budget across ALL workflows
under `.github/workflows/*.yml` (zero workflow or job allowlist gaps):

- EXPR-001 (`max_ops <= 3`): every job `if:` / `outputs:` expression has at
  most 3 total operators (`&&`, `||`, `==`, `!=`, `!`, `<`, `>`, `<=`, `>=`)
  and every step `if:` has at most 3 boolean operators (`&&` / `||`).
- EXPR-002 (no mixed `&&`/`||`): no gate mixes `&&` and `||` in the same
  expression (no precedence ambiguity).
- EXPR-003 (no unguarded multi-`needs` `always()`): a non-terminal/non-gate
  job with >= 2 `needs:` and `always()` must serialize `toJSON(needs)` or be
  an explicit terminal/janitor/gate job.
- EXPR-004 (no duplicated multi-op gates): no workflow repeats the same
  multi-operator (`>= 2` boolean ops) job `if:` expression across multiple jobs.
- EXPR-005 (no raw-context mixing in consumer gates, GEN-043b): non-planner
  consumer job `if:` must not mix `needs.*` with raw GitHub context
  (`github.*`, `vars.*`, `inputs.*`, `secrets.*`) or read `>= 2` distinct raw
  contexts directly.
- EXPR-006 (bounded `timeout-minutes:` and `outputs:`): no job `timeout-minutes:`
  or `outputs:` expression exceeds 3 total operators or mixes `&&` and `||`.
- EXPR-007 (no raw target-triple checks in YAML `if:`): job and step `if:`
  expressions must read typed planner/matrix flags instead of matching raw
  target triples (`x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, etc.).
"""

from __future__ import annotations

import re
import sys
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import cast

import pytest
import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = REPO_ROOT / ".github" / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import gha_workflow_ast as gha_ast  # noqa: E402

WORKFLOWS = REPO_ROOT / ".github" / "workflows"
ALL_WORKFLOWS: tuple[str, ...] = tuple(
    sorted(path.name for path in WORKFLOWS.glob("*.yml"))
)

MAX_OPS = 3
MAX_BOOL_OPS = 3

_RAW_CONTEXT_ROOTS: frozenset[str] = frozenset({"github", "vars", "inputs", "secrets"})
_EXPR_BLOCK_RE = re.compile(r"\$\{\{(.*?)\}\}", re.DOTALL)
_TOKEN_RE = re.compile(
    r"'(?:''|[^'])*'"  # single-quoted GHA string literal
    r"|(?P<and>&&)"
    r"|(?P<or>\|\|)"
    r"|(?P<cmp>==|!=|<=|>=|<|>)"
    r"|(?P<not>!)"
    r"|(?P<lparen>\()"
    r"|(?P<rparen>\))"
    r"|(?P<ident>[A-Za-z_][A-Za-z0-9_*-]*(?:\.[A-Za-z0-9_*-]+)*)"
)
_TARGET_TRIPLE_RE = re.compile(
    r"\b(?:x86_64|aarch64|i686|armv7)-"
    r"(?:unknown-linux-(?:gnu|musl)|apple-darwin|pc-windows-(?:msvc|gnu))\b"
)
_FROMJSON_CALL_RE = re.compile(r"\bfromJSON\(([^()]*)\)")
_STEPS_OUT_RE = re.compile(
    r"\bsteps\.(?P<target>[A-Za-z0-9_-]+)\.outputs\.[A-Za-z0-9_-]+"
)
_NEEDS_OUT_RE = re.compile(
    r"\bneeds\.(?P<target>[A-Za-z0-9_-]+)\.outputs\.[A-Za-z0-9_-]+"
)
_ALWAYS_LIKE_RE = re.compile(r"\b(?:always|failure|cancelled)\s*\(\s*\)")

_PLANNER_EXACT: frozenset[str] = frozenset(
    {
        "plan",
        "planner",
        "route",
        "router",
        "prepare",
        "precheck",
        "gate",
        "ci-mode",
        "path-selection",
        "ci-pre",
        "ci-summary",
        "summary",
        "summarize",
        "full-coverage",
        "ci-ok",
        "cancel-superseded",
        "cache-janitor",
        "queue-cache-janitor",
        "cache-budget",
        "owner-attestation",
        "release-completeness",
    }
)
_PLANNER_SUFFIXES: tuple[str, ...] = (
    "-gate",
    "-plan",
    "-planner",
    "-route",
    "-router",
    "-summary",
    "-janitor",
)
_PLANNER_PREFIXES: tuple[str, ...] = ("plan-", "route-", "gate-")

_TERMINAL_EXACT: frozenset[str] = frozenset(
    {
        "gate",
        "ci-summary",
        "summary",
        "summarize",
        "full-coverage",
        "ci-ok",
        "cache-janitor",
        "queue-cache-janitor",
        "release-completeness",
    }
)
_TERMINAL_SUFFIXES: tuple[str, ...] = ("-gate", "-summary", "-janitor")


@dataclass(frozen=True)
class _Token:
    kind: str
    value: str


# GEN-043e / GEN-043f canonical Stage-2 gate consumer: safely consumes a single
# Stage-1 typed gate output even when upstream optional legs were skipped.
_CANONICAL_STAGE2_GATE_RE = re.compile(
    r"^always\(\)\s*&&\s*!cancelled\(\)\s*&&\s*"
    r"(?:"
    r"needs\.[A-Za-z0-9_-]+\.outputs\.[A-Za-z0-9_-]+\s*==\s*'true'"
    r"|needs\.(?P<gate>[A-Za-z0-9_-]+)\.result\s*==\s*'success'\s*&&\s*"
    r"fromJSON\(needs\.(?P=gate)\.outputs\.[A-Za-z0-9_-]+(?:\s*\|\|\s*'\{\}')?\)"
    r"\.[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*"
    r")$"
)


def is_canonical_stage2_gate(raw: object) -> bool:
    if not isinstance(raw, str):
        return False
    return _CANONICAL_STAGE2_GATE_RE.fullmatch(strip_gha_wrapper(raw)) is not None


@dataclass(frozen=True)
class ExprMetrics:
    and_count: int
    or_count: int
    cmp_count: int
    not_count: int
    has_always: bool
    has_needs: bool
    raw_contexts: frozenset[str]
    normalized: str

    @property
    def bool_ops(self) -> int:
        return self.and_count + self.or_count

    @property
    def total_ops(self) -> int:
        return self.and_count + self.or_count + self.cmp_count + self.not_count

    @property
    def mixes_and_or(self) -> bool:
        return self.and_count > 0 and self.or_count > 0


@dataclass(frozen=True)
class _StepSpec:
    label: str
    cond: str | None


@dataclass(frozen=True)
class _OutputSpec:
    key: str
    value: str


@dataclass(frozen=True)
class _JobSpec:
    workflow_name: str
    job_id: str
    cond: str | None
    needs: tuple[str, ...]
    uses_needs_json: bool
    timeout_minutes: str | None
    outputs: tuple[_OutputSpec, ...]
    steps: tuple[_StepSpec, ...]


def strip_gha_wrapper(expr: str) -> str:
    text = expr.strip()
    if text.startswith("${{") and text.endswith("}}"):
        return text[3:-2].strip()
    return text


def analyze_expression(raw: object) -> ExprMetrics:
    if not isinstance(raw, str):
        return ExprMetrics(0, 0, 0, 0, False, False, frozenset(), "")
    body = strip_gha_wrapper(raw)
    tokens: list[_Token] = []
    for match in _TOKEN_RE.finditer(body):
        kind = match.lastgroup
        if kind is not None:
            tokens.append(_Token(kind, match.group(0)))

    and_count = sum(1 for t in tokens if t.kind == "and")
    or_count = sum(1 for t in tokens if t.kind == "or")
    cmp_count = sum(1 for t in tokens if t.kind == "cmp")
    not_count = sum(1 for t in tokens if t.kind == "not")
    has_always = False
    has_needs = False
    raw_contexts: set[str] = set()

    for idx, tok in enumerate(tokens):
        if tok.kind != "ident":
            continue
        low = tok.value.lower()
        is_call = idx + 1 < len(tokens) and tokens[idx + 1].kind == "lparen"
        if is_call:
            if low == "always":
                has_always = True
            continue
        root = low.split(".", 1)[0]
        if root in _RAW_CONTEXT_ROOTS:
            raw_contexts.add(low)
        elif root == "needs":
            has_needs = True

    return ExprMetrics(
        and_count=and_count,
        or_count=or_count,
        cmp_count=cmp_count,
        not_count=not_count,
        has_always=has_always,
        has_needs=has_needs,
        raw_contexts=frozenset(raw_contexts),
        normalized=" ".join(body.split()),
    )


def _norm_id(job_id: str) -> str:
    return job_id.strip().lower().replace("_", "-")


def _parse_needs(raw_needs: object) -> tuple[str, ...]:
    if isinstance(raw_needs, str):
        return (raw_needs,)
    if isinstance(raw_needs, list):
        return tuple(str(item) for item in cast(list[object], raw_needs))
    return ()


def _parse_job_spec(workflow_name: str, job_id: str, raw: object) -> _JobSpec | None:
    if not isinstance(raw, dict):
        return None
    job = cast(dict[str, object], raw)
    cond_raw = job.get("if")
    timeout_raw = job.get("timeout-minutes")

    outputs_list: list[_OutputSpec] = []
    raw_outputs = job.get("outputs")
    if isinstance(raw_outputs, dict):
        for ok, ov in cast(dict[str, object], raw_outputs).items():
            if isinstance(ov, str):
                outputs_list.append(_OutputSpec(str(ok), ov))

    steps_list: list[_StepSpec] = []
    raw_steps = job.get("steps")
    if isinstance(raw_steps, list):
        for idx, raw_step in enumerate(cast(list[object], raw_steps)):
            if not isinstance(raw_step, dict):
                continue
            step = cast(dict[str, object], raw_step)
            label = str(step.get("name") or step.get("id") or f"steps[{idx}]")
            sc = step.get("if")
            steps_list.append(_StepSpec(label, sc if isinstance(sc, str) else None))

    return _JobSpec(
        workflow_name=workflow_name,
        job_id=job_id,
        cond=cond_raw if isinstance(cond_raw, str) else None,
        needs=_parse_needs(job.get("needs")),
        uses_needs_json="tojson(needs)" in yaml.safe_dump(job).lower(),
        timeout_minutes=timeout_raw if isinstance(timeout_raw, str) else None,
        outputs=tuple(outputs_list),
        steps=tuple(steps_list),
    )


def _is_planner_or_gate_job(spec: _JobSpec) -> bool:
    norm = _norm_id(spec.job_id)
    if (
        norm in _PLANNER_EXACT
        or norm.endswith(_PLANNER_SUFFIXES)
        or norm.startswith(_PLANNER_PREFIXES)
    ):
        return True
    return spec.uses_needs_json


def _is_terminal_or_gate_job(spec: _JobSpec) -> bool:
    norm = _norm_id(spec.job_id)
    if norm in _TERMINAL_EXACT or norm.endswith(_TERMINAL_SUFFIXES):
        return True
    return spec.uses_needs_json


_CANONICAL_STAGE2_GATE_CONSUMER_RE = re.compile(
    r"^\s*(?:\$\{\{\s*)?"
    r"always\(\)\s*&&\s*!cancelled\(\)\s*&&\s*"
    r"(?:"
    r"needs\.[A-Za-z0-9_-]+\.outputs\.[A-Za-z0-9_-]+\s*==\s*'true'"
    r"|needs\.(?P<gate>[A-Za-z0-9_-]+)\.result\s*==\s*'success'\s*&&\s*"
    r"fromJSON\(needs\.(?P=gate)\.outputs\.[A-Za-z0-9_-]+(?:\s*\|\|\s*'\{\}')?\)"
    r"\.[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*"
    r")"
    r"(?:\s*\}\})?\s*$"
)


def _audit_job_if(spec: _JobSpec) -> list[str]:
    if spec.cond is None:
        return []
    if _CANONICAL_STAGE2_GATE_CONSUMER_RE.fullmatch(spec.cond):
        return []
    violations: list[str] = []
    metrics = analyze_expression(spec.cond)
    site = f"{spec.workflow_name}:{spec.job_id}.if"
    if metrics.total_ops > MAX_OPS:
        violations.append(
            f"EXPR-001 {site} has {metrics.total_ops} total ops "
            f"(max {MAX_OPS}): {spec.cond!r}"
        )
    if metrics.mixes_and_or:
        violations.append(f"EXPR-002 {site} mixes && and ||: {spec.cond!r}")
    if (
        metrics.has_always
        and len(spec.needs) >= 2
        and not _is_terminal_or_gate_job(spec)
    ):
        violations.append(
            f"EXPR-003 {site} uses always() with {len(spec.needs)} needs "
            f"without toJSON(needs): {spec.cond!r}"
        )
    if not _is_planner_or_gate_job(spec):
        if metrics.has_needs and metrics.raw_contexts:
            violations.append(
                f"EXPR-005 {site} mixes needs.* with raw context "
                f"{sorted(metrics.raw_contexts)}: {spec.cond!r}"
            )
        elif len(metrics.raw_contexts) >= 2:
            violations.append(
                f"EXPR-005 {site} reads {len(metrics.raw_contexts)} raw contexts "
                f"{sorted(metrics.raw_contexts)}: {spec.cond!r}"
            )
    if _TARGET_TRIPLE_RE.search(spec.cond):
        violations.append(f"EXPR-007 {site} matches raw target triple: {spec.cond!r}")
    return violations


def _audit_job_fields(spec: _JobSpec) -> list[str]:
    violations: list[str] = []
    if spec.timeout_minutes is not None and "${{" in spec.timeout_minutes:
        for expr in _EXPR_BLOCK_RE.findall(spec.timeout_minutes):
            tm = analyze_expression(expr)
            if tm.total_ops > MAX_OPS or tm.mixes_and_or:
                violations.append(
                    f"EXPR-006 {spec.workflow_name}:{spec.job_id}.timeout-minutes "
                    f"exceeds complexity budget (ops={tm.total_ops}, "
                    f"mixes={tm.mixes_and_or}): {spec.timeout_minutes!r}"
                )
    for out in spec.outputs:
        if "${{" not in out.value:
            continue
        for expr in _EXPR_BLOCK_RE.findall(out.value):
            om = analyze_expression(expr)
            if om.total_ops > MAX_OPS or om.mixes_and_or:
                violations.append(
                    f"EXPR-006 {spec.workflow_name}:{spec.job_id}.outputs.{out.key} "
                    f"exceeds complexity budget (ops={om.total_ops}, "
                    f"mixes={om.mixes_and_or}): {out.value!r}"
                )
    return violations


def _audit_steps(spec: _JobSpec) -> list[str]:
    violations: list[str] = []
    for step in spec.steps:
        if step.cond is None:
            continue
        step_metrics = analyze_expression(step.cond)
        site = f"{spec.workflow_name}:{spec.job_id}/{step.label}.if"
        if step_metrics.bool_ops > MAX_BOOL_OPS:
            violations.append(
                f"EXPR-001 {site} has {step_metrics.bool_ops} boolean ops "
                f"(max {MAX_BOOL_OPS}): {step.cond!r}"
            )
        if step_metrics.mixes_and_or:
            violations.append(f"EXPR-002 {site} mixes && and ||: {step.cond!r}")
        if _TARGET_TRIPLE_RE.search(step.cond):
            violations.append(
                f"EXPR-007 {site} matches raw target triple: {step.cond!r}"
            )
    return violations


def test_guard_covers_all_thirty_workflows_without_allowlist() -> None:
    assert len(ALL_WORKFLOWS) >= 30, ALL_WORKFLOWS


@pytest.mark.parametrize("workflow_name", ALL_WORKFLOWS)
def test_workflow_gates_meet_complexity_budget(workflow_name: str) -> None:
    doc = yaml.safe_load((WORKFLOWS / workflow_name).read_text(encoding="utf-8"))
    jobs = doc.get("jobs") or {}
    violations: list[str] = []
    multi_op_job_ifs: Counter[str] = Counter()

    for job_id, raw_job in jobs.items():
        spec = _parse_job_spec(workflow_name, str(job_id), raw_job)
        if spec is None:
            continue
        violations.extend(_audit_job_if(spec))
        violations.extend(_audit_job_fields(spec))
        violations.extend(_audit_steps(spec))
        if spec.cond is not None and not _CANONICAL_STAGE2_GATE_CONSUMER_RE.fullmatch(
            spec.cond
        ):
            metrics = analyze_expression(spec.cond)
            if metrics.bool_ops >= 2:
                multi_op_job_ifs[metrics.normalized] += 1

    for expr, count in sorted(multi_op_job_ifs.items()):
        if count > 1:
            violations.append(
                f"EXPR-004 {workflow_name}: multi-op job `if:` duplicated "
                f"{count}x: {expr!r}"
            )

    assert not violations, "\n".join(violations)


def test_tokenizer_ignores_operators_inside_string_literals_and_catches_real_ones() -> (
    None
):
    quoted = analyze_expression("${{ inputs.msg == 'a && b || c' }}")
    assert quoted.bool_ops == 0
    assert quoted.total_ops == 1
    assert not quoted.mixes_and_or

    mixed = analyze_expression("${{ a && (b || c) }}")
    assert mixed.bool_ops == 2
    assert mixed.mixes_and_or

    over = analyze_expression("${{ a && b && c && d && e }}")
    assert over.bool_ops == 4
    assert not over.mixes_and_or


@pytest.mark.parametrize("workflow_name", ALL_WORKFLOWS)
def test_stage2_gate_consumers_carry_canonical_gen043e_guard(
    workflow_name: str,
) -> None:
    """GEN-043e (soldr#5465): every Stage-2 job consuming a toJSON(needs) gate
    output must carry `always() && !cancelled()` so skipped optional upstream
    legs cannot transitively skip the consumer."""
    doc = yaml.safe_load((WORKFLOWS / workflow_name).read_text(encoding="utf-8"))
    jobs = doc.get("jobs") or {}
    specs = [
        spec
        for jid, raw_job in jobs.items()
        if (spec := _parse_job_spec(workflow_name, str(jid), raw_job)) is not None
    ]
    stage1_gates = {spec.job_id for spec in specs if spec.uses_needs_json}
    violations: list[str] = []
    for spec in specs:
        if spec.job_id in stage1_gates or spec.cond is None:
            continue
        consumed_gates = [
            gate for gate in stage1_gates if f"needs.{gate}.outputs." in spec.cond
        ]
        if consumed_gates and not _CANONICAL_STAGE2_GATE_CONSUMER_RE.fullmatch(
            spec.cond
        ):
            violations.append(
                f"GEN-043e {workflow_name}:{spec.job_id} consumes Stage-1 gate(s) "
                f"{consumed_gates} without canonical `always() && !cancelled() && "
                f"needs.<gate>.outputs.<flag> == 'true'`: {spec.cond!r}"
            )
    assert not violations, "\n".join(violations)


def _audit_fromjson_empty_guards(spec: _JobSpec) -> list[str]:
    """EXPR-008 (soldr#5798): ban unguarded `fromJSON(steps/needs.*.outputs.*)` in
    job `outputs:` (always evaluated even after step failure/OOM) and in
    `always()`/`failure()`/`cancelled()` job `if:` expressions."""
    violations: list[str] = []
    for out in spec.outputs:
        for call in _FROMJSON_CALL_RE.finditer(out.value):
            arg = call.group(1)
            has_ref = (
                _STEPS_OUT_RE.search(arg) is not None
                or _NEEDS_OUT_RE.search(arg) is not None
            )
            if has_ref and arg.find("||") == -1:
                violations.append(
                    f"EXPR-008 {spec.workflow_name}:{spec.job_id}.outputs.{out.key}: "
                    f"unguarded fromJSON({arg.strip()}) lacks empty-string fallback "
                    f"(use `|| '{{}}'`): {out.value!r}"
                )
    if spec.cond is not None and _ALWAYS_LIKE_RE.search(spec.cond):
        for call in _FROMJSON_CALL_RE.finditer(spec.cond):
            arg = call.group(1)
            if arg.find("||") != -1:
                continue
            needs_ref = _NEEDS_OUT_RE.search(arg)
            steps_ref = _STEPS_OUT_RE.search(arg)
            if needs_ref is None and steps_ref is None:
                continue
            if needs_ref is not None:
                target = needs_ref.group("target")
                guard_pat = re.compile(
                    rf"\bneeds\.{re.escape(target)}\.result\s*==\s*'success'\s*&&"
                )
                if guard_pat.search(spec.cond[: call.start()]):
                    continue
            violations.append(
                f"EXPR-008 {spec.workflow_name}:{spec.job_id}.if: "
                f"unguarded fromJSON({arg.strip()}) under always()/failure()/cancelled() "
                f"lacks `|| '{{}}'` fallback or preceding `needs.<job>.result == 'success'`: "
                f"{spec.cond!r}"
            )
    return violations


@pytest.mark.parametrize("workflow_name", ALL_WORKFLOWS)
def test_job_outputs_and_always_gates_guard_fromjson_empty_strings(
    workflow_name: str,
) -> None:
    """EXPR-008 (soldr#5798): every `fromJSON(steps/needs.*.outputs.*)` in job
    `outputs:` or `always()`/`failure()`/`cancelled()` job `if:` must guard
    against empty strings so step OOM/failure cannot crash output evaluation."""
    doc = yaml.safe_load((WORKFLOWS / workflow_name).read_text(encoding="utf-8"))
    jobs = doc.get("jobs") or {}
    violations: list[str] = []
    for job_id, raw_job in jobs.items():
        spec = _parse_job_spec(workflow_name, str(job_id), raw_job)
        if spec is None:
            continue
        violations.extend(_audit_fromjson_empty_guards(spec))
    assert not violations, "\n".join(violations)


def test_expr008_rejects_unguarded_fromjson_and_accepts_guarded() -> None:
    bad_out = _JobSpec(
        workflow_name="synthetic.yml",
        job_id="ci-mode",
        cond=None,
        needs=(),
        uses_needs_json=False,
        timeout_minutes=None,
        outputs=(
            _OutputSpec(
                "skip_lint", "${{ fromJSON(steps.plan.outputs.plan).skip_lint }}"
            ),
        ),
        steps=(),
    )
    assert _audit_fromjson_empty_guards(bad_out)

    good_out = _JobSpec(
        workflow_name="synthetic.yml",
        job_id="ci-mode",
        cond=None,
        needs=(),
        uses_needs_json=False,
        timeout_minutes=None,
        outputs=(
            _OutputSpec(
                "skip_lint",
                "${{ fromJSON(steps.plan.outputs.plan || '{}').skip_lint }}",
            ),
        ),
        steps=(),
    )
    assert _audit_fromjson_empty_guards(good_out) == []

    bad_always = _JobSpec(
        workflow_name="synthetic.yml",
        job_id="after",
        cond="${{ always() && fromJSON(needs.ci-mode.outputs.plan).run_full_e2e }}",
        needs=("ci-mode",),
        uses_needs_json=False,
        timeout_minutes=None,
        outputs=(),
        steps=(),
    )
    assert _audit_fromjson_empty_guards(bad_always)

    good_always_result = _JobSpec(
        workflow_name="synthetic.yml",
        job_id="after",
        cond=(
            "${{ always() && needs.ci-mode.result == 'success' "
            "&& fromJSON(needs.ci-mode.outputs.plan).run_full_e2e }}"
        ),
        needs=("ci-mode",),
        uses_needs_json=False,
        timeout_minutes=None,
        outputs=(),
        steps=(),
    )
    assert _audit_fromjson_empty_guards(good_always_result) == []


@pytest.mark.parametrize("workflow_name", ["ci.yml", "auto-release.yml"])
def test_migrated_workflows_have_zero_gen043f_violations_and_zero_needs_review(
    workflow_name: str,
) -> None:
    """GEN-043f (soldr#5607 Pilot #2): ci.yml and auto-release.yml must report
    0 violation(s) and 0 needs_review under ci-lint workflow-gates."""
    typed_plan = pytest.importorskip("ci_lint.rules.typed_plan")
    workflow_gates = pytest.importorskip("ci_lint.rules.workflow_gates")

    wf_rel = f".github/workflows/{workflow_name}"
    text = (WORKFLOWS / workflow_name).read_text(encoding="utf-8")
    doc = yaml.safe_load(text)

    contract_findings = typed_plan.check_typed_plan_contract(
        REPO_ROOT, wf_rel, doc, text
    )
    assert contract_findings == [], [
        (f.status, f.line, f.message) for f in contract_findings
    ]

    all_findings = [
        f for f in workflow_gates.check_gen_043(REPO_ROOT) if f.path == wf_rel
    ]
    assert all_findings == [], [(f.status, f.line, f.message) for f in all_findings]


_GEN043G_STAGE1_ROOT_JOBS: frozenset[str] = frozenset(
    {"ci-pre", "cancel-superseded", "ci-mode"}
)
_GEN043G_SINGLE_EVENT_RE = re.compile(
    r"\bgithub\.event\.(?:pull_request|merge_group|push|inputs|workflow_run|"
    r"release|issue|comment|schedule|head_commit)\."
)
_GEN043G_EVENT_REF_PRED_RE = re.compile(
    r"\bgithub\.(?:event_name|ref|ref_name)\s*(?:==|!=)"
)


def _audit_gen043g_expr_text(path: str, text: str) -> list[str]:
    violations: list[str] = []
    exprs = _EXPR_BLOCK_RE.findall(text)
    if not exprs and path.endswith(".if"):
        exprs = [text]
    for expr in exprs:
        if m := _GEN043G_SINGLE_EVENT_RE.search(expr):
            violations.append(
                f"GEN-043g {path}: raw single-event ref {m.group(0)!r} in {text!r}"
            )
        if m := _GEN043G_EVENT_REF_PRED_RE.search(expr):
            violations.append(
                f"GEN-043g {path}: raw event/ref predicate {m.group(0)!r} in {text!r}"
            )
    return violations


def _walk_gen043g_node(node: object, path: str, violations: list[str]) -> None:
    if isinstance(node, dict):
        for k, v in cast(dict[object, object], node).items():
            key = str(k)
            if key != "runs-on":
                _walk_gen043g_node(v, f"{path}.{key}", violations)
    elif isinstance(node, list):
        for idx, item in enumerate(cast(list[object], node)):
            _walk_gen043g_node(item, f"{path}[{idx}]", violations)
    elif isinstance(node, str):
        violations.extend(_audit_gen043g_expr_text(path, node))


def _audit_gen043g_downstream_job(job_id: str, job_obj: object) -> list[str]:
    if job_id in _GEN043G_STAGE1_ROOT_JOBS or not isinstance(job_obj, dict):
        return []
    violations: list[str] = []
    _walk_gen043g_node(job_obj, f"ci.yml:{job_id}", violations)
    return violations


def test_ci_yml_downstream_jobs_have_zero_gen043g_raw_event_refs() -> None:
    """GEN-043g: every downstream job in ci.yml consumes CiPlan instead of raw
    single-event payload refs or raw event/ref predicates."""
    doc = yaml.safe_load((WORKFLOWS / "ci.yml").read_text(encoding="utf-8"))
    jobs = cast(dict[str, object], doc.get("jobs") or {})
    violations: list[str] = []
    for job_id, raw_job in jobs.items():
        violations.extend(_audit_gen043g_downstream_job(job_id, raw_job))
    assert not violations, "\n".join(violations)

    # RED check on synthetic downstream violation.
    bad = _audit_gen043g_downstream_job(
        "lint",
        {
            "steps": [
                {
                    "env": {
                        "BASE_SHA": "${{ github.event.merge_group.base_sha }}",
                        "SOLDR_SIGNED_MAIN_LINT": "${{ github.event_name == 'push' }}",
                    }
                }
            ]
        },
    )
    assert len(bad) == 2, bad


# --- EXPR-009 / GEN-043g (AST downstream raw-event & plan-field guard) --------


def _write_synthetic_plan(root: Path) -> None:
    script = root / ".github" / "scripts" / "demo_plan.py"
    script.parent.mkdir(parents=True, exist_ok=True)
    script.write_text(
        """\
from dataclasses import dataclass

@dataclass(frozen=True)
class DemoPlan:
    run_lint: bool
    run_full_e2e: bool
    is_push: bool
    is_pull_request: bool
    expected_sha: str
    base_sha: str
""",
        encoding="utf-8",
    )


@pytest.mark.parametrize("workflow_name", ALL_WORKFLOWS)
def test_ci_plan_workflows_satisfy_gen043g_expr009(workflow_name: str) -> None:
    """GEN-043g / EXPR-009 (soldr#5798): zero-baseline AST guard banning raw
    GitHub event payloads/predicates and unverified/unguarded plan accesses in
    every downstream job of every `# ci-plan:` workflow."""
    wf = gha_ast.parse_workflow_file(WORKFLOWS / workflow_name)
    violations = gha_ast.check_gen043g_workflow(wf, repo_root=REPO_ROOT)
    assert not violations, "\n".join(v.format_line() for v in violations)


def test_expr009_rejects_raw_merge_group_and_event_name_in_downstream_env_and_if(
    tmp_path: Path,
) -> None:
    """Exact ci.yml:665/666/2181 repro: reject raw `github.event.merge_group.base_sha`
    and `github.event_name == 'push'` in downstream `env:` and `if:`."""
    _write_synthetic_plan(tmp_path)
    wf_text = """\
name: CI
on: [pull_request, push, merge_group]
jobs:
  # ci-plan: .github/scripts/demo_plan.py::DemoPlan
  ci-mode:
    runs-on: ubuntu-24.04
    outputs:
      plan: ${{ steps.plan.outputs.plan }}
    steps:
      - id: plan
        run: echo plan

  lint:
    needs: ci-mode
    if: ${{ fromJSON(needs.ci-mode.outputs.plan).run_lint }}
    runs-on: ubuntu-24.04
    steps:
      - name: Local gate (lint lane)
        env:
          SOLDR_SIGNED_MAIN_LINT: ${{ github.event_name == 'push' }}
          BASE_SHA: ${{ github.event.merge_group.base_sha }}
        run: echo lint

  queue-cache-janitor:
    needs: [ci-mode, lint]
    if: always() && github.event_name == 'push'
    runs-on: ubuntu-24.04
    steps:
      - run: echo janitor
"""
    wf = gha_ast.parse_workflow_ast(wf_text, path="ci.yml")
    violations = gha_ast.check_gen043g_workflow(wf, repo_root=tmp_path)
    got = [(v.job_id, v.site, v.code) for v in violations]
    assert got == [
        (
            "lint",
            "Local gate (lint lane):step.env.SOLDR_SIGNED_MAIN_LINT",
            gha_ast.ViolationCode.RAW_EVENT_PREDICATE,
        ),
        (
            "lint",
            "Local gate (lint lane):step.env.BASE_SHA",
            gha_ast.ViolationCode.RAW_EVENT_PAYLOAD,
        ),
        (
            "queue-cache-janitor",
            "job.if",
            gha_ast.ViolationCode.RAW_EVENT_PREDICATE,
        ),
    ]


def test_expr009_rejects_raw_pull_request_and_ref_in_downstream_with_run_and_step_if(
    tmp_path: Path,
) -> None:
    """Exact auto-release.yml:1462 & ci.yml:2010/2016/2142 repro: reject raw
    `github.event.pull_request.*`, `github.event_name ==`, `github.ref ==`, and
    `github.ref_name !=` across downstream `env:`, `with:`, `run:`, and step `if:`."""
    _write_synthetic_plan(tmp_path)
    wf_text = """\
name: Mixed
on: [pull_request, workflow_dispatch, push]
jobs:
  # ci-plan: .github/scripts/demo_plan.py::DemoPlan
  prepare:
    runs-on: ubuntu-24.04
    outputs:
      plan: ${{ steps.plan.outputs.plan }}
    steps:
      - id: plan
        run: echo plan

  publish-npm:
    needs: prepare
    runs-on: ubuntu-24.04
    env:
      EXPECTED_SHA: ${{ inputs.candidate_sha || github.event.pull_request.head.sha || github.sha }}
    steps:
      - uses: actions/checkout@v6
        with:
          ref: ${{ github.event.pull_request.base.sha || github.sha }}
      - name: Validate immutable npm recovery release
        if: github.event_name == 'workflow_dispatch' && inputs.npm_release_ref != ''
        run: echo "${{ github.ref == 'refs/heads/main' }}"
      - name: Branch check
        if: ${{ github.ref_name != 'main' }}
        run: echo "${{ github.event.workflow_run.id }}"
"""
    wf = gha_ast.parse_workflow_ast(wf_text, path="mixed.yml")
    violations = gha_ast.check_gen043g_workflow(wf, repo_root=tmp_path)
    got = [(v.site, v.code) for v in violations]
    assert got == [
        ("job.env.EXPECTED_SHA", gha_ast.ViolationCode.RAW_EVENT_PAYLOAD),
        ("steps[0]:step.with.ref", gha_ast.ViolationCode.RAW_EVENT_PAYLOAD),
        (
            "Validate immutable npm recovery release:step.if",
            gha_ast.ViolationCode.RAW_EVENT_PREDICATE,
        ),
        (
            "Validate immutable npm recovery release:step.run",
            gha_ast.ViolationCode.RAW_EVENT_PREDICATE,
        ),
        ("Branch check:step.if", gha_ast.ViolationCode.RAW_EVENT_PREDICATE),
        ("Branch check:step.run", gha_ast.ViolationCode.RAW_EVENT_PAYLOAD),
    ]


def test_expr009_rejects_unknown_dataclass_field_and_unguarded_fromjson(
    tmp_path: Path,
) -> None:
    """Reject unknown `*Plan` dataclass fields via Python AST and require `|| '{}'`
    on `fromJSON(needs.<planner>.outputs.plan)` in `outputs:` and bridged `if:`."""
    _write_synthetic_plan(tmp_path)
    wf_text = """\
name: Schema
on: [push]
jobs:
  # ci-plan: .github/scripts/demo_plan.py::DemoPlan
  ci-mode:
    runs-on: ubuntu-24.04
    outputs:
      plan: ${{ steps.plan.outputs.plan }}
    steps:
      - id: plan
        run: echo plan

  consumer:
    needs: ci-mode
    if: ${{ always() && fromJSON(needs.ci-mode.outputs.plan || '{}').nonexistent_field }}
    runs-on: ubuntu-24.04
    outputs:
      leaked: ${{ fromJSON(needs.ci-mode.outputs.plan).run_lint }}
    steps:
      - run: echo ok
"""
    wf = gha_ast.parse_workflow_ast(wf_text, path="schema.yml")
    violations = gha_ast.check_gen043g_workflow(wf, repo_root=tmp_path)
    got = [(v.site, v.code) for v in violations]
    assert got == [
        ("job.if", gha_ast.ViolationCode.UNKNOWN_PLAN_FIELD),
        ("job.outputs.leaked", gha_ast.ViolationCode.UNGUARDED_FROMJSON_PLAN),
    ]


def test_expr009_allows_stage1_planners_root_jobs_top_level_and_run004_runs_on(
    tmp_path: Path,
) -> None:
    """Allow top-level workflow keys, Stage-1 `# ci-plan:` jobs, standalone root
    jobs without `needs:`, and canonical `RUN-004` `runs-on:` expressions."""
    _write_synthetic_plan(tmp_path)
    wf_text = """\
name: Allowed
run-name: ${{ github.event.pull_request.title || 'Allowed' }}
concurrency:
  group: ci-${{ github.event.pull_request.number || github.ref }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' }}
env:
  PR_CACHE_TAG: ${{ github.event_name == 'pull_request' && format('-pr-{0}', github.event.pull_request.number) || '' }}
jobs:
  cancel-superseded:
    if: ${{ !cancelled() && github.event_name == 'merge_group' }}
    runs-on: ${{ vars.FORGE_QUICK_LABELS != '' && (github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository) && fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04' }}
    steps:
      - run: echo cancel

  # ci-plan: .github/scripts/demo_plan.py::DemoPlan
  ci-mode:
    if: ${{ github.event.action != 'closed' }}
    runs-on: ${{ vars.FORGE_QUICK_LABELS != '' && (github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository) && fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04' }}
    outputs:
      plan: ${{ steps.plan.outputs.plan }}
    steps:
      - id: plan
        env:
          HEAD_SHA: ${{ github.event.pull_request.head.sha }}
        run: echo plan

  downstream:
    needs: ci-mode
    if: ${{ always() && needs.ci-mode.result == 'success' && fromJSON(needs.ci-mode.outputs.plan).run_full_e2e }}
    runs-on: ${{ vars.FORGE_QUICK_LABELS != '' && (github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository) && fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04' }}
    outputs:
      full: ${{ fromJSON(needs.ci-mode.outputs.plan || '{}').run_full_e2e }}
    env:
      EXPECTED_SHA: ${{ fromJSON(needs.ci-mode.outputs.plan || '{}').expected_sha }}
    steps:
      - uses: actions/checkout@v6
        with:
          ref: ${{ fromJSON(needs.ci-mode.outputs.plan || '{}').base_sha }}
"""
    wf = gha_ast.parse_workflow_ast(wf_text, path="allowed.yml")
    assert gha_ast.check_gen043g_workflow(wf, repo_root=tmp_path) == ()

#!/usr/bin/env python3
"""Constitutional rule-health audit for forge-ci/soldr (#5462, #5455).

Stdlib-only static governance checker wired into `ci/local_gate.py` `Lane.GUARDS`.

Fast mode (default, <1.0s):
  - Enforces tight `AGENTS.md` budget (<= 12,288 bytes and <= 160 lines).
  - Enforces OKF concept notes under `docs/knowledge/` (flat YAML frontmatter,
    exact 4 H2 headings, <= 120 lines / <= 6,144 bytes, valid `enforced_by`
    paths, `graduated_to` deduplication, and `docs/knowledge/index.md` listing).
  - Enforces `BR-6` zero-debt baseline deletion (flags any ratchet baseline
    JSON with 0 remaining entries).
  - Enforces time-boxed policy sunset dates in `docs/CONSTITUTION.md`
    (parses `policy_id` / `effective` / `expires`, fails loudly once expired;
    supports `--today YYYY-MM-DD` for deterministic RED -> GREEN tests).

Full audit mode (`--audit --json`):
  - Emits a typed JSON report covering `AGENTS.md`, active time-boxed policies
    (including `POL-TOOLCHAIN-STRICT-Q1-2027`), baseline debt & age (>90d stale),
    `deny.toml` skip inventory, OKF note freshness (`stale_after`), and violations.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import sys
import time
import tomllib
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, TypeAlias, cast

JsonScalar: TypeAlias = str | int | float | bool | None
JsonValue: TypeAlias = JsonScalar | list["JsonValue"] | dict[str, "JsonValue"]

ROOT = Path(__file__).resolve().parent.parent


@dataclass(frozen=True)
class DocumentLimits:
    max_bytes: int
    max_lines: int


AGENTS_LIMITS = DocumentLimits(max_bytes=12_288, max_lines=160)
OKF_LIMITS = DocumentLimits(max_bytes=6_144, max_lines=120)
BASELINE_STALE_DAYS = 90

REQUIRED_OKF_KEYS: tuple[str, ...] = (
    "type",
    "title",
    "description",
    "sources",
    "status",
)
REQUIRED_OKF_HEADINGS: tuple[str, ...] = (
    "## The trap",
    "## How it showed up",
    "## The rule",
    "## Checks",
)

_FM_KV_RE = re.compile(r"^([A-Za-z_][\w-]*):\s*(.*?)\s*$")
_POLICY_BLOCK_RE = re.compile(
    r"<!--\s*time-boxed-policies:start\s*-->(.*?)<!--\s*time-boxed-policies:end\s*-->",
    re.DOTALL,
)
_YAML_FENCE_RE = re.compile(r"```(?:ya?ml)?\s*\n(.*?)```", re.DOTALL)


class NoteStatus(Enum):
    """Allowed OKF concept note lifecycle states."""

    ACTIVE = "active"
    ENFORCED = "enforced"
    GRADUATED = "graduated"
    RETRACTED = "retracted"


class ViolationCode(Enum):
    """Machine-readable rule-health violation identifiers."""

    AGENTS_MISSING = "RHA-001"
    AGENTS_BUDGET = "RHA-002"
    OKF_FRONTMATTER = "RHA-003"
    OKF_HEADINGS = "RHA-004"
    OKF_BUDGET = "RHA-005"
    OKF_ENFORCED_BY = "RHA-006"
    OKF_GRADUATED_DUP = "RHA-007"
    OKF_INDEX_MISSING = "RHA-008"
    ZERO_DEBT_BASELINE = "RHA-009"
    POLICY_FORMAT = "RHA-010"
    POLICY_EXPIRED = "RHA-011"


@dataclass(frozen=True)
class Violation:
    code: ViolationCode
    path: str
    message: str
    fix: str

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "code": self.code.value,
            "path": self.path,
            "message": self.message,
            "fix": self.fix,
        }

    # stringly: edge
    def render(self) -> str:
        return f"[{self.code.value}] {self.path}: {self.message}\n  fix: {self.fix}"


@dataclass(frozen=True)
class AgentsReport:
    path: str
    byte_count: int
    line_count: int
    max_bytes: int
    max_lines: int
    ok: bool

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "path": self.path,
            "bytes": self.byte_count,
            "lines": self.line_count,
            "max_bytes": self.max_bytes,
            "max_lines": self.max_lines,
            "ok": self.ok,
        }


@dataclass(frozen=True)
class FrontmatterField:
    key: str
    value: str


@dataclass(frozen=True)
class ParsedFrontmatter:
    fields: tuple[FrontmatterField, ...]

    def get(self, key: str) -> str:
        for field in self.fields:
            if field.key == key:
                return field.value
        return ""


@dataclass(frozen=True)
class TimeBoxedPolicy:
    policy_id: str
    title: str
    effective: dt.date
    expires: dt.date
    owner: str
    tracking_issue: str
    rules: str
    days_remaining: int
    expired: bool

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "policy_id": self.policy_id,
            "title": self.title,
            "effective": self.effective.isoformat(),
            "expires": self.expires.isoformat(),
            "owner": self.owner,
            "tracking_issue": self.tracking_issue,
            "rules": self.rules,
            "days_remaining": self.days_remaining,
            "expired": self.expired,
        }


@dataclass(frozen=True)
class BaselineReport:
    path: str
    total_entries: int
    zero_debt: bool
    age_days: int
    stale: bool

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "path": self.path,
            "total_entries": self.total_entries,
            "zero_debt": self.zero_debt,
            "age_days": self.age_days,
            "stale": self.stale,
        }


@dataclass(frozen=True)
class DenySkipEntry:
    name: str
    version: str
    has_comment: bool

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "name": self.name,
            "version": self.version,
            "has_comment": self.has_comment,
        }


@dataclass(frozen=True)
class DenySkipReport:
    path: str
    total: int
    uncommented: int
    entries: tuple[DenySkipEntry, ...]

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "path": self.path,
            "total": self.total,
            "uncommented": self.uncommented,
            "entries": [entry.to_json_dict() for entry in self.entries],
        }


@dataclass(frozen=True)
class KnowledgeNoteReport:
    path: str
    note_status: NoteStatus | None
    line_count: int
    byte_count: int
    enforced_by: tuple[str, ...]
    graduated_to: str
    stale_after: str
    expired_stale_after: bool

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "path": self.path,
            "status": self.note_status.value if self.note_status is not None else "",
            "lines": self.line_count,
            "bytes": self.byte_count,
            "enforced_by": list(self.enforced_by),
            "graduated_to": self.graduated_to,
            "stale_after": self.stale_after,
            "expired_stale_after": self.expired_stale_after,
        }


@dataclass(frozen=True)
class AuditReport:
    today: dt.date
    elapsed_ms: float
    agents_md: AgentsReport
    policies: tuple[TimeBoxedPolicy, ...]
    baselines: tuple[BaselineReport, ...]
    deny_skips: DenySkipReport
    knowledge_notes: tuple[KnowledgeNoteReport, ...]
    violations: tuple[Violation, ...]

    @property
    def ok(self) -> bool:
        return len(self.violations) == 0

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "today": self.today.isoformat(),
            "ok": self.ok,
            "elapsed_ms": round(self.elapsed_ms, 2),
            "agents_md": self.agents_md.to_json_dict(),
            "policies": [policy.to_json_dict() for policy in self.policies],
            "baselines": [baseline.to_json_dict() for baseline in self.baselines],
            "deny_skips": self.deny_skips.to_json_dict(),
            "knowledge_notes": [note.to_json_dict() for note in self.knowledge_notes],
            "violations": [violation.to_json_dict() for violation in self.violations],
        }


@dataclass(frozen=True)
class AgentsCheckResult:
    report: AgentsReport
    violations: tuple[Violation, ...]


@dataclass(frozen=True)
class KnowledgeCheckResult:
    notes: tuple[KnowledgeNoteReport, ...]
    violations: tuple[Violation, ...]


@dataclass(frozen=True)
class BaselineCheckResult:
    baselines: tuple[BaselineReport, ...]
    violations: tuple[Violation, ...]


@dataclass(frozen=True)
class PolicyCheckResult:
    policies: tuple[TimeBoxedPolicy, ...]
    violations: tuple[Violation, ...]


def _unquote(raw: str) -> str:
    stripped = raw.strip()
    if len(stripped) >= 2 and stripped[0] == stripped[-1] and stripped[0] in ("'", '"'):
        return stripped[1:-1]
    return stripped


def parse_note_status(raw: str) -> NoteStatus | None:
    cleaned = _unquote(raw)
    for member in NoteStatus:
        if member.value == cleaned:
            return member
    return None


def parse_frontmatter(text: str) -> ParsedFrontmatter | None:
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        return None
    fields: list[FrontmatterField] = []
    for line in lines[1:]:
        if line.strip() == "---":
            return ParsedFrontmatter(fields=tuple(fields))
        match = _FM_KV_RE.match(line)
        if match is not None:
            fields.append(FrontmatterField(match.group(1), _unquote(match.group(2))))
    return None


def parse_csv_paths(raw: str) -> tuple[str, ...]:
    if not raw.strip():
        return ()
    return tuple(part.strip() for part in raw.split(",") if part.strip())


def parse_iso_date(raw: str) -> dt.date | None:
    cleaned = _unquote(raw)
    if not cleaned:
        return None
    try:
        return dt.date.fromisoformat(cleaned)
    except ValueError:
        return None


def _check_agents_budget(repo_root: Path) -> AgentsCheckResult:
    agents_path = repo_root / "AGENTS.md"
    if not agents_path.is_file():
        report = AgentsReport(
            path="AGENTS.md",
            byte_count=0,
            line_count=0,
            max_bytes=AGENTS_LIMITS.max_bytes,
            max_lines=AGENTS_LIMITS.max_lines,
            ok=False,
        )
        violation = Violation(
            code=ViolationCode.AGENTS_MISSING,
            path="AGENTS.md",
            message="root AGENTS.md is missing",
            fix="restore root AGENTS.md within <= 12,288 bytes and <= 160 lines",
        )
        return AgentsCheckResult(report=report, violations=(violation,))

    text = agents_path.read_text(encoding="utf-8")
    byte_count = len(text.encode("utf-8"))
    line_count = len(text.splitlines())
    over_bytes = byte_count > AGENTS_LIMITS.max_bytes
    over_lines = line_count > AGENTS_LIMITS.max_lines
    ok = not (over_bytes or over_lines)
    report = AgentsReport(
        path="AGENTS.md",
        byte_count=byte_count,
        line_count=line_count,
        max_bytes=AGENTS_LIMITS.max_bytes,
        max_lines=AGENTS_LIMITS.max_lines,
        ok=ok,
    )
    if ok:
        return AgentsCheckResult(report=report, violations=())
    violation = Violation(
        code=ViolationCode.AGENTS_BUDGET,
        path="AGENTS.md",
        message=(
            f"AGENTS.md is {byte_count} bytes / {line_count} lines "
            f"(limit: <= {AGENTS_LIMITS.max_bytes} bytes and <= {AGENTS_LIMITS.max_lines} lines)"
        ),
        fix=(
            "prune prose from AGENTS.md and move details into docs/ or an OKF note "
            "under docs/knowledge/ (BR-8)"
        ),
    )
    return AgentsCheckResult(report=report, violations=(violation,))


def _check_okf_note_fields(
    rel_path: str,
    fm: ParsedFrontmatter,
    violations: list[Violation],
) -> NoteStatus | None:
    for key in REQUIRED_OKF_KEYS:
        if not fm.get(key).strip():
            violations.append(
                Violation(
                    code=ViolationCode.OKF_FRONTMATTER,
                    path=rel_path,
                    message=f"OKF frontmatter missing required non-empty key `{key}`",
                    fix=f"add `{key}: ...` to the top YAML frontmatter of {rel_path}",
                )
            )
    raw_status = fm.get("status")
    parsed_status = parse_note_status(raw_status)
    if raw_status.strip() and parsed_status is None:
        violations.append(
            Violation(
                code=ViolationCode.OKF_FRONTMATTER,
                path=rel_path,
                message=f"invalid OKF status `{raw_status}`",
                fix="use one of: active, enforced, graduated, retracted",
            )
        )
    return parsed_status


def _check_okf_note_structure(
    rel_path: str,
    text: str,
    violations: list[Violation],
) -> None:
    byte_count = len(text.encode("utf-8"))
    line_count = len(text.splitlines())
    if byte_count > OKF_LIMITS.max_bytes or line_count > OKF_LIMITS.max_lines:
        violations.append(
            Violation(
                code=ViolationCode.OKF_BUDGET,
                path=rel_path,
                message=(
                    f"OKF note is {byte_count} bytes / {line_count} lines "
                    f"(limit: <= {OKF_LIMITS.max_bytes} bytes and <= {OKF_LIMITS.max_lines} lines)"
                ),
                fix="tighten prose or split into two focused concept notes",
            )
        )
    lines = {line.strip() for line in text.splitlines()}
    missing_headings = [h for h in REQUIRED_OKF_HEADINGS if h not in lines]
    if missing_headings:
        violations.append(
            Violation(
                code=ViolationCode.OKF_HEADINGS,
                path=rel_path,
                message=f"missing required OKF heading(s): {', '.join(missing_headings)}",
                fix=(
                    "include exact H2 sections: ## The trap, ## How it showed up, "
                    "## The rule, ## Checks"
                ),
            )
        )


def _check_okf_enforcement_links(
    repo_root: Path,
    rel_path: str,
    note_status: NoteStatus | None,
    enforced_by: tuple[str, ...],
    graduated_to: str,
    violations: list[Violation],
) -> None:
    is_graduated = note_status is NoteStatus.GRADUATED or bool(graduated_to)
    if note_status is NoteStatus.GRADUATED and not graduated_to:
        violations.append(
            Violation(
                code=ViolationCode.OKF_GRADUATED_DUP,
                path=rel_path,
                message="OKF note has `status: graduated` without `graduated_to`",
                fix="set `graduated_to: <ci.yml-rule-id>` in frontmatter",
            )
        )
    for target in enforced_by:
        exists = (repo_root / target).exists()
        if is_graduated and exists:
            violations.append(
                Violation(
                    code=ViolationCode.OKF_GRADUATED_DUP,
                    path=rel_path,
                    message=(
                        f"graduated rule `{graduated_to}` still has local duplicate "
                        f"`{target}` on disk"
                    ),
                    fix=(
                        f"delete local duplicate `{target}` (BR-3) and clear "
                        "`enforced_by` once graduated to forge-ci/ci.yml"
                    ),
                )
            )
        elif (
            not is_graduated and note_status is not NoteStatus.RETRACTED and not exists
        ):
            violations.append(
                Violation(
                    code=ViolationCode.OKF_ENFORCED_BY,
                    path=rel_path,
                    message=f"`enforced_by` target `{target}` does not exist",
                    fix=f"update `enforced_by` in {rel_path} to an existing check path",
                )
            )


def _audit_single_okf_note(
    repo_root: Path,
    note_path: Path,
    today: dt.date,
    violations: list[Violation],
) -> KnowledgeNoteReport:
    rel_path = note_path.relative_to(repo_root).as_posix()
    text = note_path.read_text(encoding="utf-8")
    byte_count = len(text.encode("utf-8"))
    line_count = len(text.splitlines())
    fm = parse_frontmatter(text)
    if fm is None:
        violations.append(
            Violation(
                code=ViolationCode.OKF_FRONTMATTER,
                path=rel_path,
                message="missing YAML frontmatter (`--- ... ---`) at top of note",
                fix=f"add flat YAML frontmatter to {rel_path}",
            )
        )
        _check_okf_note_structure(rel_path, text, violations)
        return KnowledgeNoteReport(
            path=rel_path,
            note_status=None,
            line_count=line_count,
            byte_count=byte_count,
            enforced_by=(),
            graduated_to="",
            stale_after="",
            expired_stale_after=False,
        )

    note_status = _check_okf_note_fields(rel_path, fm, violations)
    _check_okf_note_structure(rel_path, text, violations)
    enforced_by = parse_csv_paths(fm.get("enforced_by"))
    graduated_to = fm.get("graduated_to").strip()
    _check_okf_enforcement_links(
        repo_root, rel_path, note_status, enforced_by, graduated_to, violations
    )
    stale_after_raw = fm.get("stale_after").strip()
    stale_date = parse_iso_date(stale_after_raw)
    expired_stale = stale_date is not None and today > stale_date
    return KnowledgeNoteReport(
        path=rel_path,
        note_status=note_status,
        line_count=line_count,
        byte_count=byte_count,
        enforced_by=enforced_by,
        graduated_to=graduated_to,
        stale_after=stale_after_raw,
        expired_stale_after=expired_stale,
    )


def _check_knowledge_notes(repo_root: Path, today: dt.date) -> KnowledgeCheckResult:
    kb_dir = repo_root / "docs" / "knowledge"
    if not kb_dir.is_dir():
        return KnowledgeCheckResult(notes=(), violations=())

    violations: list[Violation] = []
    notes: list[KnowledgeNoteReport] = []
    graduated_owners: dict[str, str] = {}

    index_path = kb_dir / "index.md"
    index_text = index_path.read_text(encoding="utf-8") if index_path.is_file() else ""
    if not index_path.is_file():
        violations.append(
            Violation(
                code=ViolationCode.OKF_INDEX_MISSING,
                path="docs/knowledge/index.md",
                message="docs/knowledge/index.md is missing",
                fix="create docs/knowledge/index.md and run `ci-lint agent-docs --fix`",
            )
        )

    for note_path in sorted(kb_dir.glob("*.md")):
        if note_path.name == "index.md":
            continue
        report = _audit_single_okf_note(repo_root, note_path, today, violations)
        notes.append(report)
        if report.graduated_to:
            previous = graduated_owners.get(report.graduated_to)
            if previous is not None:
                violations.append(
                    Violation(
                        code=ViolationCode.OKF_GRADUATED_DUP,
                        path=report.path,
                        message=(
                            f"duplicate `graduated_to` target `{report.graduated_to}` "
                            f"(already claimed by `{previous}`)"
                        ),
                        fix="consolidate duplicate graduated notes under one concept file",
                    )
                )
            else:
                graduated_owners[report.graduated_to] = report.path
        if index_text and f"({note_path.name})" not in index_text:
            violations.append(
                Violation(
                    code=ViolationCode.OKF_INDEX_MISSING,
                    path="docs/knowledge/index.md",
                    message=f"concept note `{note_path.name}` is not listed in index.md",
                    fix="run `ci-lint agent-docs --repo . --fix` to refresh index.md",
                )
            )

    return KnowledgeCheckResult(notes=tuple(notes), violations=tuple(violations))


def parse_baseline_total(data: object) -> int | None:
    """Return total baselined violation count for a ratchet JSON, or None if not a ratchet."""
    if not isinstance(data, dict):
        return None
    mapping = cast(dict[str, JsonValue], data)
    files_node = mapping.get("files")
    if isinstance(files_node, dict):
        return _count_nested_entries(files_node)
    rules_node = mapping.get("rules")
    if isinstance(rules_node, dict):
        return _count_nested_entries(rules_node)
    total_node = mapping.get("total")
    if isinstance(total_node, int) and not isinstance(total_node, bool):
        return total_node
    return None


def _count_nested_entries(node: JsonValue) -> int:
    if isinstance(node, bool):
        return 0
    if isinstance(node, int):
        return node
    if isinstance(node, list):
        return len(node)
    if isinstance(node, dict):
        return sum(_count_nested_entries(value) for value in node.values())
    return 0


def _discover_baseline_files(repo_root: Path) -> tuple[Path, ...]:
    candidates: list[Path] = []
    ci_dir = repo_root / "ci"
    if ci_dir.is_dir():
        candidates.extend(sorted(ci_dir.glob("*baseline*.json")))
    for baseline_dir in (".pyrighter", ".basedpyright"):
        bp_baseline = repo_root / baseline_dir / "baseline.json"
        if bp_baseline.is_file():
            candidates.append(bp_baseline)
    return tuple(candidates)


def _check_baselines(repo_root: Path, today: dt.date) -> BaselineCheckResult:
    reports: list[BaselineReport] = []
    violations: list[Violation] = []

    for path in _discover_baseline_files(repo_root):
        rel_path = path.relative_to(repo_root).as_posix()
        try:
            raw: object = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        total = parse_baseline_total(raw)
        if total is None:
            continue
        mtime_date = dt.datetime.fromtimestamp(
            path.stat().st_mtime, tz=dt.timezone.utc
        ).date()
        age_days = max(0, (today - mtime_date).days)
        zero_debt = total == 0
        stale = (not zero_debt) and age_days > BASELINE_STALE_DAYS
        reports.append(
            BaselineReport(
                path=rel_path,
                total_entries=total,
                zero_debt=zero_debt,
                age_days=age_days,
                stale=stale,
            )
        )
        if zero_debt:
            violations.append(
                Violation(
                    code=ViolationCode.ZERO_DEBT_BASELINE,
                    path=rel_path,
                    message=f"BR-6 zero-debt baseline `{rel_path}` has 0 remaining entries",
                    fix=(
                        f"delete `{rel_path}` and flip its check to strict zero-baseline "
                        "mode (Tier 1 Auto-Enforce)"
                    ),
                )
            )

    return BaselineCheckResult(baselines=tuple(reports), violations=tuple(violations))


def parse_policy_blocks(text: str) -> tuple[ParsedFrontmatter, ...]:
    """Extract machine-readable time-boxed policy metadata blocks from CONSTITUTION.md."""
    blocks: list[ParsedFrontmatter] = []
    for section_match in _POLICY_BLOCK_RE.finditer(text):
        section = section_match.group(1)
        for fence_match in _YAML_FENCE_RE.finditer(section):
            fields: list[FrontmatterField] = []
            for line in fence_match.group(1).splitlines():
                kv = _FM_KV_RE.match(line)
                if kv is not None:
                    fields.append(FrontmatterField(kv.group(1), _unquote(kv.group(2))))
            if fields:
                blocks.append(ParsedFrontmatter(fields=tuple(fields)))
    return tuple(blocks)


def _check_time_boxed_policies(repo_root: Path, today: dt.date) -> PolicyCheckResult:
    constitution_path = repo_root / "docs" / "CONSTITUTION.md"
    if not constitution_path.is_file():
        return PolicyCheckResult(policies=(), violations=())

    rel_path = "docs/CONSTITUTION.md"
    text = constitution_path.read_text(encoding="utf-8")
    policies: list[TimeBoxedPolicy] = []
    violations: list[Violation] = []

    for block in parse_policy_blocks(text):
        policy_id = block.get("policy_id").strip()
        effective = parse_iso_date(block.get("effective"))
        expires = parse_iso_date(block.get("expires"))
        if not policy_id or effective is None or expires is None:
            violations.append(
                Violation(
                    code=ViolationCode.POLICY_FORMAT,
                    path=rel_path,
                    message=(
                        f"malformed time-boxed policy block (`policy_id={policy_id!r}`, "
                        f"`effective={block.get('effective')!r}`, "
                        f"`expires={block.get('expires')!r}`)"
                    ),
                    fix="specify valid policy_id and ISO YYYY-MM-DD effective/expires dates",
                )
            )
            continue
        days_remaining = (expires - today).days
        expired = today > expires
        policies.append(
            TimeBoxedPolicy(
                policy_id=policy_id,
                title=block.get("title"),
                effective=effective,
                expires=expires,
                owner=block.get("owner"),
                tracking_issue=block.get("tracking_issue"),
                rules=block.get("rules"),
                days_remaining=days_remaining,
                expired=expired,
            )
        )
        if expired:
            violations.append(
                Violation(
                    code=ViolationCode.POLICY_EXPIRED,
                    path=rel_path,
                    message=(
                        f"time-boxed policy `{policy_id}` expired on "
                        f"{expires.isoformat()} (today: {today.isoformat()})"
                    ),
                    fix=(
                        f"retire `{policy_id}` or renew its `expires:` date via "
                        "Tier-2 Developer Consent in docs/CONSTITUTION.md"
                    ),
                )
            )

    return PolicyCheckResult(policies=tuple(policies), violations=tuple(violations))


def parse_deny_skips(repo_root: Path) -> DenySkipReport:
    deny_path = repo_root / "deny.toml"
    if not deny_path.is_file():
        return DenySkipReport(path="deny.toml", total=0, uncommented=0, entries=())

    text = deny_path.read_text(encoding="utf-8")
    raw = cast(dict[str, JsonValue], tomllib.loads(text))
    bans = raw.get("bans")
    if not isinstance(bans, dict):
        return DenySkipReport(path="deny.toml", total=0, uncommented=0, entries=())
    skips = bans.get("skip")
    if not isinstance(skips, list):
        return DenySkipReport(path="deny.toml", total=0, uncommented=0, entries=())

    lines = text.splitlines()
    entries: list[DenySkipEntry] = []
    for item in skips:
        entry = _parse_one_deny_skip(item, lines)
        if entry is not None:
            entries.append(entry)
    uncommented = sum(1 for entry in entries if not entry.has_comment)
    return DenySkipReport(
        path="deny.toml",
        total=len(entries),
        uncommented=uncommented,
        entries=tuple(entries),
    )


def _parse_one_deny_skip(item: JsonValue, lines: Sequence[str]) -> DenySkipEntry | None:
    if isinstance(item, str):
        name, version = item, ""
    elif isinstance(item, dict):
        raw_name = item.get("name")
        if not isinstance(raw_name, str):
            return None
        raw_version = item.get("version")
        name = raw_name
        version = raw_version if isinstance(raw_version, str) else ""
    else:
        return None
    has_comment = _skip_has_preceding_comment(name, lines)
    return DenySkipEntry(name=name, version=version, has_comment=has_comment)


def _skip_has_preceding_comment(name: str, lines: Sequence[str]) -> bool:
    needle = f'name = "{name}"'
    for idx, line in enumerate(lines):
        if needle not in line:
            continue
        cursor = idx - 1
        while cursor >= 0:
            stripped = lines[cursor].strip()
            if stripped.startswith("#"):
                return True
            if stripped.startswith("{") and "name =" in stripped:
                cursor -= 1
                continue
            break
    return False


def run_audit(
    repo_root: Path = ROOT,
    today: dt.date | None = None,
    include_audit_extras: bool = False,
) -> AuditReport:
    started = time.perf_counter()
    resolved_today = today or dt.date.today()

    agents_res = _check_agents_budget(repo_root)
    kb_res = _check_knowledge_notes(repo_root, resolved_today)
    base_res = _check_baselines(repo_root, resolved_today)
    policy_res = _check_time_boxed_policies(repo_root, resolved_today)
    deny_skips = (
        parse_deny_skips(repo_root)
        if include_audit_extras
        else DenySkipReport(path="deny.toml", total=0, uncommented=0, entries=())
    )

    all_violations = (
        *agents_res.violations,
        *kb_res.violations,
        *base_res.violations,
        *policy_res.violations,
    )
    elapsed_ms = (time.perf_counter() - started) * 1000.0
    return AuditReport(
        today=resolved_today,
        elapsed_ms=elapsed_ms,
        agents_md=agents_res.report,
        policies=policy_res.policies,
        baselines=base_res.baselines,
        deny_skips=deny_skips,
        knowledge_notes=kb_res.notes,
        violations=all_violations,
    )


class CliArgs(NamedTuple):
    repo: Path
    today: str
    audit: bool
    emit_json: bool


def parse_args(argv: Sequence[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(
        description="Constitutional rule-health audit for forge-ci/soldr."
    )
    parser.add_argument(
        "--repo",
        type=Path,
        default=ROOT,
        help="Repository root to audit (default: repo containing this script).",
    )
    parser.add_argument(
        "--today",
        default="",
        help="Override current date as YYYY-MM-DD (deterministic tests).",
    )
    parser.add_argument(
        "--audit",
        action="store_true",
        help="Include full inventory (deny.toml skips, baseline age, note freshness).",
    )
    parser.add_argument(
        "--json",
        dest="emit_json",
        action="store_true",
        help="Emit structured JSON report to stdout.",
    )
    raw = parser.parse_args(argv)
    return CliArgs(
        repo=raw.repo,
        today=raw.today,
        audit=raw.audit,
        emit_json=raw.emit_json,
    )


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    today: dt.date | None = None
    if args.today:
        parsed_today = parse_iso_date(str(args.today))
        if parsed_today is None:
            print(
                f"rule_health_audit: invalid --today date {args.today!r} "
                "(expected YYYY-MM-DD)",
                file=sys.stderr,
            )
            return 2
        today = parsed_today

    report = run_audit(
        repo_root=args.repo.resolve(),
        today=today,
        include_audit_extras=bool(args.audit or args.emit_json),
    )

    if args.emit_json:
        print(json.dumps(report.to_json_dict(), indent=2))
    else:
        for violation in report.violations:
            print(violation.render())
        print(
            f"rule_health_audit: {len(report.violations)} violation(s), "
            f"{len(report.policies)} policy(ies), "
            f"{len(report.knowledge_notes)} OKF note(s), "
            f"{len(report.baselines)} baseline(s) "
            f"({report.elapsed_ms:.1f} ms)"
        )

    return 0 if report.ok else 1


if __name__ == "__main__":
    raise SystemExit(main())

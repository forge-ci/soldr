"""Hygiene guards for repo-local `.claude/skills/` and `.claude/workflows/` (soldr#5414)."""

from __future__ import annotations

import re
from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
SKILLS_DIR = ROOT / ".claude" / "skills"
WORKFLOWS_DIR = ROOT / ".claude" / "workflows"

FENCED_BASH_RE = re.compile(
    r"```(?:bash|sh|shell)\s*\n(.*?)```",
    re.DOTALL | re.IGNORECASE,
)
STALE_ZACKEES_REPO_RE = re.compile(
    r"(?:--repo\s+zackees/soldr|github\.com/zackees/soldr|(?<!@)zackees/soldr)"
)
ADMIN_MERGE_RE = re.compile(r"gh\s+pr\s+merge\b[^\n]*--admin\b")
RAW_GIT_PUSH_RE = re.compile(r"\bgit\s+push\b")
POSITIVE_CI_FULL_PATTERNS = (
    re.compile(r"gh\s+pr\s+edit\b[^\n]*--add-label\b[^\n]*ci-full", re.IGNORECASE),
    re.compile(
        r"(?<!never\s)(?<!don't\s)(?<!do not\s)\b(?:add|apply|attach|set)\s+(?:the\s+)?`?ci-full`?\s+label\b",
        re.IGNORECASE,
    ),
    re.compile(
        r"\b(?:opt-in\s+`?ci-full`?|add\s+`?ci-full`?\s+(?:for|to|when|on)\b)",
        re.IGNORECASE,
    ),
)


def _extract_bash_commands(markdown: str) -> list[str]:
    """Return logical shell command lines from every fenced bash/sh block."""
    commands: list[str] = []
    for match in FENCED_BASH_RE.finditer(markdown):
        block = match.group(1)
        current = ""
        for raw_line in block.splitlines():
            stripped = raw_line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            if stripped.endswith("\\"):
                current += stripped[:-1] + " "
                continue
            current += stripped
            commands.append(current.strip())
            current = ""
        if current.strip():
            commands.append(current.strip())
    return commands


def test_required_skills_exist_and_cover_key_contracts() -> None:
    expected = {
        "soldr-pipeline-triage": (
            "ci/pipeline_health.py",
            "--annotations",
            "RED_STOP_THE_LINE",
            "CB-1",
            "CB-5",
        ),
        "soldr-release-health": (
            "ci/release.py",
            "release_plan.py",
            "dry_run=true",
            "macos_arm64_runner",
            "promote_run_id",
            "channel=dev",
        ),
        "soldr-no-stringly": (
            "EnvKey",
            "SoldrError",
            "TargetTriple",
            "STR001",
            "STR005",
            "basedpyright",
            "env_flag_boundary",
            "GEN-043",
        ),
        "soldr-release": (
            "forge-ci/soldr",
            "ci/release.py",
            "release_plan.py",
            "macos_arm64_runner",
        ),
        "soldr-dev-channel": (
            "default-soldr-version.ts?ref=dev",
            "channel=dev",
            "update-dev-tag.yml",
            "base_ref",
            "dry_run=false",
        ),
        "pr-wait-fast": (
            "--annotations",
            "check-runs/",
            "soldr test",
        ),
        "pr-stack-land": (
            "ci/pipeline_health.py",
            "RED_STOP_THE_LINE",
        ),
    }
    for skill_name, markers in expected.items():
        skill_path = SKILLS_DIR / skill_name / "SKILL.md"
        assert skill_path.is_file(), f"missing skill: {skill_path}"
        text = skill_path.read_text(encoding="utf-8")
        for marker in markers:
            assert marker in text, f"{skill_path} missing {marker!r}"


def test_all_skill_fenced_bash_examples_pass_tool_guard() -> None:
    guard = load_script_module(
        ROOT / ".claude" / "hooks" / "tool_guard.py", "tool_guard_hygiene"
    )
    violations: list[str] = []
    skill_files = sorted(SKILLS_DIR.glob("*/SKILL.md"))
    assert skill_files, "expected at least one skill under .claude/skills/"

    for skill_path in skill_files:
        text = skill_path.read_text(encoding="utf-8")
        for command in _extract_bash_commands(text):
            blocked = guard.check_command(command)
            if blocked is not None:
                tool, reason = blocked
                rel = skill_path.relative_to(ROOT)
                violations.append(f"{rel}: `{command}` blocked ({tool}): {reason}")

    assert violations == [], "tool_guard denied skill commands:\n" + "\n".join(
        violations
    )


def test_no_stale_zackees_soldr_repo_references_in_skills() -> None:
    offenders: list[str] = []
    for skill_path in sorted(SKILLS_DIR.glob("*/SKILL.md")):
        text = skill_path.read_text(encoding="utf-8")
        for lineno, line in enumerate(text.splitlines(), 1):
            if STALE_ZACKEES_REPO_RE.search(line):
                rel = skill_path.relative_to(ROOT)
                offenders.append(f"{rel}:{lineno}: {line.strip()}")
    assert offenders == [], "stale zackees/soldr repo refs remain:\n" + "\n".join(
        offenders
    )


def test_workflows_contain_no_admin_merge_or_raw_git_push() -> None:
    assert WORKFLOWS_DIR.is_dir()
    offenders: list[str] = []
    for workflow_path in sorted(WORKFLOWS_DIR.rglob("*")):
        if not workflow_path.is_file():
            continue
        text = workflow_path.read_text(encoding="utf-8")
        rel = workflow_path.relative_to(ROOT)
        if ADMIN_MERGE_RE.search(text):
            offenders.append(f"{rel}: contains `gh pr merge --admin`")
        if RAW_GIT_PUSH_RE.search(text):
            offenders.append(f"{rel}: contains raw `git push`")
    assert offenders == [], "unsafe workflow instructions:\n" + "\n".join(offenders)


def test_skills_and_workflows_do_not_prescribe_ci_full_label() -> None:
    """soldr#5825: no repo skill or workflow may instruct adding the banned PR
    `ci-full` label, and `pr-stack-land` must carry the explicit ban guardrail."""
    assert WORKFLOWS_DIR.is_dir()
    scanned_paths: list[Path] = sorted(SKILLS_DIR.glob("*/SKILL.md"))
    scanned_paths.extend(p for p in sorted(WORKFLOWS_DIR.rglob("*")) if p.is_file())
    assert scanned_paths, "expected skills and workflows to scan"

    offenders: list[str] = []
    for path in scanned_paths:
        text = path.read_text(encoding="utf-8")
        rel = path.relative_to(ROOT)
        for lineno, line in enumerate(text.splitlines(), 1):
            for pat in POSITIVE_CI_FULL_PATTERNS:
                if pat.search(line):
                    offenders.append(f"{rel}:{lineno}: {line.strip()}")
                    break

    assert offenders == [], (
        "skills/workflows prescribe banned PR `ci-full` label:\n" + "\n".join(offenders)
    )

    pr_stack_land = (SKILLS_DIR / "pr-stack-land" / "SKILL.md").read_text(
        encoding="utf-8"
    )
    assert "Never apply the `ci-full` label" in pr_stack_land, (
        "pr-stack-land/SKILL.md must explicitly forbid applying the `ci-full` label"
    )
    assert "banned on PRs" in pr_stack_land, (
        "pr-stack-land/SKILL.md must note that `ci-full` is banned on PRs"
    )

"""Decentralized agent-doc & OKF knowledge bundle guard (soldr#5412, GEN-044).

Enforces:
1. Root `AGENTS.md` stays within the GEN-044a budget (<= 16,384 bytes, <= 300 lines)
   and `CLAUDE.md` delegates cleanly without divergence (symlink -> AGENTS.md).
2. Top 80 lines of `AGENTS.md` / `CLAUDE.md` contain Stop-the-Line, Self-Hosting
   Blast Radius, Zero-Stringly rules, and the Repo-Local Skills Index.
3. The retired red-`main` normalization rule ("These lanes time out on `main` too")
   never reappears in `AGENTS.md` or `docs/ARCHITECTURE.md`.
4. `docs/QUALITY_POLICIES.md` and `docs/knowledge/index.md` exist and are linked
   from both `AGENTS.md` and `docs/README.md`.
5. Every OKF concept note under `docs/knowledge/` carries valid YAML frontmatter
   and the standard four sections (`The trap`, `How it showed up`, `The rule`,
   `Checks`).
"""

from __future__ import annotations

from pathlib import Path

REPO_ROOT = Path(__file__).parents[1]
AGENTS_MD = REPO_ROOT / "AGENTS.md"
CLAUDE_MD = REPO_ROOT / "CLAUDE.md"
ARCHITECTURE_MD = REPO_ROOT / "docs" / "ARCHITECTURE.md"
CONSTITUTION_MD = REPO_ROOT / "docs" / "CONSTITUTION.md"
QUALITY_POLICIES_MD = REPO_ROOT / "docs" / "QUALITY_POLICIES.md"
DOCS_README = REPO_ROOT / "docs" / "README.md"
KNOWLEDGE_DIR = REPO_ROOT / "docs" / "knowledge"
KNOWLEDGE_INDEX = KNOWLEDGE_DIR / "index.md"

ROOT_MAX_BYTES = 16_384
CONSTITUTIONAL_MAX_BYTES = 12_288
CONSTITUTIONAL_MAX_LINES = 160
ROOT_MAX_LINES = 300
EXPECTED_CONCEPTS = (
    "decentralized-agent-docs.md",
    "self-hosting-stop-the-line.md",
    "two-stage-workflow-gates.md",
    "zero-stringly-values.md",
)


def test_root_agent_docs_are_single_source_and_within_gen_044_budget() -> None:
    assert AGENTS_MD.is_file() and not AGENTS_MD.is_symlink()
    assert CLAUDE_MD.is_symlink()
    assert CLAUDE_MD.resolve() == AGENTS_MD.resolve()

    text = AGENTS_MD.read_text(encoding="utf-8")
    byte_count = len(text.encode("utf-8"))
    line_count = len(text.splitlines())
    assert byte_count < CONSTITUTIONAL_MAX_BYTES, (
        f"AGENTS.md is {byte_count} bytes (>= {CONSTITUTIONAL_MAX_BYTES} B 12 KiB limit)"
    )
    assert byte_count <= ROOT_MAX_BYTES, (
        f"AGENTS.md is {byte_count} bytes (> {ROOT_MAX_BYTES} B GEN-044a limit)"
    )
    assert line_count <= CONSTITUTIONAL_MAX_LINES, (
        f"AGENTS.md is {line_count} lines (> {CONSTITUTIONAL_MAX_LINES} lines limit)"
    )
    assert line_count <= ROOT_MAX_LINES, (
        f"AGENTS.md is {line_count} lines (> {ROOT_MAX_LINES} lines GEN-044a limit)"
    )


def test_top_80_lines_contain_stop_the_line_blast_radius_zero_stringly_and_skills() -> (
    None
):
    lines = CLAUDE_MD.read_text(encoding="utf-8").splitlines()
    top_50 = "\n".join(lines[:50])
    top_80 = "\n".join(lines[:80])

    for label, needle in (
        ("Stop-the-Line", "Stop-the-Line"),
        ("Self-Hosting Blast Radius", "Self-Hosting Bootstrap Blast Radius"),
        ("Zero-Stringly", "Zero Stringly Values"),
    ):
        assert needle in top_50, (
            f"{label} rule must appear in the top 50 lines of AGENTS.md"
        )

    assert "Repo-Local Skills Index" in top_80, (
        "Repo-Local Skills Index must appear in the top 80 lines of AGENTS.md"
    )
    for skill in (
        ".claude/skills/pr-stack-land/SKILL.md",
        ".claude/skills/pr-wait-fast/SKILL.md",
        ".claude/skills/soldr-release/SKILL.md",
        ".claude/skills/verify/SKILL.md",
        "docs/skills/cargo-cache-internals/SKILL.md",
    ):
        assert skill in top_80, (
            f"Skill {skill!r} missing from top 80 lines of AGENTS.md"
        )
        assert (REPO_ROOT / skill).is_file(), f"Linked skill {skill!r} does not exist"


def test_retired_red_main_normalization_rule_is_gone() -> None:
    for path in (AGENTS_MD, ARCHITECTURE_MD):
        text = path.read_text(encoding="utf-8")
        assert "These lanes time out on `main` too" not in text, (
            f"{path.relative_to(REPO_ROOT)} must not normalize red `main` timeouts"
        )
        assert "rerun the failed job before blaming the PR" not in text, (
            f"{path.relative_to(REPO_ROOT)} must not advise rerunning before diagnosing"
        )


def test_quality_policies_and_knowledge_index_are_linked_everywhere() -> None:
    assert QUALITY_POLICIES_MD.is_file()
    assert KNOWLEDGE_INDEX.is_file()
    assert ARCHITECTURE_MD.is_file()

    agents_text = AGENTS_MD.read_text(encoding="utf-8")
    docs_readme_text = DOCS_README.read_text(encoding="utf-8")
    assert "docs/QUALITY_POLICIES.md" in agents_text
    assert "docs/knowledge/index.md" in agents_text
    assert "docs/ARCHITECTURE.md" in agents_text
    assert "QUALITY_POLICIES.md" in docs_readme_text
    assert "knowledge/index.md" in docs_readme_text
    assert "ARCHITECTURE.md" in docs_readme_text


def test_okf_knowledge_bundle_structure_and_concept_notes() -> None:
    index_text = KNOWLEDGE_INDEX.read_text(encoding="utf-8")
    assert index_text.startswith("---\n")
    assert "type: index" in index_text
    assert "<!-- concepts: generated," in index_text
    assert "<!-- /concepts -->" in index_text

    for name in EXPECTED_CONCEPTS:
        note = KNOWLEDGE_DIR / name
        assert note.is_file(), (
            f"Missing OKF concept note: {note.relative_to(REPO_ROOT)}"
        )
        text = note.read_text(encoding="utf-8")
        assert text.startswith("---\n"), f"{name} missing YAML frontmatter"
        for fm_key in (
            "type: concept",
            "title:",
            "description:",
            "sources:",
            "status: active",
        ):
            assert fm_key in text, f"{name} frontmatter missing {fm_key!r}"
        for heading in (
            "## The trap",
            "## How it showed up",
            "## The rule",
            "## Checks",
        ):
            assert heading in text, f"{name} missing required OKF section {heading!r}"
        assert f"({name})" in index_text, (
            f"{name} not listed in docs/knowledge/index.md"
        )


def test_self_improving_dylint_loop_documented_and_cross_linked() -> None:
    assert CONSTITUTION_MD.is_file()
    agents_text = AGENTS_MD.read_text(encoding="utf-8")
    quality_text = QUALITY_POLICIES_MD.read_text(encoding="utf-8")
    constitution_text = CONSTITUTION_MD.read_text(encoding="utf-8")

    for needle in (
        "## Self-Improving Dylint & Fast-Lint Feedback Loop",
        "Escape Post-Mortem",
        "Polyglot scaling ladder",
        "dylints/soldr_dylints/",
        "Ci-Proof:",
        "GATE-022",
        "docs/QUALITY_POLICIES.md",
        "docs/CONSTITUTION.md",
    ):
        assert needle in agents_text, (
            f"AGENTS.md missing self-improving Dylint loop marker: {needle!r}"
        )

    for needle in (
        "## 4. Self-Improving Dylint & Polyglot Fast-Lint Feedback Loop",
        "Escape-to-Rule Trigger",
        "Lint & Attestation Escape Post-Mortem",
        "Polyglot Compiler Scaling Ladder",
        "Level 1",
        "Level 2",
        "Level 3",
        "Level 4",
        "Level 5",
        "OrthogonalBatched",
        "compiletest_rs",
        "Bidirectional ratchet",
        "Ci-Proof:",
        "GATE-022",
        "BR-1..BR-8",
        "<= 6h",
        "docs/CONSTITUTION.md",
    ):
        assert needle in quality_text, (
            f"docs/QUALITY_POLICIES.md missing self-improving Dylint marker: {needle!r}"
        )

    for needle in (
        "POL-CONSENT-BOUNDARY",
        "Tier 1 — Auto-Enforce",
        "Tier 2 — Developer Consent Required",
        "Tightening existing ratchets",
        "live escaped bug class",
        "Ci-Proof:",
        "new repo-wide bans",
        "<= 6h",
    ):
        assert needle in constitution_text, (
            f"docs/CONSTITUTION.md missing consent alignment marker: {needle!r}"
        )

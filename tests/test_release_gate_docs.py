"""Release and CI governance documentation guards (soldr#2469, #5417).

Keeps RELEASE.md, SECURITY.md, docs/RELEASE_VERIFICATION.md,
docs/RELEASE_GOVERNANCE_CHECKLIST.md, docs/CI_MODES.md, and
.github/workflows/README.md aligned with the live `forge-ci/soldr` repository
controls (active ruleset 25877035 merge queue + `CI summary`, `auto-release.yml`
publication environments, exact-SHA `full_ci_gate`, typed workflow planners, and
removal of stale root `LOOP.md`).
"""

from __future__ import annotations

import re
from pathlib import Path

import yaml

REPO_ROOT = Path(__file__).parents[1]
AGENTS_MD = REPO_ROOT / "AGENTS.md"
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "auto-release.yml"
VERIFICATION = REPO_ROOT / "docs" / "RELEASE_VERIFICATION.md"
GOVERNANCE = REPO_ROOT / "docs" / "RELEASE_GOVERNANCE_CHECKLIST.md"
CI_MODES = REPO_ROOT / "docs" / "CI_MODES.md"
QUALITY_POLICIES = REPO_ROOT / "docs" / "QUALITY_POLICIES.md"
FLEET_CI_CONTRACT = REPO_ROOT / "docs" / "FLEET_CI_CONTRACT.md"
CONTRIBUTING_TESTS = REPO_ROOT / "docs" / "CONTRIBUTING_TESTS.md"
CROSS_COMPILE = REPO_ROOT / "docs" / "CROSS_COMPILE.md"
FORGE_QUICK_NOTE = (
    REPO_ROOT
    / "docs"
    / "knowledge"
    / "forge-quick-routing-and-merge-queue-throughput.md"
)
CANONICAL_TARGETS = REPO_ROOT / "ci" / "canonical-targets.json"
WORKFLOWS_README = REPO_ROOT / ".github" / "workflows" / "README.md"
RELEASE_MD = REPO_ROOT / "RELEASE.md"
SECURITY_MD = REPO_ROOT / "SECURITY.md"

# Jobs that actually publish something users can consume.
PUBLISHING_JOBS = ("publish", "publish-pypi", "publish-npm")


def flowed(path: Path) -> str:
    """Doc text with runs of whitespace collapsed."""
    return re.sub(r"\s+", " ", path.read_text(encoding="utf-8"))


def workflow_jobs() -> dict:
    return yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]


def jobs_declaring_an_environment() -> set[str]:
    return {name for name, job in workflow_jobs().items() if job.get("environment")}


def test_publications_declare_the_fleet_pypi_and_release_environments() -> None:
    """PyPI uses `pypi` OIDC environment; npm uses `release`."""
    assert jobs_declaring_an_environment() == {"publish-pypi", "publish-npm"}


def test_the_verification_doc_does_not_imply_a_blanket_environment_gate() -> None:
    text = flowed(VERIFICATION)
    assert "final publication happens in the `release` environment" not in text
    assert "**PyPI** runs in the `pypi`" in text
    assert "**npm** runs in the `release` environment" in text


def test_docs_reflect_active_main_ruleset_and_merge_queue() -> None:
    """soldr#5417: docs must reflect ruleset 25877035 (merge queue + CI summary)
    and must not carry stale 'main is not currently branch-protected' claims."""
    stale_phrases = (
        "not currently branch-protected",
        "no required checks, no rulesets",
        "Protect `main` — not configured today",
        "The repository currently has no required checks",
        "It is **not** today",
    )
    for path in (RELEASE_MD, SECURITY_MD, VERIFICATION, GOVERNANCE, CI_MODES):
        text = flowed(path)
        for phrase in stale_phrases:
            assert phrase not in text, (
                f"{path.relative_to(REPO_ROOT)} still contains stale branch-protection "
                f"claim {phrase!r}"
            )
        assert "25877035" in text, (
            f"{path.relative_to(REPO_ROOT)} should document active ruleset 25877035"
        )
        assert "CI summary" in text, (
            f"{path.relative_to(REPO_ROOT)} should name required check `CI summary`"
        )
        assert "merge queue" in text.lower(), (
            f"{path.relative_to(REPO_ROOT)} should document the merge queue"
        )


def test_docs_do_not_claim_release_time_revalidation() -> None:
    """No inline lint/test/e2e job exists in auto-release.yml (delegated to full_ci_gate)."""
    jobs = set(workflow_jobs())
    for suspect in ("lint", "test", "e2e", "clippy", "fmt"):
        assert suspect not in jobs, (
            f"auto-release.yml gained a {suspect!r} job; update SECURITY.md and "
            "docs/RELEASE_VERIFICATION.md"
        )
    for path in (SECURITY_MD, VERIFICATION):
        text = flowed(path)
        assert "does **not** currently re-run lint" in text, (
            f"{path.name} must state that auto-release.yml delegates lint/e2e "
            "to full_ci_gate rather than re-running them inline"
        )


def test_every_publishing_job_still_exists() -> None:
    """Guards the workflow assertions from silently passing on a renamed job."""
    jobs = set(workflow_jobs())
    for name in PUBLISHING_JOBS:
        assert name in jobs, f"publishing job {name!r} disappeared from the workflow"


def test_no_stale_zackees_soldr_repo_references_in_reconciled_docs() -> None:
    """soldr#5417: CLI/API/workflow commands must reference forge-ci/soldr,
    while preserving npm package name `@zackees/soldr`."""
    stale_patterns = (
        re.compile(r"--repo\s+zackees/soldr\b"),
        re.compile(r"repos/zackees/soldr\b"),
        re.compile(r"--signer-workflow\s+zackees/soldr/"),
        re.compile(r"https://github\.com/zackees/soldr/"),
    )
    checked_paths = (
        RELEASE_MD,
        SECURITY_MD,
        VERIFICATION,
        GOVERNANCE,
        CI_MODES,
        WORKFLOWS_README,
    )
    for path in checked_paths:
        text = path.read_text(encoding="utf-8")
        for pat in stale_patterns:
            match = pat.search(text)
            assert match is None, (
                f"{path.relative_to(REPO_ROOT)} has stale repo reference "
                f"{match.group(0)!r}; use forge-ci/soldr"
            )
    # npm package scope `@zackees/soldr` stays intact.
    assert "@zackees/soldr" in RELEASE_MD.read_text(encoding="utf-8")


def test_ci_and_workflow_docs_document_typed_planners_and_schedules() -> None:
    """soldr#5417: CI_MODES.md and .github/workflows/README.md must document
    GEN-043 / EXPR-001..004 and the typed workflow planners."""
    for path in (CI_MODES, WORKFLOWS_README):
        text = path.read_text(encoding="utf-8")
        for needle in (
            "ci_plan.py",
            "release_plan.py",
            "cache_budget_plan.py",
            "GEN-043",
            "EXPR-001",
        ):
            assert needle in text, (
                f"{path.relative_to(REPO_ROOT)} is missing {needle!r}"
            )


def test_stale_root_loop_md_is_removed() -> None:
    """soldr#5417: stale root LOOP.md (referencing retired zccache vars) is removed."""
    assert not (REPO_ROOT / "LOOP.md").exists(), (
        "Stale root LOOP.md must stay removed (soldr#5417)"
    )


def test_docs_ban_ci_full_pr_label() -> None:
    """soldr#5825: docs and contract metadata must ban the PR `ci-full` label,
    document proofing + deterministic path/target-scoped routing + target-replay.yml,
    and preserve exact-SHA release workflow_dispatch (`CI full <sha>` + `Full coverage`)."""
    forbidden_phrases = (
        "Add the `ci-full`",
        "add `ci-full`",
        "opt-in `ci-full`",
        "Opt-in `ci-full`",
        "PR labelled `ci-full`",
        "| PR with `ci-full` | full |",
        "unless required by platform/release scope",
        "Both `ci-test` and `ci-full`",
        "complete `ci-full` PR",
        "for opt-in ci-test, ci-full, and exact-SHA",
        "for ci-full and exact-SHA",
    )
    checked_paths = (
        AGENTS_MD,
        CI_MODES,
        QUALITY_POLICIES,
        FLEET_CI_CONTRACT,
        CONTRIBUTING_TESTS,
        CROSS_COMPILE,
        FORGE_QUICK_NOTE,
        CANONICAL_TARGETS,
    )
    for path in checked_paths:
        text = flowed(path)
        for phrase in forbidden_phrases:
            assert phrase not in text, (
                f"{path.relative_to(REPO_ROOT)} still prescribes PR `ci-full` "
                f"via {phrase!r} (soldr#5825)"
            )

    agents_text = flowed(AGENTS_MD)
    for needle in (
        "`ci-full`",
        "banned",
        "Ci-Proof:",
        "target-scoped",
        "target-replay.yml",
        "CI full <sha>",
        "workflow_dispatch",
    ):
        assert needle in agents_text, (
            f"AGENTS.md missing ci-full ban/routing marker {needle!r} (soldr#5825)"
        )

    ci_modes_text = flowed(CI_MODES)
    for needle in (
        "`ci-full` PR Ban Policy",
        "banned",
        "Ci-Proof:",
        "target-scoped",
        "target-replay.yml",
        "workflow_dispatch",
        "candidate_sha",
        "Full coverage",
    ):
        assert needle in ci_modes_text, (
            f"docs/CI_MODES.md missing ci-full ban/routing marker {needle!r} "
            "(soldr#5825)"
        )

    workflows_readme_text = flowed(WORKFLOWS_README)
    for needle in ("target-replay.yml", "release-watchdog.yml"):
        assert needle in workflows_readme_text, (
            f".github/workflows/README.md missing workflow {needle!r} (soldr#5825)"
        )

"""RED -> GREEN unit tests for ci/rule_health_audit.py (#5462)."""

# pyright: strict

from __future__ import annotations

import datetime as dt
import json
import sys
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT / "ci") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "ci"))

import rule_health_audit as audit  # noqa: E402  # pylint: disable=wrong-import-position


def _seed_healthy_repo(root: Path) -> None:
    """Create a minimal repo fixture that passes every constitutional check."""
    (root / "AGENTS.md").write_text(
        "# AGENTS.md\n\nGovernance: [docs/CONSTITUTION.md](docs/CONSTITUTION.md)\n",
        encoding="utf-8",
    )
    (root / "docs" / "knowledge").mkdir(parents=True)
    (root / "docs" / "CONSTITUTION.md").write_text(
        "# Constitution\n\n"
        "<!-- time-boxed-policies:start -->\n"
        "```yaml\n"
        "policy_id: POL-TOOLCHAIN-STRICT-Q1-2027\n"
        'title: "Strict Toolchains"\n'
        "effective: 2026-12-26\n"
        "expires: 2027-03-31\n"
        "owner: forge-ci/soldr\n"
        "tracking_issue: forge-ci/soldr#5469\n"
        "rules: RUST-036\n"
        "```\n"
        "<!-- time-boxed-policies:end -->\n",
        encoding="utf-8",
    )
    (root / "ci").mkdir()
    (root / "ci" / "guard.py").write_text("# guard\n", encoding="utf-8")
    (root / "ci" / "nonzero-baseline.json").write_text(
        json.dumps({"files": {"ci/guard.py": 3}}),
        encoding="utf-8",
    )
    (root / "docs" / "knowledge" / "sample-note.md").write_text(
        "---\n"
        "type: concept\n"
        'title: "Sample Note"\n'
        'description: "Sample description"\n'
        'sources: "forge-ci/soldr#5462"\n'
        "status: enforced\n"
        "enforced_by: ci/guard.py\n"
        "stale_after: 2027-06-30\n"
        "---\n\n"
        "# Sample Note\n\n"
        "## The trap\n\nTrap.\n\n"
        "## How it showed up\n\nIncident.\n\n"
        "## The rule\n\nRule.\n\n"
        "## Checks\n\nCheck.\n",
        encoding="utf-8",
    )
    (root / "docs" / "knowledge" / "index.md").write_text(
        "---\n"
        "type: index\n"
        'description: "Index"\n'
        "---\n\n"
        "- [Sample Note](sample-note.md) — Sample description\n",
        encoding="utf-8",
    )
    (root / "deny.toml").write_text(
        '[bans]\nskip = [\n    # upstream pin\n    { name = "hashbrown" },\n]\n',
        encoding="utf-8",
    )


def test_healthy_synthetic_repo_passes(tmp_path: Path) -> None:
    _seed_healthy_repo(tmp_path)
    report = audit.run_audit(tmp_path, today=dt.date(2026, 12, 26))
    assert report.ok, report.violations
    assert len(report.policies) == 1
    assert report.policies[0].policy_id == "POL-TOOLCHAIN-STRICT-Q1-2027"
    assert not report.policies[0].expired


def test_red_zero_count_baseline_fails(tmp_path: Path) -> None:
    _seed_healthy_repo(tmp_path)
    zero_baseline = tmp_path / "ci" / "empty-baseline.json"
    zero_baseline.write_text(
        json.dumps({"rules": {"PY-002": {}, "PY-003": {}}}),
        encoding="utf-8",
    )

    report = audit.run_audit(tmp_path, today=dt.date(2026, 12, 26))
    assert not report.ok
    codes = [v.code for v in report.violations]
    assert audit.ViolationCode.ZERO_DEBT_BASELINE in codes

    # GREEN: deleting the 0-count baseline clears the violation
    zero_baseline.unlink()
    clean = audit.run_audit(tmp_path, today=dt.date(2026, 12, 26))
    assert clean.ok


def test_red_oversized_agents_md_fails(tmp_path: Path) -> None:
    _seed_healthy_repo(tmp_path)
    (tmp_path / "AGENTS.md").write_text("x" * 13_000 + "\n", encoding="utf-8")

    report = audit.run_audit(tmp_path, today=dt.date(2026, 12, 26))
    assert not report.ok
    assert not report.agents_md.ok
    assert any(v.code is audit.ViolationCode.AGENTS_BUDGET for v in report.violations)


def test_red_missing_okf_frontmatter_and_headings_fail(tmp_path: Path) -> None:
    _seed_healthy_repo(tmp_path)
    bad_note = tmp_path / "docs" / "knowledge" / "broken-note.md"
    bad_note.write_text("# Missing Frontmatter\n\n## The trap\n\nOnly one heading.\n")
    (tmp_path / "docs" / "knowledge" / "index.md").write_text(
        "---\ntype: index\ndescription: Index\n---\n"
        "- [Sample](sample-note.md)\n"
        "- [Broken](broken-note.md)\n",
        encoding="utf-8",
    )

    report = audit.run_audit(tmp_path, today=dt.date(2026, 12, 26))
    assert not report.ok
    codes = {v.code for v in report.violations}
    assert audit.ViolationCode.OKF_FRONTMATTER in codes
    assert audit.ViolationCode.OKF_HEADINGS in codes


def test_red_duplicated_graduated_to_local_guard_fails(tmp_path: Path) -> None:
    _seed_healthy_repo(tmp_path)
    note = tmp_path / "docs" / "knowledge" / "sample-note.md"
    note.write_text(
        note.read_text(encoding="utf-8").replace(
            "status: enforced\nenforced_by: ci/guard.py\n",
            "status: graduated\nenforced_by: ci/guard.py\ngraduated_to: GEN-099\n",
        ),
        encoding="utf-8",
    )

    report = audit.run_audit(tmp_path, today=dt.date(2026, 12, 26))
    assert not report.ok
    assert any(
        v.code is audit.ViolationCode.OKF_GRADUATED_DUP for v in report.violations
    )

    # GREEN: deleting the local duplicate guard resolves the violation
    (tmp_path / "ci" / "guard.py").unlink()
    clean = audit.run_audit(tmp_path, today=dt.date(2026, 12, 26))
    assert clean.ok


def test_red_duplicate_graduated_to_across_notes_fails(tmp_path: Path) -> None:
    _seed_healthy_repo(tmp_path)
    (tmp_path / "ci" / "guard.py").unlink()
    for slug in ("first-grad.md", "second-grad.md"):
        (tmp_path / "docs" / "knowledge" / slug).write_text(
            "---\n"
            "type: concept\n"
            f'title: "{slug}"\n'
            'description: "Graduated rule"\n'
            'sources: "forge-ci/soldr#5462"\n'
            "status: graduated\n"
            "graduated_to: GEN-044\n"
            "---\n\n"
            "## The trap\n\nT.\n\n"
            "## How it showed up\n\nH.\n\n"
            "## The rule\n\nR.\n\n"
            "## Checks\n\nC.\n",
            encoding="utf-8",
        )
    (tmp_path / "docs" / "knowledge" / "index.md").write_text(
        "---\ntype: index\ndescription: Index\n---\n"
        "- [Sample](sample-note.md)\n"
        "- [First](first-grad.md)\n"
        "- [Second](second-grad.md)\n",
        encoding="utf-8",
    )
    # Remove sample-note so only graduated notes are evaluated
    (tmp_path / "docs" / "knowledge" / "sample-note.md").unlink()

    report = audit.run_audit(tmp_path, today=dt.date(2026, 12, 26))
    assert not report.ok
    assert any(
        v.code is audit.ViolationCode.OKF_GRADUATED_DUP for v in report.violations
    )


def test_time_boxed_policy_sunset_red_and_green(tmp_path: Path) -> None:
    _seed_healthy_repo(tmp_path)

    # GREEN on effective date and final active day
    assert audit.main(["--repo", str(tmp_path), "--today", "2026-12-26"]) == 0
    assert audit.main(["--repo", str(tmp_path), "--today", "2027-03-31"]) == 0

    # RED one day after expires: 2027-03-31
    assert audit.main(["--repo", str(tmp_path), "--today", "2027-04-01"]) == 1
    expired_report = audit.run_audit(tmp_path, today=dt.date(2027, 4, 1))
    assert any(
        v.code is audit.ViolationCode.POLICY_EXPIRED
        and "POL-TOOLCHAIN-STRICT-Q1-2027" in v.message
        for v in expired_report.violations
    )


def test_audit_json_mode_emits_typed_report(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    _seed_healthy_repo(tmp_path)
    code = audit.main(
        ["--repo", str(tmp_path), "--today", "2026-12-26", "--audit", "--json"]
    )
    assert code == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload["ok"] is True
    assert payload["today"] == "2026-12-26"
    assert payload["agents_md"]["ok"] is True
    assert payload["deny_skips"]["total"] == 1
    assert payload["deny_skips"]["uncommented"] == 0
    assert payload["policies"][0]["policy_id"] == "POL-TOOLCHAIN-STRICT-Q1-2027"
    assert payload["policies"][0]["expires"] == "2027-03-31"
    assert payload["policies"][0]["expired"] is False
    assert len(payload["knowledge_notes"]) == 1
    assert len(payload["baselines"]) == 1


def test_real_repo_passes_fast_and_under_one_second() -> None:
    report = audit.run_audit(REPO_ROOT, today=dt.date(2026, 12, 26))
    assert report.ok, report.violations
    assert report.elapsed_ms < 1000.0
    assert any(
        p.policy_id == "POL-TOOLCHAIN-STRICT-Q1-2027"
        and p.expires == dt.date(2027, 3, 31)
        for p in report.policies
    )

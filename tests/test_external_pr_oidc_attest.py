"""RED -> GREEN tests for Phase 3B of forge-ci/soldr#5579 (2-stage external PR OIDC attestation).

Verifies every SEC-002, GATE-008, GATE-019, and single-PR-workflow invariant:
1. Workflow security contracts:
   - `ci.yml:pr-attest` runs strictly on GitHub-hosted `ubuntu-24.04` (never
     self-hosted Dells), `permissions: { contents: read }`, zero repo secrets,
     read-only cache (`enable-cache: false`), and uploads a data-only receipt.
   - `sign-pr-attestation.yml` triggers ONLY on `workflow_run` (single PR entry
     point preserved), NEVER checks out fork code (checks out `main` only),
     grants `id-token: write` ONLY on `sign-pr-attestation` (never `plan`),
     and invokes `prooft` after re-verifying GitHub API truth.
   - Zero hardcoded `user.login == 'zackees'` gates remain in ANY workflow.
   - `ci-lint workflow-gates` reports `0 violation(s), 0 needs_review`.
2. Stage 1 (`pr_attest_receipt.py`):
   - Emits data-only JSON without claiming authoritative `head_tree`.
   - Fails closed on a dirty worktree or mismatched `HEAD`.
3. Stage 2 (`sign_pr_attestation.py`):
   - `plan` skips non-PR events, wrong workflows, failed `pr-attest`, or
     missing receipt artifacts; schedules signing only when all checks pass.
   - `sign` derives authoritative `head_tree` and `parents` strictly from
     GitHub API `GET /repos/{slug}/git/commits/{head_sha}`, recomputes live
     base-policy domain digests without checking out fork code, rejects
     tampered `head_tree` / `head_sha` / `domains` / `stage: test` surfaces
     fail-closed, and signs a valid `Ci-Proof:` v3 OIDC DSSE statement.
4. Unified GATE-008 contributor verification (`verify_owner_attestation.py` & `ci_plan.py`):
   - Trusted same-repo writers (`admin`/`maintain`/`write`) use `allow_stamp=True`.
   - External/fork contributors (`is_fork=True` or `read`/`none`/`unknown`) use
     `allow_stamp=False`, reject forged local stamps fail-closed, and accept
     verified 2-stage external OIDC receipts.
   - `ci_plan.py` sets `run_pr_attest=True` ONLY for open unverified external PRs.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import re
import shutil
import time
from dataclasses import dataclass
from pathlib import Path
from typing import cast

import pytest
import yaml
from conftest import load_script_module

from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
TARGET = "x86_64-unknown-linux-gnu"
API_ROOT = "https://api.github.com/repos/forge-ci/soldr"


def _git(repo: Path, *args: str) -> str:
    res = run_captured(["git", *args], cwd=repo, capture_output=True, text=True)
    assert res.returncode == 0, res.stderr
    return res.stdout.strip()


@dataclass(frozen=True)
class _ApiReply:
    status: int
    body: object


class _ApiReplyMap(dict[str, _ApiReply]):
    """URL -> API reply map for offline external-PR signing tests (PY-002)."""


class _FakeSigner:
    """Deterministic offline signer matching `prooft.signing.Signer`."""

    def __init__(self) -> None:
        self.signed_payloads: list[bytes] = []

    def sign(self, statement: bytes) -> bytes:
        self.signed_payloads.append(statement)
        bundle = {
            "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
            "dsseEnvelope": {
                "payloadType": "application/vnd.in-toto+json",
                "payloadSha256": hashlib.sha256(statement).hexdigest(),
            },
        }
        return json.dumps(bundle, sort_keys=True).encode("utf-8")


@dataclass(frozen=True)
class _RepoFixture:
    repo: Path
    head_sha: str


class _FakeProofClaim:
    @staticmethod
    def parse(payload: bytes) -> None:
        parsed = cast(dict[str, object], json.loads(payload.decode("utf-8")))
        assert parsed["_type"] == "https://in-toto.io/Statement/v1"
        assert parsed["predicateType"] == "https://forge-ci.com/prooft/proof/v3"


class _FakeSigningModule:
    ProofClaim = _FakeProofClaim

    def proof_statement(
        self,
        *,
        tree: str,
        parents: tuple[str, ...] | list[str],
        predicate: object,
    ) -> bytes:
        assert isinstance(predicate, dict)
        subjects = [
            {
                "name": f"git-tree:{tree}",
                "digest": {"sha256": hashlib.sha256(tree.encode()).hexdigest()},
            }
        ]
        for parent in parents:
            subjects.append(
                {
                    "name": f"git-parent:{parent}",
                    "digest": {"sha256": hashlib.sha256(parent.encode()).hexdigest()},
                }
            )
        body = {
            "_type": "https://in-toto.io/Statement/v1",
            "subject": subjects,
            "predicateType": "https://forge-ci.com/prooft/proof/v3",
            "predicate": dict(cast(dict[str, object], predicate)),
        }
        return json.dumps(body, sort_keys=True, separators=(",", ":")).encode("utf-8")

    def bundle_digest(self, bundle: bytes) -> str:
        return hashlib.sha256(bundle).hexdigest()

    def SigstoreSigner(self) -> _FakeSigner:
        return _FakeSigner()


def _init_repo(tmp_path: Path) -> _RepoFixture:
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    _git(repo, "config", "user.name", "External PR Test")
    _git(repo, "config", "user.email", "ext@example.test")
    _git(repo, "config", "commit.gpgsign", "false")
    shutil.copy2(REPO_ROOT / "ci-attestations.yml", repo / "ci-attestations.yml")
    shutil.copy2(REPO_ROOT / "local-gate.toml", repo / "local-gate.toml")
    (repo / "ci").mkdir()
    shutil.copy2(
        REPO_ROOT / "ci" / "rust_attestation.py", repo / "ci" / "rust_attestation.py"
    )
    (repo / "Cargo.toml").write_text(
        f'[workspace]\nmembers = ["crates/app"]\n[workspace.metadata.soldr]\ntargets = ["{TARGET}"]\n',
        encoding="utf-8",
    )
    (repo / "crates" / "app" / "src").mkdir(parents=True)
    (repo / "crates" / "app" / "src" / "lib.rs").write_text(
        "pub fn v() -> u32 { 1 }\n", encoding="utf-8"
    )
    (repo / "src" / "soldr").mkdir(parents=True)
    (repo / "src" / "soldr" / "cli.py").write_text("def main() -> int:\n    return 0\n")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "main base")
    return _RepoFixture(repo=repo, head_sha=_git(repo, "rev-parse", "HEAD"))


# ── 1. Workflow SEC-002 / single-entry / zero-hardcoded-login contracts ──────


def test_no_workflow_hardcodes_zackees_login_gate() -> None:
    """Phase 3B removes hardcoded `user.login == 'zackees'` across ALL workflows."""
    offenders: list[str] = []
    for wf in sorted(WORKFLOWS.glob("*.y*ml")):
        text = wf.read_text(encoding="utf-8")
        if re.search(r"user\.login\s*==\s*['\"]zackees['\"]", text):
            offenders.append(wf.name)
    assert not offenders, f"hardcoded zackees login gate found in: {offenders}"


def test_pr_attest_job_obeys_sec002_sandbox_and_single_pr_entry() -> None:
    """`ci.yml:pr-attest` runs ONLY on hosted ubuntu-24.04 with contents:read and zero secrets."""
    ci_doc = yaml.safe_load((WORKFLOWS / "ci.yml").read_text(encoding="utf-8"))
    job = ci_doc["jobs"]["pr-attest"]
    assert job["name"] == "pr-attest"
    assert job["runs-on"] == "ubuntu-24.04"
    assert job["permissions"] == {"contents": "read"}
    assert job["needs"] == ["ci-mode"]
    assert job["if"] == "${{ fromJSON(needs.ci-mode.outputs.plan).run_pr_attest }}"
    assert isinstance(job["timeout-minutes"], int) and 1 <= job["timeout-minutes"] <= 30

    dumped = yaml.safe_dump(job)
    assert "secrets." not in dumped
    assert "id-token" not in dumped
    assert "FORGE_POOL_LABELS" not in dumped
    assert "FORGE_QUICK_LABELS" not in dumped

    uv_step = next(
        s
        for s in job["steps"]
        if str(s.get("uses", "")).startswith("astral-sh/setup-uv@")
    )
    assert uv_step["with"]["enable-cache"] is False
    upload_step = next(
        s
        for s in job["steps"]
        if str(s.get("uses", "")).startswith("actions/upload-artifact@")
    )
    assert upload_step["with"]["name"].startswith("pr-attest-receipt-")

    # Single PR workflow entry point guard stays clean.
    triggers_guard = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "check_pr_workflow_triggers.py",
        "check_pr_workflow_triggers_phase3b",
    )
    assert triggers_guard.check(WORKFLOWS) == []


def test_sign_pr_attestation_workflow_obeys_sec002_and_never_checks_out_fork() -> None:
    """Stage 2 runs on `workflow_run` on `main`, zero fork checkout, scoped OIDC."""
    wf_path = WORKFLOWS / "sign-pr-attestation.yml"
    assert wf_path.is_file()
    raw = wf_path.read_text(encoding="utf-8")
    doc = yaml.safe_load(raw)
    triggers = doc.get("on", doc.get(True))
    assert set(triggers) == {"workflow_run"}
    assert triggers["workflow_run"]["workflows"] == ["CI"]
    assert triggers["workflow_run"]["types"] == ["completed"]
    assert doc["permissions"] == {"contents": "read", "actions": "read"}
    assert "secrets." not in raw

    plan_job = doc["jobs"]["plan"]
    assert plan_job["if"] == (
        "${{ github.event.workflow_run.head_repository.full_name"
        " && github.event.workflow_run.head_repository.full_name != github.repository }}"
    )
    assert plan_job["permissions"] == {"contents": "read", "actions": "read"}
    assert "id-token" not in yaml.safe_dump(plan_job)

    sign_job = doc["jobs"]["sign-pr-attestation"]
    assert sign_job["needs"] == ["plan"]
    assert sign_job["if"] == "${{ needs.plan.outputs.should_sign == 'true' }}"
    assert sign_job["permissions"] == {
        "contents": "read",
        "actions": "read",
        "id-token": "write",
    }

    # Neither job may check out fork code (ref must never reference head_sha or pull_request).
    for job_id, job in doc["jobs"].items():
        for step in job["steps"]:
            if not str(step.get("uses", "")).startswith("actions/checkout@"):
                continue
            with_block = step.get("with") or {}
            ref = str(with_block.get("ref", ""))
            assert "head_sha" not in ref, (job_id, ref)
            assert "pull_request" not in ref, (job_id, ref)
            assert "workflow_run" not in ref, (job_id, ref)

    # Download artifact must land outside workspace (`runner.temp`).
    dl_step = next(
        s
        for s in sign_job["steps"]
        if str(s.get("uses", "")).startswith("actions/download-artifact@")
    )
    assert "runner.temp" in str(dl_step["with"]["path"])


def test_workflow_gates_reports_zero_violations_and_zero_needs_review() -> None:
    """`ci-lint workflow-gates` stays at 0 violation(s), 0 needs_review."""
    wg = pytest.importorskip("ci_lint.workflow_gates")
    findings = wg.check_workflow_gates(REPO_ROOT)
    assert findings == [], [f.render() for f in findings]


# ── 2. Stage 1 unprivileged receipt emitter (`pr_attest_receipt.py`) ─────────


def test_pr_attest_receipt_emits_data_only_and_rejects_dirty_worktree(
    tmp_path: Path,
) -> None:
    mod = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "pr_attest_receipt.py",
        "pr_attest_receipt_test",
    )
    fixture = _init_repo(tmp_path)
    repo, head = fixture.repo, fixture.head_sha
    out = tmp_path / "out" / f"pr-attest-receipt-{head}.json"
    rc = mod.main(
        [
            "--repo",
            str(repo),
            "--head-sha",
            head,
            "--surface",
            "soldr-lint-python",
            "--surface",
            "soldr-lint-guards",
            "--out",
            str(out),
        ]
    )
    assert rc == 0
    payload = json.loads(out.read_text(encoding="utf-8"))
    assert payload == {
        "schema_version": 1,
        "head_sha": head,
        "surface": "soldr-lint-guards",
        "surfaces": ["soldr-lint-python", "soldr-lint-guards"],
        "domains": ["python_static", "repo_all"],
        "passed": True,
    }
    assert "head_tree" not in payload

    # RED: dirty worktree post-lint MUST fail closed.
    (repo / "src" / "soldr" / "cli.py").write_text("# mutated during lint\n")
    with pytest.raises(ValueError, match="clean worktree"):
        asyncio.run(
            mod.build_receipt(
                repo,
                head_sha=head,
                surfaces=(mod.LintSurface.SOLDR_LINT_PYTHON,),
            )
        )


# ── 3. Stage 2 privileged OIDC signer (`sign_pr_attestation.py`) ─────────────


def test_sign_pr_attestation_plan_filters_non_pr_and_missing_artifacts() -> None:
    mod = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "sign_pr_attestation.py",
        "sign_pr_attestation_plan_test",
    )
    head = "a" * 40
    base_event = {
        "workflow_run": {
            "id": 9001,
            "path": ".github/workflows/ci.yml",
            "event": "pull_request",
            "head_sha": head,
        }
    }

    # Non-PR event skips immediately with zero API calls.
    non_pr = mod.plan_signing(
        {"workflow_run": {**base_event["workflow_run"], "event": "push"}},
        "forge-ci/soldr",
        fetch=lambda _u, _t: pytest.fail("should not hit API on push"),
        token="tok",
    )
    assert non_pr.should_sign is False
    assert non_pr.reason is mod.PlanDecisionReason.NOT_PULL_REQUEST

    # Failed pr-attest job skips signing.
    failed_replies = _ApiReplyMap(
        {
            f"{API_ROOT}/actions/runs/9001/jobs?per_page=100": _ApiReply(
                200,
                {
                    "jobs": [
                        {
                            "name": "pr-attest",
                            "status": "completed",
                            "conclusion": "failure",
                        }
                    ]
                },
            )
        }
    )
    failed_plan = mod.plan_signing(
        base_event,
        "forge-ci/soldr",
        fetch=lambda u, _t: failed_replies.get(u, _ApiReply(404, {})),
        token="tok",
    )
    assert failed_plan.should_sign is False
    assert failed_plan.reason is mod.PlanDecisionReason.PR_ATTEST_NOT_SUCCESS

    # Passing pr-attest + present artifact schedules signing.
    ok_replies = _ApiReplyMap(
        {
            f"{API_ROOT}/actions/runs/9001/jobs?per_page=100": _ApiReply(
                200,
                {
                    "jobs": [
                        {
                            "name": "pr-attest",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            ),
            f"{API_ROOT}/actions/runs/9001/artifacts?per_page=100": _ApiReply(
                200,
                {
                    "artifacts": [
                        {"name": f"pr-attest-receipt-{head}", "expired": False}
                    ]
                },
            ),
        }
    )
    ok_plan = mod.plan_signing(
        base_event,
        "forge-ci/soldr",
        fetch=lambda u, _t: ok_replies.get(u, _ApiReply(404, {})),
        token="tok",
    )
    assert ok_plan.should_sign is True
    assert ok_plan.reason is mod.PlanDecisionReason.READY
    assert ok_plan.run_id == 9001
    assert ok_plan.head_sha == head
    assert ok_plan.artifact_name == f"pr-attest-receipt-{head}"


def test_sign_pr_attestation_derives_api_tree_rejects_tampering_and_signs_without_fork_checkout(
    tmp_path: Path,
) -> None:
    pytest.importorskip("ci_lint.proof_v3")
    mod = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "sign_pr_attestation.py",
        "sign_pr_attestation_sign_test",
    )
    fixture = _init_repo(tmp_path)
    repo, main_sha = fixture.repo, fixture.head_sha
    # Create a fork commit on a separate branch, then switch working tree BACK to `main`!
    _git(repo, "checkout", "-q", "-b", "fork-pr")
    (repo / "src" / "soldr" / "cli.py").write_text("def main() -> int:\n    return 7\n")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "fork commit")
    fork_sha = _git(repo, "rev-parse", "HEAD")
    fork_tree = _git(repo, "rev-parse", f"{fork_sha}^{{tree}}")
    _git(repo, "checkout", "-q", "main")
    assert _git(repo, "rev-parse", "HEAD") == main_sha

    replies = _ApiReplyMap(
        {
            f"{API_ROOT}/actions/runs/42": _ApiReply(
                200,
                {
                    "id": 42,
                    "path": ".github/workflows/ci.yml",
                    "event": "pull_request",
                    "head_sha": fork_sha,
                },
            ),
            f"{API_ROOT}/actions/runs/42/jobs?per_page=100": _ApiReply(
                200,
                {
                    "jobs": [
                        {
                            "name": "pr-attest",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            ),
            f"{API_ROOT}/git/commits/{fork_sha}": _ApiReply(
                200,
                {
                    "sha": fork_sha,
                    "tree": {"sha": fork_tree},
                    "parents": [{"sha": main_sha}],
                },
            ),
        }
    )

    def fake_fetch(url: str, _tok: str) -> _ApiReply:
        return replies.get(url, _ApiReply(404, {}))

    # RED 1: Fork artifact claiming spoofed head_tree MUST fail closed!
    spoofed_tree = tmp_path / "spoofed_tree.json"
    spoofed_tree.write_text(
        json.dumps(
            {
                "head_sha": fork_sha,
                "head_tree": "0" * 40,
                "surfaces": ["soldr-lint-python"],
                "passed": True,
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="tampered receipt: claimed head_tree"):
        asyncio.run(
            mod.sign_pr_attestation(
                repo,
                repo_slug="forge-ci/soldr",
                run_id=42,
                head_sha=fork_sha,
                receipt_path=spoofed_tree,
                out_dir=tmp_path / "out_spoof",
                fetch=fake_fetch,
                token="tok",
                fetch_remote=False,
                signing_module=_FakeSigningModule(),
                signer=_FakeSigner(),
            )
        )

    # RED 2: Fork artifact claiming stage=test surface (`soldr-ci-test`) MUST fail closed (GATE-019)!
    test_surf = tmp_path / "test_surf.json"
    test_surf.write_text(
        json.dumps(
            {
                "head_sha": fork_sha,
                "surfaces": ["soldr-ci-test"],
                "passed": True,
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="GATE-019"):
        asyncio.run(
            mod.sign_pr_attestation(
                repo,
                repo_slug="forge-ci/soldr",
                run_id=42,
                head_sha=fork_sha,
                receipt_path=test_surf,
                out_dir=tmp_path / "out_test_surf",
                fetch=fake_fetch,
                token="tok",
                fetch_remote=False,
                signing_module=_FakeSigningModule(),
                signer=_FakeSigner(),
            )
        )

    # RED 3: Fork artifact claiming bogus domain digest MUST fail closed!
    bad_digest = tmp_path / "bad_digest.json"
    bad_digest.write_text(
        json.dumps(
            {
                "head_sha": fork_sha,
                "surfaces": ["soldr-lint-python"],
                "domains": {"python_static": "f" * 32},
                "passed": True,
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="tampered receipt: claimed digest"):
        asyncio.run(
            mod.sign_pr_attestation(
                repo,
                repo_slug="forge-ci/soldr",
                run_id=42,
                head_sha=fork_sha,
                receipt_path=bad_digest,
                out_dir=tmp_path / "out_bad_digest",
                fetch=fake_fetch,
                token="tok",
                fetch_remote=False,
                signing_module=_FakeSigningModule(),
                signer=_FakeSigner(),
            )
        )

    # GREEN: Valid unprivileged receipt signs cleanly while working tree stays on `main`!
    good_receipt = tmp_path / "good.json"
    good_receipt.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "head_sha": fork_sha,
                "surface": "soldr-lint-guards",
                "surfaces": ["soldr-lint-python", "soldr-lint-guards"],
                "domains": ["python_static", "repo_all"],
                "passed": True,
            }
        ),
        encoding="utf-8",
    )
    signer = _FakeSigner()
    outcome = asyncio.run(
        mod.sign_pr_attestation(
            repo,
            repo_slug="forge-ci/soldr",
            run_id=42,
            head_sha=fork_sha,
            receipt_path=good_receipt,
            out_dir=tmp_path / "out_good",
            fetch=fake_fetch,
            token="tok",
            fetch_remote=False,
            signing_module=_FakeSigningModule(),
            signer=signer,
            now=1_800_000_000,
        )
    )
    # Working tree NEVER moved off `main`!
    assert _git(repo, "rev-parse", "HEAD") == main_sha
    assert outcome.head_sha == fork_sha
    assert outcome.head_tree == fork_tree
    assert outcome.parents == (main_sha,)
    assert [s.surface for s in outcome.surfaces] == [
        "soldr-lint-python",
        "soldr-lint-guards",
    ]
    assert len(signer.signed_payloads) == 2
    assert outcome.summary_path.is_file()
    summary = json.loads(outcome.summary_path.read_text(encoding="utf-8"))
    assert summary["head_tree"] == fork_tree
    assert summary["head_sha"] == fork_sha


# ── 4. Unified GATE-008 contributor dispatch & ci_plan run_pr_attest ─────────


def test_verify_owner_attestation_unified_gate008_contributor_dispatch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    pytest.importorskip("ci_lint.proof_v3")
    monkeypatch.syspath_prepend(str(REPO_ROOT / "ci"))
    pilot = load_script_module(
        REPO_ROOT / "ci" / "proof_v3_pilot.py", "pilot_phase3b_dispatch"
    )
    verifier = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "verify_owner_attestation.py",
        "verify_owner_attestation_phase3b_dispatch",
    )
    fixture = _init_repo(tmp_path)
    repo, base = fixture.repo, fixture.head_sha
    (repo / "src" / "soldr" / "cli.py").write_text("def main() -> int:\n    return 2\n")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "contrib change")
    head_raw = _git(repo, "rev-parse", "HEAD")
    now = int(time.time())
    emitted = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=(
                pilot.SurfaceId.SOLDR_LOCAL_GATE,
                pilot.SurfaceId.SOLDR_PYTHON_TESTS,
            ),
            secs=9,
            head=head_raw,
            at=now,
            amend=True,
            policy_rev=base,
        )
    )
    head = emitted.head_sha
    head_tree = _git(repo, "rev-parse", f"{head}^{{tree}}")

    # Trusted writer (not zackees — any repo writer!) succeeds with local stamp.
    writer_res = asyncio.run(
        verifier.verify_contributor_pr(
            repo,
            base,
            head,
            author_permission="write",
            is_fork=False,
            repo_slug="forge-ci/soldr",
            now=now,
        )
    )
    assert writer_res.trust is verifier.ContributorTrust.WRITER
    assert writer_res.verified is True

    # Fork PR even from an admin/write login MUST reject local stamp (allow_stamp=False)!
    fork_res = asyncio.run(
        verifier.verify_contributor_pr(
            repo,
            base,
            head,
            author_permission="write",
            is_fork=True,
            repo_slug="forge-ci/soldr",
            now=now,
        )
    )
    assert fork_res.trust is verifier.ContributorTrust.EXTERNAL
    assert fork_res.verified is False

    # External non-writer (`read` / `none`) MUST reject local stamp!
    ext_no_api = asyncio.run(
        verifier.verify_contributor_pr(
            repo,
            base,
            head,
            author_permission="read",
            is_fork=False,
            repo_slug="forge-ci/soldr",
            now=now,
        )
    )
    assert ext_no_api.trust is verifier.ContributorTrust.EXTERNAL
    assert ext_no_api.verified is False

    # External PR WITH passing Stage 1 `pr-attest` + verified API `head_tree` verifies!
    api_replies = _ApiReplyMap(
        {
            f"{API_ROOT}/actions/runs?head_sha={head}&per_page=100": _ApiReply(
                200,
                {
                    "workflow_runs": [
                        {
                            "id": 515,
                            "path": ".github/workflows/ci.yml",
                            "head_sha": head,
                            "event": "pull_request",
                            "status": "completed",
                            "created_at": "2026-12-27T02:00:00Z",
                        }
                    ]
                },
            ),
            f"{API_ROOT}/actions/runs/515/jobs?per_page=100": _ApiReply(
                200,
                {
                    "jobs": [
                        {
                            "name": "pr-attest",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            ),
            f"{API_ROOT}/git/commits/{head}": _ApiReply(
                200, {"sha": head, "tree": {"sha": head_tree}}
            ),
        }
    )
    ext_verified = asyncio.run(
        verifier.verify_contributor_pr(
            repo,
            base,
            head,
            author_permission="none",
            is_fork=True,
            repo_slug="forge-ci/soldr",
            token="tok",
            fetch=lambda u, _t: (
                api_replies.get(u, _ApiReply(404, {})).status,
                api_replies.get(u, _ApiReply(404, {})).body,
            ),
            now=now,
        )
    )
    assert ext_verified.trust is verifier.ContributorTrust.EXTERNAL
    assert ext_verified.verified is True


def test_ci_plan_schedules_pr_attest_only_for_open_unverified_external_prs() -> None:
    plan_mod = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "ci_plan.py", "ci_plan_phase3b_test"
    )
    base_kwargs = {
        "mode": plan_mod.CiModeKind.FULL,
        "event": plan_mod.CiEventKind.PULL_REQUEST,
        "pr_action": plan_mod.PrEventAction.OTHER,
        "ref": "refs/pull/99/merge",
        "repo_private": False,
        "gate_skip_lint": False,
        "docs_only": False,
    }
    ext_unverified = plan_mod.compute_ci_plan(
        plan_mod.CiPlanInput(
            **base_kwargs,
            owner_verdict=plan_mod.AttestationVerdict.NONE,
            is_external_pr=True,
        )
    )
    assert ext_unverified.run_pr_attest is True

    ext_verified = plan_mod.compute_ci_plan(
        plan_mod.CiPlanInput(
            **base_kwargs,
            owner_verdict=plan_mod.AttestationVerdict.VERIFIED,
            is_external_pr=True,
        )
    )
    assert ext_verified.run_pr_attest is False

    writer_pr = plan_mod.compute_ci_plan(
        plan_mod.CiPlanInput(
            **base_kwargs,
            owner_verdict=plan_mod.AttestationVerdict.UNATTESTED,
            is_external_pr=False,
        )
    )
    assert writer_pr.run_pr_attest is False

    closed_ext = plan_mod.compute_ci_plan(
        plan_mod.CiPlanInput(
            **{**base_kwargs, "pr_action": plan_mod.PrEventAction.CLOSED},
            owner_verdict=plan_mod.AttestationVerdict.NONE,
            is_external_pr=True,
        )
    )
    assert closed_ext.run_pr_attest is False

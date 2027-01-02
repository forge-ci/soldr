"""RED -> GREEN tests for Phase 3A of forge-ci/soldr#5579 (`Ci-Proof:` v3 pilot).

Verifies byte-for-byte parity with `ci_lint.proof_v3@f0ce2630`:
- `ci-attestations.yml` dual v1/v2 + v3 `domains:` / `surfaces:` schema parsing
- Compact 1-line `Ci-Proof:` trailer <= 512 B (vs 21-65 lines / ~6.3 KB legacy)
- Dual verification of v3, legacy v1/v2, stacked-commit Git-DAG inheritance,
  and squash-merged `origin/main` protected base anchors (#5557)
- Fail-closed rejection of tampered/malformed trailers, dirty Rust/`Cargo.toml`/
  `include_str!` edits, `GATE-019` local test-surface stamps, forged fork stamps,
  and tampered external-PR artifact payloads
- Safe 2-stage external-contributor OIDC receipt verification
"""

from __future__ import annotations

import asyncio
import json
import shutil
import time
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
import yaml
from conftest import load_script_module

from soldr._process import run_captured

if TYPE_CHECKING:
    from ci._tools import AsyncCommandOutcome, AsyncInvocationPlan

REPO_ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-linux-gnu"
BUNDLE_SHA = "ab" * 32
API_ROOT = "https://api.github.com/repos/forge-ci/soldr"


def _git(repo: Path, *args: str) -> str:
    res = run_captured(["git", *args], cwd=repo, capture_output=True, text=True)
    assert res.returncode == 0, res.stderr
    return res.stdout.strip()


@dataclass(frozen=True)
class PilotRepo:
    root: Path
    base: str


@dataclass(frozen=True)
class ApiReply:
    status: int
    body: object


class _ApiReplyMap(dict[str, ApiReply]):
    """URL -> API reply map for external PR tests (PY-002)."""


def _init_pilot_repo(tmp_path: Path) -> PilotRepo:
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    _git(repo, "config", "user.name", "Pilot Test")
    _git(repo, "config", "user.email", "pilot@example.test")
    _git(repo, "config", "commit.gpgsign", "false")
    # These short-lived repos switch branches and commit in rapid succession.
    # Detached auto-maintenance can race the next proof scan and leave a
    # missing tree looking like changes to every domain. Keep objects loose.
    _git(repo, "config", "maintenance.auto", "false")
    _git(repo, "config", "gc.auto", "0")
    shutil.copy2(REPO_ROOT / "ci-attestations.yml", repo / "ci-attestations.yml")
    shutil.copy2(REPO_ROOT / "local-gate.toml", repo / "local-gate.toml")
    (repo / "ci").mkdir()
    shutil.copy2(
        REPO_ROOT / "ci" / "rust_attestation.py",
        repo / "ci" / "rust_attestation.py",
    )
    (repo / "Cargo.toml").write_text(
        f'[workspace]\nmembers = ["crates/app"]\n[workspace.metadata.soldr]\ntargets = ["{TARGET}"]\n',
        encoding="utf-8",
    )
    (repo / "crates" / "app" / "src").mkdir(parents=True)
    (repo / "crates" / "app" / "src" / "lib.rs").write_text(
        'pub const ENV_PY: &str = include_str!("../../../src/soldr/_env.py");\n'
        "pub fn version() -> u32 { 1 }\n",
        encoding="utf-8",
    )
    (repo / "src" / "soldr").mkdir(parents=True)
    (repo / "src" / "soldr" / "_env.py").write_text("ENV = 1\n", encoding="utf-8")
    (repo / "src" / "soldr" / "cli.py").write_text(
        "def run() -> int:\n    return 0\n", encoding="utf-8"
    )
    (repo / "docs").mkdir()
    (repo / "docs" / "guide.md").write_text("# Guide v1\n", encoding="utf-8")
    (repo / ".github" / "workflows").mkdir(parents=True)
    (repo / ".github" / "workflows" / "ci.yml").write_text(
        "name: CI\n", encoding="utf-8"
    )
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "base")
    _git(repo, "rev-parse", "--verify", "HEAD^{tree}")
    base = _git(repo, "rev-parse", "HEAD")
    return PilotRepo(root=repo, base=base)


def _commit_files(repo: Path, message: str, files: dict[str, str]) -> str:
    for rel, content in files.items():
        path = repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", message)
    _git(repo, "rev-parse", "--verify", "HEAD^{tree}")
    return _git(repo, "rev-parse", "HEAD")


def _load_pilot(monkeypatch: pytest.MonkeyPatch):
    monkeypatch.syspath_prepend(str(REPO_ROOT / "ci"))
    return load_script_module("ci/proof_v3_pilot.py", "soldr_proof_v3_pilot")


def _load_verifier():
    return load_script_module(
        ".github/scripts/verify_owner_attestation.py",
        "soldr_verify_owner_attestation_v3",
    )


def _load_external():
    return load_script_module(
        ".github/scripts/owner_external_attestation.py",
        "soldr_owner_external_attestation_v3",
    )


def test_ci_attestations_yml_parses_cleanly_for_both_v1_and_v3() -> None:
    attest = pytest.importorskip("ci_lint.attestations")
    gate_push = pytest.importorskip("ci_lint.gate_push_prooft")
    text = (REPO_ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    loaded = attest.parse_definition(text)
    assert loaded.findings == [], loaded.findings
    assert loaded.definition is not None
    defn = loaded.definition
    # Legacy v1 gates and jobs stay intact.
    assert defn.version == 1
    assert defn.gate("rust/all/ci-static") is not None
    assert defn.gate("rust/all/unchanged") is not None
    assert defn.gate("python/all/pyrighter") is not None
    assert defn.job("ci.yml:lint") is not None
    # Additive v3 domains and surfaces parse cleanly.
    policy = defn.proof_policy
    assert policy is not None
    assert {dom.name for dom in policy.domains} == {
        "rust_workspace",
        "rust_platform",
        "rust_ui",
        "wheel_packaging",
        "python_static",
        "python_tests",
        "workflows",
        "docs",
        "repo_all",
    }
    assert {surf.name for surf in policy.surfaces} == {
        "soldr-lint-rust",
        "soldr-lint-python",
        "soldr-lint-guards",
        "soldr-python-tests",
        "soldr-local-gate",
        "soldr-ci-test",
    }
    assert set(policy.jobs()) == {"ci.yml:lint", "ci.yml:python-tests"}
    assert policy.required_domains_for_job("ci.yml:lint") == (
        "rust_workspace",
        "python_static",
        "repo_all",
    )
    assert policy.required_domains_for_job("ci.yml:python-tests") == ("python_tests",)
    assert set(defn.all_skip_jobs()) == {"ci.yml:lint", "ci.yml:python-tests"}
    assert defn.gate("python/all/pytest") is not None
    assert defn.gate("python/all/pytest-unchanged") is not None
    # GATE-019: local lanes/gates stay lint-only; soldr-ci-test has no proves-jobs.
    ci_test_surface = policy.surface("soldr-ci-test")
    assert ci_test_surface is not None
    assert ci_test_surface.stage == "test"
    assert ci_test_surface.proves_jobs == ()
    assert gate_push.check_gate_019(REPO_ROOT) == []


def test_python_proof_inputs_match_pinned_verifier(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    attest = pytest.importorskip("ci_lint.attestations")
    proof = pytest.importorskip("ci_lint.proof_v3")
    pilot = _load_pilot(monkeypatch)
    policy = attest.parse_definition(
        (REPO_ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    ).definition.proof_policy
    assert (
        pilot.python_test_attestation.MANDATORY_PYTHON_STATIC_FILES
        == proof.MANDATORY_PYTHON_INPUTS
    )
    for name in (pilot.DomainId.PYTHON_TESTS, pilot.DomainId.PYTHON_STATIC):
        domain = policy.domain(pilot.domain_id_wire(name))
        for path in (
            ".config/nextest.toml",
            ".basedpyright/baseline.json",
            "ci/py_lint_baseline.json",
            "install.sh",
            "bench/run_comparison.sh",
            "perf/lib/common.sh",
            "docs/guide.md",
            "crates/app/src/lib.rs",
            "notes/design.md",
        ):
            assert pilot._path_in_domain_offline(
                path, name, frozenset()
            ) == proof.path_in_domain(path, domain), (name, path)


def test_compact_trailer_is_single_line_under_512_bytes_and_matches_ci_lint(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    proof_v3 = pytest.importorskip("ci_lint.proof_v3")
    attest = pytest.importorskip("ci_lint.attestations")
    pilot = _load_pilot(monkeypatch)
    pilot_repo = _init_pilot_repo(tmp_path)
    repo, base = pilot_repo.root, pilot_repo.base
    head = _commit_files(
        repo,
        "feat: update rust lib",
        {"crates/app/src/lib.rs": "pub fn version() -> u32 { 2 }\n"},
    )
    loaded = attest.load_definition(repo, rev=base)
    assert loaded is not None and loaded.definition is not None
    policy = loaded.definition.proof_policy
    assert policy is not None

    # Byte-for-byte domain digest parity between offline stdlib helper and ci_lint.proof_v3.
    for dom_id in pilot.DomainId:
        dom_def = policy.domain(pilot.domain_id_wire(dom_id))
        assert dom_def is not None
        expected = proof_v3.compute_domain_digest(repo, head, dom_def)
        offline = asyncio.run(pilot._compute_domain_digest_offline(repo, head, dom_id))
        assert offline == expected, dom_id

    now = int(time.time())
    for surface in pilot.SurfaceId:
        built = asyncio.run(
            pilot.build_compact_proof(
                repo,
                head,
                surface,
                secs=12,
                host="linux-x86_64",
                at=now,
                policy_rev=base,
            )
        )
        trailer = built.trailer_line()
        assert len(trailer.splitlines()) == 1
        assert built.byte_length() <= 512, (surface, built.byte_length(), trailer)
        # Exact byte-for-byte match against ci_lint.proof_v3.make_proof:
        surf_def = policy.surface(pilot.surface_id_wire(surface))
        assert surf_def is not None
        ref = proof_v3.make_proof(
            surf_def.name,
            cmd=surf_def.canonical_cmd,
            domains=tuple(
                proof_v3.DomainDigest(d.domain, d.digest) for d in built.domains
            ),
            tree=built.tree,
            parents=built.parents,
            scope=built.scope,
            secs=built.secs,
            host=built.host,
            at=built.at,
        )
        assert trailer == ref.trailer()
        assert attest.parse_trailers(f"msg\n\n{trailer}\n") == []
        assert attest.unreadable_records(f"msg\n\n{trailer}\n") == ()


def test_dual_verification_accepts_v3_legacy_stacked_dag_and_squash_anchor(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    attest = pytest.importorskip("ci_lint.attestations")
    pilot = _load_pilot(monkeypatch)
    verifier = _load_verifier()
    pilot_repo = _init_pilot_repo(tmp_path)
    repo, base = pilot_repo.root, pilot_repo.base
    # Mark base as squash-merged origin/main (no trailers on M0, #5557).
    _git(repo, "update-ref", "refs/remotes/origin/main", base)
    now = int(time.time())

    # 1. Single-commit v3 proof (soldr-local-gate + soldr-python-tests, <= 512 B each)
    # passes dual verifier; omitting soldr-python-tests fails closed when Python changed.
    c1 = _commit_files(
        repo,
        "c1: rust + python edit",
        {
            "crates/app/src/lib.rs": (
                'pub const ENV_PY: &str = include_str!("../../../src/soldr/_env.py");\n'
                "pub fn version() -> u32 { 3 }\n"
            ),
            "src/soldr/cli.py": "def run() -> int:\n    return 1\n",
        },
    )
    emitted_lint_only = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=(pilot.SurfaceId.SOLDR_LOCAL_GATE,),
            secs=11,
            head=c1,
            at=now,
            amend=True,
            policy_rev=base,
        )
    )
    assert asyncio.run(
        verifier.verify(repo, base, emitted_lint_only.head_sha, now=now)
    ), "missing soldr-python-tests proof must fail closed when Python changed"
    emitted = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=(
                pilot.SurfaceId.SOLDR_LOCAL_GATE,
                pilot.SurfaceId.SOLDR_PYTHON_TESTS,
            ),
            secs=11,
            head=emitted_lint_only.head_sha,
            at=now,
            amend=True,
            policy_rev=base,
        )
    )
    assert len(emitted.trailers) == 2
    assert emitted.max_trailer_bytes <= 512
    c1_stamped = emitted.head_sha
    res_c1 = asyncio.run(
        pilot.verify_commit_dual(
            repo,
            base,
            c1_stamped,
            now=now,
            required_jobs=(pilot.DEFAULT_LINT_JOB, pilot.PYTHON_TESTS_JOB),
        )
    )
    assert res_c1.outcome is pilot.ProofVerificationOutcome.VERIFIED_V3
    assert asyncio.run(verifier.verify(repo, base, c1_stamped, now=now)) == []

    # 2. Stacked commit C2 touching ONLY non-embedded Python + docs inherits rust_workspace!
    c2 = _commit_files(
        repo,
        "c2: non-embedded py + docs",
        {
            "src/soldr/cli.py": "def run() -> int:\n    return 2\n",
            "docs/guide.md": "# Guide v2\n",
        },
    )
    emitted_c2 = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=pilot.select_surfaces_for_push(
                rust_unchanged=True, python_changed=True, python_tests_unchanged=False
            ),
            secs=4,
            head=c2,
            at=now,
            amend=True,
            policy_rev=base,
        )
    )
    c2_stamped = emitted_c2.head_sha
    res_c2 = asyncio.run(
        pilot.verify_commit_dual(
            repo,
            base,
            c2_stamped,
            now=now,
            required_jobs=(pilot.DEFAULT_LINT_JOB, pilot.PYTHON_TESTS_JOB),
        )
    )
    assert res_c2.outcome is pilot.ProofVerificationOutcome.VERIFIED_V3
    assert "rust_workspace" in res_c2.satisfied_domains
    assert "python_tests" in res_c2.satisfied_domains
    assert asyncio.run(verifier.verify(repo, base, c2_stamped, now=now)) == []

    # 3. Squash-merged origin/main base anchor (#5557): unscanned note off M0
    # proves only `soldr-lint-guards` (1 line <= 512 B) and inherits rust + python + python_tests from M0!
    _git(repo, "checkout", "-q", "-b", "docs-off-squash-main", base)
    d1 = _commit_files(repo, "docs: clarify design", {"DESIGN_PHASE1.md": "# Draft\n"})
    emitted_d1 = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=pilot.select_surfaces_for_push(
                rust_unchanged=True, python_changed=False, python_tests_unchanged=True
            ),
            secs=2,
            head=d1,
            at=now,
            amend=True,
            policy_rev=base,
        )
    )
    assert len(emitted_d1.trailers) == 1
    assert emitted_d1.max_trailer_bytes <= 512
    res_d1 = asyncio.run(
        pilot.verify_commit_dual(
            repo,
            base,
            emitted_d1.head_sha,
            now=now,
            required_jobs=(pilot.DEFAULT_LINT_JOB, pilot.PYTHON_TESTS_JOB),
        )
    )
    assert res_d1.outcome is pilot.ProofVerificationOutcome.VERIFIED_V3
    assert res_d1.anchor_kind is pilot.AnchorSourceKind.LOCAL_ORIGIN_BASE
    assert asyncio.run(verifier.verify(repo, base, emitted_d1.head_sha, now=now)) == []

    # 4. Legacy v1 Ci-Attestation branch off base remains 100% accepted!
    _git(repo, "checkout", "-q", "-b", "legacy-v1-branch", base)
    leg = _commit_files(
        repo,
        "legacy: update rust",
        {"crates/app/src/lib.rs": "pub fn version() -> u32 { 9 }\n"},
    )
    leg_tree = _git(repo, "rev-parse", f"{leg}^{{tree}}")
    leg_trailers = [
        attest.make(
            gate,
            tree=leg_tree,
            parents=(base,),
            lane=lane,
            key="",
            via="run",
            secs=5,
            at=now,
        ).trailer()
        for gate, lane in (
            (f"rust/{TARGET}/clippy", "rust"),
            (f"rust/{TARGET}/dylint", "rust"),
            ("general/all/lint-policy", "rust"),
            ("python/all/unchanged", "py-static"),
            ("python/all/pytest", "guards"),
        )
    ]
    _git(
        repo,
        "commit",
        "--amend",
        "-qm",
        "legacy: update rust\n\n" + "\n".join(leg_trailers),
    )
    leg_stamped = _git(repo, "rev-parse", "HEAD")
    assert asyncio.run(verifier.verify(repo, base, leg_stamped, now=now)) == []


@pytest.mark.parametrize(
    ("dirty_path", "dirty_content"),
    [
        ("crates/app/src/lib.rs", "pub fn version() -> u32 { 999 }\n"),
        (
            "Cargo.toml",
            f'[workspace]\nmembers = ["crates/app"]\n# dirty\n[workspace.metadata.soldr]\ntargets = ["{TARGET}"]\n',
        ),
        ("src/soldr/_env.py", "ENV = 999  # embedded via include_str!\n"),
    ],
)
def test_dirty_rust_or_include_str_edit_fails_closed(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    dirty_path: str,
    dirty_content: str,
) -> None:
    pytest.importorskip("ci_lint.proof_v3")
    pilot = _load_pilot(monkeypatch)
    verifier = _load_verifier()
    pilot_repo = _init_pilot_repo(tmp_path)
    repo, base = pilot_repo.root, pilot_repo.base
    now = int(time.time())

    c1 = _commit_files(
        repo,
        "c1: clean attested",
        {"docs/guide.md": "# Guide c1\n"},
    )
    asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=(pilot.SurfaceId.SOLDR_LOCAL_GATE,),
            secs=10,
            head=c1,
            at=now,
            amend=True,
            policy_rev=base,
        )
    )

    # C2 mutates a Rust / Cargo.toml / include_str! file but stamps only py+guards!
    c2 = _commit_files(repo, f"c2: dirty {dirty_path}", {dirty_path: dirty_content})
    emitted_c2 = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=(
                pilot.SurfaceId.SOLDR_LINT_PYTHON,
                pilot.SurfaceId.SOLDR_LINT_GUARDS,
            ),
            secs=3,
            head=c2,
            at=now,
            amend=True,
            policy_rev=base,
        )
    )
    res = asyncio.run(
        pilot.verify_commit_dual(repo, base, emitted_c2.head_sha, now=now)
    )
    assert res.outcome is not pilot.ProofVerificationOutcome.VERIFIED_V3
    assert "rust_workspace" not in res.satisfied_domains
    failures = asyncio.run(verifier.verify(repo, base, emitted_c2.head_sha, now=now))
    assert failures, f"expected fail-closed rejection for dirty {dirty_path}"


def test_tampered_and_malformed_trailers_and_test_stage_stamp_fail_closed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    pytest.importorskip("ci_lint.proof_v3")
    pilot = _load_pilot(monkeypatch)
    verifier = _load_verifier()
    pilot_repo = _init_pilot_repo(tmp_path)
    repo, base = pilot_repo.root, pilot_repo.base
    now = int(time.time())

    # 1. Tampered Ci-Proof stamp fails closed.
    c1 = _commit_files(repo, "tampered", {"docs/guide.md": "# tampered\n"})
    proof = asyncio.run(
        pilot.build_compact_proof(
            repo, c1, pilot.SurfaceId.SOLDR_LOCAL_GATE, secs=10, at=now, policy_rev=base
        )
    )
    obj = json.loads(proof.compact_json())
    obj["secs"] = 999
    tampered_line = "Ci-Proof: " + json.dumps(
        obj, sort_keys=True, separators=(",", ":")
    )
    _git(repo, "commit", "--amend", "-qm", f"tampered\n\n{tampered_line}")
    tampered_sha = _git(repo, "rev-parse", "HEAD")
    res_tampered = asyncio.run(
        pilot.verify_commit_dual(repo, base, tampered_sha, now=now)
    )
    assert res_tampered.outcome is pilot.ProofVerificationOutcome.REJECTED
    assert asyncio.run(verifier.verify(repo, base, tampered_sha, now=now))

    # 2. Truncated/malformed Ci-Proof fails closed.
    _git(repo, "checkout", "-q", "-b", "malformed", base)
    _commit_files(repo, "malformed", {"docs/guide.md": "# broken\n"})
    _git(repo, "commit", "--amend", "-qm", 'malformed\n\nCi-Proof: {"v":3')
    bad_sha = _git(repo, "rev-parse", "HEAD")
    res_bad = asyncio.run(pilot.verify_commit_dual(repo, base, bad_sha, now=now))
    assert res_bad.outcome is pilot.ProofVerificationOutcome.REJECTED
    assert asyncio.run(verifier.verify(repo, base, bad_sha, now=now))

    # 3. GATE-019: local stamp on stage=test surface (`soldr-ci-test`) fails closed.
    _git(repo, "checkout", "-q", "-b", "test-stage", base)
    c_test = _commit_files(repo, "test surf", {"docs/guide.md": "# test\n"})
    emitted_test = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=(pilot.SurfaceId.SOLDR_CI_TEST,),
            secs=10,
            head=c_test,
            at=now,
            amend=True,
            policy_rev=base,
        )
    )
    res_test = asyncio.run(
        pilot.verify_commit_dual(repo, base, emitted_test.head_sha, now=now)
    )
    assert res_test.outcome is pilot.ProofVerificationOutcome.REJECTED
    assert asyncio.run(verifier.verify(repo, base, emitted_test.head_sha, now=now))


def test_external_pr_forged_stamp_rejected_and_oidc_receipt_verified(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    proof_v3 = pytest.importorskip("ci_lint.proof_v3")
    pilot = _load_pilot(monkeypatch)
    verifier = _load_verifier()
    external = _load_external()
    pilot_repo = _init_pilot_repo(tmp_path)
    repo, base = pilot_repo.root, pilot_repo.base
    now = int(time.time())

    head = _commit_files(
        repo,
        "external pr",
        {"crates/app/src/lib.rs": "pub fn version() -> u32 { 42 }\n"},
    )
    emitted = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=(pilot.SurfaceId.SOLDR_LOCAL_GATE,),
            secs=8,
            head=head,
            at=now,
            amend=True,
            policy_rev=base,
        )
    )
    head_sha = emitted.head_sha
    head_tree = _git(repo, "rev-parse", f"{head_sha}^{{tree}}")

    # RED: Forged local stamp on external/fork PR (allow_stamp=False) MUST fail closed!
    fork_res = asyncio.run(
        pilot.verify_commit_dual(repo, base, head_sha, allow_stamp=False, now=now)
    )
    assert fork_res.outcome is pilot.ProofVerificationOutcome.REJECTED
    assert asyncio.run(
        verifier.verify(repo, base, head_sha, allow_stamp=False, now=now)
    )

    # Mock GitHub API responses for 2-stage pr-attest + workflow_run OIDC receipt.
    responses = _ApiReplyMap(
        {
            f"{API_ROOT}/actions/runs?head_sha={head_sha}&per_page=100": ApiReply(
                200,
                {
                    "workflow_runs": [
                        {
                            "id": 777,
                            "path": ".github/workflows/ci.yml",
                            "head_sha": head_sha,
                            "event": "pull_request",
                            "status": "completed",
                            "created_at": "2026-12-27T01:00:00Z",
                        }
                    ]
                },
            ),
            f"{API_ROOT}/actions/runs/777/jobs?per_page=100": ApiReply(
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
            f"{API_ROOT}/git/commits/{head_sha}": ApiReply(
                200,
                {"sha": head_sha, "tree": {"sha": head_tree}},
            ),
        }
    )

    def fake_fetch(url: str, _token: str) -> object:
        reply = responses.get(url, ApiReply(404, {"message": "Not Found"}))
        return (reply.status, reply.body)

    def fake_oidc(
        bundle: str, slug: str, tree: str, surface: str, _domains: object
    ) -> object:
        ok = (
            bundle == BUNDLE_SHA
            and slug == "forge-ci/soldr"
            and tree == head_tree
            and surface == "soldr-local-gate"
        )
        return proof_v3.OidcBundleCheck(ok, now, "ok" if ok else "mismatch")

    # RED: Tampered fork artifact claiming wrong head_tree MUST fail closed!
    tampered_failures = asyncio.run(
        external.verify_external_pr(
            verifier,
            repo,
            "forge-ci/soldr",
            base,
            head_sha,
            surface_name="soldr-local-gate",
            fetch=fake_fetch,
            token="tok",
            bundle_sha256=BUNDLE_SHA,
            claimed=external.ExternalReceiptClaim(head_tree="0" * 40),
            oidc_verifier=fake_oidc,
            now=now,
        )
    )
    assert tampered_failures

    # GREEN: Valid 2-stage OIDC receipt bound to API-derived head_tree verifies!
    ok_failures = asyncio.run(
        external.verify_external_pr(
            verifier,
            repo,
            "forge-ci/soldr",
            base,
            head_sha,
            surface_name="soldr-local-gate",
            fetch=fake_fetch,
            token="tok",
            bundle_sha256=BUNDLE_SHA,
            oidc_verifier=fake_oidc,
            now=now,
        )
    )
    assert ok_failures == []

    # Pilot wrapper also verifies the exact same external OIDC receipt cleanly.
    pilot_check = pilot.verify_external_pr_receipt(
        repo,
        "forge-ci/soldr",
        head_sha,
        base_sha=base,
        surface=pilot.SurfaceId.SOLDR_LOCAL_GATE,
        fetch=fake_fetch,
        token="tok",
        bundle_sha256=BUNDLE_SHA,
        oidc_verifier=fake_oidc,
        now=now,
    )
    assert pilot_check.ok and pilot_check.receipt is not None
    dual_ext = asyncio.run(
        pilot.verify_commit_dual(
            repo,
            base,
            head_sha,
            allow_stamp=False,
            external_receipts=(pilot_check.receipt,),
            now=now,
        )
    )
    assert dual_ext.outcome is pilot.ProofVerificationOutcome.VERIFIED_EXTERNAL_OIDC


def test_verifier_redacts_ci_proof_trailers_in_diagnostics() -> None:
    verifier = _load_verifier()
    raw = (
        'bad-stamp: Ci-Proof: {"at":1,"auth":{"kind":"stamp",'
        '"val":"0123456789abcdef0123456789abcdef"},"v":3}'
    )
    sanitized = verifier.sanitize_receipt_detail(raw)
    assert "Ci-Proof:" not in sanitized
    assert "0123456789abcdef0123456789abcdef" not in sanitized
    assert "[redacted]" in sanitized


def test_embedded_rust_paths_uses_bounded_batch_git_calls(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """_embedded_rust_paths must use O(1) git grep + cat-file --batch, never O(N) git show."""
    pilot = _load_pilot(monkeypatch)
    pilot_repo = _init_pilot_repo(tmp_path)
    repo = pilot_repo.root

    # Add 25 .rs files (only 2 contain include_str!/include_bytes!) plus an embedded asset.
    extra_files = {
        "assets/banner.txt": "hello\n",
        "assets/bytes.bin": "raw-bytes\n",
        "crates/app/src/with_bytes.rs": (
            'pub const DATA: &[u8] = include_bytes!("../../../assets/bytes.bin");\n'
        ),
        "crates/app/src/with_str.rs": (
            '// include_str!("../../../docs/guide.md") commented out\n'
            'pub const BANNER: &str = include_str!("../../../assets/banner.txt");\n'
        ),
    }
    for idx in range(23):
        extra_files[f"crates/app/src/mod_{idx}.rs"] = (
            f"pub fn f_{idx}() -> u32 {{ {idx} }}\n"
        )
    head = _commit_files(repo, "add many rs files", extra_files)
    entries = asyncio.run(pilot._ls_tree(repo, head))

    git_calls: list[list[str]] = []
    real_transport = pilot._git_transport

    async def spy_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        git_calls.append([str(part) for part in plan.argv])
        return await real_transport(plan)

    embedded = asyncio.run(
        pilot._embedded_rust_paths(repo, head, entries, transport=spy_transport)
    )

    assert embedded == frozenset(
        {"src/soldr/_env.py", "assets/banner.txt", "assets/bytes.bin"}
    )
    assert len(git_calls) == 2, (
        f"expected 2 git calls (grep + cat-file), got {git_calls}"
    )
    assert "grep" in git_calls[0]
    assert "cat-file" in git_calls[1] and "--batch" in git_calls[1]
    assert all("show" not in call for call in git_calls)

    # Also verify clean empty return (1 git grep call, 0 cat-file calls) when no .rs matches.
    no_inc_head = _commit_files(
        repo,
        "remove all include macros",
        {
            "crates/app/src/lib.rs": "pub fn version() -> u32 { 9 }\n",
            "crates/app/src/with_bytes.rs": "pub fn empty_bytes() {}\n",
            "crates/app/src/with_str.rs": "pub fn empty_str() {}\n",
        },
    )
    no_inc_entries = asyncio.run(pilot._ls_tree(repo, no_inc_head))
    git_calls.clear()
    assert (
        asyncio.run(
            pilot._embedded_rust_paths(
                repo, no_inc_head, no_inc_entries, transport=spy_transport
            )
        )
        == frozenset()
    )
    assert len(git_calls) == 1 and "grep" in git_calls[0]


def test_fine_grained_v3_domains_declared_and_digests_isolated(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """soldr#5826: additive rust_platform, rust_ui, and wheel_packaging domains
    preserve existing domains and isolate input digests accurately."""
    pilot = _load_pilot(monkeypatch)
    doc = yaml.safe_load(
        (REPO_ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    )
    domains = doc["domains"]
    for existing in (
        "rust_workspace",
        "python_static",
        "python_tests",
        "workflows",
        "docs",
        "repo_all",
    ):
        assert existing in domains
    assert domains["rust_platform"]["inputs"] == [
        "crates/soldr-platform/**",
        "crates/soldr-fetch/src/fetch/*_sysroot.rs",
        "crates/soldr-fetch/src/fetch/*_toolchain*.rs",
        "crates/soldr-cli/src/target_lifecycle/**",
        "Cargo.lock",
        "rust-toolchain.toml",
    ]
    assert domains["rust_ui"]["inputs"] == ["crates/soldr-ui/**"]
    assert domains["wheel_packaging"]["inputs"] == [
        "pyproject.toml",
        "src/soldr/**",
        "crates/soldr-cli/src/wheel_*.rs",
    ]

    pilot_repo = _init_pilot_repo(tmp_path)
    repo = pilot_repo.root
    base = _commit_files(
        repo,
        "seed fine-grained domain inputs",
        {
            "crates/soldr-platform/src/lib.rs": "pub fn p() -> u32 { 1 }\n",
            "crates/soldr-fetch/src/fetch/linux_sysroot.rs": "pub fn s() -> u32 { 1 }\n",
            "crates/soldr-fetch/src/fetch/rust_toolchain_fetch.rs": "pub fn t() -> u32 { 1 }\n",
            "crates/soldr-cli/src/target_lifecycle/mod.rs": "pub fn l() -> u32 { 1 }\n",
            "Cargo.lock": "# lock v1\n",
            "rust-toolchain.toml": '[toolchain]\nchannel = "1.100.1"\n',
            "crates/soldr-ui/src/lib.rs": "pub fn ui() -> u32 { 1 }\n",
            "pyproject.toml": '[project]\nname = "soldr"\n',
            "crates/soldr-cli/src/wheel_build.rs": "pub fn w() -> u32 { 1 }\n",
        },
    )

    base_digests = asyncio.run(
        pilot.compute_domain_digests(repo, base, policy_rev=base)
    )
    base_map = {rec.domain: rec.digest for rec in base_digests}
    assert {
        "rust_platform",
        "rust_ui",
        "wheel_packaging",
        "rust_workspace",
        "python_static",
        "python_tests",
        "workflows",
        "docs",
        "repo_all",
    } <= set(base_map)

    # 1. Editing only crates/soldr-ui/** mutates rust_ui, not rust_platform or wheel_packaging.
    ui_head = _commit_files(
        repo,
        "edit rust_ui only",
        {"crates/soldr-ui/src/lib.rs": "pub fn ui() -> u32 { 2 }\n"},
    )
    ui_changed = pilot.diff_domains(
        base_digests,
        asyncio.run(pilot.compute_domain_digests(repo, ui_head, policy_rev=base)),
    )
    assert "rust_ui" in ui_changed
    assert "rust_workspace" in ui_changed
    assert "rust_platform" not in ui_changed
    assert "wheel_packaging" not in ui_changed

    # 2. Editing each rust_platform input mutates rust_platform, not rust_ui or wheel_packaging.
    for idx, (rel, content) in enumerate(
        (
            ("crates/soldr-platform/src/lib.rs", "pub fn p() -> u32 { 2 }\n"),
            (
                "crates/soldr-fetch/src/fetch/linux_sysroot.rs",
                "pub fn s() -> u32 { 2 }\n",
            ),
            (
                "crates/soldr-fetch/src/fetch/rust_toolchain_fetch.rs",
                "pub fn t() -> u32 { 2 }\n",
            ),
            (
                "crates/soldr-cli/src/target_lifecycle/mod.rs",
                "pub fn l() -> u32 { 2 }\n",
            ),
            ("Cargo.lock", "# lock v2\n"),
            ("rust-toolchain.toml", '[toolchain]\nchannel = "1.101.0"\n'),
        )
    ):
        _git(repo, "checkout", "-q", "-b", f"plat-{idx}", base)
        plat_head = _commit_files(repo, f"edit {rel}", {rel: content})
        plat_changed = pilot.diff_domains(
            base_digests,
            asyncio.run(pilot.compute_domain_digests(repo, plat_head, policy_rev=base)),
        )
        assert "rust_platform" in plat_changed, rel
        assert "rust_ui" not in plat_changed, rel
        assert "wheel_packaging" not in plat_changed, rel

    # 3. Editing each wheel_packaging input mutates wheel_packaging, not rust_platform or rust_ui.
    for idx, (rel, content) in enumerate(
        (
            ("pyproject.toml", '[project]\nname = "soldr"\nversion = "0.9.99"\n'),
            ("src/soldr/cli.py", "def run() -> int:\n    return 9\n"),
            ("crates/soldr-cli/src/wheel_build.rs", "pub fn w() -> u32 { 2 }\n"),
        )
    ):
        _git(repo, "checkout", "-q", "-b", f"wheel-{idx}", base)
        wheel_head = _commit_files(repo, f"edit {rel}", {rel: content})
        wheel_changed = pilot.diff_domains(
            base_digests,
            asyncio.run(
                pilot.compute_domain_digests(repo, wheel_head, policy_rev=base)
            ),
        )
        assert "wheel_packaging" in wheel_changed, rel
        assert "rust_platform" not in wheel_changed, rel
        assert "rust_ui" not in wheel_changed, rel

    # 4. Editing docs leaves all three fine-grained domains unchanged.
    _git(repo, "checkout", "-q", "-b", "docs-only", base)
    docs_head = _commit_files(repo, "edit docs", {"docs/guide.md": "# Guide v9\n"})
    docs_changed = pilot.diff_domains(
        base_digests,
        asyncio.run(pilot.compute_domain_digests(repo, docs_head, policy_rev=base)),
    )
    assert "docs" in docs_changed
    assert "rust_platform" not in docs_changed
    assert "rust_ui" not in docs_changed
    assert "wheel_packaging" not in docs_changed


def test_fine_grained_v3_domains_match_ci_lint_byte_for_byte(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Offline digest computation for the new domains matches ci_lint.proof_v3."""
    proof_v3 = pytest.importorskip("ci_lint.proof_v3")
    attest = pytest.importorskip("ci_lint.attestations")
    pilot = _load_pilot(monkeypatch)
    pilot_repo = _init_pilot_repo(tmp_path)
    repo = pilot_repo.root
    head = _commit_files(
        repo,
        "populate fine-grained domains",
        {
            "crates/soldr-platform/src/lib.rs": "pub fn p() -> u32 { 1 }\n",
            "crates/soldr-fetch/src/fetch/win_sysroot.rs": "pub fn s() -> u32 { 1 }\n",
            "crates/soldr-fetch/src/fetch/zig_toolchain_v2.rs": "pub fn t() -> u32 { 1 }\n",
            "crates/soldr-cli/src/target_lifecycle/install.rs": "pub fn i() -> u32 { 1 }\n",
            "Cargo.lock": "# lock\n",
            "rust-toolchain.toml": '[toolchain]\nchannel = "1.100.1"\n',
            "crates/soldr-ui/src/app.rs": "pub fn ui() -> u32 { 1 }\n",
            "pyproject.toml": '[project]\nname = "soldr"\n',
            "crates/soldr-cli/src/wheel_pack.rs": "pub fn w() -> u32 { 1 }\n",
        },
    )
    loaded = attest.load_definition(repo, rev=head)
    assert loaded is not None and loaded.definition is not None
    policy = loaded.definition.proof_policy
    assert policy is not None

    for dom_id in (
        pilot.DomainId.RUST_PLATFORM,
        pilot.DomainId.RUST_UI,
        pilot.DomainId.WHEEL_PACKAGING,
    ):
        dom_def = policy.domain(pilot.domain_id_wire(dom_id))
        assert dom_def is not None
        expected = proof_v3.compute_domain_digest(repo, head, dom_def)
        offline = asyncio.run(pilot._compute_domain_digest_offline(repo, head, dom_id))
        assert offline == expected, dom_id


def test_diff_domains_helper_is_pure_sorted_and_fail_closed(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """soldr#5826: diff_domains detects modified, added, and removed domains."""
    pilot = _load_pilot(monkeypatch)
    rec = pilot.DomainDigestRecord

    base_map = {
        "rust_platform": "a" * 32,
        "rust_ui": "b" * 32,
        "wheel_packaging": "c" * 32,
    }
    assert pilot.diff_domains(base_map, dict(base_map)) == ()

    base_recs = tuple(rec(domain=k, digest=v) for k, v in base_map.items())
    assert pilot.diff_domains(base_recs, base_recs) == ()
    assert pilot.diff_domains(base_map, base_recs) == ()

    head_map = {
        "rust_platform": "a" * 32,
        "rust_ui": "9" * 32,  # modified
        "docs": "d" * 32,  # added in head
        # wheel_packaging removed in head -> fail closed
    }
    assert pilot.diff_domains(base_map, head_map) == (
        "docs",
        "rust_ui",
        "wheel_packaging",
    )
    head_recs = tuple(rec(domain=k, digest=v) for k, v in head_map.items())
    assert pilot.diff_domains(base_recs, head_recs) == (
        "docs",
        "rust_ui",
        "wheel_packaging",
    )


@pytest.mark.parametrize(
    ("include_guards", "include_pytest"), [(False, True), (True, False), (True, True)]
)
def test_writer_with_unchanged_rust_needs_tests_and_packaging_guard(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    include_guards: bool,
    include_pytest: bool,
) -> None:
    pytest.importorskip("ci_lint.gate_trust")
    jobs = load_script_module(
        ".github/scripts/verified_job_proofs.py", "soldr_split_proofs"
    )
    pilot = _load_pilot(monkeypatch)
    sample = _init_pilot_repo(tmp_path)
    repo, base = sample.root, sample.base
    _git(repo, "update-ref", "refs/remotes/origin/main", base)
    start = _commit_files(
        repo,
        "python-only repair",
        {
            "ci/local_gate.py": (REPO_ROOT / "ci/local_gate.py").read_text(
                encoding="utf-8"
            ),
            ".github/scripts/build_release_sdist.py": "print('test')\n",
        },
    )
    surfaces = [pilot.SurfaceId.SOLDR_LINT_PYTHON]
    if include_pytest:
        surfaces.append(pilot.SurfaceId.SOLDR_PYTHON_TESTS)
    if include_guards:
        surfaces.append(pilot.SurfaceId.SOLDR_LINT_GUARDS)
    head = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=tuple(surfaces),
            secs=1,
            head=start,
            amend=True,
            policy_rev=base,
        )
    ).head_sha
    monkeypatch.setenv("GITHUB_REPOSITORY", "forge-ci/soldr")
    monkeypatch.setenv("GITHUB_EVENT_NAME", "pull_request")
    assert jobs.verify_jobs(repo, base, head) == jobs.Coverage(
        False, include_guards and include_pytest
    )


@pytest.mark.parametrize("merge_method", [True, False])
def test_exact_writer_queue_proofs_and_guard_coverage(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, merge_method: bool
) -> None:
    trust = pytest.importorskip("ci_lint.gate_trust")
    mode = load_script_module(".github/scripts/ci_mode.py", "ci_mode")
    jobs = load_script_module(
        ".github/scripts/verified_job_proofs.py", "soldr_job_proofs"
    )
    pilot = _load_pilot(monkeypatch)
    sample = _init_pilot_repo(tmp_path)
    repo, base = sample.root, sample.base
    _git(repo, "update-ref", "refs/remotes/origin/main", base)
    guard = """def checks():
    lint = [Check("Verify PyPI sdist packaging", (*script("build_release_sdist.py", "--with", "maturin"), "check"), Lane.GUARDS, launches_soldr=True)]
    return lint
"""
    start = _commit_files(
        repo,
        "ci surface edit",
        {
            "ci/local_gate.py": guard,
            ".github/scripts/build_release_sdist.py": "print('test')\n",
            ".github/workflows/ci.yml": "name: changed\n",
        },
    )
    lint_only = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=(pilot.SurfaceId.SOLDR_LOCAL_GATE,),
            secs=1,
            head=start,
            amend=True,
            policy_rev=base,
        )
    ).head_sha
    monkeypatch.setenv("GITHUB_REPOSITORY", "forge-ci/soldr")
    monkeypatch.setenv("GITHUB_EVENT_NAME", "pull_request")
    assert jobs.verify_jobs(repo, base, lint_only) == jobs.Coverage(True, False)
    head = asyncio.run(
        pilot.emit_commit_proofs(
            repo,
            surfaces=(
                pilot.SurfaceId.SOLDR_LOCAL_GATE,
                pilot.SurfaceId.SOLDR_PYTHON_TESTS,
            ),
            secs=2,
            head=lint_only,
            amend=True,
            policy_rev=base,
        )
    ).head_sha
    assert jobs.verify_jobs(repo, base, head) == jobs.Coverage(True, True)
    # Mutating the checkout cannot substitute for the checked-in guard.
    (repo / "ci/local_gate.py").write_text("raise RuntimeError()\n", encoding="utf-8")
    assert jobs.verify_jobs(repo, base, head).tests
    assert not jobs._sdist_guard(
        "def checks():\n    return []\n" + guard.replace("def checks", "def dormant")
    )
    tree = _git(repo, "rev-parse", "HEAD^{tree}")
    parents = ("-p", base, "-p", head) if merge_method else ("-p", base)
    queue = _git(repo, "commit-tree", tree, *parents, "-m", "queue")
    _git(repo, "checkout", "-q", "--detach", queue)
    payload = tmp_path / "event.json"
    payload.write_text(
        json.dumps(
            {
                "merge_group": {
                    "base_sha": base,
                    "head_sha": queue,
                    "head_ref": f"refs/heads/gh-readonly-queue/main/pr-42-{base}",
                }
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setenv("GITHUB_EVENT_NAME", "merge_group")
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(payload))
    monkeypatch.setenv("GITHUB_TOKEN", "test")

    def current(*_args: object):
        return {
            "pull_request": {
                "head": {"sha": head, "repo": {"full_name": "forge-ci/soldr"}},
                "base": {"ref": "main", "repo": {"full_name": "forge-ci/soldr"}},
                "labels": [],
            }
        }

    monkeypatch.setattr(mode, "lookup_current_pull_request", current)
    monkeypatch.setattr(mode, "lookup_author_permission", lambda *_: "write")
    monkeypatch.setattr(trust, "audit_sampled", lambda *_: False)

    def verify(reason: str = "surface-changed") -> object:
        return jobs.verify_jobs(repo, base, queue, trust_reason=reason)

    assert verify() == jobs.Coverage(True, True)
    assert verify("trusted") == jobs.Coverage(True, True)
    for why in (
        "audit-sample",
        "queue-unreadable",
        "compositional-queue-trust",
        "full-label",
        "",
    ):
        assert verify(why) == jobs.Coverage()
    monkeypatch.setattr(trust, "audit_sampled", lambda *_: True)
    assert verify() == jobs.Coverage()
    monkeypatch.setattr(trust, "audit_sampled", lambda *_: False)
    monkeypatch.setattr(mode, "lookup_author_permission", lambda *_: "read")
    assert verify() == jobs.Coverage()
    monkeypatch.setattr(mode, "lookup_author_permission", lambda *_: "write")
    if merge_method:
        _git(repo, "update-ref", "refs/remotes/origin/main", queue)
        monkeypatch.setenv("GITHUB_EVENT_NAME", "push")
        monkeypatch.setenv("GITHUB_REF", "refs/heads/main")
        monkeypatch.setenv("GITHUB_SHA", queue)
        event = {
            "repository": {"full_name": "forge-ci/soldr"},
            "ref": "refs/heads/main",
            "before": base,
            "after": queue,
            "deleted": False,
            "forced": False,
            "created": False,
        }
        payload.write_text(json.dumps(event), encoding="utf-8")
        pr = current()["pull_request"]
        pr["base"]["sha"] = base
        pr.update(
            number=42,
            state="closed",
            merge_commit_sha=queue,
            merged_at="2026-12-30T07:09:50Z",
        )
        run = {
            "repository": event["repository"],
            "path": ".github/workflows/ci.yml",
            "event": "merge_group",
            "conclusion": "success",
            "head_sha": queue,
            "head_branch": f"gh-readonly-queue/main/pr-42-{base}",
        }
        pulls = [pr]
        monkeypatch.setattr(
            jobs,
            "_api",
            lambda path, _: (
                pulls if path.startswith("commits/") else {"workflow_runs": [run]}
            ),
        )

        def pushed(reason="not-pull-request", protected=True):
            return jobs.verify_jobs(
                repo, base, queue, trust_reason=reason, protected_main=protected
            )

        # The fixture contains v3 proofs but no concrete signing gates.
        assert pushed() == jobs.Coverage()
        monkeypatch.setattr(jobs, "_signable", lambda *_: True)
        assert pushed() == jobs.Coverage(True, True)
        assert not pushed(protected=False).lint
        assert not pushed(reason="audit-sample").lint
        monkeypatch.setattr(trust, "audit_sampled", lambda *_: True)
        assert not pushed().lint
        monkeypatch.setattr(trust, "audit_sampled", lambda *_: False)
        monkeypatch.setattr(mode, "lookup_author_permission", lambda *_: "read")
        assert not pushed().lint
        monkeypatch.setattr(mode, "lookup_author_permission", lambda *_: "write")
        for data, key, invalid in (
            (pr, "merged_at", None),
            (pr, "merge_commit_sha", head),
            (pr, "state", "open"),
            (pr, "labels", [{"name": "ci-full"}]),
            (pr["base"], "sha", head),
            (pr["head"], "sha", base),
            (pr["head"]["repo"], "full_name", "fork/soldr"),
            (run, "head_branch", "main"),
            (run, "head_sha", head),
            (run, "conclusion", "failure"),
            (run, "event", "pull_request"),
        ):
            with monkeypatch.context() as patch:
                patch.setitem(data, key, invalid)
                assert not pushed().lint
        pulls.append(pr)
        assert not pushed().lint
        pulls.pop()
        payload.write_text(json.dumps({**event, "forced": True}), encoding="utf-8")
        assert not pushed().lint

    # A newer PR with a different tree cannot lend receipts to an old queue job.
    head = base
    assert verify() == jobs.Coverage()

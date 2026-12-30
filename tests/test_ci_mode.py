"""The routine CI budget and explicit full-validation contract (soldr#3344)."""

from __future__ import annotations

import io
import json
import re
from pathlib import Path

import pytest
import yaml
from conftest import load_script_module

ROOT = Path(__file__).parents[1]
WORKFLOW = ROOT / ".github" / "workflows" / "ci.yml"
MODE = load_script_module(ROOT / ".github" / "scripts" / "ci_mode.py", "ci_mode")
COVERAGE = load_script_module(
    ROOT / ".github" / "scripts" / "ci_full_coverage.py", "ci_full_coverage"
)
SHA = "a" * 40


class _MockHttpResponse(io.BytesIO):
    def __init__(self, body: bytes, headers: dict[str, str]) -> None:
        super().__init__(body)
        self.headers = headers


def _mock_http_response(payload: object, date: str) -> _MockHttpResponse:
    return _MockHttpResponse(json.dumps(payload).encode(), {"Date": date})


def _job(name: str) -> str:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    match = re.search(rf"^  {re.escape(name)}:\s*$", workflow, re.MULTILINE)
    assert match, name
    end = re.search(r"^  [\w-]+:\s*$", workflow[match.end() :], re.MULTILINE)
    return workflow[match.start() : match.end() + end.start() if end else None]


def test_owner_attestation_controls_lint_and_is_required() -> None:
    job = _job("ci-mode")
    assert "needs:" not in job
    assert "steps.verify.outputs.verified" in job
    assert "verify_owner_attestation.py" in job
    assert "fromJSON(needs.ci-mode.outputs.plan).run_lint" in _job("lint")
    assert "ci_plan.py" in job
    assert "--gate-skip-lint" in job


def test_full_mode_wires_skip_lint_env_and_plan_output() -> None:
    import yaml

    jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
    assert jobs["ci-mode"]["outputs"]["plan"] == "${{ steps.plan.outputs.plan }}"
    assert (
        jobs["full-coverage"]["env"]["CI_SKIP_LINT"]
        == "${{ fromJSON(needs.ci-mode.outputs.plan || '{}').skip_lint }}"
    )


def test_full_required_lanes_have_no_attestation_only_ancestor() -> None:
    import yaml

    jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
    pre_jobs = yaml.safe_load(
        (WORKFLOW.parent / "ci-pre.yml").read_text(encoding="utf-8")
    )["jobs"]
    contract = json.loads((ROOT / "ci" / "canonical-targets.json").read_text())
    ancestors = set()
    pending = list(COVERAGE.required_jobs(COVERAGE.JsonDocument(contract)))
    while pending:
        name = pending.pop()
        if name in ancestors:
            continue
        ancestors.add(name)
        dependencies = jobs[name].get("needs", [])
        pending.extend(
            [dependencies] if isinstance(dependencies, str) else dependencies
        )

    assert {"lint", "build-linux-x64", "ci-mode"} <= ancestors
    assert not ancestors & {"lint-docs", "cancel-superseded"}
    # soldr#5522: PR Python policy (PY-002/PY-003) and owner lint receipt
    # verification live inside root job `ci-mode` as conditional steps (zero
    # `needs:` on `ci-mode`), eliminating transitive-skip poisoning on
    # push/merge_group/schedule/workflow_dispatch.
    assert "owner-attestation" not in jobs
    ci_mode = jobs["ci-mode"]
    assert "needs" not in ci_mode
    assert ci_mode.get("if") == "${{ !github.event.pull_request.closed_at }}"
    verify_step = next(s for s in ci_mode["steps"] if s.get("id") == "verify")
    assert verify_step["if"] == "${{ fromJSON(steps.edge.outputs.event).is_review }}"
    assert "user.login == 'zackees'" not in WORKFLOW.read_text(encoding="utf-8")
    assert "owner-attestation" not in pre_jobs
    assert "user.login == 'zackees'" not in (WORKFLOW.parent / "ci-pre.yml").read_text(
        encoding="utf-8"
    )


def test_preflight_collapse_and_linux_jobs_use_typed_planner_gates() -> None:
    """soldr#5442, #5522: owner-attestation & route are folded into root job
    ci-mode (no skipped ancestor), path-selection is skipped on merge_group,
    and Linux x64 starts in parallel with Lint on merge_group."""
    import yaml

    jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
    # owner-attestation and path-selection are folded into ci-mode (root job
    # with zero needs; dead path-selection stub deleted per soldr#5601).
    assert "owner-attestation" not in jobs
    assert "path-selection" not in jobs
    assert "needs" not in jobs["ci-mode"]
    for downstream in ("lint-docs", "lint-pool", "lint", "build-linux-x64"):
        needs = jobs[downstream].get("needs", [])
        needs_list = [needs] if isinstance(needs, str) else list(needs)
        assert "path-selection" not in needs_list, downstream
    # Separate route job is collapsed into ci-mode.
    assert "route" not in jobs
    assert "runs-on" in jobs["ci-mode"]["outputs"]
    outputs = jobs["ci-mode"]["outputs"]
    assert outputs["plan"] == "${{ steps.plan.outputs.plan }}"
    # A second representation can disagree with the decision used by CI summary.
    assert {
        "skip_lint",
        "docs_only",
        "owner_unattested",
        "run_build_linux_x64",
    }.isdisjoint(outputs)
    assert not any(
        "fromJSON(steps.plan.outputs.plan" in value for value in outputs.values()
    )
    # The queue starts its Linux host job directly from ci-mode, even
    # when valid proof lets it skip hosted lint.
    mq_linux = jobs["build-linux-x64-mq"]
    mq_needs = mq_linux["needs"]
    mq_needs_list = [mq_needs] if isinstance(mq_needs, str) else list(mq_needs)
    assert mq_needs_list == ["ci-mode"]
    assert "lint" not in mq_needs_list
    assert "lint-pool" not in mq_needs_list
    assert (
        mq_linux["if"]
        == "${{ fromJSON(needs.ci-mode.outputs.plan).run_build_linux_x64_mq }}"
    )
    checkout, *_, tests = mq_linux["steps"]
    assert checkout["uses"].startswith("actions/checkout@")
    assert checkout["with"]["ref"] == "${{ needs.ci-mode.outputs.checkout_sha }}"
    assert "--target x86_64-unknown-linux-gnu" in tests["run"]
    assert tests["env"]["SOLDR_VERDICTS"] == "off"
    assert "build-linux-x64-mq" in jobs["ci-summary"]["needs"]
    assert "lint" in jobs["ci-summary"]["needs"]


def test_build_lanes_use_typed_plan_without_cancelled_bridge() -> None:
    """Queue builds use the direct Linux job. Nightly and release builds use the serial job."""
    import yaml

    jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
    linux = jobs["build-linux-x64"]["if"]
    assert "!cancelled()" not in linux
    assert (
        linux
        == "${{ fromJSON(needs.ci-mode.outputs.plan).run_build_linux_x64_serial }}"
    )
    assert (
        jobs["build-linux-x64-mq"]["if"]
        == "${{ fromJSON(needs.ci-mode.outputs.plan).run_build_linux_x64_mq }}"
    )
    # Test-tier descendants depend on build-linux-x64 / e2e-cross-bootstrap-soldr
    # via GitHub's implicit success() plus the typed plan flags.
    for name, upstream, expected_expr in (
        (
            "e2e-linux-x64",
            "build-linux-x64",
            "${{ fromJSON(needs.ci-mode.outputs.plan).run_test_tier }}",
        ),
        (
            "e2e-cross-bootstrap-soldr",
            "build-linux-x64",
            "${{ fromJSON(needs.ci-mode.outputs.plan).run_e2e_bootstrap }}",
        ),
        (
            "e2e-macos-arm64-build",
            "e2e-cross-bootstrap-soldr",
            "${{ fromJSON(needs.ci-mode.outputs.plan).run_macos_e2e }}",
        ),
        (
            "reld-dogfood-proof-linux",
            "build-linux-x64",
            "${{ fromJSON(needs.ci-mode.outputs.plan).run_test_tier }}",
        ),
    ):
        assert upstream in jobs[name]["needs"], name
        assert jobs[name]["if"] == expected_expr, name


def test_mode_is_decided_once_and_dispatch_requires_candidate_sha() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert "format('CI full {0}', inputs.candidate_sha)" in workflow
    assert "candidate_sha:" in workflow
    assert (
        "required: true"
        in workflow.split("candidate_sha:", 1)[1].split("permissions:", 1)[0]
    )
    assert "ci_mode.py" in _job("ci-mode")
    assert "mode: ${{ steps.mode.outputs.mode }}" in _job("ci-mode")
    assert "checkout_sha: ${{ steps.mode.outputs.checkout_sha }}" in _job("ci-mode")


def test_docs_only_pr_can_request_full_ci_without_duplicate_lint_status() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    pull_request_trigger = workflow.split("  pull_request:\n", 1)[1].split(
        "  workflow_dispatch:\n", 1
    )[0]
    assert "paths-ignore:" not in pull_request_trigger
    assert not (ROOT / ".github" / "workflows" / "lint-docs-shim.yml").exists()


def test_minimal_jobs_and_full_jobs_have_explicit_dependencies() -> None:
    assert "ci-mode" in _job("lint")
    assert "fromJSON(needs.ci-mode.outputs.plan).run_lint" in _job("lint")
    assert "ci-mode" in _job("build-linux-x64")
    assert "fromJSON(needs.ci-mode.outputs.plan).run_build_linux_x64_serial" in _job(
        "build-linux-x64"
    )
    assert "ci-mode" in _job("build-linux-x64-mq")
    assert "fromJSON(needs.ci-mode.outputs.plan).run_build_linux_x64_mq" in _job(
        "build-linux-x64-mq"
    )
    expected_family_flag = {
        "pep517-daemon-smoke": "run_pep517_smoke",
        "windows-e2e-policy": "run_e2e_bootstrap",
        "e2e-cross-bootstrap-soldr": "run_e2e_bootstrap",
        "e2e-linux-x64-gnu-build": "run_linux_gnu_e2e",
        "e2e-linux-arm64-build": "run_linux_gnu_e2e",
        "e2e-linux-arm64": "run_linux_gnu_e2e",
        "e2e-linux-x64-musl-build": "run_linux_musl_e2e",
        "e2e-linux-x64-musl": "run_linux_musl_e2e",
        "e2e-linux-arm64-musl-build": "run_linux_musl_e2e",
        "e2e-linux-arm64-musl": "run_linux_musl_e2e",
        "e2e-macos-x64-build": "run_macos_e2e",
        "e2e-macos-x64": "run_macos_e2e",
        "e2e-macos-arm64-build": "run_macos_e2e",
        "e2e-macos-arm64": "run_macos_e2e",
        "e2e-windows-x64-build": "run_windows_msvc_e2e",
        "e2e-windows-x64": "run_windows_msvc_e2e",
        "e2e-windows-x64-gnu-build": "run_windows_gnu_e2e",
        "e2e-windows-x64-gnu": "run_windows_gnu_e2e",
        "e2e-windows-arm64-build": "run_windows_msvc_e2e",
        "e2e-windows-arm64": "run_windows_msvc_e2e",
        "wheel-cross-policy": "run_wheel_cross",
        "wheel-cross-verify": "run_wheel_cross",
    }
    full_jobs = tuple(expected_family_flag)
    for name in full_jobs:
        job = _job(name)
        assert "ci-mode" in job, name
        expected = f"fromJSON(needs.ci-mode.outputs.plan).{expected_family_flag[name]}"
        assert expected in job, name
    assert "fromJSON(needs.ci-mode.outputs.plan).run_test_tier" in _job("e2e-linux-x64")
    # soldr#4395, #5669 (F2-02): hosted macOS never runs in the test tier, and
    # the reld live-fetch probe is folded into e2e-macos-arm64 to halve macos-15
    # runner acquisitions.
    assert "run_reld_live_fetch: true" in _job("e2e-macos-arm64")
    scheduled = set(
        re.findall(
            r"^  ([\w-]+):\s*$",
            WORKFLOW.read_text().split("jobs:\n", 1)[1],
            re.MULTILINE,
        )
    )
    assert scheduled == set(full_jobs) | {
        "ci-mode",
        "lint",
        "build-linux-x64",
        "build-linux-x64-mq",
        "e2e-linux-x64",
        "full-coverage",
        "ci-summary",
        "cancel-on-bootstrap-failure",
        "cancel-on-e2e-linux-x64-failure",
        # Path- or event-scoped side jobs from the consolidated PR entry
        # point (#3349); each carries its own gate independent of CI mode.
        "lint-docs",
        # zackees/ci.yml#6: the cache janitor + budget verdict (ci-pre.yml).
        "ci-pre",
        "python-tests",
        "signed-lint",
        "signed-reused-lint",
        # soldr#5579 Phase 3B: Stage 1 sandboxed external-contributor PR attestation.
        "pr-attest",
        # Just-in-time Lint lease selector (SEC-002 requires id-token: write on
        # a lease-only pool-select job; general runner routing is folded into
        # ci-mode per soldr#5442).
        "lint-pool",
        # GEN-022 (forge-ci/ci.yml#405/#409): merge-queue housekeeping,
        # event-scoped and independent of CI mode.
        "cancel-superseded",
        "queue-cache-janitor",
        "setup-soldr-action",
        "cook-size-gate",
        "macos-recovery-replay",
        # soldr#3276 §6: reld dogfooding evidence jobs. Informational only
        # (not in `full-coverage`'s `needs:`), so they carry their own gate.
        # macOS ARM64 runs folded inside `e2e-macos-arm64` (soldr#5669 F2-02).
        "reld-dogfood-proof-linux",
        "reld-live-fetch-windows-x64",
    }


def test_ci_concurrency_coalesces_dispatch_without_cancelling_main_or_merge_group() -> (
    None
):
    # soldr#5669 (F2-10): overlapping `CI full` workflow_dispatch runs on the
    # same ref (including refs/heads/main) must coalesce/serialize under one
    # group, while `push` on main keeps unique run_id groups and neither `push`
    # nor `merge_group` is cancelled in progress.
    workflow_text = WORKFLOW.read_text(encoding="utf-8")
    doc = yaml.safe_load(workflow_text)
    concurrency = doc["concurrency"]
    assert (
        "github.event.after && github.ref == 'refs/heads/main' && github.run_id || github.ref"
        in concurrency["group"]
    )
    assert (
        concurrency["cancel-in-progress"] == "${{ !!github.event.pull_request.number }}"
    )


def test_target_run_isolates_verify_toolchain_cache_and_runs_optional_reld_probe() -> (
    None
):
    # soldr#5669 (F2-02, F2-10): isolate `Verify pinned Rust toolchain` from
    # shared /opt/forge-cache/soldr across parallel musl shards, and wire the
    # folded `run_reld_live_fetch` probe inside `_ci-target-run.yml`.
    target_run = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "_ci-target-run.yml").read_text(
            encoding="utf-8"
        )
    )
    steps = target_run["jobs"]["target-run"]["steps"]
    verify_step = next(
        s for s in steps if s.get("name") == "Verify pinned Rust toolchain"
    )
    assert (
        verify_step["env"]["SOLDR_CACHE_DIR"]
        == "${{ runner.temp }}/soldr-verify-toolchain"
    )
    probe_step = next(
        s for s in steps if s.get("name") == "Live SOLDR_LINKER=reld fetch + link probe"
    )
    assert "inputs.run_reld_live_fetch" in probe_step["if"]
    assert "ci/reld_live_fetch_probe.py" in probe_step["run"]


def test_manual_run_passes_candidate_sha_to_every_checkout_surface() -> None:
    assert "ref: ${{ needs.ci-mode.outputs.checkout_sha }}" in _job("lint")
    assert "source_ref: ${{ needs.ci-mode.outputs.checkout_sha }}" in _job(
        "build-linux-x64"
    )
    assert "source_ref: ${{ needs.ci-mode.outputs.checkout_sha }}" in _job(
        "e2e-linux-x64"
    )
    assert "ref: ${{ needs.ci-mode.outputs.checkout_sha }}" in _job(
        "e2e-cross-bootstrap-soldr"
    )
    assert "ref: ${{ needs.ci-mode.outputs.checkout_sha }}" in _job(
        "wheel-cross-verify"
    )
    target_run = (ROOT / ".github" / "workflows" / "_ci-target-run.yml").read_text()
    assert "source_ref:" in target_run
    assert (
        "ref: ${{ inputs.source_ref != '' && inputs.source_ref || github.sha }}"
        in target_run
    )
    for name in (
        "e2e-linux-arm64",
        "e2e-linux-x64-musl",
        "e2e-linux-arm64-musl",
        "e2e-windows-x64",
        "e2e-windows-x64-gnu",
        "e2e-windows-arm64",
        "e2e-macos-x64",
        "e2e-macos-arm64",
    ):
        job = _job(name)
        assert "uses: ./.github/workflows/_ci-target-run.yml" in job
        assert "source_ref: ${{ needs.ci-mode.outputs.checkout_sha }}" in job


def test_full_mode_overrides_old_fast_build_policy() -> None:
    win_policy = _job("windows-e2e-policy")
    wheel_policy = _job("wheel-cross-policy")
    assert "PLAN_FULL_E2E" in win_policy
    assert "--full" in win_policy
    assert "windows_e2e_policy.py --full" not in win_policy
    assert "PLAN_FULL_E2E" in wheel_policy
    assert "--full" in wheel_policy
    assert "wheel_lane_policy.py --full" not in wheel_policy
    assert "contains(github.event.pull_request.labels" not in _job(
        "pep517-daemon-smoke"
    )


def test_label_changes_recompute_mode_and_ban_ci_full_on_pr() -> None:
    labels = [{"name": "fast-build"}]
    event = {"pull_request": {"head": {"sha": SHA}, "labels": labels}}
    assert MODE.select_mode(
        "pull_request", event, "", author_permission="write"
    ) == MODE.ModeSelection(MODE.CiMode.MINIMAL, SHA)
    labels.append({"name": "ci-test"})
    assert MODE.select_mode(
        "pull_request", event, "", author_permission="write"
    ) == MODE.ModeSelection(MODE.CiMode.TEST, SHA)
    labels.append({"name": "ci-full"})
    with pytest.raises(MODE.BannedPrLabelError, match="ci-full"):
        MODE.select_mode("pull_request", event, "", author_permission="write")
    labels.pop()
    assert MODE.select_mode(
        "pull_request", event, "", author_permission="write"
    ) == MODE.ModeSelection(MODE.CiMode.TEST, SHA)
    labels.pop()
    assert MODE.select_mode(
        "pull_request", event, "", author_permission="write"
    ) == MODE.ModeSelection(MODE.CiMode.MINIMAL, SHA)


@pytest.mark.parametrize("raw_label", ["ci-full", "CI-FULL", "Ci-Full", " ci-full "])
@pytest.mark.parametrize("permission", ["write", "maintain", "admin", "read", None])
def test_banned_ci_full_label_fails_closed_regardless_of_permission_or_case(
    raw_label: str, permission: str | None
) -> None:
    event = {
        "pull_request": {
            "head": {"sha": SHA},
            "labels": [{"name": "ci-test"}, {"name": raw_label}],
        }
    }
    assert "ci-full" in MODE.BANNED_PR_LABELS
    with pytest.raises(MODE.BannedPrLabelError) as exc_info:
        MODE.select_mode("pull_request", event, "", author_permission=permission)
    msg = str(exc_info.value)
    assert "ci-full" in msg
    assert "./push" in msg
    assert "target-replay.yml" in msg
    assert "workflow_dispatch" in msg


def test_cli_exits_nonzero_with_clear_stderr_on_banned_ci_full_label(
    tmp_path: Path, capsys: pytest.CaptureFixture[str], monkeypatch: pytest.MonkeyPatch
) -> None:
    event_path = tmp_path / "event.json"
    out_path = tmp_path / "github_output.txt"
    event_path.write_text(
        json.dumps(
            {
                "pull_request": {
                    "head": {"sha": SHA},
                    "labels": [{"name": "ci-full"}],
                }
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(MODE, "lookup_author_permission", lambda *_, **__: "write")
    monkeypatch.setattr(
        "sys.argv",
        [
            "ci_mode.py",
            "--event-name",
            "pull_request",
            "--event-path",
            str(event_path),
            "--checked-out-sha",
            SHA,
            "--github-output",
            str(out_path),
        ],
    )
    rc = MODE.main()
    captured = capsys.readouterr()
    assert rc == 1
    assert "ci-full" in captured.err
    assert "target-replay.yml" in captured.err
    assert not out_path.exists()


def test_linux_e2e_cells_require_planned_build_tiers() -> None:
    assert "fromJSON(needs.ci-mode.outputs.plan).run_test_tier" in _job("e2e-linux-x64")
    assert "fromJSON(needs.ci-mode.outputs.plan).run_linux_gnu_e2e" in _job(
        "e2e-linux-arm64-build"
    )


def test_dispatch_requires_full_sha_and_push_keeps_test_mode() -> None:
    assert MODE.select_mode("workflow_dispatch", {}, SHA) == MODE.ModeSelection(
        MODE.CiMode.FULL, SHA
    )
    # The planner keeps pushes build-free even though mode selection returns TEST.
    assert MODE.select_mode("push", {"after": SHA}, "") == MODE.ModeSelection(
        MODE.CiMode.TEST, SHA
    )
    assert MODE.select_mode("schedule", {}, SHA) == MODE.ModeSelection(
        MODE.CiMode.FULL, SHA
    )
    with pytest.raises(ValueError, match="schedule requires"):
        MODE.select_mode("schedule", {}, "")
    with pytest.raises(ValueError, match="40-character"):
        MODE.select_mode("workflow_dispatch", {}, "main")
    MODE.verify_checkout(SHA, SHA.upper())
    with pytest.raises(ValueError, match="checked out"):
        MODE.verify_checkout(SHA, "b" * 40)


def test_full_sentinel_rejects_skipped_and_missing_canonical_jobs() -> None:
    contract = {"targets": [{"ci": {"build_job": "build-a", "run_job": "run-a"}}]}
    needs = {
        job: {"result": "success"}
        for job in COVERAGE.required_jobs(COVERAGE.JsonDocument(contract))
    }
    assert (
        COVERAGE.coverage_failures(
            COVERAGE.JsonDocument(contract), COVERAGE.JsonDocument(needs)
        )
        == []
    )
    needs["run-a"]["result"] = "skipped"
    assert COVERAGE.coverage_failures(
        COVERAGE.JsonDocument(contract), COVERAGE.JsonDocument(needs)
    ) == ["run-a: skipped"]
    del needs["build-a"]
    assert COVERAGE.coverage_failures(
        COVERAGE.JsonDocument(contract), COVERAGE.JsonDocument(needs)
    ) == [
        "build-a: missing",
        "run-a: skipped",
    ]


def test_full_sentinel_rejects_build_only_supported_platforms() -> None:
    contract = {
        "targets": [
            {
                "triple": "aarch64-apple-darwin",
                "ci": {
                    "build_job": "build-mac-arm",
                    "run_job": None,
                    "execution_exception": {"issue": 3071},
                },
            }
        ]
    }
    needs = {
        job: {"result": "success"}
        for job in COVERAGE.required_jobs(COVERAGE.JsonDocument(contract))
    }
    assert COVERAGE.coverage_failures(
        COVERAGE.JsonDocument(contract), COVERAGE.JsonDocument(needs)
    ) == ["aarch64-apple-darwin: no full-CI execution job (soldr#3071)"]


def test_current_full_contract_requires_both_macos_execution_jobs() -> None:
    contract = json.loads((ROOT / "ci" / "canonical-targets.json").read_text())
    needs = {
        job: {"result": "success"}
        for job in COVERAGE.required_jobs(COVERAGE.JsonDocument(contract))
    }
    assert (
        COVERAGE.coverage_failures(
            COVERAGE.JsonDocument(contract), COVERAGE.JsonDocument(needs)
        )
        == []
    )
    needs["e2e-macos-arm64"]["result"] = "skipped"
    assert COVERAGE.coverage_failures(
        COVERAGE.JsonDocument(contract), COVERAGE.JsonDocument(needs)
    ) == ["e2e-macos-arm64: skipped"]


def test_native_arm_replay_provisions_rust_objcopy_runtime_before_tests() -> None:
    target_run = (ROOT / ".github" / "workflows" / "_ci-target-run.yml").read_text()
    provision = target_run.index("- name: Provision native ARM rust-objcopy runtime")
    replay = target_run.index("- name: Run owned pre-built native tests")
    assert provision < replay
    step = target_run[provision:replay]
    assert "fromJSON(needs.plan.outputs.provision_arm_objcopy)" in step
    assert "python .github/scripts/provision_macos_objcopy.py" in step
    assert '--soldr "$SOLDR_BIN"' in step
    assert '--channel "$RUSTUP_TOOLCHAIN"' in step
    assert '--rustc "$RUSTC"' in step


def test_macos_runner_modes_are_opt_in_and_architecture_matched() -> None:
    contract = json.loads((ROOT / "ci" / "canonical-targets.json").read_text())
    mac_targets = {
        target["triple"]: target["ci"]
        for target in contract["targets"]
        if "apple-darwin" in target["triple"]
    }
    assert mac_targets["x86_64-apple-darwin"]["runner"] == "macos-15-intel"
    assert mac_targets["aarch64-apple-darwin"]["runner"] == "macos-15"
    for ci in mac_targets.values():
        build = _job(ci["build_job"])
        run = _job(ci["run_job"])
        assert "upload_test_archive: true" in build
        assert "uses: ./.github/workflows/_ci-target-run.yml" in run
        assert f"runs_on: {ci['runner']}" in run
        assert "source_ref: ${{ needs.ci-mode.outputs.checkout_sha }}" in run
        assert (
            "fromJSON(needs.ci-mode.outputs.plan).run_macos_e2e" in run
            or "fromJSON(needs.ci-mode.outputs.plan).run_full_e2e" in run
        )
    assert "fromJSON(needs.ci-mode.outputs.plan).run_macos_e2e" in _job("e2e-macos-x64")
    assert "fromJSON(needs.ci-mode.outputs.plan).run_macos_e2e" in _job(
        "e2e-macos-arm64"
    )


def test_full_sentinel_has_all_required_dependencies() -> None:
    contract = json.loads((ROOT / "ci" / "canonical-targets.json").read_text())
    job = _job("full-coverage")
    assert "always()" in job
    assert "fromJSON(needs.ci-mode.outputs.plan).run_full_e2e" in job
    needs_line = next(
        line for line in job.splitlines() if line.startswith("    needs: ")
    )
    dependencies = {
        name.strip() for name in needs_line.split("[", 1)[1].split("]", 1)[0].split(",")
    }
    for required in COVERAGE.required_jobs(COVERAGE.JsonDocument(contract)):
        assert required in dependencies, required


def test_full_overrides_platform_and_wheel_path_policies() -> None:
    windows = load_script_module(
        ROOT / ".github" / "scripts" / "windows_e2e_policy.py", "windows_e2e_full"
    )
    wheel = load_script_module(
        ROOT / ".github" / "scripts" / "wheel_lane_policy.py", "wheel_full"
    )
    assert windows.decide_windows_e2e(
        event_name="pull_request",
        labels=["fast-build"],
        changed_paths=["README.md"],
        full=True,
    ).run
    assert wheel.decide_wheel_lane(
        event_name="pull_request", changed_paths=["README.md"], full=True
    ).run


def test_expensive_smokes_run_only_on_smoke_gates_or_full_mode_on_candidate_sha() -> (
    None
):
    for name in ("setup-soldr-action", "cook-size-gate"):
        job = _job(name)
        assert "needs: [ci-mode, build-linux-x64]" in job
        assert "fromJSON(needs.ci-mode.outputs.plan).run_smoke_gates" in job
        assert "fromJSON(needs.ci-mode.outputs.plan).run_full_e2e" not in job
        assert "source_ref: ${{ needs.ci-mode.outputs.checkout_sha }}" in job
        workflow = (ROOT / ".github" / "workflows" / f"{name}.yml").read_text()
        triggers = workflow.split("on:\n", 1)[1].split("permissions:", 1)[0]
        assert "  push:" not in triggers
        assert "  workflow_call:" in triggers
        assert "source_ref:" in triggers
        assert "ref: ${{ inputs.source_ref || github.sha }}" in workflow
        assert name in COVERAGE.EXTRA_REQUIRED
        assert name in _job("full-coverage").split("needs: ", 1)[1].split("\n", 1)[0]


def test_full_mode_overrides_documentation_only_skip() -> None:
    assert "fromJSON(needs.ci-mode.outputs.plan).run_lint_docs" in _job("lint-docs")
    assert "fromJSON(needs.ci-mode.outputs.plan).run_lint" in _job("lint")
    assert "fromJSON(needs.ci-mode.outputs.plan).run_build_linux_x64_serial" in _job(
        "build-linux-x64"
    )
    assert "ci_plan.py" in _job("ci-mode")


@pytest.mark.parametrize("permission", ["read", "triage", "none", None, "unknown"])
@pytest.mark.parametrize("association", ["CONTRIBUTOR", "MEMBER", "OWNER"])
def test_external_author_is_full_without_labels(permission, association) -> None:
    event = {
        "pull_request": {
            "head": {"sha": SHA},
            "labels": [],
            "author_association": association,
        }
    }
    assert MODE.select_mode(
        "pull_request", event, "", author_permission=permission
    ) == MODE.ModeSelection(MODE.CiMode.FULL, SHA)


@pytest.mark.parametrize("permission", ["write", "maintain", "admin"])
def test_effective_writer_keeps_minimal_even_from_a_fork(permission) -> None:
    event = {
        "pull_request": {
            "head": {"sha": SHA, "repo": {"fork": True}},
            "labels": [],
            "author_association": "NONE",
        }
    }
    assert MODE.select_mode(
        "pull_request", event, "", author_permission=permission
    ) == MODE.ModeSelection(MODE.CiMode.MINIMAL, SHA)


def test_external_label_removal_and_revoked_permission_cannot_downgrade() -> None:
    labels = [{"name": "ci-full"}]
    event = {"pull_request": {"head": {"sha": SHA}, "labels": labels}}
    with pytest.raises(MODE.BannedPrLabelError):
        MODE.select_mode("pull_request", event, "", author_permission="read")
    labels.clear()
    assert MODE.select_mode(
        "pull_request", event, "", author_permission="read"
    ) == MODE.ModeSelection(MODE.CiMode.FULL, SHA)
    assert MODE.select_mode(
        "pull_request", event, "", author_permission="write"
    ) == MODE.ModeSelection(MODE.CiMode.MINIMAL, SHA)
    assert MODE.select_mode(
        "pull_request", event, "", author_permission=None
    ) == MODE.ModeSelection(MODE.CiMode.FULL, SHA)


@pytest.mark.parametrize("age", [61, 3600, -60])
def test_stale_or_future_permission_response_is_unknown(age) -> None:
    data = {"permission": "admin", "user": {"login": "writer"}}
    assert (
        MODE.permission_from_response(
            data,
            login="writer",
            response_date="Thu, 01 Oct 2026 17:00:00 GMT",
            now=1790874000 + age,
        )
        is None
    )


@pytest.mark.parametrize("permission", ["admin", "write", "read", "none"])
def test_fresh_matching_permission_response_is_accepted(permission) -> None:
    assert (
        MODE.permission_from_response(
            {"permission": permission, "user": {"login": "Writer"}},
            login="writer",
            response_date="Thu, 01 Oct 2026 17:00:00 GMT",
            now=1790874005,
        )
        == permission
    )


@pytest.mark.parametrize(
    "data",
    [
        {"permission": "admin", "user": {"login": "different"}},
        {"permission": ["admin"], "user": {"login": "writer"}},
        {"permission": "custom-admin", "user": {"login": "writer"}},
        {"permission": "admin"},
    ],
)
def test_mismatched_or_malformed_permission_response_is_unknown(data) -> None:
    assert (
        MODE.permission_from_response(
            data,
            login="writer",
            response_date="Thu, 01 Oct 2026 17:00:00 GMT",
            now=1790874005,
        )
        is None
    )


def test_selector_rejects_a_different_checkout_without_sha_override(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    event = tmp_path / "event.json"
    output = tmp_path / "output"
    event.write_text(json.dumps({"pull_request": {"head": {"sha": SHA}}}))
    monkeypatch.chdir(ROOT)
    monkeypatch.setattr(MODE, "lookup_author_permission", lambda *args: "write")
    monkeypatch.setattr(
        "sys.argv",
        [
            "ci_mode.py",
            "--event-name",
            "pull_request",
            "--event-path",
            str(event),
            "--github-output",
            str(output),
        ],
    )
    with pytest.raises(ValueError, match="checked out .* expected " + SHA):
        MODE.main()
    assert not output.exists()


def test_selector_executes_trusted_base_source_with_read_only_token() -> None:
    job = _job("ci-mode")
    assert "ref: ${{ github.event.pull_request.base.sha || github.sha }}" in job
    assert "'.ci-selector/.github/scripts/ci_event.py'" in job
    assert 'python3 "$SCRIPT_DIR/ci_mode.py"' in job
    assert "resolve-head" not in job
    assert "--checked-out-sha" not in job
    assert "SCRIPT_DIR: ${{ fromJSON(steps.edge.outputs.event).script_dir }}" in job
    assert "GITHUB_TOKEN: ${{ github.token }}" in job
    assert "permissions:\n  contents: read" in WORKFLOW.read_text()
    assert "pull_request_target:" not in WORKFLOW.read_text()


def test_live_lookup_is_bound_to_base_repo_and_requests_fresh_data(monkeypatch) -> None:
    event = {
        "pull_request": {
            "base": {"repo": {"full_name": "o/r"}},
            "user": {"login": "writer"},
        }
    }
    requests = []

    def respond(request, timeout):
        requests.append((request, timeout))
        return _mock_http_response(
            {"permission": "write", "user": {"login": "writer"}},
            "Thu, 01 Oct 2026 17:00:00 GMT",
        )

    monkeypatch.setattr(MODE.urllib.request, "urlopen", respond)
    monkeypatch.setattr(MODE.time, "time", lambda: 1790874005)
    assert MODE.lookup_author_permission(event, "o/r", "test-token") == "write"
    assert MODE.lookup_author_permission(event, "o/r", "test-token") == "write"
    assert len(requests) == 2  # reruns never reuse a prior decision
    request, timeout = requests[0]
    assert (
        request.full_url
        == "https://api.github.com/repos/o/r/collaborators/writer/permission"
    )
    assert request.get_header("Cache-control") == "no-cache"
    assert timeout == 20
    assert MODE.lookup_author_permission(event, "different/repo", "test-token") is None
    assert len(requests) == 2


def test_permission_api_failure_is_unknown_and_selects_full(monkeypatch) -> None:
    event = {
        "pull_request": {
            "head": {"sha": SHA},
            "labels": [],
            "base": {"repo": {"full_name": "o/r"}},
            "user": {"login": "dependabot[bot]", "type": "Bot"},
        }
    }

    def unavailable(*_args, **_kwargs):
        raise MODE.urllib.error.URLError("permission unavailable")

    monkeypatch.setattr(MODE.urllib.request, "urlopen", unavailable)
    permission = MODE.lookup_author_permission(event, "o/r", "test-token")
    assert permission is None
    assert MODE.select_mode(
        "pull_request", event, "", author_permission=permission
    ) == MODE.ModeSelection(MODE.CiMode.FULL, SHA)


@pytest.mark.parametrize(
    "repository",
    [
        "zackees/soldr",
        "zackees/zccache",
        "FastLED/fbuild",
        "zackees/clud",
        "zackees/mimalloc-pprof",
        "zackees/bosn",
        "zackees/kernal-api",
        "FastLED/cli",
        "FastLED/FastLED",
    ],
)
def test_one_selector_is_portable_to_every_fleet_identity(
    repository, monkeypatch
) -> None:
    event = {
        "pull_request": {
            "head": {"sha": SHA},
            "labels": [],
            "base": {"repo": {"full_name": repository}},
            "user": {"login": "contributor"},
        }
    }
    requested = []

    def respond(request, timeout):
        requested.append(request.full_url)
        return _mock_http_response(
            {"permission": "read", "user": {"login": "contributor"}},
            "Thu, 01 Oct 2026 17:00:00 GMT",
        )

    monkeypatch.setattr(MODE.urllib.request, "urlopen", respond)
    monkeypatch.setattr(MODE.time, "time", lambda: 1790874005)
    permission = MODE.lookup_author_permission(event, repository, "test-token")
    assert requested == [
        f"https://api.github.com/repos/{repository}/collaborators/contributor/permission"
    ]
    assert MODE.SELECTOR_SCHEMA == "fleet-ci-mode/v1"
    assert MODE.select_mode(
        "pull_request", event, "", author_permission=permission
    ) == MODE.ModeSelection(MODE.CiMode.FULL, SHA)
    assert MODE.select_mode(
        "pull_request", event, "", author_permission="write"
    ) == MODE.ModeSelection(MODE.CiMode.MINIMAL, SHA)


@pytest.mark.parametrize("job", ["setup-soldr-action", "cook-size-gate"])
def test_full_smokes_receive_no_repository_secrets(job) -> None:
    """Full validation runs untrusted candidates with only the read-only token."""
    assert "secrets:" not in _job(job)


def test_merge_queue_selects_minimal_mode_on_exact_group_identity():
    event = {"merge_group": {"head_sha": SHA}}
    assert MODE.select_mode("merge_group", event, "") == MODE.ModeSelection(
        MODE.CiMode.MINIMAL, SHA
    )
    with pytest.raises(ValueError, match="merge_group"):
        MODE.select_mode("merge_group", {"merge_group": {"head_sha": "main"}}, "")


@pytest.mark.parametrize(
    "alias, canonical, mode",
    [("ci-windows", "ci-test", "test")],
)
def test_reviewed_adapter_aliases_use_common_selection(alias, canonical, mode):
    event = {"pull_request": {"head": {"sha": SHA}, "labels": [{"name": alias}]}}
    assert MODE.select_mode(
        "pull_request",
        event,
        "",
        author_permission="write",
        label_aliases=MODE.LabelAliases((MODE.LabelAlias(alias, canonical),)),
    ) == MODE.ModeSelection(MODE.parse_ci_mode(mode), SHA)
    assert MODE.select_mode(
        "pull_request",
        event,
        "",
        author_permission="read",
        label_aliases=MODE.LabelAliases((MODE.LabelAlias(alias, canonical),)),
    ) == MODE.ModeSelection(MODE.CiMode.FULL, SHA)


def test_label_alias_rejects_ci_full_target() -> None:
    with pytest.raises(ValueError, match="ci-test"):
        MODE.LabelAlias("ci:full", "ci-full")


@pytest.mark.parametrize(
    "adapter",
    [
        {},
        {"schema_version": True, "label_aliases": {}},
        {"schema_version": 1.0, "label_aliases": {}},
        {"schema_version": 1, "label_aliases": {"ci-full": "ci-test"}},
        {"schema_version": 1, "label_aliases": {"ci:full": "ci-full"}},
        {"schema_version": 1, "label_aliases": {"legacy": "minimal"}},
        {"schema_version": 1, "label_aliases": {"": "ci-full"}},
    ],
)
def test_invalid_selector_adapter_cannot_override_literal_contract(adapter):
    with pytest.raises(ValueError):
        MODE.label_aliases_from_adapter(adapter)


@pytest.mark.parametrize(
    "mutation",
    [
        "valid",
        "valid-banned-label",
        "stale",
        "wrong-base",
        "wrong-number",
        "bad-labels",
        "closed",
    ],
)
def test_current_pr_lookup_binds_fresh_metadata_to_original_scope(
    monkeypatch, mutation
):
    original = {"number": 12, "pull_request": {"base": {"repo": {"full_name": "o/r"}}}}
    data = {
        "number": 12,
        "state": "open",
        "head": {"sha": SHA},
        "base": {"repo": {"full_name": "o/r"}},
        "labels": [
            {"name": "ci-full" if mutation == "valid-banned-label" else "ci-test"}
        ],
    }
    if mutation == "wrong-base":
        data["base"]["repo"]["full_name"] = "other/repo"
    elif mutation == "wrong-number":
        data["number"] = 13
    elif mutation == "bad-labels":
        data["labels"] = [{}]
    elif mutation == "closed":
        data["state"] = "closed"
    requests = []

    def respond(request, timeout):
        requests.append(request.full_url)
        return _mock_http_response(data, "Thu, 01 Oct 2026 17:00:00 GMT")

    monkeypatch.setattr(MODE.urllib.request, "urlopen", respond)
    monkeypatch.setattr(
        MODE.time, "time", lambda: 1790874000 + (61 if mutation == "stale" else 5)
    )
    result = MODE.lookup_current_pull_request(original, "o/r", "test-token")
    assert requests == ["https://api.github.com/repos/o/r/pulls/12"]
    assert result == (
        {"number": 12, "pull_request": data}
        if mutation in ("valid", "valid-banned-label")
        else None
    )


def test_baseline_zero_deps_has_no_dead_fast_build_label_guards() -> None:
    baseline = (ROOT / ".github" / "workflows" / "baseline-zero-deps.yml").read_text(
        encoding="utf-8"
    )
    assert "fast-build" not in baseline


def test_attestation_admission_reads_commit_trailers_not_cache_side_entries() -> None:
    """zackees/ci.yml#198 (GATE-010): retiring the `att1-*` side entries must
    leave ci-mode's admission intact. It verifies the `Ci-Attestation:`
    trailers on the exact head with ancestry fallback and holds no `actions`
    permission, so it cannot list or read a cache entry at all."""
    import yaml

    job = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]["ci-mode"]
    assert "actions" not in job["permissions"]
    assert job["outputs"]["plan"] == "${{ steps.plan.outputs.plan }}"
    plan = next(step for step in job["steps"] if step.get("id") == "plan")
    assert "steps.verify.outputs.verified" in plan["env"]["PLAN_OWNER_VERIFIED"]
    gate = next(step for step in job["steps"] if step.get("id") == "gate")
    assert "ci_lint local-gate verify --repo . --trust --github-output" in gate["run"]
    checkout = job["steps"][0]
    assert checkout["with"]["fetch-depth"].endswith("&& 12 || 0 }}")
    assert any(step.get("id") == "pr-history" for step in job["steps"])
    text = " ".join(str(step) for step in job["steps"])
    for retired in ("attest keys", "attest resolve", "att1-", "actions/cache"):
        assert retired not in text, retired


def test_target_run_caches_only_verified_component_archives() -> None:
    jobs = yaml.safe_load((WORKFLOW.parent / "_ci-target-run.yml").read_text())["jobs"]
    plan = jobs["plan"]
    assert "rust-toolchain.toml" in plan["steps"][0]["with"]["sparse-checkout"]
    for output in ("archive_variant", "archive_pin", "write_archives"):
        assert plan["outputs"][output] == "${{ steps.plan.outputs." + output + " }}"
    steps = jobs["target-run"]["steps"]
    by_name = {step.get("name"): step for step in steps}
    restore = by_name["Restore verified Rust component downloads"]
    save = by_name["Save verified Rust component downloads"]
    assert restore["if"] == "needs.plan.outputs.archive_variant != ''"
    assert restore["with"] == {
        "path": ".soldr-actions-cache/target-toolchain/archives",
        "key": "target-archives-v1-${{ needs.plan.outputs.archive_variant }}-${{ needs.plan.outputs.archive_pin }}",
    }
    assert save["with"] == {
        "path": restore["with"]["path"],
        "key": "${{ steps.target_archives.outputs.cache-primary-key }}",
    }
    assert "strategy.job-index == 0" in save["if"]
    assert "fromJSON(needs.plan.outputs.write_archives)" in save["if"]
    assert "steps.target_archives.outputs.cache-hit != 'true'" in save["if"]
    scope = by_name["Scope archive budget to hosted provisioning"]
    reset = by_name["Return replay fixtures to default toolchain storage"]
    assert scope["if"] == reset["if"] == restore["if"]
    assert "SOLDR_RUSTUP_ARCHIVE_CACHE_MAX_MB=180" in scope["run"]
    assert (
        'SOLDR_TOOLCHAIN_STORE=$GITHUB_WORKSPACE/.soldr-actions-cache/target-toolchain"'
        in scope["run"]
    )
    assert 'SOLDR_TOOLCHAIN_STORE="' in reset["run"]
    assert 'SOLDR_RUSTUP_ARCHIVE_CACHE_MAX_MB="' in reset["run"]
    order = [
        restore,
        scope,
        by_name["Provision pinned Rust toolchain through soldr"],
        by_name["Verify pinned Rust toolchain"],
        by_name["Provision native ARM rust-objcopy runtime"],
        save,
        reset,
        by_name["Run owned pre-built native tests"],
    ]
    assert sorted(order, key=steps.index) == order


def test_ci_job_conditions_read_at_most_one_planner_decision() -> None:
    jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
    for name, job in jobs.items():
        condition = str(job.get("if", ""))
        # Count across all producers, even when each plan is read only once.
        assert (
            len(re.findall(r"fromJSON\(needs\.[\w-]+\.outputs\.plan\b", condition)) <= 1
        ), name
        assert "needs.ci-mode.outputs.skip_lint" not in condition, name

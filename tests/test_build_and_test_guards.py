"""Regression tests for the two assertion guards in `_build-and-test.yml`.

Both steps assert something that never fails loudly on its own:

* soldr#1838 -- the build silently ran uncached (a daemon fallback);
* soldr#1799 -- soldr's managed toolchain homes leaked onto a host-resolved
  tool, which flips which rustc runs, invalidates cargo fingerprints and
  zccache keys, and leaves warm builds recompiling the world.

They are deliberately gated differently, and the difference is easy to erase
by copying one line from the other:

* #1838 is advisory off `linux-gnu`, because a flaky Windows/macOS daemon
  race should surface in the log without gating the build. That is a stated
  platform story.
* #1799 is unconditional, because `home_origin` correctness is the CLAUDE.md
  invariant on every platform. It carried the neighbour's advisory
  expression until soldr#1799 follow-up work removed it.

Neither expression is live today -- `ci.yml` is the only caller and passes
`x86_64-unknown-linux-gnu` -- so nothing at runtime would notice them
drifting. Hence a test.

Plain-text parsing, matching `test_thin_v2_verify_workflow.py`: pyyaml is not
a dependency here, and a guard that skips when a module is missing is the
failure mode these very steps exist to prevent.
"""

import json
import re
import tomllib
from pathlib import Path

import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "_build-and-test.yml"
CARGO_TOML = REPO_ROOT / "Cargo.toml"
NEXTEST_CONFIG = REPO_ROOT / ".config" / "nextest.toml"

GUARD_1799 = "Assert managed toolchain homes did not leak (soldr#1799)"
GUARD_1838 = "Assert the build did not silently run uncached (soldr#1838)"
CI_TEST_DRIVER = "Build ci-test driver"
CI_CARGO_GUARD = "Prepare CI Cargo guard"
CI_STAGE_LINT = "1. Lint & Dylint (preflight, Clippy, Dylint)"
CI_STAGE_COMPILE = "2. Compile test binaries (nextest-compile)"
CI_STAGE_TESTS = "3. All tests (Nextest [profile.ci])"
CI_STAGE_POLICY = "4. Dependency policy checks (deny, audit, machete)"
CI_STAGE_SUMMARY = "5. Render test timing & failure summary"
CI_VALIDATION_STAGES = (
    (CI_STAGE_LINT, "lint", "ci-test-lint.log"),
    (CI_STAGE_COMPILE, "compile", "ci-test-compile.log"),
    (CI_STAGE_TESTS, "tests", "ci-test-tests.log"),
    (CI_STAGE_POLICY, "policy", "ci-test-policy.log"),
)
BROKER_HANDOFF = "Hand off bootstrap broker to source revision"
DYLINT_TESTS_COOK = "Cook the Dylint UI-test dependency layer (soldr#3042)"
SOURCE_DRIVER_DOWNLOAD = "Reuse shared source driver if already available"
SOURCE_DRIVER_VERIFY = "Verify shared source driver provenance"
CANONICAL_CACHE = "Select canonical host CI cache domain"
FINAL_CACHE_STOP = "Stop canonical host CI cache"
INDEX_BUILD_LOGS = "Index build logs"
UPLOAD_BUILD_LOGS = "Upload build log artifacts"
JOURNAL_REPORT = "Report compile journal analysis (soldr#3040)"
COMPILE_BUDGET_GUARD = (
    "Check warm compile budget and zccache hit rate (soldr#5476, report-only)"
)
THIRD_PARTY_RATCHET = "Ratchet third-party compiles (soldr#3040, report-only)"
FINGERPRINT_LOG = "$SOLDR_CACHE_DIR/logs/cargo-fingerprint.log"
COMPILE_JOURNAL_BASELINE = (
    REPO_ROOT
    / ".github"
    / "scripts"
    / "baselines"
    / "compile_journal_baseline_33536940076.json"
)
BUILD_LOGS_UPLOAD = "Upload build log artifacts"
ZCCACHE_STORE = "Restore Tier-2 zccache object store (soldr#3039)"
ZCCACHE_SAVE = "Save Tier-2 zccache object store (soldr#3102)"
ZCCACHE_SCRUB = "Scrub runtime coordination state from the object store (soldr#3039)"
# soldr#4442: workspace-relative path so Dell and hosted runners hash one
# identical @actions/cache version; attached into SOLDR_CACHE_DIR/cache/zccache/daemon-state.
ZCCACHE_STORE_PATH = ".soldr-actions-cache/zccache-daemon-state"
CACHE_ENV_VARS = ("SOLDR_CACHE_DIR", "ZCCACHE_CACHE_DIR")
CACHE_SHELL_ASSIGNMENT = re.compile(
    r"^(?:(?:export|env)\s+)?(?:SOLDR_CACHE_DIR|ZCCACHE_CACHE_DIR)\s*="
    r"|^\$env:(?:SOLDR_CACHE_DIR|ZCCACHE_CACHE_DIR)\s*="
)


def _step_body(workflow: str, step_name: str) -> str:
    """The lines of one step, from its `- name:` to the next step's."""
    start = workflow.index(f"- name: {step_name}")
    nxt = workflow.find("\n      - name: ", start + 1)
    return workflow[start : nxt if nxt != -1 else len(workflow)]


def test_the_toolchain_home_guard_is_unconditional() -> None:
    # soldr#1799 acceptance: "CI workflow fails on any host-resolved tool
    # executing under managed homes" -- on any platform, not just Linux.
    body = _step_body(WORKFLOW.read_text(encoding="utf-8"), GUARD_1799)
    assert "continue-on-error" not in body, (
        "the #1799 toolchain-home guard must hard-fail everywhere; an "
        "advisory gate would let a home leak land silently, which is the "
        "entire failure mode the issue exists for"
    )


def test_the_uncached_build_guard_keeps_its_documented_platform_split() -> None:
    # The inverse: #1838 IS advisory off linux-gnu on purpose, and flipping it
    # to unconditional would gate builds on a known-flaky off-Linux race.
    body = _step_body(WORKFLOW.read_text(encoding="utf-8"), GUARD_1838)
    assert "continue-on-error" in body, (
        "the #1838 guard is intentionally advisory off linux-gnu; making it "
        "unconditional would gate the build on a flaky daemon race"
    )
    assert "linux-gnu" in body


def test_both_guards_still_exist() -> None:
    # Cheap protection against the step-body lookup silently matching nothing
    # if a step is renamed -- these assertions are only meaningful while the
    # steps they name are present.
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert workflow.count(f"- name: {GUARD_1799}") == 1
    assert workflow.count(f"- name: {GUARD_1838}") == 1


def test_the_guards_run_the_scripts_they_claim_to() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert "check_toolchain_homes.py" in _step_body(workflow, GUARD_1799)
    assert "check_compile_fallbacks.py" in _step_body(workflow, GUARD_1838)


def test_hosted_runner_compile_concurrency_uses_heavy_unit_exclusivity() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert "CARGO_BUILD_JOBS:" not in workflow
    assert "SOLDR_JOBS:" not in workflow
    assert "exclusive compiler admission" in workflow
    assert "An OOM is an admission bug" in workflow
    assert "Enlarge swap (OOM headroom)" in workflow


def test_setup_soldr_job_caps_are_cleared_before_source_work() -> None:
    """The bootstrap action must not silently cap the source revision.

    setup-soldr 0.9.10 exports both legacy one-job overrides through
    ``GITHUB_ENV`` when ``ci-tests: true``.  Omitting the variables from the
    reusable job's ``env`` block therefore does not make them unset.  Keep the
    cleanup local to this host-validation boundary so normal callers' explicit
    Soldr/Cargo overrides continue to win everywhere else.
    """
    workflow = WORKFLOW.read_text(encoding="utf-8")
    clear_caps = "unset CARGO_BUILD_JOBS SOLDR_JOBS"

    command_by_step = {
        CI_TEST_DRIVER: "soldr cargo build",
        BROKER_HANDOFF: '"$source_soldr" daemon start',
        CI_CARGO_GUARD: "install_ci_cargo_guard.py",
    }
    for step_name, source_command in command_by_step.items():
        body = _step_body(workflow, step_name)
        assert clear_caps in body
        assert body.index(clear_caps) < body.index(source_command)

    guard_body = _step_body(workflow, CI_CARGO_GUARD)
    assert "unset CARGO_BUILD_JOBS SOLDR_JOBS NEXTEST_TEST_THREADS" in guard_body
    for step_name, _, _ in CI_VALIDATION_STAGES:
        body = _step_body(workflow, step_name)
        assert 'source "${RUNNER_TEMP}/soldr-ci-cargo-guard/stage-env.sh"' in body
        assert body.index("stage-env.sh") < body.index("ci-test --stage")


def test_the_dylint_tests_tree_is_cooked_inside_ci_test_not_as_a_serial_step() -> None:
    """soldr#3460: the tests-tree cook (soldr#3042) moved into `soldr ci-test`.

    As a workflow step it ran serially between the broker handoff and
    prescribed host validation -- ~63 s on this lane's critical path. ci-test
    now plans it as `dylint-cook-*` stages inside its Dylint branch, which
    keeps soldr#3042's guarantee (none of those compiles run beside tests)
    while overlapping Nextest compilation. Re-adding the step would pay the
    cost twice.
    """
    workflow = WORKFLOW.read_text(encoding="utf-8")

    assert f"- name: {DYLINT_TESTS_COOK}" not in workflow
    assert "cook_dylint_tests_tree.py" not in workflow


def test_source_driver_reuse_is_exact_sha_opportunistic_and_fails_closed() -> None:
    """A same-run driver may save the duplicate link, never gate this lane."""
    workflow = WORKFLOW.read_text(encoding="utf-8")
    download = _step_body(workflow, SOURCE_DRIVER_DOWNLOAD)
    verify = _step_body(workflow, SOURCE_DRIVER_VERIFY)
    build = _step_body(workflow, CI_TEST_DRIVER)

    assert "source_driver_artifact_name:" in workflow
    assert "required: false" in workflow
    assert 'default: ""' in workflow

    assert "actions/download-artifact@" in download
    assert "continue-on-error: true" in download
    assert "inputs.source_driver_artifact_name != ''" in download
    assert "run-id:" not in download
    assert "repository:" not in download
    assert "github-token:" not in download

    assert "inputs.source_driver_artifact_name != ''" in verify
    assert "continue-on-error: true" in verify
    # A full dispatch checks out the explicit candidate rather than the dispatch
    # branch; provenance must follow that source ref, with github.sha as fallback.
    assert (
        "expected_sha=\"${{ inputs.source_ref != '' && inputs.source_ref || github.sha }}\""
        in verify
    )
    assert "verify_shared_source_driver.py" in verify
    assert '--download-outcome "${{ steps.source_driver_download.outcome }}"' in verify
    assert '--expected-sha "$expected_sha"' in verify
    assert '--output "$source_soldr"' in verify

    assert "steps.shared_source_driver.outcome != 'success'" in build
    assert "soldr cargo build" in build
    # The driver BUILDS in the workspace target dir, so its rustc invocations
    # match ci-test's and share zccache contexts (a $RUNNER_TEMP target dir
    # made 29 units miss every run). It RUNS from a copy outside that dir:
    # ci-test's Dylint UI-test cook stages build into that tree too, so the
    # copy must happen in this step, before host validation (soldr#3396
    # retired the stable-tree cargo-chef cook, whose skeleton build stubbed
    # every bin; soldr#3460 moved the UI-test cook into ci-test).
    assert 'source_soldr="${RUNNER_TEMP}/soldr-source-driver/' in verify
    assert "CARGO_TARGET_DIR: ${{ github.workspace }}/target" in build
    assert "CARGO_TARGET_DIR: ${{ runner.temp }}/soldr-source-driver" not in build
    assert (
        'install -D "${GITHUB_WORKSPACE}/target/${{ inputs.target }}/debug/soldr"'
        in build
    )
    assert (
        '"${RUNNER_TEMP}/soldr-source-driver/${{ inputs.target }}/debug/soldr"' in build
    )
    assert build.index("soldr cargo build") < build.index("install -D")
    build_at = workflow.index("- name: Build ci-test driver")
    assert build_at < workflow.index(f"- name: {CI_CARGO_GUARD}")
    assert build_at < workflow.index(f"- name: {CI_STAGE_LINT}")
    assert "- name: Cook stable dependency tree" not in workflow
    assert 'source_soldr="${GITHUB_WORKSPACE}/target/' not in workflow


def test_source_compile_guards_cover_the_complete_validation_run() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    validation_start = workflow.index(f"- name: {CI_CARGO_GUARD}")
    validation_end = workflow.index(f"- name: {CI_STAGE_SUMMARY}")
    fallback_guard = workflow.index(f"- name: {GUARD_1838}")
    home_guard = workflow.index(f"- name: {GUARD_1799}")

    assert validation_start < validation_end < fallback_guard < home_guard
    assert "if: always()" in _step_body(workflow, GUARD_1838)
    assert "if: always()" in _step_body(workflow, GUARD_1799)


def test_dev_and_test_profiles_share_all_host_ci_compile_settings() -> None:
    # The warm-up path drives dev and nextest drives test. They share
    # target/<triple>/debug, so a setting delta makes every unit stale at the
    # handoff. Keep all dev overrides mirrored in test unless that handoff is
    # deliberately removed from the workflow.
    manifest = tomllib.loads(CARGO_TOML.read_text(encoding="utf-8"))
    profiles = manifest["profile"]
    assert profiles["test"] == profiles["dev"]


def test_dev_and_test_profiles_optimize_hot_deps_without_single_cgu() -> None:
    # soldr#5686 (SPD-4): external deps compile at opt-level=1 (preserving
    # rustc's default share-generics=y), while soldr-nextest-wrapper and hot
    # compression/storage/serialization deps compile at opt-level=3 in both
    # dev and test without pinning codegen-units=1 (soldr#4014).
    manifest = tomllib.loads(CARGO_TOML.read_text(encoding="utf-8"))
    profiles = manifest["profile"]
    hot_o3 = (
        "soldr-nextest-wrapper",
        "zstd-sys",
        "zstd",
        "zstd-safe",
        "lz4_flex",
        "libsqlite3-sys",
        "rusqlite",
        "fjall",
        "lsm-tree",
        "prost",
        "serde_json",
        "regex-automata",
    )
    for name in ("dev", "test"):
        profile = profiles[name]
        assert profile.get("codegen-units") != 1
        packages = profile["package"]
        assert packages["*"]["opt-level"] == 1
        assert packages["*"]["debug"] is False
        for crate in hot_o3:
            assert packages[crate]["opt-level"] == 3, (
                f"[profile.{name}.package.{crate}] must set opt-level = 3"
            )
            assert packages[crate].get("codegen-units") != 1


def test_ci_test_is_the_only_host_test_orchestration_entrypoint() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert "- name: Run prescribed host validation" not in workflow
    assert workflow.count(f"- name: {CI_CARGO_GUARD}") == 1
    assert workflow.count(f"- name: {CI_STAGE_SUMMARY}") == 1
    # soldr#4519 / soldr#5686: leave NEXTEST_TEST_THREADS unset in workflow YAML
    # so `soldr ci-test` auto-sizes concurrency from CPUs, cgroup/host memory,
    # and runner caps (4 on 4-vCPU hosted runners, up to 16 on 16-64 vCPU Dells).
    assert "NEXTEST_TEST_THREADS:" not in workflow
    assert workflow.count("- name: Hand off bootstrap broker to source revision") == 1
    assert "soldr broker remove" in workflow
    assert '"$source_soldr" daemon start' in workflow
    assert '"$source_soldr" broker remove' in workflow
    for step_name, stage_flag, _ in CI_VALIDATION_STAGES:
        assert workflow.count(f"- name: {step_name}") == 1
        body = _step_body(workflow, step_name)
        assert 'SOLDR_RUSTC_WRAPPER="$source_soldr" "$source_soldr"' in body
        assert "bootstrap_wrapper" not in body
        if stage_flag == "tests":
            assert (
                f'ci-test --stage {stage_flag} --ci-profile --target "${{{{ inputs.target }}}}"'
                in body
            )
        else:
            assert (
                f'ci-test --stage {stage_flag} --target "${{{{ inputs.target }}}}"'
                in body
            )
    assert "ci-test --stage unit-tests" not in workflow
    assert "ci-test --stage integration-tests" not in workflow
    assert "SOLDR_VERDICTS" not in _step_body(workflow, CI_STAGE_TESTS)
    assert "nextest run --no-run" not in workflow
    assert "Run library + CLI smoke tests" not in workflow


def test_ci_test_traps_bare_cargo_but_keeps_nested_cargo_on_soldr() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    guard = _step_body(workflow, CI_CARGO_GUARD)

    assert 'real_cargo=$("$source_soldr" rustup which cargo)' in guard
    assert "install_ci_cargo_guard.py" in guard
    assert "export SOLDR_REAL_CARGO=%q" in guard
    assert "export CARGO=%q" in guard
    assert "export SOLDR_NEXTEST_RESTORE_CARGO=%q" in guard
    assert "export PATH=%q:" in guard
    assert (
        "unset CARGO_BUILD_JOBS SOLDR_JOBS NEXTEST_TEST_THREADS SOLDR_CI_TEST_CARGO_RUNNER"
        in guard
    )
    assert "SOLDR_CI_TEST_CARGO_RUNNER=" not in workflow
    assert "test-runner-path" not in workflow
    assert "GITHUB_ENV" not in guard
    assert "GITHUB_PATH" not in guard
    assert "CARGO_BUILD_JOBS=" not in guard
    assert "SOLDR_JOBS=" not in guard

    # soldr#5690 (SPD-6): Step 3 points CARGO_TARGET_<triple>_RUNNER
    # directly at the compiled `soldr-nextest-wrapper` binary when present,
    # eliminating both `/bin/sh` forks (`nextest_wrapper.sh` + `soldr-ci-test-runner`).
    for step_name in (CI_STAGE_TESTS,):
        body = _step_body(workflow, step_name)
        assert (
            'native_wrapper="${GITHUB_WORKSPACE}/target/${{ inputs.target }}/debug/soldr-nextest-wrapper"'
            in body
        )
        assert 'if [[ -x "$native_wrapper" ]]; then' in body
        assert 'export "${runner_var}=${native_wrapper}"' in body
        assert "GITHUB_ENV" not in body
        assert "GITHUB_PATH" not in body

    nextest_config = NEXTEST_CONFIG.read_text(encoding="utf-8")
    wrapper_start = nextest_config.index("[scripts.wrapper.timeout-diagnostics]")
    wrapper_end = nextest_config.find("\n[", wrapper_start + 1)
    wrapper = nextest_config[
        wrapper_start : wrapper_end if wrapper_end != -1 else len(nextest_config)
    ]
    assert 'target-runner = "within-wrapper"' in wrapper

    ci_wrapper_start = nextest_config.index("[scripts.wrapper.timeout-diagnostics-ci]")
    ci_wrapper_end = nextest_config.find("\n[", ci_wrapper_start + 1)
    ci_wrapper = nextest_config[
        ci_wrapper_start : ci_wrapper_end
        if ci_wrapper_end != -1
        else len(nextest_config)
    ]
    assert 'target-runner = "overrides-wrapper"' in ci_wrapper
    assert 'run-wrapper = "timeout-diagnostics-ci"' in nextest_config


def test_canonical_cache_domain_precedes_every_host_build_and_test() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    domain = _step_body(workflow, CANONICAL_CACHE)
    assert workflow.count(f"- name: {CANONICAL_CACHE}") == 1
    setup_end = workflow.find(
        "\n      - name: ", workflow.index("Setup pinned soldr toolchain") + 1
    )
    assert workflow.startswith(
        "\n      - name: Install ci-test Rust components", setup_end
    )
    assert "forge_env.py select" in domain
    assert workflow.index(CANONICAL_CACHE) < workflow.index(CI_TEST_DRIVER)
    assert workflow.index(CANONICAL_CACHE) < workflow.index(GUARD_1838)
    assert workflow.index(CANONICAL_CACHE) < workflow.index(GUARD_1799)
    assert workflow.index(CANONICAL_CACHE) < workflow.index(CI_CARGO_GUARD)
    for step_name, _, _ in CI_VALIDATION_STAGES:
        assert workflow.index(CANONICAL_CACHE) < workflow.index(step_name)
    assert workflow.index(CANONICAL_CACHE) < workflow.index(
        f"- name: {FINAL_CACHE_STOP}\n"
    )


def test_no_later_host_step_switches_the_canonical_cache_domain() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    domain = _step_body(workflow, CANONICAL_CACHE)
    later = workflow[workflow.index(domain) + len(domain) :]
    later_lines = [line.lstrip() for line in later.splitlines()]
    assert not any(line.startswith("SOLDR_CACHE_DIR:") for line in later_lines)
    assert not any(line.startswith("ZCCACHE_CACHE_DIR:") for line in later_lines)
    assert not any(CACHE_SHELL_ASSIGNMENT.match(line) for line in later_lines)
    assert not any(
        "GITHUB_ENV" in line
        and any(f"{variable}=" in line for variable in CACHE_ENV_VARS)
        for line in later_lines
    )
    assert 'check_toolchain_homes.py "$SOLDR_CACHE_DIR/logs/builds"' in workflow


def test_cargo_fingerprint_logging_is_enabled_in_the_canonical_domain_step() -> None:
    # Prevents the CARGO_LOG echo from drifting onto a single step's `env:`
    # (where it would only affect that one step's process, not the lane) or
    # being duplicated/removed silently -- $GITHUB_ENV is the only mechanism
    # that makes it visible to every later host build and test step.
    workflow = WORKFLOW.read_text(encoding="utf-8")
    domain = _step_body(workflow, CANONICAL_CACHE)
    cargo_log_line = (
        'echo "CARGO_LOG=cargo::core::compiler::fingerprint=info" >> "$GITHUB_ENV"'
    )
    assert cargo_log_line in domain
    assert workflow.count(cargo_log_line) == 1
    assert "CARGO_LOG:" not in workflow


def test_the_ci_test_run_persists_cargos_fingerprint_stderr() -> None:
    # Without persistence the fingerprint lines exist only in the GHA
    # console, because soldr does not write cargo stderr to logs/builds --
    # the redirection has to survive across every split validation stage
    # alongside the CARGO trap wiring and still forward to the console.
    workflow = WORKFLOW.read_text(encoding="utf-8")
    guard = _step_body(workflow, CI_CARGO_GUARD)
    assert 'mkdir -p "$SOLDR_CACHE_DIR/logs"' in guard
    assert ': > "$SOLDR_CACHE_DIR/logs/ci-test.log"' in guard
    for step_name, stage_flag, stage_log_name in CI_VALIDATION_STAGES:
        body = _step_body(workflow, step_name)
        assert f'2> >(tee -a "{FINGERPRINT_LOG}") |' in body
        assert 'SOLDR_RUSTC_WRAPPER="$source_soldr" "$source_soldr"' in body
        assert f"ci-test --stage {stage_flag}" in body
        assert f'stage_log="$SOLDR_CACHE_DIR/logs/{stage_log_name}"' in body
        assert 'tee -a "$SOLDR_CACHE_DIR/logs/ci-test.log" "$stage_log"' in body


def test_host_validation_publishes_output_before_cache_shutdown() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    summary = _step_body(workflow, CI_STAGE_SUMMARY)
    upload = _step_body(workflow, "Upload prescribed host validation output")
    stop = _step_body(workflow, FINAL_CACHE_STOP)

    ordered_names = [
        CI_CARGO_GUARD,
        *(name for name, _, _ in CI_VALIDATION_STAGES),
        CI_STAGE_SUMMARY,
        "Upload prescribed host validation output",
        FINAL_CACHE_STOP,
    ]
    positions = [workflow.index(f"- name: {name}") for name in ordered_names]
    assert positions == sorted(positions)

    for step_name, _, _ in CI_VALIDATION_STAGES:
        body = _step_body(workflow, step_name)
        assert "set -euo pipefail" in body

    assert "if: always()" in summary
    assert "render_nextest_summary.py" in summary
    assert '--junit "$GITHUB_WORKSPACE/target/nextest/ci/junit-ci.xml"' in summary
    assert '--summary-file "$GITHUB_STEP_SUMMARY"' in summary
    assert "--append" in summary
    for _, _, stage_log_name in CI_VALIDATION_STAGES:
        assert f"$SOLDR_CACHE_DIR/logs/{stage_log_name}" in summary

    assert "if: always()" in upload
    assert "${{ env.SOLDR_CACHE_DIR }}/logs/ci-test.log" in upload
    assert "${{ env.SOLDR_CACHE_DIR }}/logs/ci-test-*.log" in upload
    assert "target/nextest/ci/junit-ci.xml" in upload
    assert "timeout-minutes: 3" in stop
    assert 'timeout -k 10s 90s "$source_soldr" cache shutdown' in stop
    assert 'timeout -k 10s 30s "$source_soldr" broker remove' in stop
    assert "--no-depgraph-save --shutdown-timeout-seconds 75 --json" in stop
    assert "/proc/pressure/io" in stop
    assert "shutdown-phase-" in stop


def test_the_journal_report_runs_between_the_index_and_the_upload() -> None:
    # The report must precede the upload so its JSON is inside the artifact,
    # and the ratchet must follow the upload so evidence survives a failing
    # gate.
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert workflow.count(f"- name: {JOURNAL_REPORT}") == 1
    assert workflow.count(f"- name: {THIRD_PARTY_RATCHET}") == 1
    assert (
        workflow.index(f"- name: {INDEX_BUILD_LOGS}")
        < workflow.index(f"- name: {JOURNAL_REPORT}")
        < workflow.index(f"- name: {UPLOAD_BUILD_LOGS}")
        < workflow.index(f"- name: {THIRD_PARTY_RATCHET}")
    )


def test_the_journal_report_is_advisory() -> None:
    # Dropping `if: always()` would hide the analysis on exactly the failing
    # runs where it matters most; dropping `continue-on-error: true` would
    # let a reporting-script bug redden the whole lane -- same advisory
    # pattern as the "Report Dylint tree sizes" step above it in the
    # workflow.
    workflow = WORKFLOW.read_text(encoding="utf-8")
    body = _step_body(workflow, JOURNAL_REPORT)
    assert "if: always()" in body
    assert "continue-on-error: true" in body
    assert "analyze_compile_journal.py" in body
    assert (
        "--compare-baseline .github/scripts/baselines/compile_journal_baseline_33536940076.json"
    ) in body
    assert '--json-out "$SOLDR_CACHE_DIR/logs/compile-journal-analysis.json"' in body


def test_the_third_party_ratchet_is_wired_report_only_and_can_fail() -> None:
    # Each #3039 phase lowers its own threshold in its own PR and updates
    # this assertion -- the numbers are pinned so a change is visible in
    # review, exactly like the `NEXTEST_TEST_THREADS` assertion above.
    workflow = WORKFLOW.read_text(encoding="utf-8")
    body = _step_body(workflow, THIRD_PARTY_RATCHET)
    assert "check_third_party_compiles.py" in body
    assert "if: always()" in body
    assert "continue-on-error" not in body
    assert "--max-misses 100000" in body
    assert "--max-dirty-third-party 100000" in body


def test_the_analysis_scripts_and_baseline_exist() -> None:
    # The workflow names these paths as strings, so nothing else would
    # notice a rename.
    analyze_script = REPO_ROOT / ".github" / "scripts" / "analyze_compile_journal.py"
    ratchet_script = REPO_ROOT / ".github" / "scripts" / "check_third_party_compiles.py"
    assert analyze_script.is_file()
    assert ratchet_script.is_file()
    assert COMPILE_JOURNAL_BASELINE.is_file()

    baseline = json.loads(COMPILE_JOURNAL_BASELINE.read_text(encoding="utf-8"))
    assert baseline["run_id"] == "33536940076"
    metrics = baseline["metrics"]
    assert metrics["total_units"] == 1569
    assert metrics["third_party"] == 1326
    assert metrics["hits"] == 0
    assert metrics["context_not_found"] == 1447
    assert metrics["uncacheable_input"] == 120


def test_the_tier2_object_store_is_restored_before_any_compile() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert workflow.count(f"- name: {ZCCACHE_STORE}") == 1
    # The store has to be on disk before the first cacheable compile, and it
    # must not be restored before the canonical domain step chooses where
    # that store lives.
    assert (
        workflow.index(CANONICAL_CACHE)
        < workflow.index(ZCCACHE_STORE)
        < workflow.index(CI_TEST_DRIVER)
    )


def test_the_object_store_entry_excludes_the_compile_journals() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    body = _step_body(workflow, ZCCACHE_STORE)
    assert f"path: {ZCCACHE_STORE_PATH}" in body
    assert "/cache/zccache/history" not in body
    assert "/cache/zccache/logs" not in body
    # actions/cache globs `path` with implicitDescendants=false and then tars
    # the matched directory recursively, so a `!subdir` negation is a silent
    # no-op -- the journals stay out by POSITIVE selection of `daemon-state`,
    # and a future edit that swaps to a negation must fail here.
    path_line = next(
        line for line in body.splitlines() if line.strip().startswith("path:")
    )
    assert "!" not in path_line

    # The artifact step still ships the journals and session logs, and it does
    # so from OUTSIDE the cached tree -- if `daemon-state` ever appears in that
    # step, the two stores have started to overlap and the run-scoped artifact
    # would be carrying cross-run cache content.
    artifact = _step_body(workflow, BUILD_LOGS_UPLOAD)
    assert "/cache/zccache/history/**/*.jsonl" in artifact
    assert "/cache/zccache/logs/" in artifact
    assert "daemon-state" not in artifact


def test_log_artifacts_carry_the_shadow_admission_estimates() -> None:
    """soldr#3152: every lane that uploads compile journals also uploads the
    daemon's `admission-estimate.jsonl`, so `fit_memory_estimate.py` can join
    an estimate to its measured peak from one artifact."""
    workflows = REPO_ROOT / ".github" / "workflows"
    uploads = {
        "_build-and-test.yml": "${{ env.SOLDR_CACHE_DIR }}/cache/soldr-daemon/logs/",
        "_ci-cross-build-linux.yml": "~/.soldr/cache/soldr-daemon/logs/",
        "_bootstrap-e2e.yml": "~/.soldr/cache/soldr-daemon/logs/",
        "cook-size-gate.yml": "${{ runner.temp }}/setup-soldr-soldr/cache/soldr-daemon/logs/",
    }
    for name, daemon_logs in uploads.items():
        text = (workflows / name).read_text(encoding="utf-8")
        assert "cache/zccache/logs/" in text, name
        path_blocks = [
            line.strip() for line in text.splitlines() if line.strip() == daemon_logs
        ]
        assert path_blocks, f"{name} does not upload {daemon_logs}"


def test_the_object_store_key_rotates_and_falls_back() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    body = _step_body(workflow, ZCCACHE_STORE)
    # actions/cache never re-saves on an exact-key hit, so the key must be
    # unique per run or the store freezes after the first save. The two
    # prefix restore-keys pick main's newest same-graph, then any-graph,
    # generation. soldr#4415 follow-up: the ci-attestations lineage resolver
    # (`ci-lint attest resolve`) is retired -- prooft pushes attest only
    # rust/all/lint, so its required test gate never matched again.
    key_line = next(
        line for line in body.splitlines() if line.strip().startswith("key:")
    )
    assert key_line.rstrip().endswith("}}-${{ github.run_id }}")
    assert "lineage" not in body
    assert "restore-keys: |" in body
    restore_lines = [line.strip() for line in body.splitlines()]
    first_restore = restore_lines[restore_lines.index("restore-keys: |") + 1]
    assert first_restore.startswith("zccache-unit-v1-${{ inputs.target }}-")
    assert "attest resolve" not in workflow
    assert "ci-attestations" not in workflow
    assert "\n  actions: read\n" not in workflow
    assert "if: env.FORGE_SEED_ZCCACHE == '1'" in body
    assert "zccache-unit-v1-${{ inputs.target }}-" in restore_lines
    assert any(
        line.startswith("zccache-unit-v1-${{ inputs.target }}-")
        and line.endswith("}}-")
        and line != "zccache-unit-v1-${{ inputs.target }}-"
        for line in restore_lines
    )
    assert (
        "hashFiles('Cargo.lock', 'dylints/**/Cargo.lock', 'rust-toolchain.toml', "
        "'dylints/**/rust-toolchain.toml')"
    ) in key_line


def test_runtime_coordination_state_is_scrubbed_before_the_cache_save() -> None:
    """The post-step tars the same tree `soldr save` refuses to collect.

    `archive_always_excludes_cache_path` (soldr-cache/src/cache_lib/
    save_inventory.rs) drops any path with a `staging` component plus every
    lock/socket/pid file *in every save profile*, because the daemon deletes
    its own `.active.lock` between the walk and the stat and killed a real
    `soldr save`. `tar` has that race too, and a failed cache save is only a
    warning -- the entry would silently never be written while the lane stayed
    green. Restoring a stale lock or socket into a later run's root is the
    other half: that is documented as preventing the compile daemon from
    starting.
    """
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert workflow.count(f"- name: {ZCCACHE_SCRUB}") == 1
    body = _step_body(workflow, ZCCACHE_SCRUB)

    assert "if: always()" in body
    assert "continue-on-error: true" in body
    assert "env.FORGE_SAVE_TO_ACTIONS == '1'" in body
    assert "$SOLDR_CACHE_DIR/cache/zccache/daemon-state" in body
    assert "-name staging -prune" in body
    for pattern in ("'*.lock'", "'*.sock'", "'*.socket'", "'*.pid'"):
        assert pattern in body, pattern

    # Order is the point: scrubbing under a live daemon would not close the
    # race, so this must follow the shutdown, and both must precede the
    # `actions/cache` post-step (which runs after every main step).
    assert workflow.index(f"- name: {FINAL_CACHE_STOP}\n") < workflow.index(
        f"- name: {ZCCACHE_SCRUB}"
    )
    # soldr#3102: the save is an explicit main-only step (restore/save split)
    # that follows the scrub, so PR runs never write their own generation.
    assert workflow.count(f"- name: {ZCCACHE_SAVE}") == 1
    save = _step_body(workflow, ZCCACHE_SAVE)
    assert (
        "if: ${{ env.FORGE_SAVE_TO_ACTIONS == '1' && github.ref == 'refs/heads/main' "
        "&& steps.host_ci_cache_stop.outcome == 'success' "
        "&& steps.zccache_unit_stage.outputs.staged == 'true' }}" in save
    )
    assert "actions/cache/save@" in save
    assert "steps.zccache_unit_store.outputs.cache-primary-key" in save
    assert ZCCACHE_STORE_PATH in save
    assert workflow.index(f"- name: {ZCCACHE_SCRUB}") < workflow.index(
        f"- name: {ZCCACHE_SAVE}"
    )
    assert "actions/cache/restore@" in _step_body(workflow, ZCCACHE_STORE)


def test_the_object_store_is_registered_in_the_ownership_manifest() -> None:
    manifest = json.loads(
        (REPO_ROOT / "ci" / "cache-ownership.json").read_text(encoding="utf-8")
    )
    entry = next(
        (
            item
            for item in manifest["entries"]
            if item.get("id") == "build-and-test-zccache-unit"
        ),
        None,
    )
    # The manifest is how a reviewer finds every cross-run store, and a step
    # name that drifts from its entry makes it unfindable.
    assert entry is not None
    assert entry["tier"] == "zccache-unit"
    assert entry["workflow"] == "_build-and-test.yml"
    assert entry["mechanism"] == "actions/cache"
    assert entry["step"] == ZCCACHE_STORE


def test_build_log_upload_uses_v7_and_skips_green_runs() -> None:
    """soldr#4548: upload diagnostic build logs only on failure/cancellation."""
    workflow = WORKFLOW.read_text(encoding="utf-8")
    body = _step_body(workflow, UPLOAD_BUILD_LOGS)
    assert (
        "actions/upload-artifact@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a # v7" in body
    )
    assert (
        "if: always() && !success() && steps.host_ci_cache.outcome == 'success'" in body
    )


def test_the_host_lane_does_not_export_an_ignored_soldr_linker() -> None:
    """soldr#4622: the lane links through soldr's managed gcc driver.

    `soldr build` puts the managed gcc in `CARGO_TARGET_<T>_LINKER`, so a
    `SOLDR_LINKER=fast` from setup-soldr's default was ignored with a warning
    on every stage. rustc already passes `-fuse-ld=lld` to that driver, which
    runs the runner's `ld.lld`: `fast` would select the same linker. The lane
    opts out instead of exporting a setting that does nothing.
    """
    body = _step_body(
        WORKFLOW.read_text(encoding="utf-8"), "Setup pinned soldr toolchain"
    )
    assert re.search(r"^\s+linker: platform-default\s*$", body, re.M), (
        "the setup-soldr step must pass `linker: platform-default` (soldr#4622)"
    )
    assert "soldr#4622" in body


def test_linux_bootstraps_use_portable_public_rust_until_runner_1379() -> None:
    """Nix Rustup's managed overlay needs a loader absent in the Ubuntu job."""
    for name in (
        "_build-and-test.yml",
        "_bootstrap-e2e.yml",
        "_ci-cross-build-linux.yml",
        "ci.yml",
        "auto-release.yml",
    ):
        workflow = (WORKFLOW.parent / name).read_text(encoding="utf-8")
        env = workflow.split("\nenv:\n", 1)[1].split("\njobs:", 1)[0]
        assert '  FORGE_DISABLE_PUBLIC_RUSTUP_OVERLAY: "1"' in env.splitlines(), name


def test_skip_attested_lint_input_and_main_only_zccache_trim_contract() -> None:
    """soldr#5441: wire skip_attested_lint to ci-test and skip Tier-2 trim off main."""
    workflow = WORKFLOW.read_text(encoding="utf-8")
    ci = (WORKFLOW.parent / "ci.yml").read_text(encoding="utf-8")

    # Reusable workflow input + conditional skipping of Step 1 (--stage lint)
    # and Step 4 (--stage policy) when lint was already attested (soldr#5441, #5887).
    assert "skip_attested_lint:" in workflow
    lint_body = _step_body(workflow, CI_STAGE_LINT)
    assert "if: inputs.skip_attested_lint != true" in lint_body
    assert "--skip-attested-lint" not in lint_body
    policy_body = _step_body(workflow, CI_STAGE_POLICY)
    assert "if: inputs.skip_attested_lint != true" in policy_body

    # ci.yml plumbs ci_plan.py's typed JSON plan into build-linux-x64.
    assert "plan: ${{ steps.plan.outputs.plan }}" in ci
    assert (
        "skip_attested_lint: ${{ fromJSON(needs.ci-mode.outputs.plan).skip_attested_lint }}"
        in ci
    )

    # Tier-2 zccache measurement/pruning/trimming runs only on refs/heads/main,
    # skipping both pull_request and merge_group where overlays are ephemeral.
    trim_body = _step_body(
        workflow,
        "Measure, prune and trim the Tier-2 zccache store (soldr#3120, soldr#3252)",
    )
    assert (
        "if: always() && steps.host_ci_cache_stop.outcome == 'success'"
        " && github.ref == 'refs/heads/main'"
    ) in trim_body


def test_headless_ui_decoupling_contract() -> None:
    """soldr#5475: decouple soldr-ui from headless Linux CI while keeping releases full."""
    workflow = WORKFLOW.read_text(encoding="utf-8")
    ci = (WORKFLOW.parent / "ci.yml").read_text(encoding="utf-8")
    auto_release = (WORKFLOW.parent / "auto-release.yml").read_text(encoding="utf-8")

    # Reusable workflow input + conditional forwarding to driver build and ci-test.
    assert "headless:" in workflow
    driver_body = _step_body(workflow, CI_TEST_DRIVER)
    assert 'if [[ "${{ inputs.headless }}" == "true" ]]; then' in driver_body
    assert "driver_extra_args+=(--no-default-features)" in driver_body

    for step_name, _, _ in CI_VALIDATION_STAGES:
        stage_body = _step_body(workflow, step_name)
        assert 'if [[ "${{ inputs.headless }}" == "true" ]]; then' in stage_body
        assert (
            "ci_test_extra_args+=(--no-default-features --exclude soldr-ui)"
            in stage_body
        )

    # ci.yml passes the same typed headless decision into both
    # build-linux-x64 and build-linux-x64-mq (soldr#5563), and hosted lint
    # unconditionally builds its driver headless (soldr#5572).
    assert "plan: ${{ steps.plan.outputs.plan }}" in ci
    ci_doc = yaml.safe_load(ci)
    serial_with = ci_doc["jobs"]["build-linux-x64"]["with"]
    mq = ci_doc["jobs"]["build-linux-x64-mq"]["steps"][-1]
    assert (
        serial_with["headless"]
        == "${{ fromJSON(needs.ci-mode.outputs.plan).headless_ci_test }}"
    )
    assert (
        mq["env"]["HEADLESS"]
        == "${{ fromJSON(needs.ci-mode.outputs.plan).headless_ci_test }}"
    )
    assert mq["env"]["SOLDR_VERDICTS"] == "off"
    # Published bootstrap drivers do not all support ci-test --stage.
    # One full run avoids skew between unit and integration filters.
    assert "soldr ci-test --stage" not in mq["run"]
    assert "soldr cargo build --locked -p soldr-nextest-wrapper" in mq["run"]
    assert "export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=" in mq["run"]
    assert "export NEXTEST_TEST_THREADS=$((cpus < 16 ? cpus : 16))" in mq["run"]
    assert mq["run"].count("soldr cargo nextest run") == 1
    assert (
        'soldr cargo nextest run --locked --workspace --profile ci --no-fail-fast "${args[@]}"'
        in mq["run"]
    )
    assert (
        "soldr cargo build --locked --profile dev -p soldr-cli --bin soldr --no-default-features"
        not in ci
    )

    # Shipped release builds must keep default `ui` enabled.
    assert "--no-default-features" not in auto_release


def test_compile_cache_budget_guard_runs_right_after_journal_analysis() -> None:
    """soldr#5476: warm compile budget & hit-rate guard follows journal analysis."""
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert workflow.count(f"- name: {COMPILE_BUDGET_GUARD}") == 1
    assert (
        workflow.index(f"- name: {JOURNAL_REPORT}")
        < workflow.index(f"- name: {COMPILE_BUDGET_GUARD}")
        < workflow.index(f"- name: {UPLOAD_BUILD_LOGS}")
    )
    body = _step_body(workflow, COMPILE_BUDGET_GUARD)
    assert "if: always()" in body
    assert (
        "uv run --no-project --python 3.13 python .github/scripts/check_compile_cache_budget.py"
        in body
    )
    assert (
        '--summary-json "$SOLDR_CACHE_DIR/logs/compile-journal-analysis.json"' in body
    )
    assert '--build-log "$SOLDR_CACHE_DIR/logs/driver-build.log"' in body
    assert '--ci-test-log "$SOLDR_CACHE_DIR/logs/ci-test.log"' in body
    assert "--mode report-only" in body
    assert (
        REPO_ROOT / ".github" / "scripts" / "check_compile_cache_budget.py"
    ).is_file()


def test_codegen_plugin_alignment_and_compile_cache_budget_pin_uv_python_313() -> None:
    """soldr#5575 Blocker 3: both diagnostic gates run under pinned uv python 3.13."""
    workflow = WORKFLOW.read_text(encoding="utf-8")
    setup_python = "actions/setup-python@a309ff8b426b58ec0e2a45f0f869d46889d02405"
    setup_uv = "astral-sh/setup-uv@d4b2f3b6ecc6e67c4457f6d3e41ec42d3d0fcb86"
    assert setup_python in workflow
    assert setup_uv in workflow

    alignment_step = "Check Forge codegen plugin alignment (soldr#5474)"
    assert workflow.index(setup_uv) < workflow.index(f"- name: {alignment_step}")
    assert workflow.index(setup_uv) < workflow.index(f"- name: {COMPILE_BUDGET_GUARD}")

    align_body = _step_body(workflow, alignment_step)
    assert (
        "uv run --no-project --python 3.13 python .github/scripts/check_codegen_plugin_alignment.py"
        in align_body
    )
    assert "python3 .github/scripts/check_codegen_plugin_alignment.py" not in align_body
    assert (
        '--json-out "$SOLDR_CACHE_DIR/logs/codegen-plugin-alignment.json"' in align_body
    )

    budget_body = _step_body(workflow, COMPILE_BUDGET_GUARD)
    assert (
        "uv run --no-project --python 3.13 python .github/scripts/check_compile_cache_budget.py"
        in budget_body
    )
    assert "python3 .github/scripts/check_compile_cache_budget.py" not in budget_body


def test_hosted_lint_uses_installed_driver_and_restores_dylint_seed() -> None:
    """An unproven PR must get cross lint without building the product."""
    ci = (WORKFLOW.parent / "ci.yml").read_text(encoding="utf-8")
    lint_job = ci.split("  lint:\n", 1)[1].split("  signed-lint:\n", 1)[0]

    setup = _step_body(lint_job, "Install Soldr for lint")
    assert re.search(r"^\s+linker: platform-default\s*$", setup, re.M)

    # The hosted fallback uses the installed driver, including untrusted PRs.
    assert "soldr cargo build" not in lint_job
    assert "soldr build --" not in lint_job
    assert "soldr-hosted-lint/bin" not in lint_job

    dylint_id = _step_body(lint_job, "Resolve Dylint nightly + cargo-dylint version")
    assert "if: env.FORGE_SEED_DYLINT == '1'" in dylint_id
    assert "dylint_toolchain_channel.py" in dylint_id

    dylint_trees = _step_body(lint_job, "Restore Dylint libraries and analysis trees")
    assert "if: env.FORGE_SEED_DYLINT == '1'" in dylint_trees
    assert "actions/cache/restore@" in dylint_trees
    assert "target/dylint/libraries" in dylint_trees
    assert "target/dylint/target" in dylint_trees
    assert "dylint-foundation-v2-x86_64-unknown-linux-gnu-" in dylint_trees

    dylint_driver = _step_body(
        lint_job, "Restore Dylint driver and prepared-plan marker"
    )
    assert "if: env.FORGE_SEED_DYLINT == '1'" in dylint_driver
    assert "actions/cache/restore@" in dylint_driver
    assert ".soldr-actions-cache/dylint/drivers" in dylint_driver
    assert ".soldr-actions-cache/dylint/prepared" in dylint_driver
    assert "dylint-driver-v1-x86_64-unknown-linux-gnu-" in dylint_driver

    attach_driver = _step_body(
        lint_job, "Attach restored Dylint driver and prepared-plan marker (soldr#4442)"
    )
    assert "if: env.FORGE_SEED_DYLINT == '1'" in attach_driver
    assert "forge_env.py attach --layer dylint-driver" in attach_driver

    attach_trees = _step_body(
        lint_job, "Attach restored Dylint trees to the node cache slot"
    )
    assert (
        "if: env.FORGE_CACHE_MODE == 'node' && env.FORGE_SEED_DYLINT == '1'"
        in attach_trees
    )
    assert "forge_env.py attach --layer dylint-trees" in attach_trees

    assert (
        lint_job.index("Select persistent lint cache domain")
        < lint_job.index("Restore Dylint libraries and analysis trees")
        < lint_job.index("Attach restored Dylint trees to the node cache slot")
        < lint_job.index("Rust lint (Clippy, Dylint and Cargo policy)")
    )


def test_bootstrap_driver_build_sets_soldr_canonical_off() -> None:
    # soldr#5586 / #5669 (FLAKE-03): suppress pre-0.9.71 bootstrap
    # `off-profile cargo invocation` warnings on the driver build step.
    body = _step_body(WORKFLOW.read_text(encoding="utf-8"), CI_TEST_DRIVER)
    assert 'SOLDR_CANONICAL: "off"' in body


def test_spd6_six_step_host_validation_and_double_sh_bypass() -> None:
    """soldr#5690 (SPD-6): 6 discrete host-validation steps + zero /bin/sh wrapper forks."""
    doc = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    steps = doc["jobs"]["build-and-test"]["steps"]
    by_name = {
        str(step["name"]): (idx, step)
        for idx, step in enumerate(steps)
        if "name" in step
    }

    expected_sequence = [
        CI_CARGO_GUARD,
        CI_STAGE_LINT,
        CI_STAGE_COMPILE,
        CI_STAGE_TESTS,
        CI_STAGE_POLICY,
        CI_STAGE_SUMMARY,
        "Upload prescribed host validation output",
    ]
    indices = [by_name[name][0] for name in expected_sequence]
    assert indices == sorted(indices)
    assert indices == list(range(indices[0], indices[0] + len(expected_sequence)))

    # Step 1 and Step 4 skip cleanly when lint was already attested (soldr#5887).
    lint_step = by_name[CI_STAGE_LINT][1]
    assert lint_step.get("if") == "inputs.skip_attested_lint != true"
    policy_step = by_name[CI_STAGE_POLICY][1]
    assert policy_step.get("if") == "inputs.skip_attested_lint != true"

    # Step 6 renders timing & failure summary even when an earlier stage fails.
    summary_step = by_name[CI_STAGE_SUMMARY][1]
    assert summary_step.get("if") == "always()"
    assert summary_step.get("continue-on-error") is True
    summary_run = str(summary_step.get("run", ""))
    assert ".github/scripts/render_nextest_summary.py" in summary_run
    assert '--junit "$GITHUB_WORKSPACE/target/nextest/ci/junit-ci.xml"' in summary_run
    assert '--summary-file "$GITHUB_STEP_SUMMARY"' in summary_run
    assert "--append" in summary_run

    # Upload preserves combined ci-test.log, per-stage logs, and JUnit XML.
    upload_step = by_name["Upload prescribed host validation output"][1]
    upload_with = upload_step.get("with")
    assert isinstance(upload_with, dict)
    upload_path = str(upload_with.get("path", ""))
    assert "${{ env.SOLDR_CACHE_DIR }}/logs/ci-test.log" in upload_path
    assert "${{ env.SOLDR_CACHE_DIR }}/logs/ci-test-*.log" in upload_path
    assert "target/nextest/ci/junit-ci.xml" in upload_path

    # Nextest TOML keeps local dev on `timeout-diagnostics` (within-wrapper)
    # while `[profile.ci]` uses `timeout-diagnostics-ci` (overrides-wrapper).
    nextest_doc = tomllib.loads(NEXTEST_CONFIG.read_text(encoding="utf-8"))
    wrappers = nextest_doc["scripts"]["wrapper"]
    assert wrappers["timeout-diagnostics"]["target-runner"] == "within-wrapper"
    assert wrappers["timeout-diagnostics-ci"]["target-runner"] == "overrides-wrapper"
    ci_scripts = nextest_doc["profile"]["ci"]["scripts"]
    assert any(
        entry.get("run-wrapper") == "timeout-diagnostics-ci" for entry in ci_scripts
    )


def test_warm_seal_skip_dylint_and_one_shot_main_dylint_trees_save_contract() -> None:
    """soldr#5798 Item #14: skip Dylint seeding when lint is skipped, and save
    dylint-foundation-v2 once per dylints/** hash on main (including Dell node)."""
    workflow = WORKFLOW.read_text(encoding="utf-8")

    probe = _step_body(workflow, "Probe forge environment")
    assert (
        'if [[ "${{ inputs.skip_attested_lint }}" == "true" && "${{ inputs.dylint_test_targets }}" != "true" ]]; then'
        in probe
    )
    assert "probe_extra_args+=(--skip-dylint)" in probe

    stage_step = (
        "Stage Dylint libraries and analysis trees for Actions cache save (soldr#5798)"
    )
    save_step = "Save Dylint libraries and analysis trees (soldr#3047)"
    dylint_tests_step = "Dylint on test targets (full CI, host only)"

    assert workflow.count(f"- name: {stage_step}") == 1
    assert workflow.count(f"- name: {save_step}") == 1
    assert (
        workflow.index(f"- name: {stage_step}")
        < workflow.index(f"- name: {save_step}")
        < workflow.index(f"- name: {dylint_tests_step}")
    )

    stage = _step_body(workflow, stage_step)
    assert "id: dylint_trees_stage" in stage
    assert (
        "if: ${{ github.ref == 'refs/heads/main' "
        "&& steps.dylint_trees.outputs.cache-hit != 'true' "
        "&& steps.freshness_dylint_trees.outputs.cache-hit != 'true' }}" in stage
    )
    assert "forge_env.py stage --layer dylint-trees" in stage

    save = _step_body(workflow, save_step)
    assert (
        "if: ${{ github.ref == 'refs/heads/main' "
        "&& steps.dylint_trees_stage.outputs.staged == 'true' }}" in save
    )
    assert "actions/cache/save@" in save
    assert "target/dylint/libraries" in save
    assert "target/dylint/target" in save
    # Key must NOT rely on steps.dylint_trees.outputs.cache-primary-key, which
    # is empty whenever a warm Dell slot skips Restore Dylint.
    assert "steps.dylint_trees.outputs.cache-primary-key" not in save
    assert (
        "key: dylint-foundation-v2-${{ inputs.target }}-"
        "${{ hashFiles('dylints/**/rust-toolchain.toml', 'dylints/**/Cargo.toml', "
        "'dylints/**/Cargo.lock', 'dylints/**/.cargo/config.toml', 'dylints/**/src/**') }}"
        in save
    )

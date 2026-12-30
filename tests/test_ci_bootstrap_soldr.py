"""Release CI builds its source drivers with the managed compiler cache."""

from pathlib import Path

import yaml

WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml"


def test_source_bootstrap_drivers_use_soldr() -> None:
    workflow = yaml.safe_load(WORKFLOW.read_text())
    found = set()
    for job in workflow["jobs"].values():
        steps = job.get("steps", [])
        for index, step in enumerate(steps):
            name = step.get("name")
            if name not in {"Build bootstrap soldr", "Build local soldr driver"}:
                continue
            found.add(name)
            setup = next(
                previous
                for previous in steps[:index]
                if "setup-soldr@" in str(previous.get("uses", ""))
            )
            config = setup["with"]
            assert str(config["toolchain"]) == "nightly-2026-11-13"
            for key in (
                "cache",
                "build-cache",
                "target-cache",
                "cargo-registry-cache",
                "soldr-mini-cache",
                "solo-toolchain-cache",
            ):
                assert config[key] is False
            assert config["prebuild-deps"] == "none"
            assert "SOLDR_RUSTC_WRAPPER" not in step["env"]
            assert "verify_bootstrap_cache.py" in step["run"]
            assert "actions/cache/restore@" in steps[index - 1]["uses"]
            assert steps[index - 1].get("if") == step.get("if")
            assert "soldr cargo build" in step["run"]
            if name == "Build bootstrap soldr":
                assert (
                    setup["if"]
                    == step["if"]
                    == "steps.bootstrap_cache.outputs.cache-hit != 'true'"
                )
                assert "--target x86_64-unknown-linux-gnu" in step["run"]
                assert (
                    'target/x86_64-unknown-linux-gnu/debug/soldr "$RUNNER_TEMP/soldr-bin/soldr"'
                    in step["run"]
                )
                checkout = next(
                    previous
                    for previous in steps
                    if "actions/checkout@" in str(previous.get("uses", ""))
                )
                assert (
                    checkout["with"]["ref"]
                    == "${{ needs.ci-mode.outputs.checkout_sha }}"
                )
    assert found == {"Build bootstrap soldr", "Build local soldr driver"}


def test_release_action_smoke_routes_tool_probes_through_soldr() -> None:
    workflow = WORKFLOW.with_name("setup-soldr-action.yml").read_text()
    assert "soldr cargo --version" in workflow
    assert "soldr rustc --version" in workflow
    assert "\n          cargo --version" not in workflow
    assert "\n          rustc --version" not in workflow


def test_reld_proof_clears_setup_action_linker_override() -> None:
    workflow = yaml.safe_load(WORKFLOW.read_text())
    steps = workflow["jobs"]["reld-dogfood-proof-linux"]["steps"]
    proof = next(
        step for step in steps if step.get("name", "").startswith("Prove reld")
    )
    assert "unset SOLDR_LINKER" in proof["run"]


def test_reld_proof_scopes_node_cache_root_to_checkout_version() -> None:
    """Checkout-built soldr must isolate SOLDR_CACHE_DIR from setup-soldr (soldr#3456)."""
    workflow = yaml.safe_load(WORKFLOW.read_text())
    steps = workflow["jobs"]["reld-dogfood-proof-linux"]["steps"]
    build_idx = next(
        i
        for i, step in enumerate(steps)
        if step.get("name") == "Build local soldr driver"
    )
    proof_idx = next(
        i
        for i, step in enumerate(steps)
        if step.get("name", "").startswith("Prove reld")
    )
    scope_steps = [
        i
        for i, step in enumerate(steps)
        if "forge_env.py scope-version" in str(step.get("run", ""))
    ]
    assert any(build_idx < idx < proof_idx for idx in scope_steps)


def test_seed_source_is_successful_exact_main_and_nonempty() -> None:
    workflow = yaml.safe_load((WORKFLOW.parent / "setup-soldr-action.yml").read_text())
    steps = workflow["jobs"]["smoke"]["steps"]
    checkout = next(step for step in steps if step.get("id") == "seed_source")
    assert checkout["uses"].startswith("actions/checkout@")
    save = next(
        step
        for step in steps
        if step.get("name", "").startswith("Save dogfood build cache")
    )
    trim = steps[steps.index(save) - 1]
    assert trim["if"] == save["if"]
    assert save["if"] == (
        "${{ success() && github.ref == 'refs/heads/main' && steps.seed_source.outputs.commit == github.sha "
        "&& steps.dogfood-build-cache.outputs.cache-hit != 'true' }}"
    )
    assert trim["run"].index("--trim") < trim["run"].index("--seed-store")
    assert save["with"]["path"] == ".soldr-dogfood/cache/zccache/daemon-state"


def test_all_compiler_seed_readers_share_inputs_with_dogfood() -> None:
    workflow = yaml.safe_load((WORKFLOW.parent / "setup-soldr-action.yml").read_text())
    steps = workflow["jobs"]["smoke"]["steps"]
    producer = next(step for step in steps if step.get("id") == "dogfood-build-cache")
    readers = 0
    for filename in (
        "ci.yml",
        "_ci-cross-build-linux.yml",
        "baseline-zero-deps.yml",
        "cross-compile-all-targets.yml",
    ):
        jobs = yaml.safe_load((WORKFLOW.parent / filename).read_text())["jobs"]
        for job in jobs.values():
            steps = job.get("steps", [])
            for i, step in enumerate(steps):
                if step.get("id") != "compiler_seed":
                    continue
                readers += 1
                assert step["with"] == producer["with"]
                build = steps[i + 1]
                assert (
                    build["env"]["MATCHED_KEY"]
                    == "${{ steps.compiler_seed.outputs.cache-matched-key }}"
                )
                assert build["env"]["SOLDR_CACHE_LIFECYCLE"] == "command"
                assert "unset SOLDR_LINKER" in build["run"]
                assert '--cache-matched-key "$MATCHED_KEY"' in build["run"]
                assert '--config "$FORGE_CARGO_MIRROR_CONFIG"' in build["run"]
                assert (
                    '--target x86_64-unknown-linux-gnu "${mirror[@]}"' in build["run"]
                )
                if filename == "baseline-zero-deps.yml":
                    assert "--release" in build["run"]
                else:
                    assert "--profile dev" in build["run"]
                    assert "--release" not in build["run"]
    assert readers == 5

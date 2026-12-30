"""Regression guards for the cook-size workflow runtime boundary."""

from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github/workflows/cook-size-gate.yml"


def test_cook_size_gate_leaves_build_uncapped_and_isolates_the_measured_runtime() -> (
    None
):
    workflow = WORKFLOW.read_text(encoding="utf-8")

    assert 'CARGO_BUILD_JOBS: "1"' not in workflow
    assert 'SOLDR_JOBS: "1"' not in workflow
    cook_step = workflow[workflow.index("Run soldr cook against zccache") :]
    assert (
        "SOLDR_BINARY: ${{ github.workspace }}/soldr/target/ci-release/soldr"
        in cook_step
    )
    assert "SOLDR_CACHE_DIR: ${{ runner.temp }}/cook-size-soldr" in cook_step
    assert (
        "ZCCACHE_CACHE_DIR: ${{ runner.temp }}/cook-size-soldr/cache/zccache"
        in cook_step
    )
    assert "ZCCACHE_DISABLE" not in workflow


def test_cook_fixture_preparation_pins_uv_python_313() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    fixture_step = workflow[
        workflow.index("Prepare zccache fixture path dependencies") :
    ]
    assert "uv run --no-project --python 3.13 python" in fixture_step


def test_isolated_cook_and_build_use_managed_concurrency() -> None:
    """Cache isolation is independent of compiler admission.

    The ci-release build ran capped only while the pinned soldr predated
    soldr#3211 (soldr#3210: PDEATHSIG killed long compiler children when their
    spawning thread retired). The 0.9.16 pin carries the fix (soldr#3148). The
    cook step runs against an isolated ephemeral SOLDR_CACHE_DIR /
    ZCCACHE_CACHE_DIR without ZCCACHE_DISABLE (soldr#5769).
    """

    import yaml

    steps = {
        step.get("name"): step
        for step in yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"][
            "cook-size-gate"
        ]["steps"]
    }
    build_env = steps["Build soldr CLI (ci-release)"].get("env") or {}
    assert "CARGO_BUILD_JOBS" not in build_env
    assert "SOLDR_JOBS" not in build_env
    assert "soldr#3211" in WORKFLOW.read_text(encoding="utf-8")
    cook_env = steps["Run soldr cook against zccache (release profile)"]["env"]
    assert "ZCCACHE_DISABLE" not in cook_env
    assert cook_env["SOLDR_CACHE_DIR"] == "${{ runner.temp }}/cook-size-soldr"
    assert "CARGO_BUILD_JOBS" not in cook_env
    assert "SOLDR_JOBS" not in cook_env


def test_fixture_is_pinned_to_the_embedded_zccache_source() -> None:
    """The cook fixture must be an immutable ref, and the one soldr embeds.

    soldr#3301: the fixture was checked out at `ref: main`, so an unrelated
    zccache merge (03d6ebb, which deleted `vendor/`) turned the gate red on
    every open PR, and the size thresholds were being asserted against a tree
    that changed under them. The fixture tracks the vendored SHA or the
    registry version in Cargo.lock.
    """
    import re
    import tomllib

    workflow = WORKFLOW.read_text(encoding="utf-8")
    fixture_step = workflow[workflow.index("Checkout zccache fixture") :]
    ref = re.search(r'^\s+ref: "?([^"\n]+)"?', fixture_step, re.MULTILINE)
    assert ref, "cook fixture checkout declares no ref"
    pinned = ref.group(1).strip()
    assert pinned not in {
        "main",
        "master",
        "HEAD",
    }, f"cook fixture must not track a moving branch, got {pinned!r}"

    lock = tomllib.loads((REPO_ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    [embedded] = [p for p in lock["package"] if p["name"] == "zccache"]
    if "source" in embedded:
        expected = embedded["version"]
    else:
        state = REPO_ROOT / "_vender/zccache/.vendor-state"
        expected = tomllib.loads(state.read_text(encoding="utf-8"))["upstream_sha"]

    assert pinned == expected, (
        f"cook fixture is pinned to zccache {pinned}, but Soldr embeds "
        f"{expected}; update the fixture ref with the dependency"
    )


def test_linux_cook_smokes_provision_native_linker_before_setup() -> None:
    """Both full-CI smokes can land on a Dell image without clang or lld."""
    import yaml

    for workflow, job in (
        ("setup-soldr-action.yml", "smoke"),
        ("cook-size-gate.yml", "cook-size-gate"),
    ):
        document = yaml.safe_load(
            WORKFLOW.with_name(workflow).read_text(encoding="utf-8")
        )
        steps = document["jobs"][job]["steps"]
        checkout = next(
            s for s in steps if s.get("uses", "").startswith("actions/checkout@")
        )
        setup = next(
            s for s in steps if s.get("uses", "").startswith("zackees/setup-soldr@")
        )
        tools = [
            s
            for s in steps
            if s.get("run") == "bash .github/scripts/ensure_linux_build_tools.sh"
        ]
        assert len(tools) == 1, workflow
        step = tools[0]
        assert steps.index(checkout) < steps.index(step) < steps.index(setup)
        assert step["if"] == "runner.os == 'Linux'"
        assert step["shell"] == "bash"
        assert step.get("working-directory", ".") == checkout["with"].get("path", ".")

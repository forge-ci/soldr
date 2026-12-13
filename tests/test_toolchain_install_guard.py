"""Regression tests for the CI-surface toolchain-install guard (soldr#4847)."""

from __future__ import annotations

from pathlib import Path

from conftest import lint_lane_text, load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / ".github" / "scripts" / "toolchain_install_guard.py"
GUARD = load_script_module(SCRIPT_PATH, "toolchain_install_guard")


def test_current_tree_passes_the_guard() -> None:
    assert GUARD.violations(GUARD.install_counts()) == []


def test_every_allowlist_entry_carries_a_reason() -> None:
    assert all(entry.justification.strip() for entry in GUARD.ALLOWLIST)
    paths = [entry.path for entry in GUARD.ALLOWLIST]
    assert len(paths) == len(set(paths))


def test_each_install_shape_is_counted() -> None:
    for line in (
        "        uses: dtolnay/rust-toolchain@abc123 # stable",
        "RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y",
        "  && sh /tmp/rustup-init.sh -y",
        "rustup toolchain install nightly --profile minimal",
        "    && rustup target add wasm32-unknown-unknown",
        "$WRAPPER rustup default stable",
        "RUN /root/.cargo/bin/rustup component add clippy",
    ):
        assert GUARD.count_installs(line) == 1, line


def test_soldr_routed_and_read_only_lines_are_not_counted() -> None:
    for line in (
        "        run: soldr rustup target add x86_64-pc-windows-gnu",
        '"$SOLDR" rustup target add wasm32-unknown-unknown',
        "        run: soldr toolchain ensure --json",
        "rustup show active-toolchain",
        "# rustup toolchain install stable",
        "export RUSTUP_HOME=/opt/rustup",
    ):
        assert GUARD.count_installs(line) == 0, line


def test_a_new_file_a_changed_count_and_a_stale_entry_are_violations() -> None:
    counts = GUARD.install_counts()
    known = next(iter(GUARD.ALLOWLIST))

    planted = (*counts, GUARD.InstallCount("ci/imaginary/build.sh", 1))
    assert any("ci/imaginary/build.sh" in p for p in GUARD.violations(planted))

    grown = tuple(
        GUARD.InstallCount(item.path, item.count + 1)
        if item.path == known.path
        else item
        for item in counts
    )
    assert any(known.path in p for p in GUARD.violations(grown))

    gone = tuple(item for item in counts if item.path != known.path)
    problems = GUARD.violations(gone)
    assert any(known.path in p and "drop the entry" in p for p in problems)


def test_vendored_trees_and_other_file_types_are_out_of_scope() -> None:
    assert not GUARD.is_scanned(Path("ci/_vender/tool/install.sh"))
    assert not GUARD.is_scanned(Path("ci/perf_local.py"))
    assert GUARD.is_scanned(Path("docker/cook-shared-cache/Dockerfile"))
    assert GUARD.is_scanned(Path(".github/workflows/ci.yml"))


def test_lint_lane_runs_the_guard() -> None:
    assert "toolchain_install_guard.py" in lint_lane_text()

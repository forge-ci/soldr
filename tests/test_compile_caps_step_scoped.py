"""All workflow scopes must leave compiler concurrency to Soldr (#5939)."""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

import yaml

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"
CAPS = {"CARGO_BUILD_JOBS", "SOLDR_JOBS"}


def _load(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8")) or {}


@dataclass(frozen=True)
class EnvVar:
    """One `env:` entry of a workflow step."""

    name: str
    value: str


@dataclass(frozen=True)
class Step:
    """The parts of a workflow step these tests inspect."""

    variables: tuple[EnvVar, ...]
    run: str

    def env_names(self) -> set[str]:
        return {var.name for var in self.variables}

    def env_value(self, name: str) -> str | None:
        return next((var.value for var in self.variables if var.name == name), None)

    def has_cap(self) -> bool:
        return bool(CAPS & self.env_names())


def _step(name: str, job: str, step_name: str) -> Step:
    for step in _load(name)["jobs"][job]["steps"]:
        if step.get("name") == step_name:
            return Step(
                variables=tuple(
                    EnvVar(str(key), str(value))
                    for key, value in (step.get("env") or {}).items()
                ),
                run=step.get("run") or "",
            )
    raise KeyError(step_name)


def test_no_workflow_or_job_or_step_scope_caps() -> None:
    offenders = []
    for path in sorted(WORKFLOWS.glob("*.y*ml")):
        document = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
        if CAPS & set(document.get("env") or {}):
            offenders.append((path.name, "<workflow>"))
        for job_id, job in (document.get("jobs") or {}).items():
            if CAPS & set((job or {}).get("env") or {}):
                offenders.append((path.name, job_id))
            for step in job.get("steps", []):
                if CAPS & set(step.get("env") or {}):
                    offenders.append((path.name, job_id, step.get("name")))
    assert not offenders, f"workflow compile caps: {offenders}"


def test_bootstrap_e2e_builds_are_uncapped() -> None:
    # Both builds are wrapped: "Build soldr-cli" runs the released soldr pin,
    # which carries soldr#3211 since 0.9.16, and the third-party build runs
    # the freshly built source soldr.
    for name in ("Build soldr-cli", "Build third-party app through soldr"):
        step = _step("_bootstrap-e2e.yml", "bootstrap-e2e", name)
        assert not step.has_cap(), name
    text = (WORKFLOWS / "_bootstrap-e2e.yml").read_text(encoding="utf-8")
    assert "soldr#3211" in text


def test_setup_soldr_action_shares_the_managed_compiler_cache() -> None:
    build = _step("setup-soldr-action.yml", "smoke", "Build through soldr")
    test = _step("setup-soldr-action.yml", "smoke", "Test through soldr")
    for step in (build, test):
        assert not step.has_cap()
        assert "--no-cache" not in step.run
        assert "Remove-Item Env:FORGE_CARGO_MIRROR_CONFIG" not in step.run
        assert "Remove-Item Env:ZCCACHE_CACHE_DIR" not in step.run
        assert step.env_value("SOLDR_CACHE_LIFECYCLE") == "command"
        assert (
            step.env_value("SOLDR_CACHE_DIR")
            == "${{ github.workspace }}/.soldr-dogfood"
        )
        assert (
            step.env_value("ZCCACHE_CACHE_DIR")
            == "${{ github.workspace }}/.soldr-dogfood/cache/zccache"
        )
    assert (
        "soldr cargo build --package soldr-cli --target x86_64-unknown-linux-gnu"
        in build.run
    )
    assert "cargo nextest run -p soldr-cli --tests --target $hostTriple" in test.run
    steps = _load("setup-soldr-action.yml")["jobs"]["smoke"]["steps"]
    stores = [
        s["with"]["path"] for s in steps if "dogfood build cache" in s.get("name", "")
    ]
    assert stores == [".soldr-dogfood/cache/zccache/daemon-state"] * 2


def test_cook_size_gate_leaves_the_isolated_cook_uncapped() -> None:
    build = _step(
        "cook-size-gate.yml", "cook-size-gate", "Build soldr CLI (ci-release)"
    )
    assert not build.has_cap()
    cook = _step(
        "cook-size-gate.yml",
        "cook-size-gate",
        "Run soldr cook against zccache (release profile)",
    )
    assert cook.env_value("ZCCACHE_DISABLE") is None
    assert cook.env_value("SOLDR_CACHE_DIR") is not None
    assert not cook.has_cap()

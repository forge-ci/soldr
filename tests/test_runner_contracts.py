"""Cross-repo contract drift guards (forge-ci/gh-runner#1535, forge-ci/soldr#5129).

Verifies that:
1. ``contracts/cache-runtime-paths.v1.json`` stays well-formed and covers every
   ephemeral runtime directory/suffix that ``soldr-daemon`` and cache staging
   create so ``gh-runner`` repo-cache / EROFS publication never bakes stale
   ownership claims, locks, sockets, or temp files into immutable lower layers.
2. ``contracts/forge-runner-env.v1.json`` stays in sync with ``docs/env.json``
   and ``src/soldr/_env_keys.py``: every ``soldr_registered: true`` key exists
   in both registries, and every runner-input ``FORGE_*`` variable read by
   ``.github/scripts/forge_env.py`` is declared in the contract and registered
   in ``docs/env.json``.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
RUNTIME_PATHS_CONTRACT = REPO_ROOT / "contracts" / "cache-runtime-paths.v1.json"
RUNNER_ENV_CONTRACT = REPO_ROOT / "contracts" / "forge-runner-env.v1.json"
DOCS_ENV_JSON = REPO_ROOT / "docs" / "env.json"

VALID_VALUE_TYPES = frozenset(
    {
        "bool_01",
        "flag_1",
        "enum",
        "int",
        "float",
        "path",
        "url",
        "string",
        "sha256",
        "csv",
        "size",
        "json",
    }
)

FORGE_ENV_TOKEN_RE = re.compile(r"\b(FORGE_[A-Z0-9_]+|SETUP_SOLDR_[A-Z0-9_]+)\b")


def test_cache_runtime_paths_contract_covers_soldr_daemon_runtime_state() -> None:
    data = json.loads(RUNTIME_PATHS_CONTRACT.read_text(encoding="utf-8"))
    assert data["schema_version"] == 1
    assert "cache/soldr-daemon" in data["always_exclude_dirs"]
    assert "staging" in data["transient_dir_names"]
    assert ".tmp-" in data["transient_component_substrings"]
    suffixes = set(data["transient_suffixes"])
    assert {".sock", ".socket", ".pid", ".lock", ".tmp"} <= suffixes

    # Confirm `soldr-cache`'s authoritative `soldr_daemon_dir` runtime directory
    # helper matches the contract's always-excluded `cache/soldr-daemon` path.
    cache_lib = (
        REPO_ROOT / "crates" / "soldr-cache" / "src" / "cache_lib" / "mod.rs"
    ).read_text(encoding="utf-8")
    assert 'paths.cache.join("soldr-daemon")' in cache_lib


@dataclass(frozen=True)
class RunnerEnvEntry:
    name: str
    producer: object
    value_type: object
    enum_values: object
    consumers: object
    soldr_registered: object


def _load_runner_env_entries() -> list[RunnerEnvEntry]:
    contract = json.loads(RUNNER_ENV_CONTRACT.read_text(encoding="utf-8"))
    assert contract["schema_version"] == 1
    raw_vars = contract["variables"]
    assert isinstance(raw_vars, dict) and raw_vars, (
        "forge-runner-env.v1.json must declare runner variables"
    )
    entries: list[RunnerEnvEntry] = []
    for name, spec in sorted(raw_vars.items()):
        assert isinstance(name, str) and isinstance(spec, dict)
        entries.append(
            RunnerEnvEntry(
                name=name,
                producer=spec.get("producer"),
                value_type=spec.get("value_type"),
                enum_values=spec.get("enum_values"),
                consumers=spec.get("consumers"),
                soldr_registered=spec.get("soldr_registered"),
            )
        )
    return entries


def test_forge_runner_env_contract_matches_soldr_registry() -> None:
    entries = _load_runner_env_entries()

    docs_env = json.loads(DOCS_ENV_JSON.read_text(encoding="utf-8"))
    registered_names = {entry["name"] for entry in docs_env["keys"]}

    from soldr._env_keys import EnvKey

    py_names = {member.value for member in EnvKey}

    for entry in entries:
        name = entry.name
        assert isinstance(entry.producer, str) and entry.producer, (
            f"{name}: missing producer"
        )
        assert entry.value_type in VALID_VALUE_TYPES, f"{name}: bad value_type"
        if entry.value_type == "enum":
            assert isinstance(entry.enum_values, list) and entry.enum_values, (
                f"{name}: enum must declare non-empty enum_values"
            )
        consumers = entry.consumers
        assert (
            isinstance(consumers, list)
            and consumers
            and all(isinstance(c, str) for c in consumers)
        ), f"{name}: empty or non-string consumers"
        soldr_registered = entry.soldr_registered
        assert isinstance(soldr_registered, bool), (
            f"{name}: soldr_registered must be a bool"
        )
        if soldr_registered:
            assert name in registered_names, (
                f"{name} is marked soldr_registered=true in "
                "contracts/forge-runner-env.v1.json but missing from docs/env.json"
            )
            assert name in py_names, (
                f"{name} is marked soldr_registered=true but missing from "
                "src/soldr/_env_keys.py"
            )

        is_soldr_consumer = any(
            isinstance(c, str)
            and (c == "soldr" or c.startswith("soldr/") or "setup-soldr" in c)
            for c in consumers
        )
        if is_soldr_consumer:
            assert soldr_registered is True, (
                f"{name} is consumed by soldr/setup-soldr ({consumers}) and "
                "must be registered in soldr's EnvKey registry"
            )


def test_forge_env_runner_input_vars_are_declared_and_registered() -> None:
    contract = json.loads(RUNNER_ENV_CONTRACT.read_text(encoding="utf-8"))
    declared = set(contract["variables"])
    docs_env = json.loads(DOCS_ENV_JSON.read_text(encoding="utf-8"))
    registered = {entry["name"] for entry in docs_env["keys"]}

    forge_env_py = (REPO_ROOT / ".github" / "scripts" / "forge_env.py").read_text(
        encoding="utf-8"
    )
    # Every FORGE_NODE_CACHE*, FORGE_REPO_CACHE*, FORGE_FALLBACK_CACHE,
    # FORGE_SLOT_NAME, and FORGE_CARGO_MIRROR_CONFIG runner input read by
    # forge_env.py must be in both the cross-repo contract and docs/env.json.
    runner_inputs = {
        tok
        for tok in FORGE_ENV_TOKEN_RE.findall(forge_env_py)
        if tok.startswith(
            (
                "FORGE_NODE_CACHE",
                "FORGE_REPO_CACHE",
                "FORGE_FALLBACK_CACHE",
                "FORGE_SLOT_NAME",
                "FORGE_CARGO_MIRROR_CONFIG",
            )
        )
        # FORGE_NODE_CACHE_JOB_STATUS is a workflow-set release input, not exported by gh-runner.
        and tok != "FORGE_NODE_CACHE_JOB_STATUS"
    }
    assert runner_inputs, "expected runner-input FORGE_* keys in forge_env.py"
    missing_contract = sorted(runner_inputs - declared)
    missing_registry = sorted(runner_inputs - registered)
    assert not missing_contract, (
        f"forge_env.py runner inputs missing from "
        f"contracts/forge-runner-env.v1.json: {missing_contract}"
    )
    assert not missing_registry, (
        f"forge_env.py runner inputs missing from docs/env.json: {missing_registry}"
    )

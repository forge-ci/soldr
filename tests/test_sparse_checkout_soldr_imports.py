"""A sparse checkout must ship every `soldr` module its scripts import.

Workflow jobs that run one script often check out only that file. soldr#4856
moved CI scripts to `from soldr import _env`, which makes them import modules
from `src/soldr/`. #4949 converted `cancel_superseded.py` without adding
those modules to its sparse checkout, so every merge-queue run failed with
`ModuleNotFoundError: No module named 'soldr'`. `forge_route.py` failed the
same way, unnoticed, behind its step's `continue-on-error`.

This test follows the `soldr` imports of every script listed in a sparse
checkout and run from it by the same job (and the imports of those modules
in turn), and requires each imported `src/soldr/*.py` file in the same
checkout. The same holds for a script's sibling modules in `.github/scripts/`
and `ci/`, such as the shared `network_client.py` (#6005).
"""

from __future__ import annotations

import re
from pathlib import Path

import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
SOLDR_SRC = REPO_ROOT / "src" / "soldr"

# `from soldr import _env, _process`, `from soldr._env import EnvKey`.
IMPORT_RE = re.compile(r"^\s*from soldr(?:\.(\w+))? import \(?([\w, ]+)", re.MULTILINE)
# `from ._process import run_captured` inside the package.
RELATIVE_RE = re.compile(r"^\s*from \.(\w+) import", re.MULTILINE)

# `import release_plan`, `from network_client import X`, and the by-path form
# `Path(__file__).with_name("release_completeness.py")`.
SIBLING_RE = re.compile(
    r"^(?:import|from) (\w+)|with_name\(\s*\"(\w+)\.py\"", re.MULTILINE
)
SCRIPT_DIRS = (REPO_ROOT / ".github" / "scripts", REPO_ROOT / "ci")


def _sibling_scripts(script: Path) -> set[Path]:
    """Every script module `script` loads at import time, transitively."""
    found: set[Path] = set()
    pending = [script]
    while pending:
        source = pending.pop().read_text(encoding="utf-8")
        names = {a or b for a, b in SIBLING_RE.findall(source)}
        for path in (d / f"{name}.py" for d in SCRIPT_DIRS for name in names):
            if path.is_file() and path not in found | {script}:
                found.add(path)
                pending.append(path)
    return found


def _soldr_modules(source: str) -> set[str]:
    modules: set[str] = set()
    for submodule, names in IMPORT_RE.findall(source):
        if submodule:
            modules.add(submodule)
            continue
        for name in names.split(","):
            name = name.strip()
            if name and (SOLDR_SRC / f"{name}.py").is_file():
                modules.add(name)
    modules.update(RELATIVE_RE.findall(source))
    return modules


def _required_files(script: Path) -> set[str]:
    """Repo-relative `src/soldr` files a script needs, transitively."""
    required: set[str] = set()
    pending = list(_soldr_modules(script.read_text(encoding="utf-8")))
    if pending:
        # Importing any `soldr.<module>` first runs the package's
        # `__init__.py`, which imports modules of its own.
        pending.append("__init__")
    while pending:
        module = pending.pop()
        path = SOLDR_SRC / f"{module}.py"
        relative = path.relative_to(REPO_ROOT).as_posix()
        if relative in required or not path.is_file():
            continue
        required.add(relative)
        pending.extend(_soldr_modules(path.read_text(encoding="utf-8")))
    return required


def _runs(job: dict, checkout_path: str, entry: str) -> bool:
    """Whether a `run:` step of the job executes `entry` from this checkout."""
    target = f"{checkout_path.rstrip('/')}/{entry}" if checkout_path else entry
    pattern = re.compile(r"(?<![\w./-])" + re.escape(target) + r"(?![\w.-])")
    return any(
        pattern.search(str(step.get("run", ""))) for step in job.get("steps") or []
    )


def _sparse_checkouts():
    """(workflow, job, entries, scripts the job runs from that checkout)."""
    for workflow in sorted(WORKFLOWS.glob("*.y*ml")):
        document = yaml.safe_load(workflow.read_text(encoding="utf-8")) or {}
        for job_id, job in (document.get("jobs") or {}).items():
            for step in job.get("steps") or []:
                uses = str(step.get("uses", ""))
                options = step.get("with") or {}
                sparse = options.get("sparse-checkout")
                if not (uses.startswith("actions/checkout@") and sparse):
                    continue
                entries = {
                    line.strip().lstrip("/") for line in str(sparse).splitlines()
                } - {""}
                path = str(options.get("path") or "")
                run = {e for e in entries if _runs(job, path, e)}
                yield workflow.name, job_id, entries, run


def test_regex_reads_the_import_forms_ci_scripts_use():
    source = (
        "from soldr import _env  # noqa: E402\n"
        "from soldr._env import EnvKey\n"
        "from soldr._process import (  # noqa: E402\n"
        "    run_captured,\n"
        ")\n"
        "from ._env_keys import EnvKey\n"
    )
    assert _soldr_modules(source) == {"_env", "_process", "_env_keys"}


def test_sparse_checkouts_ship_the_soldr_modules_their_scripts_import():
    missing = []
    checked = 0
    for workflow, job_id, entries, run in _sparse_checkouts():
        for entry in sorted(run):
            script = REPO_ROOT / entry
            if not entry.endswith(".py") or not script.is_file():
                continue
            checked += 1
            siblings = _sibling_scripts(script)
            required = {p.relative_to(REPO_ROOT).as_posix() for p in siblings}
            for source in (script, *siblings):
                required |= _required_files(source)
            absent = sorted(required - entries)
            if absent:
                missing.append(f"{workflow} job {job_id}: {entry} needs {absent}")
    assert checked, "found no sparse-checkout script runs; the parser is broken"
    assert not missing, "\n".join(missing)


def test_sibling_scripts_are_followed_through_imports_and_by_path_loads():
    script = SCRIPT_DIRS[0] / "verify_github_release_assets.py"
    names = {path.name for path in _sibling_scripts(script)}
    assert {"release_completeness.py", "network_client.py"} <= names

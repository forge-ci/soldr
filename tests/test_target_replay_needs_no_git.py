"""The x86_64 macOS replay guest is a Recovery system without a git binary.

Every test selected for target replay (``ci/target-run-ownership.json``) must
therefore set up any Git state by hand instead of running ``git``.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SPAWNS_GIT = re.compile(r"""Command::new\(\s*"git"\s*\)""")
MOD_PATH_RE = re.compile(
    r"""(?ms)^(?P<attrs>(?:\s*#\[[^\]]+\]\s*\n)*)\s*(?:pub\s+)?mod\s+(?P<name>[A-Za-z0-9_]+)\s*;"""
)
PATH_ATTR_RE = re.compile(r"""#\[\s*path\s*=\s*"([^"]+)"\s*\]""")


def _resolve_module_path(crate: Path, binary: str, module: str) -> Path | None:
    direct = crate / "tests" / binary / f"{module}.rs"
    if direct.is_file():
        return direct
    main_rs = crate / "tests" / binary / "main.rs"
    if not main_rs.is_file():
        return None
    for match in MOD_PATH_RE.finditer(main_rs.read_text(encoding="utf-8")):
        if match.group("name") != module:
            continue
        path_match = PATH_ATTR_RE.search(match.group("attrs"))
        if path_match is not None:
            candidate = (main_rs.parent / path_match.group(1)).resolve()
            if candidate.is_file():
                return candidate
    return None


def _function_body(source: str, name: str) -> str:
    match = re.search(rf"\bfn {re.escape(name)}\(.*?^}}", source, re.M | re.S)
    return match.group(0) if match else ""


def test_replayed_integration_tests_do_not_run_git() -> None:
    config = json.loads(
        (ROOT / "ci" / "target-run-ownership.json").read_text(encoding="utf-8")
    )
    sources = {entry["id"]: entry for entry in config["source_classifications"]}
    checked: list[str] = []
    offenders: list[str] = []
    for target in config["replay_selectors"]:
        if "x86_64-apple-darwin" not in target.get("targets", ["x86_64-apple-darwin"]):
            continue
        source = sources[target["source_id"]]
        selected = target.get("test_prefix") or target.get("test_name", "")
        module, _, rest = selected.partition("::")
        crate = ROOT / "crates" / source.get("package", "")
        path = _resolve_module_path(crate, source.get("binary", ""), module)
        if path is None:
            continue
        text = path.read_text(encoding="utf-8")
        if "test_name" in target:
            text = _function_body(text, rest.rsplit("::", 1)[-1])
        checked.append(selected)
        if SPAWNS_GIT.search(text):
            offenders.append(selected)

    assert "contributor_mode::" in checked
    assert offenders == []

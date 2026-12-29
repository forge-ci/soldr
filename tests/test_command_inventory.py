"""Tests for `.github/scripts/command_inventory.py` (soldr#5521, soldr#5719)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parent.parent
INV = load_script_module(
    ROOT / ".github" / "scripts" / "command_inventory.py",
    "soldr_command_inventory",
)


def _write(repo: Path, rel: str, content: str) -> None:
    target = repo / rel
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content, encoding="utf-8")


def test_inventory_covers_all_surfaces_and_six_classifications(tmp_path: Path) -> None:
    # Rust prod typed adapter + #[cfg(test)] real fixture + build.rs pass-through
    _write(
        tmp_path,
        "crates/soldr-core/src/core/tools/git/manifest.rs",
        """\
fn render() { let _ = ManagedCommand::new("git", policy); }
#[cfg(test)]
mod tests {
    fn t() { let _ = Command::new("git"); }
}
""",
    )
    _write(
        tmp_path,
        "crates/soldr-cli/build.rs",
        'fn main() { let _ = Command::new("rustc"); }\n',
    )
    # Dylint UI test -> synthetic_test_data
    _write(
        tmp_path,
        "dylints/soldr_dylints/ui/demo.rs",
        'fn demo() { let _ = Command::new("git"); }\n',
    )
    # Python prod untyped caller vs test fixture
    _write(
        tmp_path,
        "tools/legacy.py",
        'import subprocess\nsubprocess.run(["git", "status"])\n',
    )
    _write(
        tmp_path,
        "tests/test_sample.py",
        'import subprocess\nsubprocess.run(["echo", "hi"])\n',
    )
    # Extensionless root script -> pass_through
    _write(tmp_path, "install", "#!/usr/bin/env bash\ncurl -fsSL https://example.com\n")
    # Shell typed adapter with variable indirection (`$curl_bin -> curl`)
    _write(
        tmp_path,
        ".github/scripts/download_large_asset.sh",
        '#!/usr/bin/env bash\ncurl_bin=${SOLDR_DOWNLOAD_CURL_BIN:-curl}\n"$curl_bin" -fsSL "$1"\n',
    )
    # Workflow YAML: guest-VM `with: run:` + unresolved dynamic executable
    _write(
        tmp_path,
        ".github/workflows/sample.yml",
        """\
name: Sample
on: push
jobs:
  j:
    runs-on: ubuntu-24.04
    steps:
      - uses: zackees/docker-mac-x64@deadbeef
        with:
          run: |
            curl -s http://10.0.2.2:8000/a
      - run: |
          dyn="$1"
          "$dyn" --flag
""",
    )
    # Vendored code must be excluded completely.
    _write(
        tmp_path,
        "_vender/zccache/src/lib.rs",
        'fn ignored() { let _ = Command::new("git"); }\n',
    )

    records = INV.build_inventory(tmp_path)
    assert all(not r.path.startswith("_vender/") for r in records)

    classes = {r.classification for r in records}
    assert classes == {
        INV.InventoryClassification.TYPED_ADAPTER,
        INV.InventoryClassification.UNTYPED_POLICY_CALLER,
        INV.InventoryClassification.REAL_INTEGRATION_FIXTURE,
        INV.InventoryClassification.SYNTHETIC_TEST_DATA,
        INV.InventoryClassification.PASS_THROUGH,
        INV.InventoryClassification.UNRESOLVED,
    }

    surfaces = {r.surface for r in records}
    assert INV.SurfaceKind.RUST_PROD in surfaces
    assert INV.SurfaceKind.RUST_BUILD in surfaces
    assert INV.SurfaceKind.RUST_DYLINT in surfaces
    assert INV.SurfaceKind.RUST_TEST in surfaces
    assert INV.SurfaceKind.PYTHON_PROD in surfaces
    assert INV.SurfaceKind.PYTHON_TEST in surfaces
    assert INV.SurfaceKind.EXTENSIONLESS_SCRIPT in surfaces
    assert INV.SurfaceKind.SHELL_SCRIPT in surfaces
    assert INV.SurfaceKind.WORKFLOW_YAML in surfaces

    # Indirect `$curl_bin` in download_large_asset.sh is tracked under `curl` + `typed_adapter`.
    dl_hits = [
        r for r in records if r.path == ".github/scripts/download_large_asset.sh"
    ]
    assert len(dl_hits) == 1
    assert dl_hits[0].tool_family == "curl"
    assert dl_hits[0].classification is INV.InventoryClassification.TYPED_ADAPTER

    # RED: `--check-unresolved` exits 1 when an unresolved site is present.
    assert INV.main(["--root", str(tmp_path), "--check-unresolved"]) == 1

    # GREEN: removing the unresolved dynamic executable makes `--check-unresolved` exit 0.
    _write(
        tmp_path,
        ".github/workflows/sample.yml",
        """\
name: Sample
on: push
jobs:
  j:
    runs-on: ubuntu-24.04
    steps:
      - uses: zackees/docker-mac-x64@deadbeef
        with:
          run: |
            curl -s http://10.0.2.2:8000/a
""",
    )
    assert INV.main(["--root", str(tmp_path), "--check-unresolved"]) == 0


def test_inventory_output_is_deterministic_and_live_repo_has_zero_unresolved() -> None:
    first = INV.build_inventory(ROOT)
    second = INV.build_inventory(ROOT)
    assert first == second

    json_one = INV.format_inventory(first, INV.OutputFormat.JSON)
    json_two = INV.format_inventory(second, INV.OutputFormat.JSON)
    assert json_one == json_two

    md_one = INV.format_inventory(first, INV.OutputFormat.MARKDOWN)
    md_two = INV.format_inventory(second, INV.OutputFormat.MARKDOWN)
    assert md_one == md_two

    doc = json.loads(json_one)
    assert doc["schema_version"] == 1
    assert doc["total"] == len(first)
    assert doc["total"] > 100
    assert "unresolved" not in doc["by_classification"]
    for row in doc["records"]:
        assert set(row.keys()) == {
            "path",
            "line",
            "surface",
            "tool_family",
            "classification",
            "owner",
            "disposition",
        }

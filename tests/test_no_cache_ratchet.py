"""Tests for `.github/scripts/no_cache_ratchet.py` and `_version_ratchet.py` (#5675)."""

from __future__ import annotations

import json
from collections.abc import Sequence
from pathlib import Path

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = REPO_ROOT / ".github" / "scripts"
vr = load_script_module(SCRIPTS_DIR / "_version_ratchet.py", "_version_ratchet")
ncr = load_script_module(SCRIPTS_DIR / "no_cache_ratchet.py", "no_cache_ratchet")


def _write_fake_repo(tmp_path: Path, *, version: str = "0.9.70") -> Path:
    (tmp_path / "Cargo.toml").write_text(
        f'[workspace]\n[workspace.package]\nversion = "{version}"\n',
        encoding="utf-8",
    )
    (tmp_path / "crates" / "demo" / "src").mkdir(parents=True)
    (tmp_path / "crates" / "demo" / "tests").mkdir(parents=True)
    (tmp_path / "src" / "soldr").mkdir(parents=True)
    (tmp_path / "ci").mkdir(parents=True)
    (tmp_path / ".github" / "scripts").mkdir(parents=True)
    (tmp_path / ".github" / "workflows").mkdir(parents=True)
    return tmp_path


def _write_baseline(
    repo: Path,
    files: dict[str, int],
    *,
    caps: Sequence[object] = ncr.DEFAULT_VERSION_CAPS,
    gates: Sequence[object] = (),
) -> Path:
    baseline = repo / "ci" / "no-cache-baseline.json"
    entries = tuple(
        ncr.BaselineEntry(rel_path=path, count=count)
        for path, count in sorted(files.items())
    )
    ncr.write_baseline(baseline, entries, caps, gates)
    return baseline


def test_live_repo_passes_no_cache_ratchet() -> None:
    rc = ncr.main(["--repo-root", str(REPO_ROOT)])
    assert rc == 0


def test_new_rust_python_and_workflow_sites_fail(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    repo = _write_fake_repo(tmp_path)
    (repo / "crates" / "demo" / "src" / "lib.rs").write_text(
        'fn run() { let _ = ["--no-cache", "cargo"]; }\n',
        encoding="utf-8",
    )
    (repo / "ci" / "helper.py").write_text(
        'CMD = ["soldr", "--no-cache", "build"]\n',
        encoding="utf-8",
    )
    (repo / ".github" / "workflows" / "demo.yml").write_text(
        "jobs:\n  build:\n    steps:\n      - run: SOLDR_CACHE_ENABLED=0 soldr test\n",
        encoding="utf-8",
    )
    assert ncr.main(["--repo-root", str(repo)]) == 1
    baseline = _write_baseline(repo, {})

    rc = ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)])
    err = capsys.readouterr().err
    assert rc == 1
    assert "NEW    crates/demo/src/lib.rs: 1 hit(s)" in err
    assert "NEW    ci/helper.py: 1 hit(s)" in err
    assert "NEW    .github/workflows/demo.yml: 1 hit(s)" in err


def test_bidirectional_zero_slack_fails_when_baseline_not_shrunk(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    repo = _write_fake_repo(tmp_path)
    (repo / "ci" / "legacy.py").write_text(
        'CMD = ["soldr", "build"]\n',
        encoding="utf-8",
    )
    baseline = _write_baseline(repo, {"ci/legacy.py": 1})

    rc = ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)])
    err = capsys.readouterr().err
    assert rc == 1
    assert "STALE  ci/legacy.py: 1 -> 0 hit(s)" in err


def test_excludes_tests_cfg_test_comments_and_third_party_flags(
    tmp_path: Path,
) -> None:
    repo = _write_fake_repo(tmp_path)
    # Test files are excluded everywhere.
    (repo / "crates" / "demo" / "tests" / "it.rs").write_text(
        'const F: &str = "--no-cache";\n',
        encoding="utf-8",
    )
    (repo / "crates" / "demo" / "src" / "foo_tests.rs").write_text(
        'const F: &str = "--no-cache";\n',
        encoding="utf-8",
    )
    (repo / "ci" / "test_helper.py").write_text(
        'CMD = ["soldr", "--no-cache", "test"]\n',
        encoding="utf-8",
    )
    # Production Rust file with comments, #[cfg(test)] block, and --no-cache-states.
    (repo / "crates" / "demo" / "src" / "lib.rs").write_text(
        "// Mentioning --no-cache and SOLDR_CACHE_ENABLED=0 in a comment is fine.\n"
        "/* Multi-line --no-cache comment */\n"
        'pub const OK: &str = "--no-cache-states";\n'
        "#[cfg(test)]\n"
        "mod tests {\n"
        '    const ALLOWED_IN_TEST: &str = "--no-cache";\n'
        '    const ENV: &str = "SOLDR_CACHE_ENABLED=0";\n'
        "}\n",
        encoding="utf-8",
    )
    # Production Python file with docstring, # comment, and third-party commands.
    (repo / "ci" / "docker_build.py").write_text(
        '"""Docstring mentioning soldr --no-cache and SOLDR_CACHE_ENABLED=0."""\n'
        "# Comment mentioning --no-cache\n"
        'APK = "apk add --no-cache gcc"\n'
        'DOCKER = "docker build --no-cache -t demo ."\n'
        'DOCKERX = "docker buildx build --no-cache -t demo ."\n'
        'PIP = "pip install --no-cache-dir pytest"\n'
        'STATES = ["soldr", "--no-cache-states", "cargo", "build"]\n',
        encoding="utf-8",
    )
    # Workflow with third-party commands and comments.
    (repo / ".github" / "workflows" / "ok.yml").write_text(
        "jobs:\n"
        "  docker:\n"
        "    steps:\n"
        "      # Never use --no-cache here\n"
        "      - run: apk add --no-cache curl\n"
        "      - run: docker build --no-cache .\n"
        "      - run: pip install --no-cache-dir ruff\n"
        "      - run: soldr --no-cache-states test\n",
        encoding="utf-8",
    )
    baseline = _write_baseline(repo, {})

    rc = ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)])
    assert rc == 0


def test_semver_numeric_ordering_and_parsing() -> None:
    v0970 = vr.parse_semver("0.9.70")
    v0971 = vr.parse_semver("v0.9.71-rc.1+build.42")
    v0972 = vr.parse_semver("0.9.72")
    v09100 = vr.parse_semver("0.9.100")

    assert v0970 < v0971 < v0972 < v09100
    assert v0971 == vr.SemVer(0, 9, 71)
    assert v09100.format() == "0.9.100"

    with pytest.raises(ValueError, match="invalid SemVer"):
        vr.parse_semver("0.9")
    with pytest.raises(ValueError, match="invalid SemVer"):
        vr.parse_semver("not-a-version")


def test_version_caps_lifecycle_0970_0971_0972(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    repo = _write_fake_repo(tmp_path, version="0.9.70")
    rust_file = repo / "crates" / "demo" / "src" / "lib.rs"
    ci_file = repo / "ci" / "legacy.py"
    rust_file.write_text('const X: &str = "--no-cache";\n', encoding="utf-8")
    ci_file.write_text('CMD = ["soldr", "--no-cache", "build"]\n', encoding="utf-8")
    baseline = _write_baseline(
        repo,
        {"crates/demo/src/lib.rs": 1, "ci/legacy.py": 1},
    )

    # At 0.9.70: both 0.9.71 and 0.9.72 milestones are dormant -> passes.
    assert ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)]) == 0
    _ = capsys.readouterr()

    # Bump Cargo.toml to 0.9.71 -> rust_core cap activates and FAILS!
    (repo / "Cargo.toml").write_text(
        '[workspace]\n[workspace.package]\nversion = "0.9.71"\n',
        encoding="utf-8",
    )
    rc_71_fail = ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)])
    err_71 = capsys.readouterr().err
    assert rc_71_fail == 1
    assert "VERSION CAP [rust_core] at v0.9.71" in err_71

    # Remove rust_core hit and shrink baseline -> PASSES at 0.9.71 even with CI legacy site!
    rust_file.write_text("pub fn clean() {}\n", encoding="utf-8")
    _write_baseline(repo, {"ci/legacy.py": 1})
    assert ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)]) == 0
    _ = capsys.readouterr()

    # Bump Cargo.toml to 0.9.72 -> all cap activates and FAILS (and rust_core cap hits retire_at)!
    (repo / "Cargo.toml").write_text(
        '[workspace]\n[workspace.package]\nversion = "0.9.72"\n',
        encoding="utf-8",
    )
    rc_72_fail = ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)])
    err_72 = capsys.readouterr().err
    assert rc_72_fail == 1
    assert "VERSION CAP [all] at v0.9.72" in err_72
    assert "STALE CAP GC [rust_core] retire_at=v0.9.72" in err_72

    # Remove CI legacy hit, retire the completed rust_core cap, shrink baseline -> PASSES at 0.9.72!
    ci_file.write_text('CMD = ["soldr", "build"]\n', encoding="utf-8")
    active_all_cap = (
        vr.VersionCap(
            at_version=vr.SemVer(0, 9, 72),
            retire_at=vr.SemVer(0, 9, 73),
            scope="all",
            max_total=0,
            rationale="Layer 4 burn-down",
        ),
    )
    _write_baseline(repo, {}, caps=active_all_cap)
    assert ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)]) == 0
    _ = capsys.readouterr()

    # At 0.9.73: all cap reached 0 and hit retire_at -> STALE CAP GC fires!
    (repo / "Cargo.toml").write_text(
        '[workspace]\n[workspace.package]\nversion = "0.9.73"\n',
        encoding="utf-8",
    )
    rc_73_gc = ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)])
    err_73 = capsys.readouterr().err
    assert rc_73_gc == 1
    assert "STALE CAP GC [all] retire_at=v0.9.73" in err_73


def test_feature_gate_promotion_and_gc(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    gate = vr.FeatureGate(
        id="fast-zccache-v2",
        introduced_at=vr.SemVer(0, 9, 70),
        promote_at=vr.SemVer(0, 9, 72),
        description="Remove fallback once v2 protocol is validated",
        issue="#5675",
        paths=("crates/soldr-daemon/src/proto.rs", "ci/flags.json"),
    )

    assert vr.evaluate_expired_gates(vr.SemVer(0, 9, 71), (gate,)) == []
    expired = vr.evaluate_expired_gates(vr.SemVer(0, 9, 72), (gate,))
    assert len(expired) == 1
    msg = expired[0].format_message()
    assert "EXPIRED GATE [fast-zccache-v2] (#5675)" in msg
    assert "promote the validated feature to always-on" in msg
    assert "crates/soldr-daemon/src/proto.rs" in msg

    # End-to-end via baseline JSON feature_gates field.
    repo = _write_fake_repo(tmp_path, version="0.9.71")
    baseline = _write_baseline(repo, {}, caps=(), gates=(gate,))
    assert ncr.main(["--repo-root", str(repo), "--baseline", str(baseline)]) == 0
    _ = capsys.readouterr()

    rc_expired = ncr.main(
        ["--repo-root", str(repo), "--baseline", str(baseline), "--version", "0.9.72"]
    )
    err = capsys.readouterr().err
    assert rc_expired == 1
    assert "EXPIRED GATE [fast-zccache-v2]" in err

    # Round-trip JSON schema sanity check.
    raw = json.loads(baseline.read_text(encoding="utf-8"))
    assert raw["feature_gates"][0]["id"] == "fast-zccache-v2"


def test_stale_cap_does_not_fire_if_count_nonzero() -> None:
    cap = vr.VersionCap(
        at_version=vr.SemVer(0, 9, 71),
        retire_at=vr.SemVer(0, 9, 72),
        scope="rust_core",
        max_total=0,
        rationale="Layer 3",
    )
    # Count > 0 triggers VersionCapViolation, not StaleCapViolation.
    assert vr.evaluate_stale_caps(vr.SemVer(0, 9, 72), (cap,), {"rust_core": 2}) == []
    stale = vr.evaluate_stale_caps(vr.SemVer(0, 9, 72), (cap,), {"rust_core": 0})
    assert len(stale) == 1
    assert "STALE CAP GC [rust_core]" in stale[0].format_message()

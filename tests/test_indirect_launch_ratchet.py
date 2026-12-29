"""RED -> GREEN tests for `.github/scripts/indirect_launch_ratchet.py`
(soldr#5521, soldr#5524, soldr#5512)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parent.parent
GUARD = load_script_module(
    ROOT / ".github" / "scripts" / "indirect_launch_ratchet.py",
    "soldr_indirect_launch_ratchet",
)


def test_python_scanner_catches_shell_true_os_indirect_and_wrapped_argv() -> None:
    bad = """
import os, subprocess, sys

def bad_launches():
    os.system("echo hi")
    os.popen("ls")
    os.execvp("sh", ["sh", "-c", "true"])
    subprocess.run("echo hi", shell=True)
    subprocess.run(["/bin/sh", "-c", "echo hi"])
    subprocess.Popen(["cmd.exe", "/C", "dir"])
    subprocess.check_output(["powershell", "-NoProfile", "-Command", "Get-Date"])
    cmd = ["env", "FOO=1", "bar"]
    subprocess.run(cmd)
    py_cmd = [sys.executable, "-c", "print(1)"]
    run(py_cmd)
"""
    findings = GUARD.scan_python_source("ci/example.py", bad)
    kinds = [item.kind for item in findings]
    assert kinds.count(GUARD.FindingKind.PY_OS_INDIRECT) == 3
    assert kinds.count(GUARD.FindingKind.PY_SHELL_TRUE) == 1
    assert kinds.count(GUARD.FindingKind.PY_INDIRECT_ARGV) == 5


def test_python_scanner_ignores_direct_tools_comments_and_inert_strings() -> None:
    clean = """
import subprocess, sys

# os.system("ignored") subprocess.run("x", shell=True)
DOC = "sh -c echo && cmd /C dir && powershell -Command Get-Date"

def clean_launches():
    subprocess.run(["git", "status"], check=True)
    subprocess.run(["docker", "run", "--rm", "alpine", "sh", "-c", "true"], check=True)
    subprocess.run([sys.executable, "ci/script.py"], check=True)
"""
    findings = GUARD.scan_python_source("ci/clean.py", clean)
    assert findings == []


def test_rust_scanner_catches_indirect_shells_and_raw_git_outside_owner() -> None:
    bad = """
fn bad() {
    let _ = Command::new("/bin/bash").args(["-c", "echo"]);
    let _ = ManagedCommand::new("powershell.exe", ChildEnvPolicy::Probe);
    let _ = Command::new(powershell).args(["-NoProfile", "-Command", "1"]);
    let _ = Command::new("python3").args(["-c", "print(1)"]);
    let _ = Command::new("git");
    let _ = ManagedCommand::new("git.exe", ChildEnvPolicy::Probe);
}
#[cfg(test)]
mod tests {
    fn ignored() {
        let _ = Command::new("sh").args(["-c", "true"]);
        let _ = Command::new("git").args(["status"]);
    }
}
"""
    findings = GUARD.scan_rust_source("crates/soldr-cli/src/sample.rs", bad)
    indirect = [f for f in findings if f.kind is GUARD.FindingKind.RUST_INDIRECT_LAUNCH]
    raw_git = [f for f in findings if f.kind is GUARD.FindingKind.RUST_RAW_GIT]
    assert len(indirect) == 4
    assert len(raw_git) == 2

    # Inside the designated Git owner, raw git launches are permitted.
    in_owner = GUARD.scan_rust_source(
        "crates/soldr-core/src/core/tools/git/manifest.rs",
        'fn render() { let _ = ManagedCommand::new("git", ChildEnvPolicy::Probe); }\n',
    )
    assert in_owner == []

    # Inside the designated shell owner, explicit shell launches are permitted.
    in_shell_owner = GUARD.scan_rust_source(
        GUARD.EXEMPT_SHELL_OWNER,
        'fn render() { let _ = Command::new("sh").args(["-c", "echo"]); }\n',
    )
    assert in_shell_owner == []


def test_tool_manifest_boundary_red_to_green(tmp_path: Path) -> None:
    tools = tmp_path / "tools"
    demo = tools / "demo"
    demo.mkdir(parents=True)
    (tools / "mod.rs").write_text("pub mod demo;\n", encoding="utf-8")
    (demo / "manifest.rs").write_text(
        """
impl ToolManifest for Manifest {
    fn render(&self, req: Req) -> Command {
        let mut c = ManagedCommand::new("demo", ChildEnvPolicy::Probe).into_command();
        c.arg("--version");
        c
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn golden() {
        let cmd = Manifest.render(Req::Version);
        assert_eq!(cmd.get_program(), "demo");
        assert!(cmd.get_args().eq(["--version"]));
    }
}
""",
        encoding="utf-8",
    )
    (demo / "client.rs").write_text(
        """
pub fn bad() {
    let mut c = Command::new("demo");
    c.arg("--bad");
}
""",
        encoding="utf-8",
    )

    red = GUARD.audit_tool_manifest_boundary(tools)
    assert any("Command::new(" in v for v in red), red
    assert any(".arg(" in v for v in red), red

    (demo / "client.rs").write_text(
        "pub fn ok() { /* Command::new inside comment is inert */ }\n",
        encoding="utf-8",
    )
    assert GUARD.audit_tool_manifest_boundary(tools) == []


def test_bidirectional_ratchet_enforces_both_directions() -> None:
    baseline = {"a.py": 2, "b.py": 1}
    assert GUARD.evaluate_ratchet({"a.py": 2, "b.py": 1}, baseline, "test") == (
        GUARD.RatchetResult(exceeded=(), stale=())
    )

    grown = GUARD.evaluate_ratchet({"a.py": 3, "b.py": 1, "c.py": 1}, baseline, "test")
    assert len(grown.exceeded) == 2
    assert grown.stale == ()

    shrunk = GUARD.evaluate_ratchet({"a.py": 1}, baseline, "test")
    assert shrunk.exceeded == ()
    assert len(shrunk.stale) == 2


def test_blindspot_surfaces_red_to_green_in_indirect_launch_ratchet(
    tmp_path: Path,
) -> None:
    """soldr#5720: extensionless `push`, `bench/` (incl. `test_darwin_symbols.py`),
    and `.claude/skills/` are scanned and fail RED on indirect launches / os.execvpe."""
    assert GUARD.is_python_production_file("bench/test_darwin_symbols.py") is True
    assert GUARD.is_python_production_file(".github/scripts/test_demo.py") is False

    push_file = tmp_path / "push"
    push_file.write_text(
        'import os\nos.execvpe("uv", ["uv", "--version"], {})\n',
        encoding="utf-8",
    )
    bench_dir = tmp_path / "bench"
    bench_dir.mkdir()
    bench_parent = bench_dir / "parent_cache_bench.py"
    bench_parent.write_text(
        'run_captured(["powershell", "-NoProfile", "-Command", "Get-Date"])\n',
        encoding="utf-8",
    )
    bench_darwin = bench_dir / "test_darwin_symbols.py"
    bench_darwin.write_text(
        'run_streaming("probe", ["sh", "-c", "echo hi"])\n',
        encoding="utf-8",
    )
    skill_dir = tmp_path / ".claude" / "skills" / "demo"
    skill_dir.mkdir(parents=True)
    skill_file = skill_dir / "helper.py"
    skill_file.write_text(
        'import subprocess\nsubprocess.run(["bash", "-c", "true"])\n',
        encoding="utf-8",
    )

    findings = GUARD.collect_repo_findings(tmp_path)
    by_path = {item.path: item.kind for item in findings}
    assert by_path["push"] is GUARD.FindingKind.PY_OS_INDIRECT
    assert by_path["bench/parent_cache_bench.py"] is GUARD.FindingKind.PY_INDIRECT_ARGV
    assert by_path["bench/test_darwin_symbols.py"] is GUARD.FindingKind.PY_INDIRECT_ARGV
    assert (
        by_path[".claude/skills/demo/helper.py"] is GUARD.FindingKind.PY_INDIRECT_ARGV
    )

    for clean_path in (push_file, bench_parent, bench_darwin, skill_file):
        clean_path.write_text("# migrated to typed async client\n", encoding="utf-8")
    assert GUARD.collect_repo_findings(tmp_path) == []


def test_live_repo_passes_indirect_launch_and_manifest_guard() -> None:
    assert ".github/actions/setup-soldr" in GUARD.PY_PRODUCTION_DIRS
    assert GUARD.PY_INDIRECT_BASELINE == {}
    assert GUARD.RUST_INDIRECT_BASELINE == {}
    assert GUARD.RUST_RAW_GIT_BASELINE == {}
    assert GUARD.collect_repo_findings(ROOT) == []
    assert GUARD.audit_tool_manifest_boundary(ROOT / GUARD.TOOLS_ROOT_REL) == []
    assert GUARD.main([]) == 0

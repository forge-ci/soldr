"""RED -> GREEN tests for `.github/scripts/indirect_launch_ratchet.py`
(soldr#5521, soldr#5524, soldr#5512)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from unittest.mock import patch

from conftest import load_script_module


@dataclass(frozen=True)
class _RootClientCase:
    label: str
    client_path: Path


ROOT = Path(__file__).resolve().parent.parent
GUARD = load_script_module(
    ROOT / ".github" / "scripts" / "indirect_launch_ratchet.py",
    "soldr_indirect_launch_ratchet",
)
REGISTRY = load_script_module(
    ROOT / ".github" / "scripts" / "tool_registry_guard.py",
    "soldr_tool_registry_guard",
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


def test_python_scanner_rejects_raw_tools_but_ignores_inert_strings() -> None:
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
    assert [f.kind for f in findings] == [GUARD.FindingKind.PY_RAW_TOOL] * 2
    assert "git" in findings[0].detail and "docker" in findings[1].detail


def test_rust_scanner_catches_indirect_shells_and_all_registered_fixed_tools() -> None:
    bad = """
fn bad() {
    let _ = Command::new("/bin/bash").args(["-c", "echo"]);
    let _ = ManagedCommand::new("powershell.exe", ChildEnvPolicy::Probe);
    let _ = Command::new(powershell).args(["-NoProfile", "-Command", "1"]);
    let _ = Command::new("python3").args(["-c", "print(1)"]);
    let _ = Command::new("git");
    let _ = ManagedCommand::new("git.exe", ChildEnvPolicy::Probe);
    let _ = Command::new("docker");
    let _ = ManagedCommand::new("zstd", ChildEnvPolicy::Probe);
    let _ = Command::new("uv");
    let _ = Command::new("tailscale");
    let _ = Command::new("btrfs");
    let _ = Command::new("xcrun");
    let _ = Command::new("tasklist.exe");
    let _ = Command::new("chmod");
}
#[cfg(test)]
mod tests {
    fn ignored() {
        let _ = Command::new("sh").args(["-c", "true"]);
        let _ = Command::new("git").args(["status"]);
        let _ = Command::new("docker").args(["ps"]);
    }
}
"""
    findings = GUARD.scan_rust_source("crates/soldr-cli/src/sample.rs", bad)
    indirect = [f for f in findings if f.kind is GUARD.FindingKind.RUST_INDIRECT_LAUNCH]
    raw_tools = [
        f for f in findings if f.kind is GUARD.FindingKind.RUST_RAW_REGISTERED_TOOL
    ]
    assert len(indirect) == 4
    assert len(raw_tools) == 10
    details = " ".join(f.detail for f in raw_tools)
    for expected in (
        "git",
        "docker",
        "zstd",
        "uv",
        "tailscale",
        "btrfs",
        "xcrun",
        "tasklist.exe",
        "chmod",
    ):
        assert expected in details, raw_tools

    # Inside the designated owners, raw launches of their own executables are permitted.
    assert (
        GUARD.scan_rust_source(
            "crates/soldr-core/src/core/tools/git/manifest.rs",
            'fn render() { let _ = ManagedCommand::new("git", ChildEnvPolicy::Probe); }\n',
        )
        == []
    )
    assert (
        GUARD.scan_rust_source(
            "crates/soldr-cache/src/cache_lib/tools/archive/manifest.rs",
            'fn render() { let _ = ManagedCommand::new("zstd", ChildEnvPolicy::Probe); }\n',
        )
        == []
    )
    assert (
        GUARD.scan_rust_source(
            "crates/soldr-platform/src/platform/ops/container.rs",
            'fn render() { let _ = Command::new("docker"); }\n',
        )
        == []
    )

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


def test_all_five_rust_tool_roots_fail_red_on_injected_non_manifest_arg_and_pass_green(
    tmp_path: Path,
) -> None:
    """soldr#5716: every one of the 5 Rust tool roots fails RED on injected `.arg(`
    outside manifest files and passes GREEN once clean."""
    good_manifest = """
impl ToolManifest for Manifest {
    fn render(&self, _: ()) -> Command {
        let mut c = ManagedCommand::new("demo", ChildEnvPolicy::Probe).into_command();
        c.arg("--version");
        c
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn golden() {
        let cmd = Manifest.render(());
        assert_eq!(cmd.get_program(), "demo");
        assert!(cmd.get_args().eq(["--version"]));
    }
}
"""
    # Seed all 4 ToolManifest roots cleanly.
    for root_rel in GUARD.TOOL_MANIFEST_ROOTS:
        root_dir = tmp_path / root_rel
        demo_dir = root_dir / "demo"
        demo_dir.mkdir(parents=True)
        (root_dir / "mod.rs").write_text("pub mod demo;\n", encoding="utf-8")
        (demo_dir / "manifest.rs").write_text(good_manifest, encoding="utf-8")
        (demo_dir / "mod.rs").write_text("pub fn clean() {}\n", encoding="utf-8")

    # Seed the 5th root (`soldr-platform/src/platform/ops`) cleanly.
    ops_dir = tmp_path / GUARD.PLATFORM_OPS_ROOT_REL
    ops_dir.mkdir(parents=True)
    (ops_dir / "mod.rs").write_text("pub mod host;\nmod ops_tests;\n", encoding="utf-8")
    (ops_dir / "ops_tests.rs").write_text(
        "#[test]\nfn golden() { let _ = (plan.program(), plan.args()); }\n",
        encoding="utf-8",
    )
    (ops_dir / "host.rs").write_text("pub fn clean() {}\n", encoding="utf-8")

    assert GUARD.audit_all_tool_roots(tmp_path) == []

    # Inject a non-manifest `.arg(` into EACH of the 5 roots one by one -> RED -> GREEN.
    root_client_files: list[_RootClientCase] = [
        _RootClientCase(
            label=root_rel.as_posix(),
            client_path=tmp_path / root_rel / "demo" / "mod.rs",
        )
        for root_rel in GUARD.TOOL_MANIFEST_ROOTS
    ]
    root_client_files.append(
        _RootClientCase(
            label=GUARD.PLATFORM_OPS_ROOT_REL.as_posix(),
            client_path=ops_dir / "host.rs",
        )
    )
    for case in root_client_files:
        case.client_path.write_text(
            'pub fn bad(cmd: &mut std::process::Command) { cmd.arg("--smuggled"); }\n',
            encoding="utf-8",
        )
        red = GUARD.audit_all_tool_roots(tmp_path)
        assert any(case.label in v and ".arg(" in v for v in red), (case.label, red)
        case.client_path.write_text("pub fn clean() {}\n", encoding="utf-8")
        assert GUARD.audit_all_tool_roots(tmp_path) == []


def test_tool_registry_validator_red_to_green_all_invariants(tmp_path: Path) -> None:
    """soldr#5716: duplicate ID, duplicate alias, missing owner, unregistered
    manifest directory, platform leaf violation, and FORBIDDEN_FIXED_TOOLS drift
    all fail RED and pass GREEN once fixed."""
    base_reg = REGISTRY.load_registry(ROOT)
    assert REGISTRY.validate_registry_schema(base_reg) == []

    # Duplicate ID + alias collision + missing Windows alias -> RED.
    bad_entry = REGISTRY.ToolEntry(
        id=base_reg.tools[0].id,
        aliases=("git",),
        owner_module=base_reg.tools[0].owner_module,
        additional_owners=(),
        operations=("op",),
        resolution_policy=REGISTRY.ResolutionPolicy.AMBIENT_PATH,
        execution_policy=base_reg.tools[0].execution_policy,
        passthrough_policy=REGISTRY.PassthroughPolicy.FORBIDDEN_FIXED_TOOL,
        passthrough_rationale="dup test",
        platforms=(REGISTRY.PlatformKind.WINDOWS,),
        test_fixtures=base_reg.tools[0].test_fixtures,
    )
    bad_reg = REGISTRY.ToolRegistry(
        schema_version=base_reg.schema_version,
        rust_tool_manifest_roots=base_reg.rust_tool_manifest_roots,
        rust_platform_ops_root=base_reg.rust_platform_ops_root,
        python_manifest_roots=base_reg.python_manifest_roots,
        python_manifest_files=base_reg.python_manifest_files,
        tools=(*base_reg.tools, bad_entry),
    )
    schema_red = REGISTRY.validate_registry_schema(bad_reg)
    assert any("duplicate canonical tool id" in e for e in schema_red), schema_red
    assert any("alias collision for `git`" in e for e in schema_red), schema_red
    assert any("supports windows" in e for e in schema_red), schema_red

    # FORBIDDEN_FIXED_TOOLS drift -> RED -> GREEN.
    parity_red = REGISTRY.check_passthrough_forbidden_parity(
        base_reg, 'pub const FORBIDDEN_FIXED_TOOLS: &[&str] = &["git"];\n'
    )
    assert any("`docker`" in e and "missing" in e for e in parity_red), parity_red
    live_passthrough = (ROOT / REGISTRY.PASSTHROUGH_MOD_REL).read_text(encoding="utf-8")
    assert REGISTRY.check_passthrough_forbidden_parity(base_reg, live_passthrough) == []

    # Synthetic workspace: unregistered manifest + missing owner + soldr-platform leaf violation -> RED -> GREEN.
    demo_manifest = tmp_path / "crates/soldr-core/src/core/tools/demo/manifest.rs"
    demo_manifest.parent.mkdir(parents=True)
    demo_manifest.write_text("// demo\n", encoding="utf-8")
    rogue_manifest = tmp_path / "crates/soldr-core/src/core/tools/rogue/manifest.rs"
    rogue_manifest.parent.mkdir(parents=True)
    rogue_manifest.write_text("// rogue\n", encoding="utf-8")
    ops_host = tmp_path / "crates/soldr-platform/src/platform/ops/host.rs"
    ops_host.parent.mkdir(parents=True)
    ops_host.write_text("// host\n", encoding="utf-8")
    py_manifest = tmp_path / "ci/_tools/demo_manifest.py"
    py_manifest.parent.mkdir(parents=True)
    py_manifest.write_text("# py\n", encoding="utf-8")
    pkg_manifest = tmp_path / "src/soldr/_soldr_manifest.py"
    pkg_manifest.parent.mkdir(parents=True)
    pkg_manifest.write_text("# pkg\n", encoding="utf-8")
    passthrough_file = tmp_path / REGISTRY.PASSTHROUGH_MOD_REL
    passthrough_file.parent.mkdir(parents=True)
    passthrough_file.write_text(
        'pub const FORBIDDEN_FIXED_TOOLS: &[&str] = &["demo"];\n', encoding="utf-8"
    )
    (passthrough_file.parent / "manifest.rs").write_text(
        "// passthrough\n", encoding="utf-8"
    )
    platform_cargo = tmp_path / REGISTRY.PLATFORM_CARGO_REL
    platform_cargo.parent.mkdir(parents=True, exist_ok=True)
    platform_cargo.write_text(
        '[package]\nname = "soldr-platform"\n[dependencies]\nsoldr-core = { path = "../soldr-core" }\n',
        encoding="utf-8",
    )

    synth_raw = """{
      "schema_version": 1,
      "rust_tool_manifest_roots": ["crates/soldr-core/src/core/tools"],
      "rust_platform_ops_root": "crates/soldr-platform/src/platform/ops",
      "python_manifest_roots": ["ci/_tools"],
      "python_manifest_files": ["src/soldr/_soldr_manifest.py"],
      "tools": [
        {
          "id": "demo",
          "aliases": ["demo", "demo.exe"],
          "owner_module": "crates/soldr-core/src/core/tools/missing/manifest.rs",
          "additional_owners": [
            "crates/soldr-platform/src/platform/ops/host.rs",
            "ci/_tools/demo_manifest.py",
            "src/soldr/_soldr_manifest.py"
          ],
          "operations": ["version"],
          "resolution_policy": "ambient_path",
          "execution_policy": {
            "env_policy": "probe",
            "privilege_class": "read_only_probe",
            "transport": "async_command"
          },
          "passthrough_policy": "forbidden_fixed_tool",
          "passthrough_rationale": "demo",
          "platforms": ["linux", "windows"],
          "test_fixtures": ["crates/soldr-core/src/core/tools/demo/manifest.rs"]
        }
      ]
    }"""
    synth_red = REGISTRY.validate_registry_against_workspace(
        REGISTRY.parse_registry_json(synth_raw), tmp_path
    )
    assert any("does not exist on disk" in e for e in synth_red), synth_red
    assert any("unregistered Rust tool manifest directory" in e for e in synth_red), (
        synth_red
    )
    assert any(
        "leaf crate must never depend on `soldr-core`" in e for e in synth_red
    ), synth_red

    # Fix all 3 -> GREEN.
    platform_cargo.write_text(
        '[package]\nname = "soldr-platform"\n[dependencies]\nserde = "1"\n',
        encoding="utf-8",
    )
    synth_green_raw = synth_raw.replace(
        '"owner_module": "crates/soldr-core/src/core/tools/missing/manifest.rs"',
        '"owner_module": "crates/soldr-core/src/core/tools/demo/manifest.rs"',
    ).replace(
        '"src/soldr/_soldr_manifest.py"',
        '"src/soldr/_soldr_manifest.py", "crates/soldr-core/src/core/tools/rogue/manifest.rs", "crates/soldr-core/src/core/tools/passthrough/manifest.rs"',
    )
    assert (
        REGISTRY.validate_registry_against_workspace(
            REGISTRY.parse_registry_json(synth_green_raw), tmp_path
        )
        == []
    )


def test_live_repo_passes_indirect_launch_and_manifest_guard() -> None:
    assert ".github/actions/setup-soldr" in GUARD.PY_PRODUCTION_DIRS
    assert GUARD.PY_INDIRECT_BASELINE == {}
    assert GUARD.RUST_INDIRECT_BASELINE == {}
    assert GUARD.RUST_RAW_REGISTERED_TOOL_BASELINE == {}
    assert GUARD.audit_all_tool_roots(ROOT) == []
    assert (
        REGISTRY.validate_registry_against_workspace(REGISTRY.load_registry(ROOT), ROOT)
        == []
    )
    # Assert on the CLI's real scan instead of scanning the entire repo twice.
    collect = GUARD.collect_repo_findings

    def checked_scan(root: Path) -> list[object]:
        findings = collect(root)
        assert findings == []
        return findings

    with patch.object(GUARD, "collect_repo_findings", side_effect=checked_scan) as scan:
        assert GUARD.main([]) == 0
        scan.assert_called_once_with(ROOT)


def test_fixed_executables_require_an_exact_renderer_even_for_passthrough_tools() -> (
    None
):
    bad = r"""
use std::process::Command as Child;
fn launch(program: &str) { Child::new(program); }
fn rejected() {
    let bin = PathBuf::from(r"C:\Tools\GIT.EXE");
    let alias = bin;
    Child::new(
        alias
    ).arg("status");
    launch("other-tool");
    CommandSpec::new(Path::new("/usr/bin/cargo"));
    ManagedCommand::new("git", policy);
}
"""
    path = "crates/soldr-core/src/core/tools/git/client.rs"
    hits = GUARD.scan_rust_source(path, bad)
    assert [item.line for item in hits] == [7, 10, 11, 12]
    assert "worktree_state()" in hits[0].replacement
    assert hits[1].kind is GUARD.FindingKind.RUST_UNREGISTERED_TOOL
    assert "cargo" in hits[2].detail
    assert "git/manifest.rs" in hits[3].replacement
    assert not REGISTRY.owner_matches_source_path(
        "git/manifest.rs", "git/rogue_manifest.rs"
    )
    assert not GUARD.scan_rust_source(
        path,
        r"""
        /* Command::new("unknown"); */
        let text = r#"Command::new("git")"#;
        let _ = Git::new(root).worktree_state();
        let _ = Command::new(request.program());
    """,
    )


def test_python_alias_and_hidden_launcher_reject_unknown_and_registered_tools() -> None:
    source = """
from subprocess import run as invoke
def execute(tool):
    invoke([tool, '--version'])
def check():
    tool = '/opt/bin/new-tool'
    execute(tool)
    binary = 'git.exe'
    argv = [binary, 'status']
    invoke(args=argv)
    invoke(user_argv)
    print(['other-tool', '--help'])
"""
    hits = GUARD.scan_python_source("ci/new.py", source)
    assert [item.line for item in hits] == [7, 10]
    assert "unregistered" in hits[0].replacement
    assert "git" in hits[1].detail


def test_build_script_and_folded_workflow_are_scanned(tmp_path: Path) -> None:
    for rel, source in (
        ("crates/demo/build.rs", 'fn main() { Command::new("unregistered"); }'),
        (
            "release",
            '#!/usr/bin/env python3\nimport subprocess\nsubprocess.run(["unknown"])',
        ),
        (
            ".github/workflows/ci.yml",
            "steps:\n  - run: >-\n      /usr/bin/git\n      status\n",
        ),
    ):
        path = tmp_path / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source)
    hits = GUARD.collect_repo_findings(tmp_path)
    assert sorted((item.path, item.line) for item in hits) == [
        (".github/workflows/ci.yml", 2),
        ("crates/demo/build.rs", 1),
        ("release", 3),
    ]


def test_inventory_reports_unresolved_and_zero_hit_families(tmp_path: Path) -> None:
    registry = tmp_path / REGISTRY.REGISTRY_REL
    registry.parent.mkdir(parents=True)
    registry.write_bytes((ROOT / REGISTRY.REGISTRY_REL).read_bytes())
    (tmp_path / "probe").write_text(
        "#!/usr/bin/env python3\nimport subprocess\nsubprocess.run(argv)\n"
    )
    (tmp_path / "example.sh").write_text('echo "git status"\ngit status\n')
    records = list(GUARD.inventory(tmp_path))
    assert records == list(GUARD.inventory(tmp_path))
    assert any(
        r.get("path") == "probe" and r.get("disposition") == "unresolved-review"
        for r in records
    )
    assert any(r.get("tool") == "git" and r.get("sites") == 1 for r in records)
    assert any(r.get("tool") == "tar" and r.get("sites") == 0 for r in records)


def test_hidden_raw_protocol_and_whitespace_argv_are_rejected(tmp_path: Path) -> None:
    client = tmp_path / "client.rs"
    client.write_text(
        "fn invoke(\n args: &[&str],\n) -> Option<String> {\n"
        "    cmd . args\n (args);\n    None\n}\n"
    )
    violations = REGISTRY.audit_tool_client_file(
        tmp_path,
        client,
        GUARD._strip_rust_cfg_test_items,
        GUARD._mask_rust_comments_and_strings,
    )
    assert any("raw argv wrapper" in issue for issue in violations)
    assert any("forbidden outside" in issue for issue in violations)


def test_shell_inventory_does_not_treat_heredoc_contents_as_launches() -> None:
    source = "run: |\n  cat <<'EOF'\n  git status\n  EOF\n  exec /usr/bin/git status\n"
    assert [
        (site.executable, site.line)
        for site in GUARD.shell_launches(source, workflow=True)
    ] == [("cat", 2), ("/usr/bin/git", 5)]


def test_mandatory_guard_runs_inside_soldr_lint() -> None:
    import tomllib

    checks = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["metadata"][
        "soldr"
    ]["lint"]["check"]
    guards = [check["run"] for check in checks if check["name"] == "guards"]
    assert len(guards) == 1
    assert guards[0][-3:] == ["ci/local_gate.py", "--lane", "attest-guards"]
    assert (
        'script("indirect_launch_ratchet.py")'
        in (ROOT / "ci/local_gate.py").read_text()
    )
    assert not any(
        "indirect_launch_ratchet.py" in file.read_text()
        for file in (ROOT / ".github/workflows").glob("*.y*ml")
    )

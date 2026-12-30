"""Unit and subprocess tests for `./push` Dell remote-gate offload (gh-runner#484)."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import os
import shutil
import stat
import subprocess
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType

import pytest

from soldr import _env
from soldr._env import EnvKey
from soldr._process import run_captured

ROOT = Path(__file__).resolve().parents[1]
PUSH_SCRIPT = ROOT / "push"
TEST_LINTER_PIN = "forge-ci/ci.yml@3819e0d5ec81ffb5cf77dae5749afc4433f49f77"


@dataclass(frozen=True)
class ExecCall:
    cmd: list[str]
    base: str | None
    remote: str | None

    @classmethod
    def from_exec(cls, cmd: list[str], child_env: Mapping[str, str]) -> ExecCall:
        return cls(
            cmd=cmd,
            base=child_env.get("SOLDR_PUSH_BASE"),
            remote=child_env.get("SOLDR_PUSH_REMOTE"),
        )


@dataclass(frozen=True)
class ToolEvent:
    tool: str
    argv: list[str]
    base: str | None
    remote: str | None


@dataclass(frozen=True)
class PushRun:
    proc: subprocess.CompletedProcess[str]
    events: list[ToolEvent]


def _load_push() -> ModuleType:
    loader = importlib.machinery.SourceFileLoader("soldr_push_script", str(PUSH_SCRIPT))
    spec = importlib.util.spec_from_loader("soldr_push_script", loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


def _make_repo(tmp_path: Path, *, linter: str | None = TEST_LINTER_PIN) -> Path:
    repo_root = tmp_path / "soldr"
    repo_root.mkdir()
    ci_toml = (
        f'schema = 3\nlinter = "{linter}"\n' if linter is not None else "schema = 3\n"
    )
    (repo_root / "ci.toml").write_text(ci_toml, encoding="utf-8")
    return repo_root


def _make_remote_gate(root: Path) -> Path:
    script = root / "scripts" / "remote-gate.py"
    script.parent.mkdir(parents=True, exist_ok=True)
    script.write_text("#!/usr/bin/env python3\n", encoding="utf-8")
    return script


def test_remote_offload_success_hands_off_to_prooft_push(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    remote_gate = _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[ExecCall] = []

    def fake_run(cmd: list[str]) -> int:
        ran.append(cmd)
        return 0

    def fake_exec(cmd: list[str], child_env: Mapping[str, str]) -> int:
        assert child_env["UV_PYTHON"] == "3.13"
        execed.append(ExecCall.from_exec(cmd, child_env))
        return 0

    code = push.main(
        ["--no-pr"],
        env=_env.child_env({"UV_PYTHON": "3.15"}),
        repo_root=repo_root,
        run_cmd=fake_run,
        exec_prooft=fake_exec,
    )

    assert code == 0
    assert ran == [
        [
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "python",
            str(remote_gate),
            "auto",
            str(repo_root),
            "--prooft",
        ]
    ]
    assert len(execed) == 1
    call = execed[0]
    assert call.cmd == [
        "uv",
        "run",
        "--no-project",
        "--python",
        "3.13",
        "--isolated",
        "--with",
        f"git+https://github.com/{TEST_LINTER_PIN}",
        "--with",
        push.PROOFT,
        "python",
        "ci/push_prooft.py",
        "--no-pr",
        "--base",
        "main",
    ]
    assert call.base == "main"
    assert call.remote == "origin"
    assert capsys.readouterr().err == ""


def test_remote_offload_preserves_explicit_base_and_remote(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    remote_gate = _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[ExecCall] = []

    code = push.main(
        ["--no-pr", "--base", "release", "--remote", "upstream"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd, child_env: (
            execed.append(ExecCall.from_exec(cmd, child_env)),
            0,
        )[1],
    )

    assert code == 0
    assert ran == [
        [
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "python",
            str(remote_gate),
            "auto",
            str(repo_root),
            "--prooft",
        ]
    ]
    assert len(execed) == 1
    call = execed[0]
    assert call.cmd == [
        "uv",
        "run",
        "--no-project",
        "--python",
        "3.13",
        "--isolated",
        "--with",
        f"git+https://github.com/{TEST_LINTER_PIN}",
        "--with",
        push.PROOFT,
        "python",
        "ci/push_prooft.py",
        "--no-pr",
        "--base",
        "release",
        "--remote",
        "upstream",
    ]
    assert call.base == "release"
    assert call.remote == "upstream"
    assert capsys.readouterr().err == ""


def test_remote_offload_exit_75_falls_back_to_local_prooft_push(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[ExecCall] = []

    def fake_run(cmd: list[str]) -> int:
        ran.append(cmd)
        return 75

    def fake_exec(cmd: list[str], child_env: Mapping[str, str]) -> int:
        execed.append(ExecCall.from_exec(cmd, child_env))
        return 0

    code = push.main(
        ["--remote", "upstream"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=fake_run,
        exec_prooft=fake_exec,
    )

    assert code == 0
    assert len(ran) == 1
    assert len(execed) == 1
    call = execed[0]
    assert call.cmd == [
        "uv",
        "run",
        "--no-project",
        "--python",
        "3.13",
        "--isolated",
        "--with",
        f"git+https://github.com/{TEST_LINTER_PIN}",
        "--with",
        push.PROOFT,
        "python",
        "ci/push_prooft.py",
        "--remote",
        "upstream",
        "--base",
        "main",
    ]
    assert call.base == "main"
    assert call.remote == "upstream"
    assert (
        "Dells unavailable or draining; falling back to local ./push"
        in capsys.readouterr().err
    )


@pytest.mark.parametrize("remote_rc", [1, 2])
def test_remote_offload_failure_propagates_without_local_fallback(
    tmp_path: Path, capsys: pytest.CaptureFixture[str], remote_rc: int
) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    def fake_run(cmd: list[str]) -> int:
        ran.append(cmd)
        return remote_rc

    def fake_exec(cmd: list[str], _child_env: Mapping[str, str]) -> int:
        execed.append(cmd)
        return 0

    code = push.main(
        [],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=fake_run,
        exec_prooft=fake_exec,
    )

    assert code == remote_rc
    assert len(ran) == 1
    assert execed == []
    err = capsys.readouterr().err
    assert f"remote gate failed (exit {remote_rc}); nothing was pushed" in err
    assert "./push --local" in err


def test_local_flag_bypasses_remote_and_is_stripped(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[ExecCall] = []

    code = push.main(
        ["--local", "--no-pr", "--base", "main"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd, child_env: (
            execed.append(ExecCall.from_exec(cmd, child_env)),
            0,
        )[1],
    )

    assert code == 0
    assert ran == []
    assert len(execed) == 1
    call = execed[0]
    assert call.cmd == [
        "uv",
        "run",
        "--no-project",
        "--python",
        "3.13",
        "--isolated",
        "--with",
        f"git+https://github.com/{TEST_LINTER_PIN}",
        "--with",
        push.PROOFT,
        "python",
        "ci/push_prooft.py",
        "--no-pr",
        "--base",
        "main",
    ]
    assert call.base == "main"
    assert call.remote == "origin"


@pytest.mark.parametrize(
    "env",
    [
        {"SOLDR_PUSH_LOCAL": "1"},
        {"SOLDR_REMOTE_GATE": "1"},
    ],
)
def test_env_guards_bypass_remote_offload(tmp_path: Path, env: dict[str, str]) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    code = push.main(
        ["--no-pr"],
        env=_env.child_env(env),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd, _child_env: (execed.append(cmd), 0)[1],
    )

    assert code == 0
    assert ran == []
    assert execed == [
        [
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "--isolated",
            "--with",
            f"git+https://github.com/{TEST_LINTER_PIN}",
            "--with",
            push.PROOFT,
            "python",
            "ci/push_prooft.py",
            "--no-pr",
            "--base",
            "main",
        ]
    ]


@pytest.mark.parametrize(
    "argv",
    [
        ["--dry-run"],
        ["--no-pr", "--dry-run"],
        ["-h"],
        ["--help"],
    ],
)
def test_help_and_dry_run_bypass_remote_offload(
    tmp_path: Path, argv: list[str]
) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    code = push.main(
        argv,
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd, _child_env: (execed.append(cmd), 0)[1],
    )

    assert code == 0
    assert ran == []
    assert execed == [
        [
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "--isolated",
            "--with",
            f"git+https://github.com/{TEST_LINTER_PIN}",
            "--with",
            push.PROOFT,
            "python",
            "ci/push_prooft.py",
            *argv,
            "--base",
            "main",
        ]
    ]


def test_missing_remote_gate_bypasses_remote_offload(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    code = push.main(
        ["--no-pr"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd, _child_env: (execed.append(cmd), 0)[1],
    )

    assert code == 0
    assert ran == []
    assert execed == [
        [
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "--isolated",
            "--with",
            f"git+https://github.com/{TEST_LINTER_PIN}",
            "--with",
            push.PROOFT,
            "python",
            "ci/push_prooft.py",
            "--no-pr",
            "--base",
            "main",
        ]
    ]


def test_find_remote_gate_prefers_gh_runner_root_over_sibling(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    sibling_gate = _make_remote_gate(tmp_path / "gh-runner")
    custom_root = tmp_path / "custom-gh-runner"
    custom_gate = _make_remote_gate(custom_root)

    assert push.find_remote_gate(repo_root, {}) == sibling_gate
    assert (
        push.find_remote_gate(repo_root, {"GH_RUNNER_ROOT": str(custom_root)})
        == custom_gate
    )
    assert (
        push.find_remote_gate(
            repo_root, {"GH_RUNNER_ROOT": str(tmp_path / "missing-gh-runner")}
        )
        == sibling_gate
    )


def test_find_remote_gate_discovers_main_checkout_sibling_from_linked_worktree(
    tmp_path: Path,
) -> None:
    """soldr#5614: a linked Git worktree outside the main checkout's parent
    directory (e.g. ~/.clud/worktrees/soldr2-wt-*) must still locate
    `<main-parent>/gh-runner/scripts/remote-gate.py` via `--git-common-dir`."""
    push = _load_push()

    main_parent = tmp_path / "dev" / "forge-ci"
    main_repo = main_parent / "soldr2"
    main_repo.mkdir(parents=True)
    _git(main_repo, "init", "-q", "-b", "main")
    _git(main_repo, "config", "user.email", "t@example.com")
    _git(main_repo, "config", "user.name", "t")
    _git(main_repo, "config", "commit.gpgsign", "false")
    (main_repo / "README.md").write_text("base\n", encoding="utf-8")
    _git(main_repo, "add", "README.md")
    _git(main_repo, "commit", "-qm", "base")

    main_sibling_gate = _make_remote_gate(main_parent / "gh-runner")

    worktrees_dir = tmp_path / "clud" / "worktrees"
    worktrees_dir.mkdir(parents=True)
    linked_wt = worktrees_dir / "soldr2-wt-5614"
    _git(main_repo, "worktree", "add", "-q", "-b", "wt-5614", str(linked_wt))

    # No GH_RUNNER_ROOT and no worktrees_dir/gh-runner -> resolves main sibling!
    assert push.find_remote_gate(linked_wt, {}) == main_sibling_gate.resolve()

    # GH_RUNNER_ROOT still takes precedence over main-checkout sibling.
    override_root = tmp_path / "override-gh-runner"
    override_gate = _make_remote_gate(override_root)
    assert (
        push.find_remote_gate(linked_wt, {"GH_RUNNER_ROOT": str(override_root)})
        == override_gate
    )

    # A direct worktree sibling (if present) still wins before git-common-dir fallback.
    wt_sibling_gate = _make_remote_gate(worktrees_dir / "gh-runner")
    assert push.find_remote_gate(linked_wt, {}) == wt_sibling_gate


def test_remote_gate_host_env_override(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    remote_gate = _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    code = push.main(
        [],
        env=_env.child_env({}, values={EnvKey.SOLDR_REMOTE_GATE_HOST: "dell-jw22zc3"}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda _cmd, _child_env: 0,
    )

    assert code == 0
    assert ran == [
        [
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "python",
            str(remote_gate),
            "dell-jw22zc3",
            str(repo_root),
            "--prooft",
        ]
    ]


def test_missing_ci_toml_linter_pin_raises_system_exit(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path, linter=None)
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    with pytest.raises(SystemExit, match=r"missing ci\.toml linter pin"):
        push.main(
            [],
            env=_env.child_env({}),
            repo_root=repo_root,
            run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
            exec_prooft=lambda cmd, _child_env: (execed.append(cmd), 0)[1],
        )

    assert ran == []
    assert execed == []


def _write_fake_tool(path: Path) -> None:
    path.write_text(
        f"#!{sys.executable}\n"
        "import json, os, sys\n"
        'with open(os.environ["FAKE_LOG"], "a", encoding="utf-8") as fh:\n'
        "    fh.write(json.dumps({\n"
        '        "tool": "push" if "ci/push_prooft.py" in sys.argv else "uv",\n'
        '        "argv": sys.argv[1:],\n'
        '        "base": os.environ.get("SOLDR_PUSH_BASE"),\n'
        '        "remote": os.environ.get("SOLDR_PUSH_REMOTE"),\n'
        '    }) + "\\n")\n'
        'sys.exit(0 if "ci/push_prooft.py" in sys.argv else int(os.environ.get("FAKE_UV_RC", "0")))\n',
        encoding="utf-8",
    )
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def test_subprocess_push_exec_contract(tmp_path: Path) -> None:
    repo_root = _make_repo(tmp_path)
    push_copy = repo_root / "push"
    shutil.copy2(PUSH_SCRIPT, push_copy)
    remote_gate = _make_remote_gate(tmp_path / "gh-runner")
    prooft_pin = _load_push().PROOFT

    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    _write_fake_tool(fake_bin / "uv")

    def run_push(argv: list[str], extra_env: dict[str, str]) -> PushRun:
        log_file = tmp_path / f"log-{len(list(tmp_path.glob('log-*')))}.jsonl"
        env = {
            "PATH": f"{fake_bin}{os.pathsep}{_env.get(EnvKey.PATH, '')}",
            "FAKE_LOG": str(log_file),
            **extra_env,
        }
        proc = run_captured(
            [sys.executable, str(push_copy), *argv],
            cwd=repo_root,
            env=_env.child_env(env),
            capture_output=True,
            text=True,
            check=False,
        )
        events = (
            [
                ToolEvent(**json.loads(line))
                for line in log_file.read_text(encoding="utf-8").splitlines()
            ]
            if log_file.is_file()
            else []
        )
        return PushRun(proc=proc, events=events)

    # Exit 0 from remote-gate: runs remote-gate then hands off to prooft --push.
    run = run_push(["--no-pr"], {"FAKE_UV_RC": "0"})
    assert run.proc.returncode == 0
    assert run.proc.stderr == ""
    assert [e.tool for e in run.events] == ["uv", "push"]
    assert run.events[0].argv == [
        "run",
        "--no-project",
        "--python",
        "3.13",
        "python",
        str(remote_gate),
        "auto",
        str(repo_root),
        "--prooft",
    ]
    assert run.events[1].argv == [
        "run",
        "--no-project",
        "--python",
        "3.13",
        "--isolated",
        "--with",
        f"git+https://github.com/{TEST_LINTER_PIN}",
        "--with",
        prooft_pin,
        "python",
        "ci/push_prooft.py",
        "--no-pr",
        "--base",
        "main",
    ]
    assert run.events[1].base == "main"
    assert run.events[1].remote == "origin"

    # Explicit --base and --remote are forwarded and exported to prooft env.
    run = run_push(["--base", "release", "--remote", "upstream"], {"FAKE_UV_RC": "0"})
    assert run.proc.returncode == 0
    assert [e.tool for e in run.events] == ["uv", "push"]
    assert run.events[1].argv == [
        "run",
        "--no-project",
        "--python",
        "3.13",
        "--isolated",
        "--with",
        f"git+https://github.com/{TEST_LINTER_PIN}",
        "--with",
        prooft_pin,
        "python",
        "ci/push_prooft.py",
        "--base",
        "release",
        "--remote",
        "upstream",
    ]
    assert run.events[1].base == "release"
    assert run.events[1].remote == "upstream"

    # Exit 75: prints fallback notice and runs local prooft --push.
    run = run_push(["--no-pr"], {"FAKE_UV_RC": "75"})
    assert run.proc.returncode == 0
    assert (
        "Dells unavailable or draining; falling back to local ./push" in run.proc.stderr
    )
    assert [e.tool for e in run.events] == ["uv", "push"]

    # Exit 1: propagates failure immediately without calling uvx/prooft.
    run = run_push([], {"FAKE_UV_RC": "1"})
    assert run.proc.returncode == 1
    assert [e.tool for e in run.events] == ["uv"]

    # --local strips flag and skips remote-gate.
    run = run_push(["--local", "--no-pr"], {"FAKE_UV_RC": "1"})
    assert run.proc.returncode == 0
    assert [e.tool for e in run.events] == ["push"]
    assert run.events[0].argv[-5:] == [
        "python",
        "ci/push_prooft.py",
        "--no-pr",
        "--base",
        "main",
    ]

    # SOLDR_PUSH_LOCAL=1 and SOLDR_REMOTE_GATE=1 skip remote-gate.
    for guard in ({"SOLDR_PUSH_LOCAL": "1"}, {"SOLDR_REMOTE_GATE": "1"}):
        run = run_push([], {**guard, "FAKE_UV_RC": "1"})
        assert run.proc.returncode == 0
        assert [e.tool for e in run.events] == ["push"]


def test_paired_soldr_enables_remote_build_unless_local(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = _make_repo(tmp_path)
    soldr_home = tmp_path / "soldr-home"
    soldr_home.mkdir()
    (soldr_home / "forge-ci-registration").write_text("token\n", encoding="utf-8")

    envs: list[dict[str, str]] = []
    code = push.main(
        ["--no-pr"],
        env=_env.child_env(
            {}, values={EnvKey.SOLDR_HOME: str(soldr_home), EnvKey.SOLDR_PORCELAIN: "1"}
        ),
        repo_root=repo_root,
        run_cmd=lambda _cmd: 0,
        exec_prooft=lambda _cmd, child_env: (envs.append(dict(child_env)), 0)[1],
    )
    assert code == 0
    assert envs[-1].get("SOLDR_REMOTE_BUILD") == "1"
    assert "SOLDR_PORCELAIN" not in envs[-1]

    code = push.main(
        ["--local", "--no-pr"],
        env=_env.child_env({}, values={EnvKey.SOLDR_HOME: str(soldr_home)}),
        repo_root=repo_root,
        run_cmd=lambda _cmd: 0,
        exec_prooft=lambda _cmd, child_env: (envs.append(dict(child_env)), 0)[1],
    )
    assert code == 0
    assert "SOLDR_REMOTE_BUILD" not in envs[-1]


def test_concurrent_remote_and_local_test_fail_fast(tmp_path: Path) -> None:
    push = _load_push()
    ok_remote = [sys.executable, "-c", "import sys; sys.exit(0)"]
    ok_test = [sys.executable, "-c", "import sys; sys.exit(0)"]
    assert push.run_concurrent_fail_fast(ok_remote, ok_test, cwd=tmp_path) == (0, 0)

    # A failing local test must cancel a slow remote process promptly.
    slow_remote = [sys.executable, "-c", "import time; time.sleep(30)"]
    fail_test = [sys.executable, "-c", "import sys; sys.exit(2)"]
    remote_rc, test_rc = push.run_concurrent_fail_fast(
        slow_remote, fail_test, cwd=tmp_path
    )
    assert test_rc == 2
    assert remote_rc != 0


def _git(cwd: Path, *args: str) -> str:
    return run_captured(
        ["git", "-C", str(cwd), *args],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()


@dataclass(frozen=True)
class ParkedGhRunner:
    clone: Path
    fresh_sha: str


def _gh_runner_with_parked_branch(tmp_path: Path) -> ParkedGhRunner:
    """A gh-runner clone parked on an old agent branch while `origin/main` carries
    a newer remote-gate.py (the 2026-12-18 stale storage-policy regression)."""
    upstream = tmp_path / "upstream"
    upstream.mkdir()
    _git(upstream, "init", "-q", "-b", "main")
    _git(upstream, "config", "user.email", "t@example.com")
    _git(upstream, "config", "user.name", "t")
    gate = upstream / "scripts" / "remote-gate.py"
    gate.parent.mkdir()
    gate.write_text("# stale policy\n", encoding="utf-8")
    _git(upstream, "add", "-A")
    _git(upstream, "commit", "-q", "-m", "stale")
    clone = tmp_path / "gh-runner"
    _git(tmp_path, "clone", "-q", str(upstream), str(clone))
    _git(clone, "checkout", "-q", "-b", "parked-agent-branch")
    gate.write_text("# fresh policy\n", encoding="utf-8")
    _git(upstream, "commit", "-q", "-am", "fresh")
    return ParkedGhRunner(clone, _git(upstream, "rev-parse", "HEAD"))


def test_fresh_remote_gate_runs_origin_main_not_parked_worktree(tmp_path: Path) -> None:
    push = _load_push()
    parked = _gh_runner_with_parked_branch(tmp_path)
    clone, fresh_sha = parked.clone, parked.fresh_sha
    worktree_gate = clone / "scripts" / "remote-gate.py"
    env = {"XDG_CACHE_HOME": str(tmp_path / "cache")}

    gate = push.fresh_remote_gate(worktree_gate, env)

    cache = tmp_path / "cache" / "soldr-push" / "gh-runner"
    assert gate == cache / fresh_sha / "scripts" / "remote-gate.py"
    assert gate.read_text(encoding="utf-8") == "# fresh policy\n"
    assert worktree_gate.read_text(encoding="utf-8") == "# stale policy\n"
    assert push.fresh_remote_gate(worktree_gate, env) == gate


def test_fresh_remote_gate_worktree_opt_out_and_non_git_copy(tmp_path: Path) -> None:
    push = _load_push()
    clone = _gh_runner_with_parked_branch(tmp_path).clone
    worktree_gate = clone / "scripts" / "remote-gate.py"
    cache = str(tmp_path / "cache")
    env = {"XDG_CACHE_HOME": cache, "SOLDR_REMOTE_GATE_REF": "worktree"}
    assert push.fresh_remote_gate(worktree_gate, env) == worktree_gate

    plain = _make_remote_gate(tmp_path / "plain-copy")
    assert push.fresh_remote_gate(plain, {"XDG_CACHE_HOME": cache}) == plain


def test_fresh_remote_gate_unresolvable_ref_warns_and_uses_worktree(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    push = _load_push()
    clone = _gh_runner_with_parked_branch(tmp_path).clone
    worktree_gate = clone / "scripts" / "remote-gate.py"
    env = {
        "XDG_CACHE_HOME": str(tmp_path / "cache"),
        "SOLDR_REMOTE_GATE_REF": "no-such-ref",
    }

    assert push.fresh_remote_gate(worktree_gate, env) == worktree_gate
    assert "cannot resolve no-such-ref" in capsys.readouterr().err


def test_push_skips_dell_offload_on_rust_unchanged_and_offloads_on_embedded_py(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    import hashlib

    push = _load_push()
    repo_root = _make_repo(tmp_path)
    _make_remote_gate(tmp_path / "gh-runner")
    (repo_root / "ci").mkdir()
    shutil.copy2(
        ROOT / "ci" / "rust_attestation.py", repo_root / "ci" / "rust_attestation.py"
    )
    shutil.copy2(ROOT / "local-gate.toml", repo_root / "local-gate.toml")
    (repo_root / "src" / "soldr").mkdir(parents=True)
    for name in (
        "__init__.py",
        "_env.py",
        "_env_keys.py",
        "_async_process.py",
        "_soldr_manifest.py",
        "_soldr_client.py",
        "_bundle_bins.py",
    ):
        shutil.copy2(ROOT / "src" / "soldr" / name, repo_root / "src" / "soldr" / name)
    target = "x86_64-unknown-linux-gnu"
    (repo_root / "Cargo.toml").write_text(
        f'[workspace]\nmembers = []\n[workspace.metadata.soldr]\ntargets = ["{target}"]\n',
        encoding="utf-8",
    )
    (repo_root / "docs").mkdir()
    (repo_root / "docs" / "note.md").write_text("base\n", encoding="utf-8")

    _git(repo_root, "init", "-q", "-b", "main")
    _git(repo_root, "config", "user.name", "Test")
    _git(repo_root, "config", "user.email", "test@example.com")
    _git(repo_root, "config", "commit.gpgsign", "false")
    _git(repo_root, "add", ".")
    _git(repo_root, "commit", "-qm", "base")
    tree = _git(repo_root, "rev-parse", "HEAD^{tree}")
    from dataclasses import asdict

    @dataclass(frozen=True)
    class _TrailerBody:
        v: int
        gate: str
        tree: str
        parents: list[str]
        lane: str
        key: str
        via: str
        secs: int
        host: str
        at: int

    @dataclass(frozen=True)
    class _StampedTrailer(_TrailerBody):
        stamp: str

    trailers = []
    for tool in ("clippy", "dylint"):
        body = _TrailerBody(
            v=1,
            gate=f"rust/{target}/{tool}",
            tree=tree,
            parents=[],
            lane="rust",
            key="",
            via="run",
            secs=5,
            host="linux-x86_64",
            at=1798000000,
        )
        canonical = json.dumps(asdict(body), sort_keys=True, separators=(",", ":"))
        stamp = hashlib.sha256(f"{tree}\n\n{canonical}".encode()).hexdigest()[:32]
        stamped = _StampedTrailer(**asdict(body), stamp=stamp)
        trailers.append(
            "Ci-Attestation: "
            + json.dumps(asdict(stamped), sort_keys=True, separators=(",", ":"))
        )
    _git(repo_root, "commit", "--amend", "-qm", "base\n\n" + "\n".join(trailers))
    base_sha = _git(repo_root, "rev-parse", "HEAD")
    _git(repo_root, "update-ref", "refs/remotes/origin/main", base_sha)

    # 1. GREEN: docs-only commit against verified base skips Dell remote offload.
    _git(repo_root, "checkout", "-qb", "docs-only")
    (repo_root / "docs" / "note.md").write_text("updated\n", encoding="utf-8")
    _git(repo_root, "add", ".")
    _git(repo_root, "commit", "-qm", "docs update")

    ran: list[list[str]] = []
    execed: list[ExecCall] = []
    rc = push.main(
        ["--no-pr"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd, child_env: (
            execed.append(ExecCall.from_exec(cmd, child_env)),
            0,
        )[1],
        pipeline_guard=lambda *_a: 0,
    )
    assert rc == 0
    assert ran == [], f"docs-only diff must skip Dell offload, got {ran}"
    assert len(execed) == 1
    assert "rust/all/unchanged" in capsys.readouterr().err

    # 2. RED: editing wheel_bundle.rs embedded src/soldr/_env.py must still offload.
    _git(repo_root, "checkout", "-q", base_sha)
    _git(repo_root, "checkout", "-qb", "edit-env-py")
    with (repo_root / "src" / "soldr" / "_env.py").open("a", encoding="utf-8") as fh:
        fh.write("\n# change\n")
    _git(repo_root, "add", ".")
    _git(repo_root, "commit", "-qm", "edit _env.py")

    ran2: list[list[str]] = []
    rc2 = push.main(
        ["--no-pr"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran2.append(cmd), 0)[1],
        exec_prooft=lambda _cmd, _env: 0,
        pipeline_guard=lambda *_a: 0,
    )
    assert rc2 == 0
    assert len(ran2) == 1, (
        "editing embedded src/soldr/_env.py must NOT skip Dell offload"
    )


def test_evict_old_snapshots_skips_when_advisory_lock_is_busy(
    tmp_path: Path,
) -> None:
    """soldr#5336, #5666: concurrent ./push must not rmtree snapshots while lock is held."""
    push = _load_push()
    cache = tmp_path / "cache"
    cache.mkdir()
    dirs = []
    for idx in range(4):
        d = cache / f"sha-{idx:04d}"
        d.mkdir()
        os.utime(d, (1000 + idx, 1000 + idx))
        dirs.append(d)
    keep = cache / "sha-keep"
    keep.mkdir()

    lock_path = cache / ".evict.lock"
    with lock_path.open("a+b") as holder:
        assert push._try_acquire_nonblocking_lock(holder.fileno()) is True
        try:
            assert push._evict_old_snapshots(cache, keep) is False
            for d in dirs:
                assert d.is_dir(), f"{d.name} must not be deleted while lock is held"
        finally:
            push._release_advisory_lock(holder.fileno())

    assert push._evict_old_snapshots(cache, keep) is True
    assert keep.is_dir()
    assert not dirs[0].exists()
    assert not dirs[1].exists()
    assert dirs[2].is_dir()
    assert dirs[3].is_dir()

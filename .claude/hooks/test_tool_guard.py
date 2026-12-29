#!/usr/bin/env -S uv run --no-project --script
"""Unit tests for the shell command tool guard hook.

Run via uv (sibling-module resolution works because cwd is the hook dir):

    uv run --no-project --directory .claude/hooks python -m unittest test_tool_guard
"""

import unittest
from dataclasses import dataclass
from pathlib import Path

from tool_guard import (  # type: ignore[import-not-found]
    SHELL_TOOL_NAMES,
    check_command,
    extract_command,
)

REPO_ROOT = Path(__file__).resolve().parents[2]
DEV_LOOP_SCRIPTS = ("lint", "test", "install")
UV_RUN_GUARDS = ("--no-project", "--no-sync", "--frozen")


@dataclass(frozen=True)
class _Blocked:
    tool: str
    reason: str


class ToolGuardTests(unittest.TestCase):
    def _require_blocked(self, command: str) -> _Blocked:
        result = check_command(command)
        self.assertIsNotNone(result)
        assert result is not None
        return _Blocked(tool=result[0], reason=result[1])

    def test_blocks_bare_rust_tool(self):
        result = self._require_blocked("cargo test")
        self.assertEqual(result.tool, "cargo")

    def test_blocks_bare_rustc(self):
        result = self._require_blocked("rustc --version")
        self.assertEqual(result.tool, "rustc")

    def test_blocks_bare_rustfmt(self):
        result = self._require_blocked("rustfmt --check src/lib.rs")
        self.assertEqual(result.tool, "rustfmt")

    def test_blocks_bare_clippy_driver(self):
        result = self._require_blocked("clippy-driver --version")
        self.assertEqual(result.tool, "clippy-driver")

    def test_blocks_bare_cargo_clippy(self):
        result = self._require_blocked("cargo-clippy --version")
        self.assertEqual(result.tool, "cargo-clippy")

    def test_blocks_bare_cargo_fmt(self):
        result = self._require_blocked("cargo-fmt --check")
        self.assertEqual(result.tool, "cargo-fmt")

    def test_blocks_uv_run_rust_tool_shim(self):
        commands = (
            "uv run cargo test",
            "uv run -- cargo test",
            "uv run --offline cargo build",
            "uv run --with foo cargo test",
            "uv run --with=foo cargo test",
            "uv run --isolated cargo build",
            "uv run --project . cargo check",
            "uv run -q cargo test",
            "uv run -- --offline cargo test",
        )
        for command in commands:
            with self.subTest(command=command):
                result = self._require_blocked(command)
                self.assertEqual(result.tool, "cargo")

    def test_allows_soldr_wrapped_rust_tool(self):
        self.assertIsNone(check_command("soldr cargo build"))
        self.assertIsNone(check_command("soldr --no-cache-states cargo build"))
        self.assertIsNone(check_command("soldr rustc --version"))
        self.assertIsNone(check_command("soldr rustfmt --check src/lib.rs"))
        self.assertIsNone(check_command("uv run --no-project soldr cargo check"))
        self.assertIsNone(
            check_command("uv run --no-sync soldr rustfmt --check src/lib.rs")
        )

    def test_blocks_soldr_no_cache_and_cache_disabled_env(self):
        for command in (
            "soldr --no-cache cargo build",
            "soldr build --no-cache --target x86_64-unknown-linux-gnu",
            "soldr cargo --no-cache build",
            "uv run --no-project soldr --no-cache cargo check",
            "./target/debug/soldr --no-cache cargo build",
            "env FOO=1 soldr --no-cache cargo build",
            "SOLDR_CACHE_ENABLED=0 soldr cargo build",
            "SOLDR_CACHE_ENABLED=false soldr test",
            "SOLDR_CACHE_ENABLED=off soldr lint",
            "export SOLDR_CACHE_ENABLED=0",
            "env SOLDR_CACHE_ENABLED=false soldr cargo build",
        ):
            with self.subTest(command=command):
                result = self._require_blocked(command)
                self.assertIn("tests only", result.reason)
                self.assertIn("root cause", result.reason)

    def test_allows_unrelated_no_cache_flags_and_enabled_cache_env(self):
        for command in (
            "apk add --no-cache gcc musl-dev",
            "docker build --no-cache -t img .",
            "uv pip install --no-cache-dir pytest",
            "soldr --no-cache-states cargo build",
            "SOLDR_CACHE_ENABLED=1 soldr cargo build",
            "SOLDR_CACHE_ENABLED=true soldr test",
        ):
            with self.subTest(command=command):
                self.assertIsNone(check_command(command))

    def test_blocks_bare_python(self):
        result = self._require_blocked("python ci/script.py")
        self.assertEqual(result.tool, "python")

    def test_blocks_bare_python3(self):
        result = self._require_blocked("python3 ci/script.py")
        self.assertEqual(result.tool, "python3")

    def test_blocks_unguarded_uv_run_script(self):
        for command in (
            "uv run script.py",
            "uv run python script.py",
            "uv run pytest tests/test_x.py",
            "uv run soldr cargo check",
        ):
            with self.subTest(command=command):
                result = self._require_blocked(command)
                self.assertEqual(result.tool, "uv run")
                self.assertIn("--no-project", result.reason)

    def test_allows_guarded_uv_run_script(self):
        self.assertIsNone(check_command("uv run --no-project script.py"))
        self.assertIsNone(check_command("uv run --no-project python script.py"))
        # soldr#5203: named test files run directly; whole suites do not.
        for flags in ("--no-sync", "--frozen", "--no-project --with pytest"):
            focused = f"uv run {flags} pytest tests/test_x.py -k one"
            with self.subTest(command=focused):
                self.assertIsNone(check_command(focused))
        suite = self._require_blocked("uv run --no-sync pytest tests")
        self.assertEqual(suite.tool, "pytest")

    def test_repo_dev_loop_scripts_do_not_use_unsafe_uv_shapes(self):
        failures = []
        for name in DEV_LOOP_SCRIPTS:
            path = REPO_ROOT / name
            for line_number, raw_line in enumerate(path.read_text().splitlines(), 1):
                line = raw_line.strip()
                if not line or line.startswith(("#", "echo ")):
                    continue
                if "uv sync" in line:
                    failures.append(f"{name}:{line_number}: {line}")
                if "uv run" in line and not any(flag in line for flag in UV_RUN_GUARDS):
                    failures.append(f"{name}:{line_number}: {line}")
        self.assertEqual([], failures)

    def test_blocks_bare_pip(self):
        result = self._require_blocked("pip install foo")
        self.assertEqual(result.tool, "pip")
        # Suggestion should mention `uv pip install foo`.
        self.assertIn("uv pip install foo", result.reason)

    def test_blocks_bare_pip3(self):
        result = self._require_blocked("pip3 install foo")
        self.assertEqual(result.tool, "pip3")

    def test_allows_uv_pip(self):
        self.assertIsNone(check_command("uv pip install foo"))
        self.assertIsNone(check_command("uv pip list"))

    def test_extracts_powershell_command_field(self):
        command = extract_command(
            {
                "tool_name": "PowerShell",
                "tool_input": {"command": "cargo test"},
            }
        )
        self.assertEqual(command, "cargo test")

    def test_extracts_shell_script_field(self):
        command = extract_command(
            {
                "tool_name": "Shell",
                "tool_input": {"script": "cargo test"},
            }
        )
        self.assertEqual(command, "cargo test")

    def test_accepts_codex_shell_tool_names(self):
        self.assertIn("shell_command", SHELL_TOOL_NAMES)
        self.assertIn("functions.shell_command", SHELL_TOOL_NAMES)

    def test_allows_unrelated_command(self):
        self.assertIsNone(check_command("ls -la"))
        self.assertIsNone(check_command("git status"))

    def test_blocks_compound_command(self):
        # A bare cargo invocation hidden behind && must still trip the guard.
        result = self._require_blocked("git status && cargo test")
        self.assertEqual(result.tool, "cargo")

    def test_blocks_bare_rustup(self):
        result = self._require_blocked("rustup target add x86_64-pc-windows-msvc")
        self.assertEqual(result.tool, "rustup")

    def test_blocks_bare_rustdoc(self):
        result = self._require_blocked("rustdoc --output target/doc src/lib.rs")
        self.assertEqual(result.tool, "rustdoc")

    def test_blocks_bare_rust_gdb_lldb_analyzer(self):
        for tool in ("rust-gdb", "rust-lldb", "rust-analyzer"):
            with self.subTest(tool=tool):
                result = self._require_blocked(f"{tool} --version")
                self.assertEqual(result.tool, tool)

    def test_allows_soldr_rustup_rustdoc(self):
        self.assertIsNone(
            check_command("soldr rustup target add x86_64-pc-windows-msvc")
        )
        self.assertIsNone(check_command("soldr rustdoc --output target/doc src/lib.rs"))
        self.assertIsNone(check_command("uv run --no-project soldr rustup show"))

    def test_blocks_env_prefixed_bare_cargo(self):
        # Leading env-var assignments are not a backdoor around the policy.
        cases = (
            "RUSTUP_TOOLCHAIN=1.94.1 cargo build",
            "FOO=bar BAZ=qux cargo test",
            "CARGO_PROFILE_RELEASE_DEBUG=2 CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO=packed cargo build",
            "CARGO_TARGET_DIR=/tmp/foo cargo check",
        )
        for command in cases:
            with self.subTest(command=command):
                result = self._require_blocked(command)
                self.assertEqual(result.tool, "cargo")

    def test_blocks_env_prefixed_bare_rustup(self):
        result = self._require_blocked("RUSTUP_HOME=/tmp/h rustup show")
        self.assertEqual(result.tool, "rustup")

    def test_allows_env_prefixed_soldr_invocation(self):
        # Env-var assignments before soldr are fine -- the policy is about
        # routing the *tool*, not forbidding env overrides.
        self.assertIsNone(check_command("SOLDR_TRUST_MODE=strict soldr cargo build"))
        self.assertIsNone(
            check_command("CARGO_BUILD_JOBS=4 soldr cargo build --release")
        )
        self.assertIsNone(
            check_command("FOO=bar uv run --no-project soldr cargo check")
        )

    def test_blocks_env_prefixed_bare_python(self):
        result = self._require_blocked("PYTHONPATH=/foo python ci/script.py")
        self.assertEqual(result.tool, "python")

    def test_blocks_env_prefixed_in_compound(self):
        # Env-prefixed bare cargo on the right side of && must still trip.
        result = self._require_blocked("git status && RUSTUP_TOOLCHAIN=foo cargo build")
        self.assertEqual(result.tool, "cargo")

    # ── Quoting respect ───────────────────────────────────────────────
    # The hook splits unquoted shell operators but must NOT split on
    # operators that live inside a quoted argument. Otherwise legitimate
    # wrapping commands (`bash -c '...'`, `docker run ... bash -c '...'`,
    # `ssh host '...'`) get false-positive blocked.

    def test_allows_bash_dash_c_single_quoted_cargo(self):
        # The inner `cargo build` is a quoted -c arg, not a host shell
        # command. The host invocation is `bash`, which is fine.
        self.assertIsNone(check_command("bash -c 'cargo build'"))

    def test_allows_bash_dash_c_double_quoted_cargo(self):
        self.assertIsNone(check_command('bash -c "cargo build"'))

    def test_allows_sh_dash_c_with_compound_cargo(self):
        # Even when the quoted script contains operators, the host
        # invocation is `sh -c '...'` — one segment, headed by `sh`.
        self.assertIsNone(check_command("sh -c 'cargo build && cargo test'"))

    def test_allows_docker_run_with_quoted_cargo(self):
        # Real motivating case: `docker run ... bash -c '... cargo ...'`
        # should not trip the host policy.
        self.assertIsNone(
            check_command(
                "docker run --rm -v /work:/w img bash -c 'cargo build --release'"
            )
        )

    def test_allows_docker_run_bare_cargo_after_image(self):
        # `docker run img cargo build` — cargo is an arg to docker, not
        # a host process. Whitelisting docker explicitly is not needed
        # because the first token is `docker`, which isn't in RUST_TOOLS.
        self.assertIsNone(
            check_command("docker run --rm -v /work:/w img cargo build --release")
        )

    def test_allows_ssh_with_remote_cargo(self):
        # `ssh host cargo build` — the cargo runs on the remote host.
        # First token is `ssh`, not in RUST_TOOLS.
        self.assertIsNone(check_command("ssh host cargo build"))

    def test_allows_echo_of_cargo_string(self):
        # `echo 'cargo build'` is text, not an invocation.
        self.assertIsNone(check_command("echo 'cargo build'"))

    def test_blocks_cargo_after_quoted_wrapper(self):
        # Mixing styles: a quoted wrapper segment followed by a real
        # bare cargo invocation must still trip on the second segment.
        result = self._require_blocked("bash -c 'echo ok' && cargo test")
        self.assertEqual(result.tool, "cargo")

    def test_blocks_cargo_when_operator_unquoted(self):
        # Unquoted `;` is still a segment separator: `echo hi ; cargo build`
        # exposes `cargo build` as a bare host command and must trip.
        result = self._require_blocked("echo hi ; cargo build")
        self.assertEqual(result.tool, "cargo")

    def test_blocks_cargo_with_trailing_background_amp(self):
        # `cargo build &` — `&` is a control operator but `cargo` is
        # still the head of the segment.
        result = self._require_blocked("cargo build &")
        self.assertEqual(result.tool, "cargo")

    def test_malformed_quoting_falls_back_safely(self):
        # An unclosed quote shouldn't crash the hook AND shouldn't open
        # a backdoor. The legacy regex fallback inspects every rough
        # segment so a bare cargo on either side of the broken quote
        # still trips.
        result = self._require_blocked("echo 'unclosed && cargo build")
        self.assertEqual(result.tool, "cargo")

    def test_blocks_gh_pr_merge_admin_in_all_flag_orderings(self):
        cases = (
            "gh pr merge 123 --admin",
            "gh pr merge --admin 123 --squash --delete-branch",
            "gh pr merge --squash --admin --delete-branch",
            "gh --repo forge-ci/soldr pr merge 123 --admin",
            "git status && gh pr merge 123 --admin",
        )
        for command in cases:
            with self.subTest(command=command):
                result = self._require_blocked(command)
                self.assertEqual(result.tool, "gh pr merge --admin")

    def test_allows_normal_gh_pr_merge_and_break_glass_admin(self):
        self.assertIsNone(
            check_command("gh pr merge 123 --auto --squash --delete-branch")
        )
        self.assertIsNone(
            check_command("SOLDR_ALLOW_ADMIN_MERGE=1 gh pr merge 123 --admin --squash")
        )

    def test_blocks_zccache_disable_assignments_and_exports(self):
        cases = (
            "ZCCACHE_DISABLE=1 soldr cargo check",
            "ZCCACHE_DISABLE=true soldr build --release",
            "FOO=bar ZCCACHE_DISABLE=1 soldr cargo build",
            "export ZCCACHE_DISABLE=1 && soldr cargo check",
            "export ZCCACHE_DISABLE=1",
            "env ZCCACHE_DISABLE=1 soldr cargo build",
            "env FOO=1 ZCCACHE_DISABLE=true soldr cargo test",
            "git status && ZCCACHE_DISABLE=1 soldr cargo check",
            "bash -c 'ZCCACHE_DISABLE=1 soldr cargo build'",
            "docker run --rm -e ZCCACHE_DISABLE=1 img soldr cargo build",
            '$env:ZCCACHE_DISABLE = "1"; soldr cargo check',
        )
        for command in cases:
            with self.subTest(command=command):
                result = self._require_blocked(command)
                self.assertEqual(result.tool, "ZCCACHE_DISABLE")
                self.assertIn("banned", result.reason)
                self.assertIn("soldr daemon status", result.reason)
                self.assertIn("soldr logs paths", result.reason)

    def test_allows_unsetting_or_searching_for_zccache_disable(self):
        self.assertIsNone(check_command("unset ZCCACHE_DISABLE"))
        self.assertIsNone(check_command("env -u ZCCACHE_DISABLE soldr cargo build"))
        self.assertIsNone(check_command("git grep -n ZCCACHE_DISABLE"))
        self.assertIsNone(check_command("git grep -n 'ZCCACHE_DISABLE=1'"))
        self.assertIsNone(check_command("rg ZCCACHE_DISABLE=1 crates/"))


if __name__ == "__main__":
    unittest.main()

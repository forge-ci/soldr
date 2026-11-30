"""Clippy and Dylint for the native host and every declared workspace target."""

from __future__ import annotations

import subprocess
import time
import tomllib
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path

from local_gate import run_captured


@dataclass(frozen=True)
class RustLintCheck:
    tool: str
    target: str
    command: tuple[str, ...]


def rust_lint_commands(targets: list[str], host: str) -> Iterator[RustLintCheck]:
    ordered = (host, *(target for target in targets if target != host))
    for tool in ("clippy", "dylint"):
        for target in ordered:
            scope = ["--workspace", "--all-targets"]
            if target != host:
                scope.extend(["--target", target])
            args = (
                ["clippy", *scope, "--", "-D", "warnings"]
                if tool == "clippy"
                else ["dylint", "--all", "--", *scope]
            )
            yield RustLintCheck(tool, target, ("soldr", "cargo", *args))


def run_rust_lint() -> int:
    manifest = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
    targets = manifest["workspace"]["metadata"]["soldr"]["targets"]
    host_info = run_captured(["soldr", "rustc", "-vV"])
    if host_info.returncode:
        raise ValueError(host_info.output.strip())
    host = next(
        (
            line[6:]
            for line in host_info.output.splitlines()
            if line.startswith("host: ")
        ),
        "",
    )
    if not host:
        raise ValueError("Soldr rustc did not report a host target")
    for check in rust_lint_commands(targets, host):
        print(f"{check.tool} {check.target}: starting", flush=True)
        start = time.monotonic()
        status = subprocess.run(check.command, check=False).returncode
        print(
            f"{check.tool} {check.target}: exit {status} in {time.monotonic() - start:.2f}s",
            flush=True,
        )
        if status:
            return status
    return 0


if __name__ == "__main__":
    raise SystemExit(run_rust_lint())

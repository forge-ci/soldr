"""Compile and lint CI's Rust targets without executing their tests."""

from __future__ import annotations

import subprocess
import time
import tomllib
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True)
class RustLintCheck:
    command: tuple[str, ...]
    cwd: Path


def rust_lint_commands(root: Path) -> Iterator[RustLintCheck]:
    lint_roots = sorted(path.parent for path in (root / "dylints").glob("*/Cargo.toml"))
    for lint_root in lint_roots:
        yield RustLintCheck(("soldr", "fmt", "--all", "--", "--check"), lint_root)

    # Workspace Clippy type-checks production and test targets together
    # with the default features. Dylint builds its release libraries.
    yield RustLintCheck(("soldr", "lint", "rust", "--check", "--cross-dylint"), root)

    # The two wheel builds and Windows PEP 517 smoke use maturin's extra
    # feature set. CI still links the wheels for its artifact and ABI checks.
    config = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))
    wheel_features = ",".join(config["tool"]["maturin"]["features"])
    # A shared compiler cache can replay nightly build-script cfgs on stable.
    wheel_target = root / "target/push-stable-wheel-check"
    for target in (
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
    ):
        yield RustLintCheck(
            (
                "soldr",
                "--no-cache",
                "check",
                "--locked",
                "-p",
                "soldr-cli",
                "--lib",
                "--features",
                wheel_features,
                "--target",
                target,
                "--target-dir",
                str(wheel_target),
            ),
            root,
        )

    # Standalone lint workspaces share one nightly target tree for their
    # UI test check, separate from the stable workspace artifacts.
    ui_target = root / "target/dylint/push-ui-check"
    for lint_root in lint_roots:
        yield RustLintCheck(
            ("soldr", "check", "--locked", "--tests", "--target-dir", str(ui_target)),
            lint_root,
        )


def run_rust_lint() -> int:
    root = Path.cwd()
    for check in rust_lint_commands(root):
        print(f"{check.cwd.relative_to(root)}: {' '.join(check.command)}", flush=True)
        start = time.monotonic()
        status = subprocess.run(check.command, cwd=check.cwd, check=False).returncode
        print(f"exit {status} in {time.monotonic() - start:.2f}s", flush=True)
        if status:
            return status
    return 0


if __name__ == "__main__":
    raise SystemExit(run_rust_lint())

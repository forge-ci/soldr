#!/usr/bin/env python3
"""Verify that packed Darwin DWARF survives inside the Mach-O executable.

This is intentionally a host-only check: the binary is never executed.  It
cross-compiles a temporary crate through ``soldr`` and then removes every
external dSYM/object sidecar before asking LLVM to read the executable's own
DWARF sections.

Examples::

    uv run --no-project python bench/test_darwin_symbols.py
    DARWIN_TARGETS=x86_64-apple-darwin,aarch64-apple-darwin \
        uv run --no-project python bench/test_darwin_symbols.py

Set ``LLVM_NM``/``LLVM_SYMBOLIZER`` (or ``SOLDR_LLVM_DIR``) when LLVM is not
on PATH.  The temporary project and all build output are deleted automatically.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import os
import shlex
import shutil
import sys
import tempfile
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[1]
for _bootstrap_dir in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_bootstrap_dir) not in sys.path:
        sys.path.insert(0, str(_bootstrap_dir))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBenchClient,
    AsyncBenchError,
    BenchCommandResult,
    DarwinTarget,
    ExecutablePath,
    HexAddress,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

DEFAULT_TARGET = "x86_64-apple-darwin"


def tool(name: str, key: EnvKey) -> ExecutablePath:
    override = _env.get(key)
    candidates = [override] if override else []
    llvm_dir = _env.get(EnvKey.SOLDR_LLVM_DIR)
    if llvm_dir:
        candidates.append(
            str(Path(llvm_dir) / (name + (".exe" if os.name == "nt" else "")))
        )
    managed_bin = Path.home() / ".soldr" / "bin"
    executable = name + (".exe" if os.name == "nt" else "")
    candidates.extend(
        str(path)
        for pattern in (
            f"llvm-*/bin/{executable}",
            f"syslib/llvm-tools/*/*/package/bin/{executable}",
        )
        for path in managed_bin.glob(pattern)
    )
    found = shutil.which(name)
    if found:
        candidates.append(found)
    for candidate in candidates:
        if candidate and Path(candidate).is_file():
            return ExecutablePath(Path(candidate))
    raise RuntimeError(
        f"{name} is required; install LLVM or set LLVM_* / SOLDR_LLVM_DIR"
    )


def _require_ok(result: BenchCommandResult) -> str:
    print("+", shlex.join(result.argv))
    if result.returncode != 0:
        sys.stderr.write(result.stdout)
        sys.stderr.write(result.stderr)
        prog = result.argv[0] if result.argv else "<unknown>"
        raise RuntimeError(f"command failed ({result.returncode}): {prog}")
    return result.stdout + result.stderr


async def check_target(
    target: DarwinTarget,
    *,
    client: AsyncBenchClient | None = None,
) -> None:
    bench_client = client or AsyncBenchClient()
    with tempfile.TemporaryDirectory(prefix="soldr-darwin-symbols-") as raw:
        project = Path(raw)
        (project / "Cargo.toml").write_text(
            '[package]\nname = "darwin-symbol-probe"\nversion = "0.0.0"\n'
            'edition = "2021"\n\n[profile.release]\ndebug = "line-tables-only"\n'
            'split-debuginfo = "packed"\n',
            encoding="utf-8",
        )
        src = project / "src"
        src.mkdir()
        (src / "main.rs").write_text(
            '#[no_mangle]\n#[inline(never)]\npub extern "C" fn symbol_probe(value: u64) -> u64 {\n'
            "    value.wrapping_mul(37).wrapping_add(11)\n}\n\n"
            'fn main() {\n    println!("{}", symbol_probe(7));\n}\n',
            encoding="utf-8",
        )

        try:
            _require_ok(await bench_client.soldr_darwin_release_build(project, target))
        except AsyncBenchError as exc:
            raise RuntimeError(str(exc)) from exc

        binary = project / "target" / target.value / "release" / "darwin-symbol-probe"
        if not binary.is_file():
            raise RuntimeError(f"cross-build did not produce {binary}")

        # The test is specifically executable-only. Remove all sidecars and
        # object files before inspecting the Mach-O.
        for path in project.rglob("*"):
            if path.is_dir() and path.name.endswith(".dSYM"):
                shutil.rmtree(path)
            elif path.is_file() and path.suffix in {".o", ".dwo"}:
                path.unlink()

        binary_path = ExecutablePath(binary)
        try:
            nm = _require_ok(
                await bench_client.llvm_nm_defined(
                    tool("llvm-nm", EnvKey.LLVM_NM),
                    binary_path,
                    project,
                )
            )
        except AsyncBenchError as exc:
            raise RuntimeError(str(exc)) from exc

        address_raw = next(
            (
                line.split()[0]
                for line in nm.splitlines()
                if "symbol_probe" in line and line[:1].isalnum()
            ),
            None,
        )
        if not address_raw:
            raise RuntimeError(f"{target.value}: llvm-nm could not find symbol_probe")

        try:
            symbolized = _require_ok(
                await bench_client.llvm_symbolizer_address(
                    tool("llvm-symbolizer", EnvKey.LLVM_SYMBOLIZER),
                    binary_path,
                    HexAddress(address_raw),
                    project,
                )
            )
        except (AsyncBenchError, ValueError) as exc:
            raise RuntimeError(str(exc)) from exc

        if "main.rs" not in symbolized:
            raise RuntimeError(
                f"{target.value}: embedded DWARF did not resolve symbol_probe to main.rs"
            )
        print(f"PASS {target.value}: embedded DWARF resolves symbol_probe in {binary}")


async def _main_async() -> int:
    raw_targets = [
        value.strip()
        for value in _env.get(EnvKey.DARWIN_TARGETS, DEFAULT_TARGET).split(",")
        if value.strip()
    ]
    client = AsyncBenchClient()
    for raw in raw_targets:
        try:
            target = DarwinTarget(raw)
        except ValueError as exc:
            raise SystemExit(f"invalid Darwin target: {raw}") from exc
        await check_target(target, client=client)
    return 0


def main() -> int:
    return asyncio.run(_main_async())


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError) as error:
        print(f"error: {error}", file=sys.stderr)
        raise SystemExit(1) from error

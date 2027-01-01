#!/usr/bin/env python3
"""Stdlib-only isolated probe worker executed inside target virtualenvs (#5663).

Invoked directly as ``<target-python> -I ci/_tools/_release_probe_worker.py ...``
by ``ReleaseProbeManifest`` so callers never assemble ``python -c`` code strings
and isolated virtualenvs never import repo sources instead of installed wheels.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import importlib
import importlib.metadata
import json
import sys
from collections.abc import Sequence
from enum import Enum
from typing import NamedTuple


def _cmd_dist_version(package: str, expected: str) -> int:
    actual = importlib.metadata.version(package)
    print(json.dumps({"package": package, "version": actual}))
    if actual != expected:
        print(
            f"distribution {package!r} version mismatch: actual={actual!r}, expected={expected!r}",
            file=sys.stderr,
        )
        return 1
    return 0


def _cmd_module_import(module_name: str) -> int:
    mod = importlib.import_module(module_name)
    try:
        file_path = mod.__file__
    except AttributeError:  # builtin modules have no __file__
        file_path = None
    text_path = str(file_path) if file_path is not None else ""
    print(json.dumps({"module": module_name, "file": text_path}))
    if not text_path.strip():
        print(
            f"imported module {module_name!r} has no __file__ attribute",
            file=sys.stderr,
        )
        return 1
    return 0


class _ProbeCommand(Enum):
    DIST_VERSION = "dist-version"
    MODULE_IMPORT = "module-import"


class _DistVersionArgs(NamedTuple):
    package: str
    expected: str


class _ModuleImportArgs(NamedTuple):
    module: str


def _parse_dist_version_args(raw: argparse.Namespace) -> _DistVersionArgs:
    if not isinstance(raw.package, str) or not isinstance(raw.expected, str):
        raise ValueError("Invalid parsed dist-version arguments")
    return _DistVersionArgs(package=raw.package, expected=raw.expected)


def _parse_module_import_args(raw: argparse.Namespace) -> _ModuleImportArgs:
    if not isinstance(raw.module, str):
        raise ValueError("Invalid parsed module-import arguments")
    return _ModuleImportArgs(module=raw.module)


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: Sequence[str] | None
) -> _DistVersionArgs | _ModuleImportArgs:
    raw = parser.parse_args(argv)
    match _ProbeCommand(raw.command):
        case _ProbeCommand.DIST_VERSION:
            return _parse_dist_version_args(raw)
        case _ProbeCommand.MODULE_IMPORT:
            return _parse_module_import_args(raw)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    dist_parser = subparsers.add_parser("dist-version")
    dist_parser.add_argument("--package", required=True)
    dist_parser.add_argument("--expected", required=True)

    mod_parser = subparsers.add_parser("module-import")
    mod_parser.add_argument("--module", required=True)

    args = _parse_cli_args(parser, argv)
    if isinstance(args, _DistVersionArgs):
        return _cmd_dist_version(args.package, args.expected)
    return _cmd_module_import(args.module)


if __name__ == "__main__":
    raise SystemExit(main())

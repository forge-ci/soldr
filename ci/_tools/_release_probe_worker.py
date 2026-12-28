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
    file_path = getattr(mod, "__file__", None)
    text_path = str(file_path) if file_path is not None else ""
    print(json.dumps({"module": module_name, "file": text_path}))
    if not text_path.strip():
        print(
            f"imported module {module_name!r} has no __file__ attribute",
            file=sys.stderr,
        )
        return 1
    return 0


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    dist_parser = subparsers.add_parser("dist-version")
    dist_parser.add_argument("--package", required=True)
    dist_parser.add_argument("--expected", required=True)

    mod_parser = subparsers.add_parser("module-import")
    mod_parser.add_argument("--module", required=True)

    args = parser.parse_args(argv)
    if args.command == "dist-version":
        return _cmd_dist_version(str(args.package), str(args.expected))
    if args.command == "module-import":
        return _cmd_module_import(str(args.module))
    print(f"unknown probe command: {args.command!r}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())

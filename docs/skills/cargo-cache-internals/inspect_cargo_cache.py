#!/usr/bin/env python3
"""Read-only diagnostic inspector for Cargo target/ + $CARGO_HOME/.global-cache
(soldr#5037).

Opens `.global-cache` strictly read-only (`mode=ro`) and inspects `.fingerprint`
and `.d` dep-info files without mutating any Cargo state. Detects:
- Build directory layout (`classic` vs `build-dir-new-layout` vs `mixed`)
- Mtime skew (source file mtime newer than `invoked.timestamp`)
- Path leaks (`.d` dep-info referencing an old/foreign target or checkout root)
"""

from __future__ import annotations

import argparse
import json
import sqlite3
from dataclasses import asdict, dataclass
from pathlib import Path


@dataclass(frozen=True)
class GlobalCacheSummary:
    db_exists: bool
    registry_index_count: int
    registry_src_count: int
    registry_crate_count: int
    git_db_count: int
    git_checkout_count: int


@dataclass(frozen=True)
class DiagnosticFinding:
    kind: str
    unit: str
    detail: str


@dataclass(frozen=True)
class CargoCacheReport:
    target_dir: str
    layout: str
    fingerprint_units: int
    global_cache: GlobalCacheSummary
    findings: tuple[DiagnosticFinding, ...]


def inspect_global_cache(cargo_home: Path) -> GlobalCacheSummary:
    db_path = cargo_home / ".global-cache"
    if not db_path.is_file():
        return GlobalCacheSummary(False, 0, 0, 0, 0, 0)
    uri = f"file:{db_path.as_posix()}?mode=ro"
    con = sqlite3.connect(uri, uri=True, timeout=2.0)
    try:

        def count(table: str) -> int:
            try:
                row = con.execute(f"SELECT COUNT(*) FROM {table}").fetchone()
                return int(row[0]) if row else 0
            except sqlite3.Error:
                return 0

        return GlobalCacheSummary(
            db_exists=True,
            registry_index_count=count("registry_index"),
            registry_src_count=count("registry_src"),
            registry_crate_count=count("registry_crate"),
            git_db_count=count("git_db"),
            git_checkout_count=count("git_checkout"),
        )
    finally:
        con.close()


@dataclass(frozen=True)
class _ProfileLayoutFlags:
    has_classic: bool
    has_new_layout: bool


def _classify_profile_layout(profile_dir: Path) -> _ProfileLayoutFlags:
    has_classic = (profile_dir / "deps").is_dir()
    has_new_layout = False
    build_dir = profile_dir / "build"
    if not build_dir.is_dir():
        return _ProfileLayoutFlags(
            has_classic=has_classic, has_new_layout=has_new_layout
        )
    for child in build_dir.iterdir():
        if not child.is_dir():
            continue
        if (child / "out").is_dir():
            has_classic = True
        elif any(sub.is_dir() and (sub / "out").is_dir() for sub in child.iterdir()):
            has_new_layout = True
    return _ProfileLayoutFlags(has_classic=has_classic, has_new_layout=has_new_layout)


def detect_layout(target_dir: Path) -> str:
    if not target_dir.is_dir():
        return "absent"
    has_classic = False
    has_new_layout = False
    for profile_dir in target_dir.iterdir():
        if profile_dir.is_dir():
            flags = _classify_profile_layout(profile_dir)
            has_classic = has_classic or flags.has_classic
            has_new_layout = has_new_layout or flags.has_new_layout
    if has_classic and has_new_layout:
        return "mixed"
    if has_new_layout:
        return "build-dir-new-layout"
    if has_classic:
        return "classic"
    return "empty"


def _inspect_dep_file(
    unit_name: str,
    dep_file: Path,
    invoked_mtime: float | None,
    target_str: str,
    expected_str: str | None,
) -> list[DiagnosticFinding]:
    findings: list[DiagnosticFinding] = []
    text = dep_file.read_text(encoding="utf-8", errors="replace")
    for raw_token in text.replace("\\\n", " ").split():
        token = raw_token.rstrip(":")
        if not token.startswith("/"):
            continue
        is_foreign = (
            "/target/" in token
            and not token.startswith(target_str)
            and (expected_str is None or not token.startswith(expected_str))
        )
        if is_foreign:
            findings.append(
                DiagnosticFinding(
                    kind="path_leak",
                    unit=unit_name,
                    detail=f"dep-info {dep_file.name} references foreign path {token}",
                )
            )
        if invoked_mtime is not None:
            dep_path = Path(token)
            if dep_path.is_file() and dep_path.stat().st_mtime > invoked_mtime:
                findings.append(
                    DiagnosticFinding(
                        kind="mtime_skew",
                        unit=unit_name,
                        detail=f"input {token} is newer than invoked.timestamp",
                    )
                )
    return findings


def inspect_target_dir(
    target_dir: Path,
    cargo_home: Path,
    expected_root: Path | None = None,
) -> CargoCacheReport:
    layout = detect_layout(target_dir)
    global_cache = inspect_global_cache(cargo_home)
    findings: list[DiagnosticFinding] = []
    unit_count = 0

    expected_str = str(expected_root.resolve()) if expected_root else None
    target_str = str(target_dir.resolve()) if target_dir.exists() else str(target_dir)

    if target_dir.is_dir():
        for fp_root in sorted(target_dir.rglob(".fingerprint")):
            if not fp_root.is_dir():
                continue
            for unit_dir in sorted(fp_root.iterdir()):
                if not unit_dir.is_dir():
                    continue
                unit_count += 1
                invoked = unit_dir / "invoked.timestamp"
                invoked_mtime = invoked.stat().st_mtime if invoked.is_file() else None
                for dep_file in sorted(unit_dir.glob("*.d")):
                    findings.extend(
                        _inspect_dep_file(
                            unit_dir.name,
                            dep_file,
                            invoked_mtime,
                            target_str,
                            expected_str,
                        )
                    )

    return CargoCacheReport(
        target_dir=str(target_dir),
        layout=layout,
        fingerprint_units=unit_count,
        global_cache=global_cache,
        findings=tuple(findings),
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target-dir", type=Path, default=Path("target"))
    parser.add_argument("--cargo-home", type=Path, default=Path.home() / ".cargo")
    parser.add_argument("--expected-root", type=Path, default=None)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    report = inspect_target_dir(args.target_dir, args.cargo_home, args.expected_root)
    if args.json:
        print(json.dumps(asdict(report), indent=2, sort_keys=True))
    else:
        print(
            f"layout={report.layout} units={report.fingerprint_units} "
            f"global_cache_db={report.global_cache.db_exists} "
            f"findings={len(report.findings)}"
        )
        for finding in report.findings:
            print(f"  [{finding.kind}] {finding.unit}: {finding.detail}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

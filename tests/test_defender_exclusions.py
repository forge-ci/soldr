"""Guard that Windows Defender exclusions cover Soldr cache and Dylint trees (soldr#4780)."""

from __future__ import annotations

from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "bench" / "add_defender_exclusions.ps1"


def test_defender_exclusions_cover_soldr_cache_and_dylint_paths() -> None:
    body = SCRIPT.read_text(encoding="utf-8")
    for expected in (
        r".soldr\cache",
        r".soldr\dylint",
        "LocalApplicationData",
        '"dylint"',
        "$env:DYLINT_LIBRARY_PATH",
    ):
        assert expected in body, (
            f"missing Defender exclusion for {expected} in {SCRIPT}"
        )

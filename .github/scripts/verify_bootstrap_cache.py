"""Fail Soldr bootstrap builds that compiled without observable cache activity."""

# pyright: strict
from __future__ import annotations

import re
import sys
from pathlib import Path

_ANSI = re.compile(r"\x1b\[[0-9;]*m")
_UNIT = re.compile(r"soldr\[cache\]\s+\S+\s+\[(?:HIT!|MISS)\]")
_TOTAL = re.compile(r"soldr: cache (\d+) HIT, (\d+) MISS\b")


def verify(log: str) -> bool:
    text = _ANSI.sub("", log)
    if _UNIT.search(text) or any(int(h) + int(m) for h, m in _TOTAL.findall(text)):
        return True
    # Cargo can reuse every output before the compiler wrapper is invoked.
    # A missing log or an unobserved compile must never pass as a fresh build.
    return bool(re.search(r"\bFinished .+profile .+ in ", text)) and not re.search(
        r"\bCompiling\s", text
    )


def main(path: Path) -> int:
    if verify(path.read_text(encoding="utf-8", errors="replace")):
        return 0
    print(
        "::error::No Soldr compiler cache activity. Check the wrapper and cache configuration."
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main(Path(sys.argv[1])))

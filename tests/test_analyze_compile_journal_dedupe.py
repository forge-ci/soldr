"""soldr#4632 item 5: journal records are de-duplicated by content.

Each build's history directory holds a copy of the daemon journal for its own
time window, so the same record appears in several directories. Counting lines
across directories overcounted by 3.17x on one dev host. The copies are the
same record but not always the same bytes (a re-serialized copy can order keys
differently), so the de-duplication key is the decoded record, not the line.
"""

from __future__ import annotations

import json
from pathlib import Path

from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
analyze_compile_journal = load_script_module(
    REPO_ROOT / ".github" / "scripts" / "analyze_compile_journal.py"
)


def _record(index: int, outcome: str = "hit") -> dict:
    return {
        "ts": f"2026-12-01T10:00:{index:02d}.000Z",
        "outcome": outcome,
        "latency_ns": 1_000_000 * index,
        "context_key": f"ctx-{index}",
        "args": ["--crate-name", f"crate{index}", "--out-dir", "/t/release/deps"],
    }


def _write(path: Path, lines: list[str]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("".join(line + "\n" for line in lines), encoding="utf-8")


def test_two_history_dirs_with_overlapping_records_count_distinct(
    tmp_path: Path,
) -> None:
    one, two, three, four = (_record(i) for i in range(1, 5))
    # History dir A covers records 1-3; dir B covers 2-4. Record 2 is copied
    # byte-for-byte; record 3 is the same record re-serialized with its keys in
    # another order and different separators.
    _write(
        tmp_path / "history" / "a" / "compile_journal.jsonl",
        [json.dumps(one), json.dumps(two), json.dumps(three)],
    )
    _write(
        tmp_path / "history" / "b" / "compile_journal.jsonl",
        [
            json.dumps(two),
            json.dumps(dict(reversed(list(three.items()))), separators=(",", ":")),
            json.dumps(four),
        ],
    )

    summary = analyze_compile_journal.analyze([str(tmp_path)])

    assert summary["totals"]["records"] == 4
    assert summary["inputs"]["duplicate_lines_dropped"] == 2

    raw = analyze_compile_journal.analyze([str(tmp_path)], dedupe=False)
    assert raw["totals"]["records"] == 6


def test_distinct_records_with_equal_fields_but_different_values_are_kept(
    tmp_path: Path,
) -> None:
    # Two compiles of the same unit at different times are two records.
    first = _record(1)
    second = {**_record(1), "ts": "2026-12-01T11:00:01.000Z"}
    _write(
        tmp_path / "compile_journal.jsonl",
        [json.dumps(first), json.dumps(second)],
    )

    summary = analyze_compile_journal.analyze([str(tmp_path)])

    assert summary["totals"]["records"] == 2
    assert summary["inputs"]["duplicate_lines_dropped"] == 0

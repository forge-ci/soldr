#!/usr/bin/env -S uv run --no-project --script
"""SessionStart hook: fast, cached, fail-open pipeline status banner (soldr#5416).

Checks `main` CI and non-dry-run `Auto Release` health via `ci/pipeline_health.py`
with a strict 3-second timeout and 5-minute TTL cache. Fails open silently when
offline, unauthenticated, or timed out so session startup is never blocked.

Exit code is always 0.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple, cast

_ROOT = Path(__file__).resolve().parents[2]
for _entry in (_ROOT / "src", _ROOT / "ci"):
    if str(_entry) not in sys.path:
        sys.path.insert(0, str(_entry))

import pipeline_health  # noqa: E402  # pylint: disable=wrong-import-position

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

BANNER_TIMEOUT_SECS = 3.0
CACHE_TTL_SECS = 300.0
EpochClock = Callable[[], float]


@dataclass(frozen=True)
class BannerCacheRecord:
    """Cached Stop-the-Line status persisted for 5 minutes."""

    repo: str
    verdict: pipeline_health.PipelineVerdict
    summary: str
    failing_urls: tuple[str, ...]
    checked_at_epoch: float


def default_cache_path() -> Path:
    """Resolve the 5-minute TTL cache file path using typed EnvKey reads."""
    xdg = _env.get(EnvKey.XDG_CACHE_HOME, "").strip()
    if xdg:
        base = Path(xdg)
    else:
        home = _env.get(EnvKey.HOME, "").strip()
        base = (Path(home) if home else Path.home()) / ".cache"
    return base / "soldr-pipeline-health" / "status.json"


def _parse_verdict(raw: object) -> pipeline_health.PipelineVerdict | None:
    if not isinstance(raw, str):
        return None
    for member in pipeline_health.PipelineVerdict:
        if member.value == raw:
            return member
    return None


def read_fresh_cache(
    cache_path: Path,
    *,
    now_epoch: float,
    ttl_secs: float = CACHE_TTL_SECS,
) -> BannerCacheRecord | None:
    """Return the cached record when present, valid, and within TTL."""
    if not cache_path.is_file():
        return None
    try:
        raw: object = json.loads(cache_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(raw, dict):
        return None
    data = cast(dict[str, object], raw)
    verdict = _parse_verdict(data.get("verdict"))
    checked = data.get("checked_at_epoch")
    repo = data.get("repo")
    summary = data.get("summary")
    urls_raw = data.get("failing_urls")
    if (
        verdict is None
        or not isinstance(checked, (int, float))
        or isinstance(checked, bool)
        or not isinstance(repo, str)
        or not isinstance(summary, str)
        or not isinstance(urls_raw, list)
    ):
        return None
    age = now_epoch - float(checked)
    if age < 0 or age > ttl_secs:
        return None
    urls = tuple(item for item in cast(list[object], urls_raw) if isinstance(item, str))
    return BannerCacheRecord(
        repo=repo,
        verdict=verdict,
        summary=summary,
        failing_urls=urls,
        checked_at_epoch=float(checked),
    )


def write_cache(cache_path: Path, record: BannerCacheRecord) -> None:
    """Persist BannerCacheRecord atomically; ignore filesystem errors."""
    payload = {
        "repo": record.repo,
        "verdict": record.verdict.value,
        "summary": record.summary,
        "failing_urls": list(record.failing_urls),
        "checked_at_epoch": record.checked_at_epoch,
    }
    try:
        cache_path.parent.mkdir(parents=True, exist_ok=True)
        tmp = cache_path.with_suffix(f".tmp.{os.getpid()}")
        tmp.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        os.replace(tmp, cache_path)
    except OSError:
        return


def render_banner(record: BannerCacheRecord) -> str:
    """Render a compact 2-4 line SessionStart banner."""
    match record.verdict:
        case pipeline_health.PipelineVerdict.GREEN:
            return f"PIPELINE STATUS: GREEN ({record.repo})\n  {record.summary}"
        case pipeline_health.PipelineVerdict.DEGRADED:
            return (
                f"PIPELINE STATUS: DEGRADED ({record.repo})\n"
                f"  {record.summary}\n"
                "  Run `uv run --no-project python ci/pipeline_health.py` for details."
            )
        case pipeline_health.PipelineVerdict.RED_STOP_THE_LINE:
            lines = [
                f"PIPELINE ALERT [STOP-THE-LINE]: {record.summary} ({record.repo})"
            ]
            if record.failing_urls:
                lines.append(f"  Failing run(s): {', '.join(record.failing_urls)}")
            lines.append(
                "  Run `soldr-pipeline-triage` (`uv run --no-project python "
                "ci/pipeline_health.py`) before feature work."
            )
            return "\n".join(lines)


def fetch_or_load_status(
    *,
    repo: str = pipeline_health.DEFAULT_REPO,
    cache_path: Path | None = None,
    runner: pipeline_health.CommandRunner = pipeline_health.default_runner,
    epoch_clock: EpochClock = time.time,
    timeout: float = BANNER_TIMEOUT_SECS,
    ttl_secs: float = CACHE_TTL_SECS,
) -> BannerCacheRecord | None:
    """Load fresh cached status or probe GitHub with a strict 3s timeout."""
    resolved_cache = default_cache_path() if cache_path is None else cache_path
    now_epoch = epoch_clock()
    cached = read_fresh_cache(resolved_cache, now_epoch=now_epoch, ttl_secs=ttl_secs)
    if cached is not None and cached.repo == repo:
        return cached

    report = pipeline_health.probe_stop_the_line_fast(
        repo=repo,
        runner=runner,
        timeout=timeout,
    )
    if (
        report.verdict is not pipeline_health.PipelineVerdict.RED_STOP_THE_LINE
        and report.probe_error is not None
    ):
        return None

    record = BannerCacheRecord(
        repo=report.repo,
        verdict=report.verdict,
        summary=report.summary,
        failing_urls=report.failing_urls,
        checked_at_epoch=now_epoch,
    )
    write_cache(resolved_cache, record)
    return record


class _CliArgs(NamedTuple):
    repo: str
    timeout: float
    ttl: float


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.repo, str)
        or not isinstance(raw.timeout, float)
        or not isinstance(raw.ttl, float)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(repo=raw.repo, timeout=raw.timeout, ttl=raw.ttl)


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: pipeline_health.CommandRunner = pipeline_health.default_runner,
    epoch_clock: EpochClock = time.time,
    cache_path: Path | None = None,
) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--repo", default=pipeline_health.DEFAULT_REPO)
    parser.add_argument("--timeout", type=float, default=BANNER_TIMEOUT_SECS)
    parser.add_argument("--ttl", type=float, default=CACHE_TTL_SECS)
    args = _parse_cli_args(parser, list(argv) if argv is not None else None)

    try:
        record = fetch_or_load_status(
            repo=args.repo,
            cache_path=cache_path,
            runner=runner,
            epoch_clock=epoch_clock,
            timeout=args.timeout,
            ttl_secs=args.ttl,
        )
    except Exception:
        return 0

    if record is not None:
        print(render_banner(record))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

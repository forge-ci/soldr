"""Report real dogfood cache outcomes and distinguish a warm restore from reuse."""

# pyright: strict
from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from conftest import load_script_module

from soldr._env import EnvKey

if TYPE_CHECKING:
    import report_dogfood_cache as report
else:
    report = load_script_module(".github/scripts/report_dogfood_cache.py")


def test_annotations_exclude_unattributed_units_and_do_not_double_count_footer() -> (
    None
):
    sample = report.measure(
        "2026-12-30T00:00:00Z     2.02 soldr[cache] proc_macro2 \x1b[32m[HIT!]\x1b[0m\n"
        "soldr[cache] proc_macro2 [MISS]\n"
        "soldr[cache] proc_macro2 [NC]\n"
        "soldr[cache] soldr_cli [MISS]\n"
        "soldr[cache] build_script_build [MISS]\n"
        "soldr[cache] integration [NC]\n"
        "a diagnostic says soldr[cache] proc_macro2 [MISS]\n"
        "soldr: cache 1 HIT, 3 MISS (25% hit rate, saved 1.0s)\n",
        report.parse_dependency_names(report.ROOT / "Cargo.lock"),
    )
    assert sample.overall == report.bench.CacheCounts(1, 3, 2)
    assert sample.dependencies == report.bench.CacheCounts(1, 1, 1)


def test_footer_alone_has_no_third_party_evidence() -> None:
    sample = report.measure(
        "soldr: cache 5 HIT, 2 MISS (71% hit rate, saved 4s)", set()
    )
    assert sample.overall == report.bench.CacheCounts(5, 2)
    assert sample.dependencies.hit_ratio is None


@pytest.mark.parametrize(
    ("key", "hits", "warn"),
    [("", 98, False), ("prefix", 98, True), ("exact", 99, False)],
)
def test_weighted_rate_warns_only_on_warm_miss(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    key: str,
    hits: int,
    warn: bool,
) -> None:
    build = tmp_path / "build.log"
    test = tmp_path / "test.log"
    summary = tmp_path / "summary"
    build.write_text("soldr[cache] serde [HIT!]\n" * hits, encoding="utf-8-sig")
    test.write_text("soldr[cache] syn [MISS]\n", encoding="utf-8")
    summary.write_text("Earlier summary\n", encoding="utf-8")
    monkeypatch.setenv(EnvKey.GITHUB_STEP_SUMMARY.value, str(summary))
    assert (
        report.main(
            [
                "--build-log",
                str(build),
                "--test-log",
                str(test),
                "--cache-matched-key",
                key,
            ]
        )
        == 0
    )
    output = capsys.readouterr().out
    assert ("::warning::" in output) is warn
    markdown = summary.read_text(encoding="utf-8")
    assert markdown.startswith("Earlier summary\n")
    assert (
        f"| Combined | Third-party | {hits} | 1 | 0 | {hits / (hits + 1):.2%} |"
        in markdown
    )
    assert ("Warm (cache restored)" if key else "Cold (no cache restored)") in markdown


def test_no_cacheable_work_never_claims_a_hit(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    monkeypatch.delenv(EnvKey.GITHUB_STEP_SUMMARY.value, raising=False)
    build = tmp_path / "build"
    build.write_text("soldr[cache] syn [NC]\n", encoding="utf-8")
    assert (
        report.main(
            ["--build-log", str(build), "--test-log", str(tmp_path / "missing")]
        )
        == 0
    )
    output = capsys.readouterr().out
    assert "No cacheable compiler units observed" in output
    assert "100%" not in output and "100.00%" not in output
    assert "::warning::Could not read" in output


def test_warm_build_with_no_hits_fails_even_if_subsequent_tests_hit(
    tmp_path: Path,
) -> None:
    build, test = tmp_path / "build", tmp_path / "test"
    build.write_text("soldr: cache 0 HIT, 776 MISS\n", encoding="utf-8")
    test.write_text("soldr: cache 22 HIT, 0 MISS\n", encoding="utf-8")
    args = ["--build-log", str(build), "--test-log", str(test)]
    assert report.main(args) == 0
    assert report.main([*args, "--cache-matched-key", "restored"]) == 1

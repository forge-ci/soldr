"""soldr#3343: the PyPI size/quota preflight fails before any upload."""

from __future__ import annotations

from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parent.parent
PRE = load_script_module(
    ROOT / ".github" / "scripts" / "pypi_preflight.py", "pypi_preflight"
)
MB = 1000 * 1000


def wheel(name: str, size: int):
    return PRE.Wheel(name, size)


def test_an_oversized_wheel_fails() -> None:
    verdict = PRE.evaluate(
        [wheel("a.whl", 101 * MB)], [], file_limit=100 * MB, project_limit=10_000 * MB
    )
    assert any("per-file limit" in failure for failure in verdict.failures)


def test_projected_quota_exhaustion_fails() -> None:
    published = [PRE.PublishedFile("old.whl", 9_990 * MB)]
    verdict = PRE.evaluate(
        [wheel("new.whl", 20 * MB)],
        published,
        file_limit=100 * MB,
        project_limit=10_000 * MB,
    )
    assert any("project limit" in failure for failure in verdict.failures)


def test_files_already_on_pypi_are_not_counted_twice() -> None:
    published = [PRE.PublishedFile("same.whl", 9_990 * MB)]
    verdict = PRE.evaluate(
        [wheel("same.whl", 20 * MB)],
        published,
        file_limit=100 * MB,
        project_limit=10_000 * MB,
    )
    assert not verdict.failures and verdict.new_bytes == 0


def test_near_the_limit_warns_without_failing() -> None:
    published = [PRE.PublishedFile("old.whl", 9_100 * MB)]
    verdict = PRE.evaluate(
        [wheel("new.whl", 10 * MB)],
        published,
        file_limit=100 * MB,
        project_limit=10_000 * MB,
    )
    assert not verdict.failures and verdict.warnings


def test_an_empty_dist_fails() -> None:
    verdict = PRE.evaluate([], [], file_limit=100 * MB, project_limit=10_000 * MB)
    assert verdict.failures


def test_published_files_reads_every_release() -> None:
    document = {
        "releases": {
            "0.1": [{"filename": "a.whl", "size": 3}],
            "0.2": [{"filename": "b.whl", "size": 4}],
        }
    }
    assert [f.size for f in PRE.published_files(document)] == [3, 4]


def test_an_oversized_sdist_fails_budget() -> None:
    verdict = PRE.evaluate(
        [wheel("soldr-0.9.65.tar.gz", 21 * 1024 * 1024)],
        [],
        file_limit=100 * MB,
        project_limit=10_000 * MB,
    )
    assert any("sdist size budget" in failure for failure in verdict.failures)


def test_local_wheels_includes_sdist_and_wheels(tmp_path: Path) -> None:
    (tmp_path / "soldr-0.9.65-py3-none-win_amd64.whl").write_bytes(b"whl")
    (tmp_path / "soldr-0.9.65.tar.gz").write_bytes(b"sdist")
    names = [item.name for item in PRE.local_wheels(tmp_path)]
    assert names == ["soldr-0.9.65-py3-none-win_amd64.whl", "soldr-0.9.65.tar.gz"]


def test_the_publish_job_preflights_before_uploading() -> None:
    workflow = (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    job = workflow[workflow.index("  publish-pypi:") :]
    assert job.index("pypi_preflight.py") < job.index("gh-action-pypi-publish")


def test_headroom_check_passes_and_fails_with_prune_hint() -> None:
    healthy = PRE.check_headroom(
        [PRE.PublishedFile("old.whl", 9_500 * MB)],
        project_limit=10_000 * MB,
        min_headroom_bytes=300 * MB,
    )
    assert not healthy.failures
    assert healthy.remaining_bytes == 500 * MB
    assert healthy.warnings  # > 90% warning

    tight = PRE.check_headroom(
        [PRE.PublishedFile("old.whl", 9_800 * MB)],
        project_limit=10_000 * MB,
        min_headroom_bytes=300 * MB,
    )
    assert tight.remaining_bytes == 200 * MB
    assert len(tight.failures) == 1
    assert "pypi-prune/SKILL.md" in tight.failures[0]


def test_cli_min_headroom_bytes_mode_works_without_local_dist(
    tmp_path: Path, monkeypatch, capsys
) -> None:
    missing_dist = tmp_path / "does-not-exist"
    monkeypatch.setattr(
        PRE,
        "fetch_project",
        lambda _project: {
            "releases": {"0.9.69": [{"filename": "old.whl", "size": 9_400 * MB}]}
        },
    )
    rc_ok = PRE.main(
        [
            "--dist",
            str(missing_dist),
            "--project",
            "soldr",
            "--min-headroom-bytes",
            str(300 * MB),
        ]
    )
    assert rc_ok == 0
    assert "PyPI headroom ok" in capsys.readouterr().out

    monkeypatch.setattr(
        PRE,
        "fetch_project",
        lambda _project: {
            "releases": {"0.9.69": [{"filename": "old.whl", "size": 9_850 * MB}]}
        },
    )
    rc_fail = PRE.main(
        [
            "--dist",
            str(missing_dist),
            "--project",
            "soldr",
            "--min-headroom-bytes",
            str(300 * MB),
        ]
    )
    assert rc_fail == 1
    err = capsys.readouterr().err
    assert "pypi-prune/SKILL.md" in err


def test_published_versions_ignores_empty_release_entries() -> None:
    doc = {
        "releases": {
            "0.9.68": [{"filename": "a.whl", "size": 10}],
            "0.9.69": [],
        }
    }
    assert PRE.published_versions(doc) == frozenset({"0.9.68"})


def test_prepare_job_runs_early_headroom_preflight_before_publish() -> None:
    workflow = (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    prepare = workflow[workflow.index("  prepare:") : workflow.index("  full_ci_gate:")]
    assert "--min-headroom-bytes 300000000" in prepare
    assert PRE.STDLIB_PYTHON_FLOOR == (3, 11)

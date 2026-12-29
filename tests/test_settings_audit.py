"""soldr#2469 6.2 & soldr#5460: repository settings audit verdicts, coverage, and recovery."""

from __future__ import annotations

import io
import json
import urllib.error
from pathlib import Path

import pytest
import yaml
from conftest import load_script_module

import soldr._env as _env
from soldr._env import EnvKey

ROOT = Path(__file__).resolve().parent.parent
AUDIT = load_script_module(
    ROOT / ".github" / "scripts" / "settings_audit.py", "settings_audit"
)
BASELINE = json.loads((ROOT / "ci" / "repo-settings.json").read_text(encoding="utf-8"))
BASELINE_SPEC = AUDIT.parse_baseline(BASELINE)
WORKFLOW_PATH = ROOT / ".github" / "workflows" / "settings-audit.yml"
REPO = "forge-ci/soldr"
EXPECTED_TOTAL_REQUIRED = 13


def live(**overrides: object):
    defaults = {
        f"/repos/{REPO}": dict(BASELINE["repository"]),
        f"/repos/{REPO}/immutable-releases": {
            "enabled": True,
            "enforced_by_owner": False,
        },
        f"/repos/{REPO}/actions/permissions": {
            "enabled": True,
            "allowed_actions": "all",
            "sha_pinning_required": True,
        },
        f"/repos/{REPO}/actions/permissions/workflow": dict(
            BASELINE["workflow_permissions"]
        ),
        f"/repos/{REPO}/branches/main/protection": None,
        f"/repos/{REPO}/labels?per_page=100": [
            {"name": "bug"},
            {"name": "enhancement"},
        ],
    }
    answers = {**defaults, **overrides}

    def fetch(path: str) -> object:
        value = answers[path]
        if isinstance(value, Exception):
            raise value
        return value

    return fetch


def http_error(path: str, code: int, msg: str = "Forbidden") -> urllib.error.HTTPError:
    return urllib.error.HTTPError(
        url=f"https://api.github.com{path}",
        code=code,
        msg=msg,
        hdrs=None,  # type: ignore[arg-type]
        fp=io.BytesIO(b"{}"),
    )


def all_403_fetch(path: str) -> object:
    raise http_error(path, 403, "Forbidden")


def test_matching_settings_report_nothing() -> None:
    assert not AUDIT.audit(REPO, BASELINE_SPEC, live())


def test_a_changed_setting_is_drift() -> None:
    changed = live(
        **{
            f"/repos/{REPO}/actions/permissions": {
                "enabled": True,
                "sha_pinning_required": False,
            }
        }
    )
    (finding,) = AUDIT.audit(REPO, BASELINE_SPEC, changed)
    assert (
        finding.kind is AUDIT.FindingKind.DRIFT
        and finding.setting == "actions_permissions.sha_pinning_required"
    )


def test_newly_protected_main_is_drift() -> None:
    protected = live(**{f"/repos/{REPO}/branches/main/protection": {"url": "x"}})
    (finding,) = AUDIT.audit(REPO, BASELINE_SPEC, protected)
    assert (
        finding.setting == "branch_protected"
        and finding.kind is AUDIT.FindingKind.DRIFT
    )


def test_an_unreadable_endpoint_is_unverified_not_passed() -> None:
    hidden = live(**{f"/repos/{REPO}/immutable-releases": AUDIT.Unreadable("HTTP 403")})
    (finding,) = AUDIT.audit(REPO, BASELINE_SPEC, hidden)
    assert finding.kind is AUDIT.FindingKind.UNVERIFIED
    assert finding.outcome is AUDIT.ControlOutcome.ACCESS_DENIED


def test_a_field_github_omits_without_admin_is_unverified() -> None:
    """The workflow token's GET /repos omits allow_*: access denial, not drift."""
    trimmed = {
        k: v for k, v in BASELINE["repository"].items() if not k.startswith("allow_")
    }
    findings = AUDIT.audit(REPO, BASELINE_SPEC, live(**{f"/repos/{REPO}": trimmed}))
    assert len(findings) == 4
    assert all(f.kind is AUDIT.FindingKind.UNVERIFIED for f in findings)
    assert all(f.outcome is AUDIT.ControlOutcome.ACCESS_DENIED for f in findings)


def test_four_distinct_verdicts_and_coverage_counts() -> None:
    """RED -> GREEN (#5460): 4 scenarios produce 4 distinct verdicts and exact counts."""
    spec = AUDIT.parse_baseline(BASELINE)

    # 1. All endpoints return 403 -> ZERO_COVERAGE (0/12 verified)
    zero_report = AUDIT.evaluate_audit(
        REPO,
        spec,
        all_403_fetch,
        policy=AUDIT.CoveragePolicy.REQUIRED,
        credential=AUDIT.CredentialSource.WORKFLOW_GITHUB_TOKEN,
    )
    assert zero_report.verdict is AUDIT.AuditVerdict.ZERO_COVERAGE
    assert zero_report.counts.verified_required == 0
    assert zero_report.counts.total_required == EXPECTED_TOTAL_REQUIRED
    assert zero_report.counts.access_denied_required == EXPECTED_TOTAL_REQUIRED
    assert zero_report.exit_code == 1
    assert zero_report.annotation_level is AUDIT.AnnotationLevel.ERROR

    # 2. One unavailable required control -> PARTIAL_COVERAGE (11/12 verified)
    partial_fetch = live(
        **{
            f"/repos/{REPO}/immutable-releases": http_error(
                f"/repos/{REPO}/immutable-releases", 403
            )
        }
    )
    partial_report = AUDIT.evaluate_audit(
        REPO,
        spec,
        partial_fetch,
        policy=AUDIT.CoveragePolicy.REQUIRED,
        credential=AUDIT.CredentialSource.WORKFLOW_GITHUB_TOKEN,
    )
    assert partial_report.verdict is AUDIT.AuditVerdict.PARTIAL_COVERAGE
    assert partial_report.counts.verified_required == EXPECTED_TOTAL_REQUIRED - 1
    assert partial_report.counts.total_required == EXPECTED_TOTAL_REQUIRED
    assert partial_report.counts.access_denied_required == 1
    assert partial_report.exit_code == 1
    assert partial_report.annotation_level is AUDIT.AnnotationLevel.ERROR

    # 3. Full access with matching values -> CLEAN (12/12 verified)
    clean_report = AUDIT.evaluate_audit(
        REPO,
        spec,
        live(),
        policy=AUDIT.CoveragePolicy.REQUIRED,
        credential=AUDIT.CredentialSource.SETTINGS_AUDIT_TOKEN,
    )
    assert clean_report.verdict is AUDIT.AuditVerdict.CLEAN
    assert clean_report.counts.verified_required == EXPECTED_TOTAL_REQUIRED
    assert clean_report.counts.total_required == EXPECTED_TOTAL_REQUIRED
    assert clean_report.counts.drift_required == 0
    assert clean_report.exit_code == 0
    assert clean_report.annotation_level is AUDIT.AnnotationLevel.NOTICE

    # 4. Confirmed drift -> DRIFT (11/12 verified, 1 drifted)
    drift_fetch = live(
        **{
            f"/repos/{REPO}/actions/permissions": {
                "enabled": True,
                "sha_pinning_required": False,
            }
        }
    )
    drift_report = AUDIT.evaluate_audit(
        REPO,
        spec,
        drift_fetch,
        policy=AUDIT.CoveragePolicy.REQUIRED,
        credential=AUDIT.CredentialSource.SETTINGS_AUDIT_TOKEN,
    )
    assert drift_report.verdict is AUDIT.AuditVerdict.DRIFT
    assert drift_report.counts.verified_required == EXPECTED_TOTAL_REQUIRED - 1
    assert drift_report.counts.total_required == EXPECTED_TOTAL_REQUIRED
    assert drift_report.counts.drift_required == 1
    assert drift_report.exit_code == 1
    assert drift_report.annotation_level is AUDIT.AnnotationLevel.ERROR

    verdicts = {
        zero_report.verdict,
        partial_report.verdict,
        clean_report.verdict,
        drift_report.verdict,
    }
    assert len(verdicts) == 4


def test_zero_verified_controls_never_passes_even_in_advisory_mode(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    tmp_path: Path,
) -> None:
    """Zero verified required controls must fail and never appear as a clean pass."""
    summary_path = tmp_path / "summary.md"
    monkeypatch.setattr(AUDIT, "http_fetch", lambda _token: all_403_fetch)
    with _env.patch(
        {
            EnvKey.GH_TOKEN: "ghs_workflow_secret_value_12345",
            EnvKey.GITHUB_STEP_SUMMARY: str(summary_path),
        },
        remove=(EnvKey.SOLDR_SETTINGS_AUDIT_TOKEN,),
    ):
        rc = AUDIT.main(["--repo", REPO, "--coverage-policy", "advisory"])
    assert rc == 1
    stdout = capsys.readouterr().out
    first_line = stdout.splitlines()[0]
    assert first_line.startswith("::error title=")
    assert f"0/{EXPECTED_TOTAL_REQUIRED}" in first_line
    assert "zero_coverage" in first_line
    assert "immutable_releases.enabled" in first_line
    assert "actions_permissions.sha_pinning_required" in first_line
    assert "SOLDR_SETTINGS_AUDIT_TOKEN" in first_line
    assert "Read-only" in stdout
    assert "do not grant write" in stdout.lower()
    summary = summary_path.read_text(encoding="utf-8")
    assert f"0/{EXPECTED_TOTAL_REQUIRED}" in summary
    assert "zero_coverage" in summary
    assert "SOLDR_SETTINGS_AUDIT_TOKEN" in summary
    assert "Administration: Read-only" in summary
    assert "Metadata: Read-only" in summary
    assert "ghs_workflow_secret_value_12345" not in stdout
    assert "ghs_workflow_secret_value_12345" not in summary


def test_advisory_vs_required_policy_for_partial_coverage(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    tmp_path: Path,
) -> None:
    """Partial coverage warns and exits 0 in advisory mode, fails (exit 1) in required mode."""
    one_403 = live(
        **{
            f"/repos/{REPO}/immutable-releases": http_error(
                f"/repos/{REPO}/immutable-releases", 403
            )
        }
    )
    monkeypatch.setattr(AUDIT, "http_fetch", lambda _token: one_403)
    summary_advisory = tmp_path / "advisory.md"
    with _env.patch(
        {
            EnvKey.GH_TOKEN: "ghs_advisory_token_999",
            EnvKey.GITHUB_STEP_SUMMARY: str(summary_advisory),
        },
        remove=(EnvKey.SOLDR_SETTINGS_AUDIT_TOKEN,),
    ):
        rc_advisory = AUDIT.main(["--repo", REPO, "--coverage-policy", "advisory"])
    advisory_out = capsys.readouterr().out
    assert rc_advisory == 0
    assert advisory_out.splitlines()[0].startswith("::warning title=")
    assert (
        f"{EXPECTED_TOTAL_REQUIRED - 1}/{EXPECTED_TOTAL_REQUIRED}"
        in advisory_out.splitlines()[0]
    )
    assert "immutable_releases.enabled" in advisory_out.splitlines()[0]
    assert "partial_coverage" in advisory_out.splitlines()[0]
    assert "required-mode" in summary_advisory.read_text(encoding="utf-8").lower()

    summary_required = tmp_path / "required.md"
    with _env.patch(
        {
            EnvKey.GH_TOKEN: "ghs_required_token_999",
            EnvKey.GITHUB_STEP_SUMMARY: str(summary_required),
        },
        remove=(EnvKey.SOLDR_SETTINGS_AUDIT_TOKEN,),
    ):
        rc_required = AUDIT.main(["--repo", REPO, "--coverage-policy", "required"])
    required_out = capsys.readouterr().out
    assert rc_required == 1
    assert required_out.splitlines()[0].startswith("::error title=")
    assert (
        f"{EXPECTED_TOTAL_REQUIRED - 1}/{EXPECTED_TOTAL_REQUIRED}"
        in required_out.splitlines()[0]
    )
    assert "immutable_releases.enabled" in required_out.splitlines()[0]


def test_configured_audit_token_access_denial_gives_token_specific_guidance(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """When SOLDR_SETTINGS_AUDIT_TOKEN is set yet gets 403, explain verifying its read permissions."""
    secret_tok = "github_pat_11ABCDEF_SUPER_SECRET_DO_NOT_LOG"

    def leaking_403(path: str) -> object:
        raise AUDIT.Unreadable(
            f"{path}: HTTP 403 with Bearer {secret_tok}",
            kind=AUDIT.FetchFailureKind.ACCESS_DENIED,
            status_code=403,
        )

    monkeypatch.setattr(AUDIT, "http_fetch", lambda _token: leaking_403)
    with _env.patch(
        {EnvKey.SOLDR_SETTINGS_AUDIT_TOKEN: secret_tok},
        remove=(EnvKey.GH_TOKEN, EnvKey.GITHUB_STEP_SUMMARY),
    ):
        rc = AUDIT.main(["--repo", REPO])
    out = capsys.readouterr().out
    assert rc == 1
    assert secret_tok not in out
    assert "[REDACTED]" in out
    assert "SOLDR_SETTINGS_AUDIT_TOKEN" in out
    assert "GitHub App" in out
    assert "Administration: Read-only" in out
    assert "do not grant write" in out.lower()


def test_distinguishes_optional_controls_missing_config_and_service_outage() -> None:
    """Optional controls, 404 missing config, and 503/network outage are distinct."""
    baseline_with_optional = {
        **BASELINE,
        "optional_controls": ["immutable_releases"],
    }
    spec = AUDIT.parse_baseline(baseline_with_optional)

    # Optional control unavailable while all required controls pass -> CLEAN
    optional_403 = live(
        **{
            f"/repos/{REPO}/immutable-releases": http_error(
                f"/repos/{REPO}/immutable-releases", 403
            )
        }
    )
    clean_with_opt = AUDIT.evaluate_audit(
        REPO,
        spec,
        optional_403,
        policy=AUDIT.CoveragePolicy.REQUIRED,
        credential=AUDIT.CredentialSource.SETTINGS_AUDIT_TOKEN,
    )
    assert clean_with_opt.verdict is AUDIT.AuditVerdict.CLEAN
    assert clean_with_opt.counts.verified_required == EXPECTED_TOTAL_REQUIRED - 1
    assert clean_with_opt.counts.total_required == EXPECTED_TOTAL_REQUIRED - 1
    assert clean_with_opt.counts.total_optional == 1
    assert clean_with_opt.counts.unverified_optional == 1
    assert clean_with_opt.exit_code == 0

    # 404 on required endpoint -> MISSING_CONFIG
    missing_404 = live(
        **{
            f"/repos/{REPO}/actions/permissions": http_error(
                f"/repos/{REPO}/actions/permissions", 404, "Not Found"
            )
        }
    )
    missing_report = AUDIT.evaluate_audit(
        REPO,
        AUDIT.parse_baseline(BASELINE),
        missing_404,
        policy=AUDIT.CoveragePolicy.REQUIRED,
        credential=AUDIT.CredentialSource.SETTINGS_AUDIT_TOKEN,
    )
    assert missing_report.verdict is AUDIT.AuditVerdict.PARTIAL_COVERAGE
    assert missing_report.counts.missing_config_required == 2
    assert missing_report.counts.access_denied_required == 0
    assert missing_report.counts.service_outage_required == 0
    assert any(
        "missing" in step.lower() or "404" in step for step in missing_report.next_steps
    )

    # 503 / URLError on required endpoint -> SERVICE_OUTAGE
    outage_503 = live(
        **{
            f"/repos/{REPO}/actions/permissions/workflow": http_error(
                f"/repos/{REPO}/actions/permissions/workflow",
                503,
                "Service Unavailable",
            ),
            f"/repos/{REPO}/immutable-releases": urllib.error.URLError("DNS timeout"),
        }
    )
    outage_report = AUDIT.evaluate_audit(
        REPO,
        AUDIT.parse_baseline(BASELINE),
        outage_503,
        policy=AUDIT.CoveragePolicy.REQUIRED,
        credential=AUDIT.CredentialSource.SETTINGS_AUDIT_TOKEN,
    )
    assert outage_report.verdict is AUDIT.AuditVerdict.PARTIAL_COVERAGE
    assert outage_report.counts.service_outage_required == 3
    assert outage_report.counts.access_denied_required == 0
    assert any(
        "outage" in step.lower() or "rerun" in step.lower()
        for step in outage_report.next_steps
    )


def test_missing_baseline_file_reports_zero_coverage_and_missing_config(
    capsys: pytest.CaptureFixture[str],
    tmp_path: Path,
) -> None:
    missing_file = tmp_path / "does-not-exist.json"
    summary_path = tmp_path / "summary.md"
    with _env.patch(
        {EnvKey.GITHUB_STEP_SUMMARY: str(summary_path)},
        remove=(EnvKey.SOLDR_SETTINGS_AUDIT_TOKEN, EnvKey.GH_TOKEN),
    ):
        rc = AUDIT.main(
            [
                "--repo",
                REPO,
                "--baseline",
                str(missing_file),
                "--coverage-policy",
                "advisory",
            ]
        )
    out = capsys.readouterr().out
    assert rc == 1
    assert out.splitlines()[0].startswith("::error title=")
    assert "0/0" in out.splitlines()[0]
    assert "missing_config" in out
    assert "missing_config" in summary_path.read_text(encoding="utf-8")


def test_confirmed_drift_fails_in_both_policies_and_names_drifted_controls(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    tmp_path: Path,
) -> None:
    drifted = live(
        **{f"/repos/{REPO}": {**BASELINE["repository"], "allow_auto_merge": True}}
    )
    monkeypatch.setattr(AUDIT, "http_fetch", lambda _token: drifted)
    summary_path = tmp_path / "drift.md"
    for policy in ("advisory", "required"):
        with _env.patch(
            {
                EnvKey.SOLDR_SETTINGS_AUDIT_TOKEN: "ghp_secret_drift_token_abc",
                EnvKey.GITHUB_STEP_SUMMARY: str(summary_path),
            },
            remove=(EnvKey.GH_TOKEN,),
        ):
            rc = AUDIT.main(["--repo", REPO, "--coverage-policy", policy])
        out = capsys.readouterr().out
        assert rc == 1
        first_line = out.splitlines()[0]
        assert first_line.startswith("::error title=")
        assert "drift" in first_line
        assert f"{EXPECTED_TOTAL_REQUIRED - 1}/{EXPECTED_TOTAL_REQUIRED}" in first_line
        assert "repository.allow_auto_merge" in first_line
        assert "ghp_secret_drift_token_abc" not in out


def test_settings_audit_workflow_declares_explicit_coverage_policy() -> None:
    doc = yaml.safe_load(WORKFLOW_PATH.read_text(encoding="utf-8"))
    step = next(
        s
        for s in doc["jobs"]["audit"]["steps"]
        if isinstance(s, dict) and "settings_audit.py" in str(s.get("run", ""))
    )
    assert "--coverage-policy" in step["run"]
    assert "COVERAGE_POLICY" in step["env"]
    dispatch_inputs = doc[True]["workflow_dispatch"]["inputs"]
    assert set(dispatch_inputs["coverage_policy"]["options"]) == {
        "advisory",
        "required",
    }


@pytest.mark.parametrize(
    "body",
    [
        b'{"message": "Not Found"}',
        b'{"message": "Branch not found"}',
        b"",
        b"<html>404 Not Found</html>",
    ],
)
@pytest.mark.parametrize(
    "policy",
    [AUDIT.CoveragePolicy.REQUIRED, AUDIT.CoveragePolicy.ADVISORY],
)
def test_http_fetch_404_not_found_or_missing_branch_fails_closed(
    monkeypatch: pytest.MonkeyPatch,
    body: bytes,
    policy: object,
) -> None:
    """RED -> GREEN (#5562): non-'Branch not protected' 404 never verifies branch_protected."""
    opened_streams: list[io.BytesIO] = []

    def fake_urlopen(req: object, timeout: int = 30) -> object:
        del timeout
        fp = io.BytesIO(body)
        opened_streams.append(fp)
        raise urllib.error.HTTPError(
            url=str(getattr(req, "full_url", "")),
            code=404,
            msg="Not Found",
            hdrs={},  # type: ignore[arg-type]
            fp=fp,
        )

    monkeypatch.setattr(AUDIT.urllib.request, "urlopen", fake_urlopen)
    report = AUDIT.evaluate_audit(
        "nonexistent/repo",
        BASELINE_SPEC,
        AUDIT.http_fetch(""),
        policy=policy,
    )
    assert report.verdict is AUDIT.AuditVerdict.ZERO_COVERAGE
    assert report.counts.verified_required == 0
    assert report.exit_code == 1
    branch_check = next(c for c in report.checks if c.control == "branch_protected")
    assert branch_check.outcome is AUDIT.ControlOutcome.MISSING_CONFIG
    assert opened_streams
    assert all(stream.closed for stream in opened_streams)


def test_http_fetch_404_branch_not_protected_verifies_false_and_closes_stream(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """RED -> GREEN (#5562): genuine 'Branch not protected' 404 returns None and closes stream."""
    fp = io.BytesIO(b'{"message": "Branch not protected"}')

    def fake_urlopen(req: object, timeout: int = 30) -> object:
        del timeout
        raise urllib.error.HTTPError(
            url=str(getattr(req, "full_url", "")),
            code=404,
            msg="Not Found",
            hdrs={},  # type: ignore[arg-type]
            fp=fp,
        )

    monkeypatch.setattr(AUDIT.urllib.request, "urlopen", fake_urlopen)
    result = AUDIT.http_fetch("")(f"/repos/{REPO}/branches/main/protection")
    assert result is None
    assert fp.closed


def test_baseline_declares_ci_full_forbidden_label() -> None:
    """RED -> GREEN (#5824): ci/repo-settings.json bans the retired ci-full label."""
    assert "forbidden_labels" in BASELINE
    assert "ci-full" in BASELINE["forbidden_labels"]
    controls = {c.name: c for c in BASELINE_SPEC.controls}
    assert "forbidden_labels.ci-full" in controls
    ctrl = controls["forbidden_labels.ci-full"]
    assert ctrl.section is AUDIT.BaselineSection.FORBIDDEN_LABELS
    assert ctrl.requirement is AUDIT.ControlRequirement.REQUIRED


def test_forbidden_label_absent_passes() -> None:
    report = AUDIT.evaluate_audit(
        REPO,
        BASELINE_SPEC,
        live(),
        policy=AUDIT.CoveragePolicy.REQUIRED,
        credential=AUDIT.CredentialSource.SETTINGS_AUDIT_TOKEN,
    )
    assert report.verdict is AUDIT.AuditVerdict.CLEAN
    assert report.exit_code == 0
    check = next(c for c in report.checks if c.control == "forbidden_labels.ci-full")
    assert check.outcome is AUDIT.ControlOutcome.VERIFIED
    assert check.expected == "absent"
    assert check.actual == "absent"


@pytest.mark.parametrize("live_label_name", ["ci-full", "CI-Full"])
def test_forbidden_label_present_reports_drift_case_insensitively(
    live_label_name: str,
) -> None:
    with_forbidden = live(
        **{
            f"/repos/{REPO}/labels?per_page=100": [
                {"name": "bug"},
                {"name": live_label_name},
            ]
        }
    )
    (finding,) = AUDIT.audit(REPO, BASELINE_SPEC, with_forbidden)
    assert finding.setting == "forbidden_labels.ci-full"
    assert finding.kind is AUDIT.FindingKind.DRIFT
    assert finding.outcome is AUDIT.ControlOutcome.DRIFT
    assert finding.expected == "absent"
    assert "present" in finding.actual

    report = AUDIT.evaluate_audit(
        REPO,
        BASELINE_SPEC,
        with_forbidden,
        policy=AUDIT.CoveragePolicy.REQUIRED,
        credential=AUDIT.CredentialSource.SETTINGS_AUDIT_TOKEN,
    )
    assert report.verdict is AUDIT.AuditVerdict.DRIFT
    assert report.exit_code == 1
    assert any("ci-full" in step for step in report.next_steps)


@pytest.mark.parametrize(
    "bad_value",
    ["ci-full", [123], [""], ["   "]],
)
def test_forbidden_labels_invalid_baseline_config_raises(bad_value: object) -> None:
    bad_baseline = {**BASELINE, "forbidden_labels": bad_value}
    with pytest.raises(AUDIT.BaselineConfigError):
        AUDIT.parse_baseline(bad_baseline)


def test_http_fetch_paginates_labels_link_header(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Paginated /labels responses still detect a forbidden label on page 2."""
    page1_url = f"https://api.github.com/repos/{REPO}/labels?per_page=100"
    page2_url = f"https://api.github.com/repos/{REPO}/labels?per_page=100&page=2"

    class _FakeResponse:
        def __init__(self, body: bytes, headers: dict[str, str]) -> None:
            self._body = body
            self.headers = headers

        def read(self) -> bytes:
            return self._body

        def __enter__(self) -> _FakeResponse:
            return self

        def __exit__(self, *_args: object) -> None:
            return None

    def fake_urlopen(req: object, timeout: int = 30) -> _FakeResponse:
        del timeout
        url = str(getattr(req, "full_url", ""))
        if url == page1_url:
            return _FakeResponse(
                json.dumps([{"name": "bug"}]).encode("utf-8"),
                {"Link": f'<{page2_url}>; rel="next"'},
            )
        if url == page2_url:
            return _FakeResponse(
                json.dumps([{"name": "ci-full"}]).encode("utf-8"),
                {},
            )
        raise AssertionError(f"unexpected URL: {url}")

    monkeypatch.setattr(AUDIT.urllib.request, "urlopen", fake_urlopen)
    labels = AUDIT.http_fetch("")(f"/repos/{REPO}/labels?per_page=100")
    assert labels == [{"name": "bug"}, {"name": "ci-full"}]

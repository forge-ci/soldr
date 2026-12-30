import contextlib
import io
import json
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

from _script_loader import load_script_module

SCRIPT = Path(__file__).with_name("audit_policy.py")
CASES = SCRIPT.parents[2] / "ci" / "audit-policy-cases.json"
policy = load_script_module(SCRIPT, "audit_policy")


class AuditPolicyTests(unittest.TestCase):
    """soldr#3785: advisories block only where the change owns its deps."""

    def run_main(self, event, audit_code, changed, *, github_actions=None):
        event_key = policy.EnvKey.GITHUB_EVENT_NAME
        actions_key = policy.EnvKey.GITHUB_ACTIONS
        values = {}
        remove = []
        if event is not None:
            values[event_key] = event
        else:
            remove.append(event_key)
        if github_actions is not None:
            values[actions_key] = github_actions
        else:
            remove.append(actions_key)
        diffs = []

        def diff(base):
            diffs.append(base)
            return changed

        stderr = io.StringIO()
        with (
            policy._env.patch(values, remove=remove),
            contextlib.redirect_stderr(stderr),
        ):
            code = policy.main(
                ["--base-ref", "origin/main"],
                audit=AsyncMock(return_value=audit_code),
                diff=diff,
            )
        return code, diffs, stderr.getvalue()

    def test_default_audit_client_runs_on_the_main_loop(self):
        with patch.object(
            policy.AsyncSoldrClient, "cargo", new_callable=AsyncMock
        ) as cargo:
            cargo.return_value.returncode = 0
            self.assertEqual(policy.main([]), 0)
            cargo.assert_awaited_once()

    def test_a_clean_audit_always_passes(self):
        self.assertEqual(self.run_main("push", 0, None)[0], 0)
        self.assertEqual(self.run_main("pull_request", 0, None)[0], 0)

    def test_a_finding_blocks_main_and_release_events_without_diffing(self):
        for event in ("push", "workflow_dispatch", "schedule"):
            code, diffs, stderr = self.run_main(event, 1, ["README.md"])
            self.assertEqual(code, 1, event)
            self.assertEqual(diffs, [], event)
            self.assertEqual(stderr, "", event)

    def test_a_finding_blocks_a_pr_that_changes_dependencies(self):
        for path in ("Cargo.lock", "crates/soldr-cli/Cargo.toml"):
            self.assertEqual(self.run_main("pull_request", 1, [path])[0], 1, path)

    def test_a_finding_reports_without_blocking_an_unrelated_pr(self):
        code, diffs, local_stderr = self.run_main(
            "pull_request", 1, ["ci/local_gate.py"], github_actions=None
        )
        self.assertEqual(code, 0)
        self.assertEqual(diffs, ["origin/main"])
        self.assertFalse(local_stderr.startswith("::warning::"), local_stderr)
        self.assertIn(policy.NON_BLOCKING_WARNING_BODY, local_stderr)

        code_ci, _, ci_stderr = self.run_main(
            "pull_request", 1, ["ci/local_gate.py"], github_actions="true"
        )
        self.assertEqual(code_ci, 0)
        self.assertEqual(
            ci_stderr.strip(), f"::warning::{policy.NON_BLOCKING_WARNING_BODY}"
        )

        # A local run (no event) follows the PR rule.
        code_local, _, no_event_stderr = self.run_main(
            None, 1, ["src/lib.rs"], github_actions="false"
        )
        self.assertEqual(code_local, 0)
        self.assertFalse(no_event_stderr.startswith("::warning::"), no_event_stderr)

    def test_shared_policy_cases(self):
        """soldr#5201: the Rust policy runs the same table."""
        cases = json.loads(CASES.read_text(encoding="utf-8"))["cases"]
        self.assertTrue(cases)
        for case in cases:
            with self.subTest(case=case):
                self.assertIs(
                    policy.finding_blocks(case["event"], case["changed"]),
                    case["blocks"],
                )

    def test_an_unknown_diff_fails_closed(self):
        self.assertEqual(self.run_main("pull_request", 1, None)[0], 1)

    def test_manifest_detection_matches_the_file_name_only(self):
        self.assertTrue(policy.is_dependency_manifest("Cargo.lock"))
        self.assertTrue(policy.is_dependency_manifest("a\\b\\Cargo.toml"))
        self.assertFalse(policy.is_dependency_manifest("docs/Cargo.toml.md"))
        self.assertFalse(policy.is_dependency_manifest("rust-toolchain.toml"))


if __name__ == "__main__":
    unittest.main()

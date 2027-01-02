#!/usr/bin/env python3
"""soldr's local gate (zackees/ci.yml#166, GATE-001..004).

Use `soldr lint` for local checks and `./push` for PR attestation.
List this gate's checks with
`uv run --no-project --python 3.13 python ci/local_gate.py --list`.

- Hosted `lint` combines `py-static` and repository guards (GATE-001/007).
- Direct `guards` also checks Step 4 dependency policy before attestation.
  `attest-guards` does the same while the plan runs pinned CI lint separately.
- `rust` covers fmt, CI and dependency policy, Clippy and Dylint.
- `cross` covers Windows MSVC and Apple Darwin from Linux. Clippy always
  runs. Dylint can reuse host proof for platform-independent changes (#3787).
- `wine` runs compatible Windows unit tests inside docker/wine-test.
- `winvm` replays native Windows tests. No VM means exit 75 and no proof.
- `tests` runs workspace tests in an isolated soldr root (GATE-005).
- `python-tests` runs the Python suite. Native macOS and Linux ARM tests
  stay remote.
- `python-package` runs the Python suite and sdist check concurrently
  on one hosted runner. Failure of either check fails the job.

A failed check prints a bounded tail and the path to its full output under
`<git-dir>/local-gate/logs/<run-id>/` (#3564). Any failure exits 1.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
from collections.abc import Awaitable, Callable
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass, replace
from enum import Enum
from pathlib import Path
from typing import assert_never

_ROOT = Path(__file__).resolve().parents[1]
for _p in (_ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncGitRemoteClient,
    RefSpec,
    RemoteName,
    Revision,
)
from crate_graph import (  # noqa: E402  # pylint: disable=wrong-import-position
    resolve_merge_group_base_sha,
    resolve_push_before_sha,
)
from hosted_lint import (  # noqa: E402
    CompileProof,
    GitHubEvent,
    Lane,
    LaneSelector,
    LintPart,
    RustLintScope,
    gate_parser,
    lane_wire,
    parse_cli_args,
    parse_github_event,
    parse_lane_selector,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

__all__ = ["parse_lane_selector"]

ROOT = Path(__file__).resolve().parent.parent


def ci_lint_ref(ci_toml: Path = ROOT / "ci.toml") -> str:
    """Return the forge-ci/ci.yml SHA named by ci.toml's `linter` (soldr#3616).

    ci.toml is the ONE canonical ci-lint pin. Workflow `ref:` lines must stay
    literal YAML, so tests/test_local_gate_wiring.py keeps every copy equal.
    """
    linter = tomllib.loads(ci_toml.read_text(encoding="utf-8")).get("linter", "")
    match = re.fullmatch(r"(?:forge-ci|zackees)/ci\.yml@([0-9a-f]{40})", str(linter))
    if match is None:
        raise SystemExit(
            f"{ci_toml}: linter must be 'forge-ci/ci.yml@<40-hex sha>', got {linter!r}"
        )
    return match.group(1)


# The forge-ci/ci.yml commit whose ci_lint this repository uses.
CI_LINT_REF = ci_lint_ref()


# zackees/ci.yml#198 phase 2: Clippy and Dylint for the non-Linux targets, run
# from this Linux host. No ordinary PR job lints these targets, so the
# attestation adds coverage rather than replacing a remote job (experiment X1
# found three Windows-only clippy warnings on main that way).
CROSS_TARGETS = ("x86_64-pc-windows-msvc", "aarch64-apple-darwin")
# `--lane lint` is exactly the remote Lint job (GATE-001 mirror).
LINT_ALIAS: tuple[Lane, ...] = (Lane.PY_STATIC, Lane.GUARDS)
_SDIST_CHECK = "Verify PyPI sdist packaging"
PY = ("uv", "run", "--no-project", "--python", "3.13")


def python_workers(cpu_count: int | None = None) -> int:
    """Bounded automatic PyZest worker count for `python-tests` (soldr#5634): min(cpu_count, 16)."""
    available = os.process_cpu_count if sys.version_info >= (3, 13) else os.cpu_count
    cores = cpu_count if cpu_count is not None else (available() or 1)
    return max(1, min(cores, 16))


PINNED_GATE_NAME = "Local gate mirrors the remote quick gate (GATE-001/002)"
DEPENDENCY_POLICY_NAME = "Attested dependency policy (deny, audit, machete)"
PY_POLICY_NAME = "Python policy ratchet (PY-002..PY-005)"
PYTHON_LINT_CHECKS = (
    ("Python lint", ("soldr", "lint", "--just-python", "--check")),
    (PY_POLICY_NAME, ("soldr", "lint", "--only", "py-policy")),
    (
        "Python stringly-typed closed-set ratchet",
        (*PY, "python", ".github/scripts/lint_stringly.py"),
    ),
)


@dataclass(frozen=True)
class Check:
    name: str
    argv: tuple[str, ...]
    lane: Lane
    # Diff ratchets compare against the PR base: they run locally and on
    # pull_request events, and are skipped on a push to main (nothing to diff).
    needs_base: bool = False
    launches_soldr: bool = False
    # Run after every parallel check, alone: `soldr ci-test` saturates every
    # core by itself.
    exclusive: bool = False
    # Started first, so the longest checks overlap the short guards instead
    # of trailing them.
    slow: bool = False
    # Oldest version of argv[0] that runs this check correctly, read from
    # `<tool> --version`; an older tool fails fast with an upgrade hint.
    min_version: tuple[int, ...] | None = None
    # zackees/ci.yml#196 (candidate GATE-009): prove the isolated runner saw
    # THIS worktree. A runner bound to another checkout (once, a reused bosn
    # container, zackees/bosn#314) would let the gate attest a tree it never
    # tested. A fresh nonce is written to NONCE_FILE; the runner must echo it
    # back from the tree it tests.
    tree_nonce: bool = False
    # Host-optional (local-gate.toml `optional = true`): exit
    # NOT_APPLICABLE means "cannot run on this host" -- reported, not failed,
    # and a lane made only of such checks exits NOT_APPLICABLE itself so
    # ci-lint records it `n/a` and attests nothing for it.
    optional: bool = False


# EX_TEMPFAIL: ci-lint's "not applicable on this host" for an optional lane.
NOT_APPLICABLE = 75


def _base_ref() -> str:
    base = _env.get(EnvKey.GITHUB_BASE_REF) or "main"
    return f"origin/{base}"


def script(name: str, *extra: str) -> tuple[str, ...]:
    return (*PY, *extra, "python", f".github/scripts/{name}")


def checks(base: str | None = None) -> list[Check]:
    explicit_base = base
    base = base or _base_ref()
    lint = [
        Check(
            "Verify PyPI sdist packaging",
            (*script("build_release_sdist.py", "--with", "maturin"), "check"),
            Lane.GUARDS,
            launches_soldr=True,
        ),
        # Must compare against the MERGE BASE, not the base tip. A branch
        # behind main differs from the tip in files it never touched, so a
        # tip comparison attributes main's own changes to this PR -- caught
        # while testing this step, which flagged a file the PR did not touch.
        #
        # merge-base needs real history, which the default shallow
        # pull_request checkout does not have (the first version of this step
        # skipped itself into uselessness for exactly that reason), hence
        # fetch-depth: 0 on the checkout above.
        Check(
            "Line-ceiling ratchet",
            (*script("loc_ratchet.py"), "--base-ref", base),
            Lane.GUARDS,
            needs_base=True,
        ),
        # soldr#3388 (prevention half of meta soldr#3389) — don't-grow ratchet
        # for swallowed child-process stdio in Python/shell/workflow YAML, plus
        # the check that every `ban_swallowed_child_stdio` allow/expect carries
        # a reason. Same merge-base-ratchet shape as the line-ceiling step
        # above, reusing its `origin/$GITHUB_BASE_REF` fetched by that step.
        Check(
            "Swallowed-stdio ratchet",
            (*script("swallowed_stdio_ratchet.py"), "--base-ref", base),
            Lane.GUARDS,
            needs_base=True,
        ),
        # ENV-002 checks the whole tree even in a shallow checkout.
        Check("Raw env-access ratchet", script("env_access_ratchet.py"), Lane.GUARDS),
        # ATTR-001: `getattr`, `setattr` and patching by name are illegal
        # (soldr#6018). The base stops a count from being raised by hand.
        Check(
            "Dynamic-attribute lint",
            (*script("dynamic_attribute_lint.py"), "--base-ref", base),
            Lane.GUARDS,
            needs_base=True,
        ),
        # NET-001: a raw network call has no retry, type or log (soldr#6007).
        Check("Raw network-call lint", script("network_access_lint.py"), Lane.GUARDS),
        # soldr#2493 — the 1000-line absolute ceiling for production sources.
        # Unlike the 1500-line ratchet above, this is a hard threshold: every
        # production file under crates/*/src must be at or under 1000 lines
        # (whole-tree check; needs no base ref, soldr#5554).
        Check(
            "1000-line production ceiling",
            script("loc_ceiling.py"),
            Lane.GUARDS,
        ),
        # soldr#2753 — the `.proto` files are the documented source of truth for
        # the wire format, but soldr runs no prost-build, so nothing read them
        # and they had drifted: wire.proto referenced a message it never defined
        # (invalid protobuf), and the rust_plan mirror understated its tag space
        # by two fields. Compares (message, field, tag) triples on both sides.
        Check("Protobuf schema drift", script("check_proto_drift.py"), Lane.GUARDS),
        # soldr#2752 Rule A — the manifest half of the `soldr-deps` gateway,
        # landed first because it needs no facade and no source churn. Adding a
        # third-party dependency now means amending a checked-in inventory in
        # the same PR, so the edge shows up in review instead of as one line in
        # a manifest nobody diffs. Fails in both directions, like loc_ratchet:
        # an unlisted dependency, and a listed one that is gone.
        Check(
            "Third-party dependency inventory",
            script("check_dependency_inventory.py"),
            Lane.GUARDS,
        ),
        # soldr#2937 (phase 5 of soldr#2931) — linked test products are never
        # cacheable. Fails when a normal workflow puts one in a cross-run store,
        # or restores a broad target/ snapshot downstream of cook.
        Check(
            "Cache ownership policy",
            script("check_cache_ownership.py", "--with", "pyyaml"),
            Lane.GUARDS,
        ),
        # soldr#3318: ci.yml is the only PR entry point. Structural YAML parsing
        # rejects both PR event kinds outside this file before any Rust work.
        Check(
            "Single pull-request workflow entry point",
            script("check_pr_workflow_triggers.py", "--with", "pyyaml"),
            Lane.GUARDS,
        ),
        # zackees/ci.yml#6: a cache saved in PR context carries `pr-<N>` in its
        # key so the ci-pre janitor can attribute and delete it.
        Check(
            "PR-context cache keys carry pr-<N>",
            script("check_pr_cache_keys.py", "--with", "pyyaml"),
            Lane.GUARDS,
        ),
        # soldr#2360/#2363 — the broker-fronted daemon design deliberately
        # keeps the wire at protocol_v2/client_v2, broken in place; a
        # protocol_v3/client_v3 module would mean two wire majors coexisting,
        # which defeats the minimum-version floor the design relies on to force
        # upgrades. Cheap static grep, no build required.
        Check("No protocol_v3 policy", script("no_protocol_v3.py"), Lane.GUARDS),
        # soldr#1981 — `--release` costs thin-LTO + single-CU codegen, and paying
        # that on a job whose output never ships is pure waste. soldr#1982 removed
        # the offenders; this keeps them gone. Runs before the toolchain setup so
        # a regression fails in seconds rather than after a full build.
        Check(
            "Release-profile policy",
            script("verify_release_profile_policy.py"),
            Lane.GUARDS,
        ),
        # soldr#2442 slice 4 — tree-level raw process-spawn guard: a new raw
        # `.spawn()` site in any production crate fails here by name until it
        # is routed through a sanctioned module or allowlisted with a
        # justification. Complements the soldr-daemon dylint boundary.
        Check("Spawn-path guard", script("spawn_path_guard.py"), Lane.GUARDS),
        # soldr#5521/#5524 — inventory & bidirectional zero-slack ratchet for
        # indirect process launches (Rust + Python), residual raw `git` sites
        # (#5512), and the ToolManifest boundary under core/tools/.
        Check(
            "Indirect-launch & ToolManifest guard",
            script("indirect_launch_ratchet.py"),
            Lane.GUARDS,
        ),
        # Bidirectional zero-slack + version-gated ratchet against cache bypasses (#5675).
        Check(
            "Cache-bypass ratchet (#5675)",
            script("no_cache_ratchet.py"),
            Lane.GUARDS,
        ),
        # soldr#5521/#5719 — fast (<1s) zero-slack YAML & shell command guard
        # (WSH-001..WSH-005): bans python/sh/bash -c, eval, unverified curl/wget,
        # unresolved dynamic executables, and ratchets raw gh/git in workflows.
        Check(
            "Workflow & shell tool guard",
            script("workflow_shell_tool_guard.py"),
            Lane.GUARDS,
        ),
        # soldr#5548 — enforce Python async typed-command boundary on migrated
        # async tool families (no sync public twins, no blocking waits/resolve).
        Check(
            "Async tool boundary guard",
            script("async_tool_boundary_guard.py"),
            Lane.GUARDS,
        ),
        # soldr#4847 -- a toolchain install outside soldr in a workflow,
        # Dockerfile or shell script fails here by name until it goes through
        # soldr or is allowlisted with the reason it cannot.
        Check(
            "Toolchain-install guard",
            script("toolchain_install_guard.py"),
            Lane.GUARDS,
        ),
        Check(
            "Nextest bare-Cargo guard",
            script("check_nextest_bare_cargo.py"),
            Lane.GUARDS,
        ),
        # soldr#2763 -- the v0.9.3 release died on macOS ARM64 because a release
        # script ran under the runner image's own python3, which predated the
        # 3.10 API it used. The interpreter floor was a per-file convention that
        # nothing enforced. A ratchet, like loc_ratchet: the 23 jobs already in
        # that state are baselined, and no new one may join them.
        #
        # Routed through `uv run` because the guard needs PyYAML, and because a
        # guard about pinning interpreters should not be exempt from its own
        # rule. That is also why it sits *after* the uv setup above rather than
        # with the other guards earlier in the job -- placed before it, the step died on
        # `uv: command not found`.
        Check(
            "Workflow Python interpreter pin",
            script("check_workflow_python_pin.py", "--with", "pyyaml"),
            Lane.GUARDS,
        ),
        # soldr#2945 — the lint library declares Dylint's nightly.
        # The guard checks that the declared nightly has drivers
        # published. Soldr fetches a prebuilt driver and refuses to build one
        # (binary-or-exit, #2432/#2484), so re-pinning the lint library to an undriven nightly compiles, tests, lints and
        # merges — then breaks Dylint on every host until someone runs it. This
        # asserts the exact `<version>-<nightly>` driver asset exists for every
        # release-included canonical triple, not just the CI host's. Skipped, not
        # failed, when the catalogue is unreachable — same policy as above.
        Check(
            "Dylint driver published for every shipped triple",
            script("check_dylint_driver_assets.py"),
            Lane.GUARDS,
        ),
        # soldr#3284: Dylint remains authoritative but expensive; this cheap
        # source-level tripwire must run even when the ci-test lane is skipped.
        Check(
            "Enforce platform cfg boundary",
            script("platform_cfg_boundary_ratchet.py"),
            Lane.GUARDS,
            slow=True,
        ),
        # soldr#4776: the env-flag boundary moved here from a Dylint pass so
        # it still covers test, example and bench targets now that Dylint
        # checks only `--lib --bins`.
        Check(
            "Enforce env-flag boundary",
            script("env_flag_boundary.py"),
            Lane.GUARDS,
        ),
        # soldr#4779: the orthogonal ./push Clippy matrix lints only
        # `-p soldr-platform` on four targets; that is sound only while the
        # crate's public API is arch-invariant within each OS family.
        Check(
            "soldr-platform API parity",
            script("platform_api_parity.py"),
            Lane.GUARDS,
        ),
        # Rust compiler validation is centralized in the native host lane.
        # Its single `soldr ci-test` invocation (soldr#2868) leaves this job
        # responsible for non-Rust policy, Python, and JavaScript checks.
        Check(
            "Check npm package metadata",
            ("node", "scripts/test-npm-package.js"),
            Lane.GUARDS,
        ),
        Check(
            "Verify direct CI job timeouts",
            script("verify_ci_job_timeouts.py"),
            Lane.GUARDS,
        ),
        # Three lanes assert the glibc floor of a binary soldr builds, and
        # they arrived in three separate PRs with nothing tying them
        # together. `auto-release.yml` is excluded on purpose — its ceiling
        # also covers crgx / cargo-chef, which soldr fetches prebuilt at
        # 2.39, so it legitimately differs (soldr#2170).
        Check(
            "Verify the per-PR glibc ceilings agree",
            script("check_glibc_ceilings.py"),
            Lane.GUARDS,
        ),
        # A `paths:` filter that matches nothing leaves its workflow silently
        # dark: it never runs, so it can never go red. `crates/soldr-cli/src/
        # cache_lib/**` moved to crates/soldr-cache in #1490 Phase 4, and
        # cook-size-gate kept watching the old location.
        # soldr#3018: a `#` inside a folded `run: >` block is not a comment --
        # YAML folds it onto one line and the shell then drops every argument
        # after it. That silently disabled `--grace-seconds 2700` on the macOS
        # queue watchdog, which ran at its 900s default for as long as nobody
        # noticed, and every failure looked like the flaky lane it was watching.
        Check(
            "Verify no folded run block hides arguments behind a comment",
            script("check_run_block_comments.py"),
            Lane.GUARDS,
        ),
        # soldr#5465: enforce 48h sunset on optional ci/fleet-patch-lease.toml
        # emergency host overrides so patched binaries can never linger past 48h.
        Check(
            "Fleet-patch 48h sunset lease",
            (*PY, "python", "ci/fleet_patch_lease.py"),
            Lane.GUARDS,
        ),
        Check(
            "Verify workflow path filters still match",
            script("verify_workflow_paths.py"),
            Lane.GUARDS,
        ),
        # soldr#5753 (GEN-043): fast stdlib-only typed workflow spec checks
        # (ci.yml, auto-release.yml, cache-budget.yml) plus cross-workflow
        # artifact upload/download pair and reusable-call contract verification.
        Check(
            "CI workflow typed spec & job-ID parity",
            (*script("ci_workflow_spec.py"), "--check"),
            Lane.GUARDS,
        ),
        Check(
            "Auto-release workflow typed spec & job-ID parity",
            (*script("auto_release_workflow_spec.py"), "--check"),
            Lane.GUARDS,
        ),
        Check(
            "Cache-budget workflow typed spec",
            (*script("cache_budget_workflow_spec.py"), "--check"),
            Lane.GUARDS,
        ),
        Check(
            "Workflow artifact pairs & reusable-call contracts",
            (*script("_workflow_spec_dsl.py"), "--check-all"),
            Lane.GUARDS,
        ),
        # soldr#5798 (GEN-043g / EXPR-009): line-preserving YAML + GHA
        # expression AST guard banning raw event payloads/predicates and
        # unverified/unguarded plan accesses in downstream jobs of # ci-plan:
        # workflows (zero baseline).
        Check(
            "Workflow GEN-043g (EXPR-009) downstream raw-event AST guard",
            (*script("gha_workflow_ast.py", "--with", "pyyaml"), "--check-all"),
            Lane.GUARDS,
        ),
        # soldr#5462: constitutional rule-health audit (<1.0s) enforcing tight
        # AGENTS.md budget, OKF knowledge notes, BR-6 zero-debt baseline deletion,
        # and time-boxed policy sunset dates in docs/CONSTITUTION.md.
        Check(
            "Constitutional rule-health audit",
            (*PY, "python", "ci/rule_health_audit.py"),
            Lane.GUARDS,
        ),
        # soldr#5463: workflows run from PR HEAD while security-sensitive jobs
        # check out scripts from base.sha / default_branch; catch unknown or
        # head-only flags before CI fails on unrecognized arguments.
        Check(
            "Verify base.sha workflow script compatibility",
            (*script("check_base_sha_script_compat.py"), "--base-ref", base),
            Lane.GUARDS,
        ),
        Check(
            PINNED_GATE_NAME,
            ("soldr", "lint", "--only", "ci-lint"),
            Lane.GUARDS,
            launches_soldr=True,
        ),
        Check(
            "Single lint entry point (GEN-039)",
            ("soldr", "lint", "--only", "lint-entrypoint", "--base-ref", base),
            Lane.GUARDS,
            launches_soldr=True,
        ),
        *(
            Check(
                name, argv, Lane.PY_STATIC, launches_soldr=argv[:2] == ("soldr", "lint")
            )
            for name, argv in PYTHON_LINT_CHECKS
        ),
        Check(
            "Python tests",
            (
                *PY,
                "--with",
                "pyzest==0.2.3",
                "--with",
                "pyyaml",
                "--with",
                f"git+https://github.com/forge-ci/ci.yml@{CI_LINT_REF}",
                "python",
                "-m",
                "pyzest",
                "tests/",
                ".github/scripts/",
                "-q",
                "-n",
                str(python_workers()),
            ),
            Lane.PYTHON_TESTS,
            slow=True,
        ),
    ]
    # ci-test's lint and dependency-policy stages, command for command
    # (`soldr ci-test --explain-plan`), run by the host's own soldr. Using
    # soldr as a tool on the host is safe; running soldr's *tests* there is
    # not (the `tests` lane, below). Exactly CI's commands, no stricter: a
    # broader `soldr lint deps` (full `cargo deny check`) fails on main for
    # license/advisory policy CI does not enforce, and a gate main cannot
    # pass attests nothing.
    rust = [
        Check(
            "rustfmt",
            ("soldr", "lint", "--just-rust", "--check", "--host-only", "--only", "fmt"),
            Lane.RUST,
        ),
        # soldr#4347 / soldr#5885: CI policy scan + dependency policy run in
        # the `rust` lane (separate `ci-lint` lane retired).
        Check("CI policy scan", ("soldr", "lint", "--ci-only"), Lane.RUST),
        Check(
            "cargo deny (bans)",
            ("soldr", "cargo", "deny", "check", "bans"),
            Lane.RUST,
        ),
        # soldr#3785: a third-party advisory must not turn unrelated PRs red.
        # The wrapper always reports; it blocks off pull requests (main,
        # release candidates, schedules) and on a PR that changes
        # Cargo.lock/Cargo.toml, and fails closed when it cannot diff.
        Check(
            "cargo audit",
            (*script("audit_policy.py"), "--base-ref", base),
            Lane.RUST,
        ),
        Check(
            "cargo machete",
            ("soldr", "cargo", "machete", "--skip", "./_vender/zccache"),
            Lane.RUST,
        ),
        Check(
            "Clippy and Dylint for all declared targets",
            (
                (*PY, "python", "ci/push_rust_lint.py", "--base-ref", explicit_base)
                if explicit_base is not None
                else (*PY, "python", "ci/push_rust_lint.py")
            ),
            Lane.RUST,
            exclusive=True,
        ),
    ]
    cross = [
        Check(
            "cross targets (rust-std)",
            ("soldr", "rustup", "target", "add", *CROSS_TARGETS),
            Lane.CROSS,
        )
    ]
    for target in CROSS_TARGETS:
        cross += [
            Check(
                f"clippy ({target})",
                (
                    "soldr",
                    "lint",
                    "--just-rust",
                    "--check",
                    "--only",
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--target",
                    target,
                ),
                Lane.CROSS,
                exclusive=True,
            ),
            Check(
                f"dylint ({target})",
                (*PY, "python", "ci/cross_dylint.py", target),
                Lane.CROSS,
                exclusive=True,
            ),
        ]
    wine = [
        Check(
            "windows-msvc unit tests (wine, container)",
            (*PY, "python", "ci/wine_lane.py"),
            Lane.WINE,
            exclusive=True,
        )
    ]
    # The owned Windows MSVC target-run partition, replayed natively in a
    # local dockur/windows VM; never on this host (GATE-005).
    winvm = [
        Check(
            "windows-msvc target-run (local Windows VM)",
            (*PY, "python", "ci/winvm_lane.py"),
            Lane.WINVM,
            exclusive=True,
            optional=True,
        )
    ]
    # zackees/ci.yml#168 (GATE-005), soldr#3516: soldr's test suite starts
    # soldr brokers and daemons. The nextest run-wrapper gives every test a
    # private HOME / SOLDR_CACHE_DIR / XDG root, so no test can reach the
    # caller's ~/.soldr (crates/soldr-nextest-wrapper/src/isolate.rs). No bosn
    # (owner directive 2026-10-16): ci/workspace_test.py --host runs the suite
    # on this host, with its own daemon handoff (cache shutdown, broker
    # remove, source daemon start) in a private root under
    # ~/.cache/soldr-local-gate/<worktree hash>, and refuses (exit 2) when
    # that root would be the caller's home.
    tests = [
        Check(
            "soldr tests (isolated, host private root)",
            (
                "uv",
                "run",
                "--no-project",
                "--python",
                "3.13",
                "python",
                "ci/workspace_test.py",
                "--host",
            ),
            Lane.TESTS,
            exclusive=True,
            tree_nonce=True,
        )
    ]
    return lint + rust + cross + wine + winvm + tests


@dataclass(frozen=True)
class Result:
    check: Check
    code: int
    seconds: float
    output: str


@dataclass(frozen=True)
class Captured:
    returncode: int
    output: str


def run_captured(argv: list[str], *, scrub_soldr_reentrancy: bool = False) -> Captured:
    """Run `argv` from the repository root with stdout and stderr captured
    through one temporary file, never a pipe (zackees/ci.yml PY-003): a full
    pipe blocks the child, and a soldr daemon or broker that inherits a pipe
    keeps the caller waiting for an EOF that never comes. This returns when
    the direct child exits, whatever it left running."""
    with tempfile.TemporaryFile() as out:
        proc = subprocess.run(
            argv,
            cwd=ROOT,
            env=_env.child_env(
                remove=(EnvKey.IN_SOLDR_PID, EnvKey.IN_SOLDR_ROLE)
                if scrub_soldr_reentrancy
                else ()
            ),
            stdin=subprocess.DEVNULL,
            stdout=out,
            stderr=subprocess.STDOUT,
            check=False,
        )
        out.seek(0)
        return Captured(proc.returncode, out.read().decode("utf-8", errors="replace"))


# The console excerpt on failure: long enough to diagnose a small check from
# the lane log alone, bounded so one runaway child cannot flood it. The
# complete output goes to a durable file instead (soldr#3564). When saving the
# full log fails, keep a bounded head excerpt (first actionable diagnostic)
# plus the tail inline and never direct users to a missing log path (soldr#5453).
@dataclass(frozen=True)
class LogExcerptLimits:
    tail_chars: int = 20000
    head_chars: int = 4000
    actionable_chars: int = 2000


LOG_EXCERPT = LogExcerptLimits()


_ACTIONABLE_DIAGNOSTIC_RE = re.compile(
    r"(?i)(?:^|\b)(?:error(?:\[[^\]]+\])?:|fail(?:ed)?:|traceback\b|"
    r"assertionerror\b|exception:|fatal:|panic(?:ked)?\b|violation\b)"
)
_ATTESTATION_REDACTED_RE = re.compile(
    r"(?is)"
    r"-----BEGIN [^-]+-----.*?-----END [^-]+-----"
    r"|Ci-(?:Remote-)?Attestation:\s*[^\r\n]*"
    r"|\{[^}\r\n]*(?:signature|stamp|evidence|attestations|parents|tree)[^}\r\n]*\}?"
    r"|\b(?:gh[pousr]_[A-Za-z0-9_]{10,}|github_pat_[A-Za-z0-9_]{10,})\b"
    r"|\bauthorization\s*[:=]\s*(?:(?:Bearer|Basic|Token)\s+)?['\"]?[^\s,'\";}]{4,}['\"]?"
    r"|\bBearer\s+[A-Za-z0-9._~+/=-]{8,}"
    r"|\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b"
    r"|\b(?:signature|sig|stamp|evidence|token|secret|password|"
    r"private_key|api_key|access_key|id_token)\s*[:=]\s*['\"]?[^\s,'\";}]{4,}['\"]?"
    r"|\b[0-9a-fA-F]{32,}\b"
)
_HOSTED_ATTESTATION_REASON_REL = (
    Path("soldr-hosted-lint") / "owner-attestation-reason.txt"
)
_HOSTED_FALLBACK_DESC = (
    "hosted soldr lint (ci.yml:lint -> ci/local_gate.py --lane lint)"
)
_REGENERATE_PROOF_CMD = "./push --prove-only (or ./push)"


class LogPersistStatus(Enum):
    """Whether a failed check's complete output was saved to disk."""

    SAVED = "saved"
    UNAVAILABLE = "unavailable"


@dataclass(frozen=True)
class PreparedLogDir:
    path: Path | None
    error: str | None = None


@dataclass(frozen=True)
class PersistedLog:
    status: LogPersistStatus
    path: Path | None
    error: str | None = None


@dataclass(frozen=True)
class HostedAttestationNotice:
    revision: str
    detail: str
    fallback: str
    regenerate_cmd: str


async def _git_dir_async(root: Path = ROOT) -> Path | None:
    """The repository's real git directory, resolved by git itself.

    `ROOT / ".git"` is a directory only in a primary checkout: in a linked
    worktree it is a file pointing elsewhere, so path arithmetic cannot find
    the right place to keep gate state. None when git cannot answer or names
    no existing directory -- not a repository, or git is absent.
    """
    return await AsyncGitClient(root).git_dir()


async def _head_sha_async() -> str:
    try:
        return await AsyncGitClient(ROOT).rev_parse(Revision("HEAD"))
    except AsyncGitError:
        return ""


async def _prepare_log_dir_detail_async(deps: LocalGateDeps) -> PreparedLogDir:
    run_id = f"{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}-{secrets.token_hex(3)}"
    reason = "no git directory resolved"
    git_dir = await deps.git_dir(deps.root)
    if git_dir is not None:
        try:
            run_dir = git_dir / "local-gate" / "logs" / run_id
            run_dir.mkdir(parents=True, exist_ok=True)
            return PreparedLogDir(path=run_dir)
        except OSError as exc:
            reason = f"cannot write under {git_dir}/local-gate/logs ({exc})"
    try:
        fallback = Path(deps.make_temp_dir("soldr-local-gate-logs-"))
    except OSError as exc:
        err = f"{reason}; no temp dir either ({exc})"
        print(
            f"local gate: warning: {err}; failed-check output will not be persisted",
            file=sys.stderr,
        )
        return PreparedLogDir(path=None, error=err)
    print(
        f"local gate: warning: {reason}; failed-check logs go to {fallback}",
        file=sys.stderr,
    )
    return PreparedLogDir(path=fallback)


def _prepare_log_dir_detail(deps: LocalGateDeps) -> PreparedLogDir:
    return asyncio.run(_prepare_log_dir_detail_async(deps))


def prepare_log_dir(deps: LocalGateDeps | None = None) -> Path | None:
    """This run's directory for complete failed-check logs (soldr#3564).

    The preferred location is `<git-dir>/local-gate/logs/<run-id>/`: durable,
    local-only (under the git dir, so it is never committed and never
    published), correct for worktrees, and unique per run so two gate
    invocations -- or two worktrees -- cannot overwrite each other's evidence.
    When no log location exists at all (no git directory, or nothing
    writable), degrade to a warning and None: losing the log is the bug being
    fixed here, so the gate reports where it cannot write one rather than
    crashing over its own diagnostics.
    """
    return _prepare_log_dir_detail(deps or LocalGateDeps()).path


def _persist_failed_log_detail(
    prepared: PreparedLogDir, result: Result, deps: LocalGateDeps
) -> PersistedLog:
    if prepared.path is None:
        return PersistedLog(
            status=LogPersistStatus.UNAVAILABLE,
            path=None,
            error=prepared.error or "no writable log directory",
        )
    log_dir = prepared.path
    slug = re.sub(r"[^A-Za-z0-9._-]+", "_", result.check.name).strip("._-") or "check"
    path = log_dir / f"{slug}.log"
    counter = 2
    while path.exists():  # two check names can sanitize to the same slug
        path = log_dir / f"{slug}-{counter}.log"
        counter += 1
    header = (
        f"# local gate failed check: {result.check.name}\n"
        f"# lane: {lane_wire(result.check.lane)}  exit: {result.code}"
        f"  seconds: {result.seconds:.1f}\n"
        f"# command: {' '.join(result.check.argv)}\n"
        f"# complete output follows ({len(result.output)} chars)\n"
    )
    try:
        log_dir.mkdir(parents=True, exist_ok=True)
        deps.write_text(path, header + result.output)
    except OSError as exc:
        err = f"cannot persist {path} ({exc})"
        print(f"local gate: warning: {err}", file=sys.stderr)
        return PersistedLog(status=LogPersistStatus.UNAVAILABLE, path=None, error=err)
    return PersistedLog(status=LogPersistStatus.SAVED, path=path)


def persist_failed_log(log_dir: Path, result: Result) -> Path | None:
    """Write the check's COMPLETE output to `log_dir` and return the path.

    The console prints only a bounded tail of the same text; this file is the
    whole capture with a provenance header, so a failure diagnosable only
    from its first pages (a lost assertion above 20 KB of test output) stays
    diagnosable. None when the write fails -- a missing log is warned about,
    never allowed to change the gate's exit code.
    """
    deps = LocalGateDeps()
    return _persist_failed_log_detail(PreparedLogDir(path=log_dir), result, deps).path


def _first_actionable_excerpt(
    middle: str, *, max_chars: int = LOG_EXCERPT.actionable_chars
) -> str | None:
    lines = middle.splitlines()
    for idx, line in enumerate(lines):
        if _ACTIONABLE_DIAGNOSTIC_RE.search(line):
            joined = "\n".join(lines[idx:]).strip()
            if not joined:
                return None
            if len(joined) > max_chars:
                return (
                    joined[:max_chars].rstrip() + "\n... (diagnostic excerpt truncated)"
                )
            return joined
    return None


def format_failure_lines(result: Result, persisted: PersistedLog) -> tuple[str, ...]:
    """Build bounded, truthful console lines for one failed check (soldr#5453)."""
    command = " ".join(result.check.argv)
    lines: list[str] = [
        f"\n===== FAIL: {result.check.name} (exit {result.code}) =====",
        f"$ {command}",
    ]
    body = result.output.rstrip()
    if persisted.status is LogPersistStatus.SAVED and persisted.path is not None:
        lines.append(f"full log: {persisted.path}")
        if len(body) > LOG_EXCERPT.tail_chars:
            lines.append(
                f"(console tail: last {LOG_EXCERPT.tail_chars} of {len(body)} chars;"
                " the complete output is in the full log above)"
            )
        lines.append(body[-LOG_EXCERPT.tail_chars :])
        return tuple(lines)

    write_error = persisted.error or "log directory unavailable"
    lines.append(f"full log: unavailable ({write_error})")
    if len(body) <= LOG_EXCERPT.tail_chars:
        lines.append(body)
        return tuple(lines)
    if len(body) <= LOG_EXCERPT.head_chars + LOG_EXCERPT.tail_chars:
        lines.append(
            f"(full log unavailable: {write_error}; showing all {len(body)} chars inline)"
        )
        lines.append(body)
        return tuple(lines)

    head = body[: LOG_EXCERPT.head_chars]
    middle = body[LOG_EXCERPT.head_chars : len(body) - LOG_EXCERPT.tail_chars]
    tail = body[-LOG_EXCERPT.tail_chars :]
    lines.append(
        f"(full log unavailable: {write_error}; showing first {len(head)} chars"
        f" and last {LOG_EXCERPT.tail_chars} of {len(body)} chars; re-run `$ {command}`"
        " to capture complete output)"
    )
    lines.append(head)
    actionable = _first_actionable_excerpt(middle)
    if actionable is not None:
        lines.append("... (first actionable diagnostic from omitted middle) ...")
        lines.append(actionable)
    lines.append(
        f"... ({len(middle)} chars omitted; full log could not be saved: {write_error}) ..."
    )
    lines.append(tail)
    return tuple(lines)


async def _print_failures_async(failed: list[Result], deps: LocalGateDeps) -> None:
    """Report every failed check: its exact durable log path when saved, or a
    bounded head + tail excerpt with the write error when saving fails (soldr#3564, #5453)."""
    prepared = PreparedLogDir(path=None)
    if failed:
        prepared = await _prepare_log_dir_detail_async(deps)
    for result in failed:
        persisted = _persist_failed_log_detail(prepared, result, deps)
        for line in format_failure_lines(result, persisted):
            print(line)


def tool_version(tool: str) -> tuple[int, ...] | None:
    proc = run_captured([tool, "--version"])
    match = re.search(r"(\d+)\.(\d+)\.(\d+)", proc.output)
    return tuple(int(part) for part in match.groups()) if match else None


NONCE_FILE = ".gate-nonce"
NONCE_MARKER = "gate-nonce: "


def _nonce_verdict(expected: str, seen: list[str], exit_code: int) -> str:
    """zackees/ci.yml#414: blame another worktree only on a DIFFERENT echoed
    nonce. No echo at all means the runner never reached the task (failed
    setup, reaped Docker output -- the 2026-10-22 soldr case) or completed
    without echoing; either way the destructive "stop the other session's
    container" advice would be wrong for a failure a rerun fixes, so surface
    the exit code and suggest one instead."""

    if seen:
        return (
            "the isolated runner proved a DIFFERENT worktree "
            f"(expected {NONCE_MARKER}{expected}, saw {seen[-1]}) -- it ran another checkout's tree, "
            "zackees/ci.yml#196. The tests lane runs ci/workspace_test.py --host from the gate's own "
            "cwd: check that the lane's runner was not redirected to another checkout, then rerun."
        )
    if exit_code:
        return (
            f"the isolated runner never echoed a nonce (expected {NONCE_MARKER}{expected}) and its run "
            f"failed with exit {exit_code}: the runner errored before the task reached the nonce echo "
            "(its error is above). Rerun; this is not evidence of another worktree's container "
            "(zackees/ci.yml#414)."
        )
    return (
        f"the isolated runner exited 0 without echoing a nonce (expected {NONCE_MARKER}{expected}): "
        "the task never reached the nonce echo -- check the entry script's gate-nonce print "
        "(zackees/ci.yml#414). Not another worktree's container."
    )


# Loaded in every test process, and never by the gate itself.
TEST_RUNNER_MODULE = "pytest"


def _refuse_real_gate_in_tests(deps: LocalGateDeps) -> None:
    """Stop a test from launching the real checks.

    The real checks include the whole Python suite, so a test that reaches them
    starts itself again without end. That took a 128-thread host down on
    2027-01-01, after two tests stopped replacing the check list.
    """
    if deps.checks_for is checks and TEST_RUNNER_MODULE in sys.modules:
        raise RuntimeError(
            "a test tried to run the real local gate; "
            "pass deps=LocalGateDeps(checks_for=...) with fake checks"
        )


def _run(check: Check, deps: LocalGateDeps) -> Result:
    _refuse_real_gate_in_tests(deps)
    if not check.tree_nonce:
        return _run_plain(check)
    nonce = secrets.token_hex(16)
    path = deps.root / NONCE_FILE
    deps.write_text(path, nonce + "\n")
    try:
        result = _run_plain(check)
    finally:
        path.unlink(missing_ok=True)
    if f"{NONCE_MARKER}{nonce}" in result.output:
        return result
    seen = [ln for ln in result.output.splitlines() if ln.startswith(NONCE_MARKER)]
    return Result(
        check,
        result.code or 1,
        result.seconds,
        result.output + f"\nlocal gate: {_nonce_verdict(nonce, seen, result.code)}",
    )


def _write_text(path: Path, text: str) -> None:
    path.write_text(text, encoding="utf-8")


@dataclass(frozen=True)
class LocalGateDeps:
    root: Path = ROOT
    checks_for: Callable[[str | None], list[Check]] = checks
    git_dir: Callable[[Path], Awaitable[Path | None]] = _git_dir_async
    make_temp_dir: Callable[[str], str] = lambda prefix: tempfile.mkdtemp(prefix=prefix)
    write_text: Callable[[Path, str], None] = _write_text
    run_check: Callable[[Check, LocalGateDeps], Result] = _run


def _run_plain(check: Check) -> Result:
    start = time.monotonic()
    tool = shutil.which(check.argv[0])
    if tool is None:
        return Result(check, 127, 0.0, f"{check.argv[0]}: not found on PATH")
    if check.min_version is not None:
        found = tool_version(tool)
        if found is None or found < check.min_version:
            want = ".".join(map(str, check.min_version))
            return Result(
                check,
                1,
                0.0,
                f"{check.argv[0]} {found or 'unknown'} is older than {want}; "
                f"upgrade it: uv tool upgrade {check.argv[0]}",
            )
    proc = run_captured(
        list(check.argv),
        scrub_soldr_reentrancy=(
            check.lane is Lane.PYTHON_TESTS
            or check.launches_soldr
            or check.name == DEPENDENCY_POLICY_NAME
        ),
    )
    return Result(check, proc.returncode, time.monotonic() - start, proc.output)


def _not_applicable(result: Result) -> bool:
    return result.check.optional and result.code == NOT_APPLICABLE


async def _fetch_base_async(deps: LocalGateDeps) -> None:
    """The diff ratchets need the base branch; fetch it, never fatally. Its
    output is captured to a file and forwarded only on failure, not
    swallowed (soldr#3389) and not piped (zackees/ci.yml PY-003)."""
    ref = _base_ref().removeprefix("origin/")
    try:
        proc = await AsyncGitRemoteClient(deps.root).fetch_ref(
            RemoteName("origin"), RefSpec(ref)
        )
    except (AsyncGitError, ValueError) as exc:
        print(f"note: git fetch origin {ref} failed: {exc}", file=sys.stderr)
        return
    if proc.returncode != 0:
        print(
            f"note: git fetch origin {ref} failed (exit {proc.returncode}):",
            file=sys.stderr,
        )
        detail = (proc.stderr or proc.stdout).rstrip()
        if detail:
            print(detail, file=sys.stderr)


async def report_results_async(
    results: list[Result],
    lane: Lane | LaneSelector,
    start: float,
    hosted_attestation: bool,
    deps: LocalGateDeps | None = None,
) -> int:
    skipped = [r for r in results if _not_applicable(r)]
    failed = [r for r in results if r.code != 0 and not _not_applicable(r)]
    await _print_failures_async(failed, deps or LocalGateDeps())
    total = time.monotonic() - start
    failed_part = (
        f", failed: {', '.join(r.check.name for r in failed)}" if failed else ""
    )
    print(
        f"\nlocal gate ({lane_wire(lane)}): {len(results) - len(failed) - len(skipped)}/{len(results)} passed"
        f"{f', {len(skipped)} not applicable here' if skipped else ''}{failed_part} in {total:.0f}s"
    )
    if failed or (hosted_attestation and skipped):
        return 1
    if hosted_attestation:
        with Path(_env.require(EnvKey.GITHUB_STEP_SUMMARY)).open(
            "a", encoding="utf-8"
        ) as summary:
            summary.write("All required checks in this step passed.\n")
    return NOT_APPLICABLE if results and len(skipped) == len(results) else 0


async def lint_base_async(
    base_ref: str | None,
    *,
    signed_main: bool,
    event: GitHubEvent = GitHubEvent.NONE,
    deps: LocalGateDeps | None = None,
) -> str | None:
    if base_ref is not None:
        return base_ref
    root = (deps or LocalGateDeps()).root
    if signed_main:
        if env_base := _env.get(EnvKey.BASE_SHA, "").strip():
            return env_base
        if before := await resolve_push_before_sha(root):
            return before
        try:
            return await AsyncGitClient(root).rev_parse(Revision("HEAD^"))
        except AsyncGitError as exc:
            raise ValueError(exc.detail) from exc
    if event is GitHubEvent.MERGE_GROUP:
        # soldr#5554: never drop diff ratchets on merge_group; compare against
        # the merge-queue base SHA (or HEAD^ fallback) before landing on main.
        if merge_base := resolve_merge_group_base_sha():
            return merge_base
        try:
            return await AsyncGitClient(root).rev_parse(Revision("HEAD^"))
        except AsyncGitError:
            return "HEAD~1"
    return None


def lint_base(
    base_ref: str | None,
    *,
    signed_main: bool,
    event: GitHubEvent = GitHubEvent.NONE,
) -> str | None:
    return asyncio.run(lint_base_async(base_ref, signed_main=signed_main, event=event))


_EXCLUSIVE_SUMMARY_PREFIXES = ("push_rust_lint:", "cross dylint:", "rust lint:")


def _print_exclusive_pass_summary(output: str) -> None:
    for raw in output.splitlines():
        line = raw.strip()
        if not line:
            continue
        if line.startswith(_EXCLUSIVE_SUMMARY_PREFIXES) or (
            line.startswith(("clippy ", "dylint ")) and ": exit " in line
        ):
            print(f"  {line}", flush=True)


def _run_exclusive_checks(
    exclusive: list[Check], results: list[Result], deps: LocalGateDeps
) -> None:
    if not exclusive:
        return
    if any(r.code != 0 and not _not_applicable(r) for r in results):
        names = ", ".join(c.name for c in exclusive)
        print(
            f"skip {len(exclusive)} exclusive check(s) after parallel failure: {names}",
            flush=True,
        )
        return
    for check in exclusive:
        result = deps.run_check(check, deps)
        results.append(result)
        status = (
            "n/a "
            if _not_applicable(result)
            else "ok  "
            if result.code == 0
            else "FAIL"
        )
        print(f"{status} {result.seconds:6.1f}s  {check.name}", flush=True)
        if result.code == 0:
            _print_exclusive_pass_summary(result.output)
        if _not_applicable(result):
            print(
                f"      {result.output.strip().splitlines()[-1] if result.output.strip() else ''}"
            )


def _prune_sandboxes() -> int:
    """Prune idle/old local-gate sandboxes under ~/.cache/soldr-local-gate (soldr#4074)."""
    ci_dir = str(Path(__file__).resolve().parent)
    if ci_dir not in sys.path:
        sys.path.insert(0, ci_dir)
    from local_gate_gc import (
        default_cache_root,
        format_prune_summary,
        policy_from_env,
        prune_local_gate_cache,
    )

    summary = prune_local_gate_cache(
        default_cache_root(_env.snapshot()),
        policy=policy_from_env(_env.snapshot()),
    )
    if line := format_prune_summary(summary, always=True):
        print(line, flush=True)
    return 0


def _select_lane_checks(
    available: list[Check],
    selector: Lane | LaneSelector,
    *,
    include_rust: bool,
) -> list[Check]:
    match selector:
        case LaneSelector.ALL:
            # soldr#4775: `--lane rust` (`ci/push_rust_lint.py`) already lints every
            # declared canonical target including windows-msvc and darwin, so `--lane
            # all` skips the redundant serial `cross` lane (still selectable via
            # `--lane cross`).
            return [c for c in available if c.lane is not Lane.CROSS]
        case Lane.GUARDS | LaneSelector.ATTEST_GUARDS:
            # Legacy push clients request guards directly. New attest-plans
            # already require pinned CI evidence and must not repeat that scan.
            guards = [
                c
                for c in available
                if c.lane is Lane.GUARDS
                and (selector is Lane.GUARDS or c.name != PINNED_GATE_NAME)
            ]
            # Match the exact hosted Step 4 before a PR can skip it (#5887).
            # Hosted lint uses the LINT alias and runs Step 4 in its build job.
            guards.append(
                Check(
                    DEPENDENCY_POLICY_NAME,
                    ("soldr", "ci-test", "--stage", "policy"),
                    Lane.GUARDS,
                )
            )
            return guards
        case LaneSelector.PY_POLICY:
            return [c for c in available if c.name == PY_POLICY_NAME]
        case LaneSelector.PYTHON_PACKAGE:
            # Hosted fallback only. Leave the attested PyZest and packaging
            # checks in their original lanes and reuse their exact commands.
            suites = [c for c in available if c.lane is Lane.PYTHON_TESTS]
            packaging = [c for c in available if c.name == _SDIST_CHECK]
            if not suites or len(packaging) != 1:
                raise ValueError("Python fallback requires PyZest and one sdist check")
            return [*suites, *packaging]
        case LaneSelector.LINT:
            wanted: tuple[Lane, ...] = (
                (*LINT_ALIAS, Lane.RUST) if include_rust else LINT_ALIAS
            )
            # Packaging is attested in GUARDS. CI owns its fallback in the Python
            # job, which installs Soldr even when the Lint runner has no Rust tools.
            return [c for c in available if c.lane in wanted and c.name != _SDIST_CHECK]
        case Lane():
            return [c for c in available if c.lane is selector]
        case _:
            assert_never(selector)


def sanitize_hosted_attestation_detail(raw: str, *, max_chars: int = 320) -> str:
    """Remove raw receipts, signatures, and secrets from hosted fallback details."""
    cleaned = _ATTESTATION_REDACTED_RE.sub("[redacted]", raw)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) > max_chars:
        return collapsed[:max_chars].rstrip() + "..."
    return collapsed


def _read_hosted_attestation_reason() -> str:
    runner_temp = _env.get(EnvKey.RUNNER_TEMP, "").strip()
    if not runner_temp:
        return ""
    reason_file = Path(runner_temp) / _HOSTED_ATTESTATION_REASON_REL
    try:
        if reason_file.is_file():
            return sanitize_hosted_attestation_detail(
                reason_file.read_text(encoding="utf-8")
            )
    except OSError:
        return ""
    return ""


async def build_hosted_attestation_notice_async(
    *, revision: str | None = None, detail: str | None = None
) -> HostedAttestationNotice:
    rev = (
        revision.strip()
        if revision is not None
        else (
            _env.get(EnvKey.GITHUB_SHA, "").strip()
            or await _head_sha_async()
            or "unknown"
        )
    )
    raw_detail = detail if detail is not None else _read_hosted_attestation_reason()
    sanitized = sanitize_hosted_attestation_detail(raw_detail) if raw_detail else ""
    effective_detail = (
        sanitized or "owner lint receipts missing or rejected for this commit"
    )
    return HostedAttestationNotice(
        revision=rev,
        detail=effective_detail,
        fallback=_HOSTED_FALLBACK_DESC,
        regenerate_cmd=_REGENERATE_PROOF_CMD,
    )


def build_hosted_attestation_notice(
    *, revision: str | None = None, detail: str | None = None
) -> HostedAttestationNotice:
    return asyncio.run(
        build_hosted_attestation_notice_async(revision=revision, detail=detail)
    )


def format_hosted_attestation_warning(notice: HostedAttestationNotice) -> str:
    short_rev = notice.revision[:12] if notice.revision else "unknown"
    return (
        f"UNATTESTED: running hosted soldr lint — rev {short_rev}; "
        f"{notice.detail}; fallback: {notice.fallback}; "
        f"regenerate: {notice.regenerate_cmd}"
    )


def format_hosted_attestation_summary(notice: HostedAttestationNotice) -> str:
    short_rev = notice.revision[:12] if notice.revision else "unknown"
    return (
        "### UNATTESTED: running hosted soldr lint\n\n"
        f"- **Revision:** `{notice.revision}`\n"
        f"- **Rejected receipts / reason:** {notice.detail}\n"
        f"- **Selected fallback:** {notice.fallback}\n"
        f"- **How to regenerate the exact proof:** run `{notice.regenerate_cmd}`"
        f" on `{short_rev}` to attest and stamp the required lint gates locally.\n\n"
    )


def _split_lint(
    selected: list[Check],
    lane_selector: Lane | LaneSelector,
    part: LintPart,
) -> list[Check]:
    if part is not LintPart.BOTH:
        if lane_selector is not LaneSelector.LINT:
            raise ValueError("suite filters require --lane lint")
        selected = [c for c in selected if part.includes(rust=c.lane is Lane.RUST)]
    return selected


def _step_summary(part: LintPart, results: list[Result], start: float) -> None:
    if part is not LintPart.BOTH and _env.get(EnvKey.GITHUB_STEP_SUMMARY):
        with Path(_env.require(EnvKey.GITHUB_STEP_SUMMARY)).open(
            "a", encoding="utf-8"
        ) as out:
            out.write(
                f"### {lane_wire(part).title()} lint ({time.monotonic() - start:.1f}s)\n\n"
            )
            for result in sorted(results, key=lambda r: r.check.name):
                out.write(
                    f"- {result.check.name} · {result.seconds:.1f}s · exit {result.code}\n"
                )


async def main_async(
    argv: list[str] | None = None,
    *,
    base_ref: str | None = None,
    deps: LocalGateDeps | None = None,
) -> int:
    deps = deps or LocalGateDeps()
    args = parse_cli_args(gate_parser(__doc__), argv)
    if args.prune:
        return _prune_sandboxes()

    lane_selector = args.lane
    event = parse_github_event(_env.get(EnvKey.GITHUB_EVENT_NAME, ""))
    hosted_attestation = lane_selector is LaneSelector.LINT and _env.flag(
        EnvKey.SOLDR_HOSTED_LINT_ATTESTATION
    )
    signed_main = lane_selector is LaneSelector.LINT and _env.flag(
        EnvKey.SOLDR_SIGNED_MAIN_LINT
    )
    arg_base_ref = args.base_ref
    effective_base_ref = base_ref if base_ref is not None else arg_base_ref
    base_ref = await lint_base_async(
        effective_base_ref, signed_main=signed_main, event=event, deps=deps
    )
    available = deps.checks_for(base_ref if base_ref else None)
    rust_lint_scope = args.rust_lint_scope
    # CI passes the planned scope explicitly. Every unproven Rust change
    # must run the full target matrix even without a writer attestation.
    # During rollout the reviewed base may still allocate a Python-only
    # lint runner and delegate compile checks to the host validation job.
    hosted_compile_proof = (
        lane_selector is LaneSelector.LINT
        and args.compile_proof is CompileProof.REQUIRED
        and rust_lint_scope is not RustLintScope.UNSET
    )
    if hosted_compile_proof:
        available = [
            replace(
                c,
                argv=(
                    "soldr",
                    "lint",
                    "--just-rust",
                    "--check",
                    "--host-only"
                    if event is GitHubEvent.MERGE_GROUP
                    else "--cross-dylint",
                    "--only",
                    "clippy",
                    "--only",
                    "dylint",
                ),
            )
            if "ci/push_rust_lint.py" in c.argv
            else c
            for c in available
        ]
    elif rust_lint_scope is not RustLintScope.UNSET:
        available = [
            replace(c, argv=(*c.argv, "--rust-lint-scope", rust_lint_scope.to_wire()))
            if "ci/push_rust_lint.py" in c.argv
            else c
            for c in available
        ]
    selected = _select_lane_checks(
        available,
        lane_selector,
        include_rust=(hosted_attestation or signed_main or hosted_compile_proof),
    )
    part = args.lint_part
    selected = _split_lint(selected, lane_selector, part)
    if base_ref is None and event not in (
        GitHubEvent.NONE,
        GitHubEvent.PULL_REQUEST,
        GitHubEvent.MERGE_GROUP,
    ):
        selected = [c for c in selected if not c.needs_base]
    if args.list:
        for check in selected:
            print(f"[{lane_wire(check.lane)}] {check.name}: {' '.join(check.argv)}")
        return 0
    if hosted_attestation and part is not LintPart.RUST:
        notice = await build_hosted_attestation_notice_async()
        print(f"::warning::{format_hosted_attestation_warning(notice)}", flush=True)
        with Path(_env.require(EnvKey.GITHUB_STEP_SUMMARY)).open(
            "a", encoding="utf-8"
        ) as summary:
            summary.write(format_hosted_attestation_summary(notice))
    if base_ref is None and any(c.needs_base for c in selected):
        await _fetch_base_async(deps)

    start = time.monotonic()
    parallel = sorted(
        (c for c in selected if not c.exclusive), key=lambda c: not c.slow
    )
    jobs = args.jobs
    results: list[Result] = []
    with ThreadPoolExecutor(max_workers=max(1, jobs)) as pool:
        futures = [pool.submit(deps.run_check, c, deps) for c in parallel]
        for future in as_completed(futures):
            result = future.result()
            results.append(result)
            print(
                f"{'ok  ' if result.code == 0 else 'FAIL'} {result.seconds:6.1f}s  {result.check.name}",
                flush=True,
            )
    _run_exclusive_checks([c for c in selected if c.exclusive], results, deps)

    _step_summary(part, results, start)
    return await report_results_async(
        results, lane_selector, start, hosted_attestation or signed_main, deps
    )


def main(
    argv: list[str] | None = None,
    *,
    base_ref: str | None = None,
    deps: LocalGateDeps | None = None,
) -> int:
    return asyncio.run(main_async(argv, base_ref=base_ref, deps=deps))


if __name__ == "__main__":
    sys.exit(main())

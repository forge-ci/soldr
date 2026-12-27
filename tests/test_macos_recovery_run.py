"""Unit coverage for ci/macos_recovery_run.py (soldr#3076/#3078).

The `macos-recovery-replay.yml` workflow (nightly, on dispatch, and on PRs
labelled `macos-replay` -- soldr#3116; via `_ci-target-run.yml`)
executes this script's guest script inside a zackees/docker-mac-x64
Recovery guest and verifies the collected results with it. The guest never
runs under test here -- these pin the script's text, the collected-result
parsing, and the post-collection ownership/coverage verification, which are
the pure/subprocess-only surfaces this module exposes.
"""

import json
import os
import subprocess
import sys
from pathlib import Path

import pytest
from conftest import (
    assert_recovery_verify_collected_contract,
    load_script_module,
    write_collected_recovery_summary,
)

# Use regular-file capture without an installed Python dependency.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

REPO_ROOT = Path(__file__).resolve().parents[1]
MODULE = load_script_module(
    REPO_ROOT / "ci" / "macos_recovery_run.py", "macos_recovery_run"
)


def test_build_guest_script_is_posix_sh_and_self_contained() -> None:
    script = MODULE.build_guest_script()
    assert script.startswith("#!/bin/sh")
    assert "fetch soldr /tmp/soldr x" in script
    assert "/tmp/soldr --version" in script
    assert "/tmp/soldr --help" in script
    assert 'exit "$FAIL"' in script


def test_build_guest_script_declares_every_check() -> None:
    """Every name in CHECKS must be either a `fetch NAME` call (whose
    generic `fetch()` helper records `fetch_NAME` dynamically) or a literal
    `record NAME pass` call on its success path."""
    script = MODULE.build_guest_script()
    for name in MODULE.CHECKS:
        if name.startswith("fetch_"):
            file_name = name[len("fetch_") :]
            assert f"fetch {file_name} " in script, name
        else:
            assert f"record {name} pass" in script, name


def test_build_guest_script_replay_stages_are_present() -> None:
    script = MODULE.build_guest_script()
    assert "diskutil eraseDisk APFS Work" in script
    assert "/tmp/work" in script
    assert "nextest list \\" in script
    assert "nextest run $REUSE_ARGS \\" in script
    assert '--extract-to "$WORK/extract"' in script
    assert "--partition hash:1/1" in script
    assert "--no-fail-fast" in script
    assert 'TMPDIR="$WORK/tmp"' in script
    # soldr#3454: the native wrapper runs every test; no exec shim replaces it.
    assert 'exec "$@"' not in script
    assert "nextest_timeout_wrapper" not in script
    assert "-name soldr-nextest-wrapper" in script
    assert "RUSTUP_TOOLCHAIN" in script
    assert "SOLDR_TEST_WORKSPACE_ROOT" in script
    assert "SOLDR_TEST_FIXTURES_DIR" in script
    assert "SOLDR_USE_SYSTEM_CMAKE=1" in script


def test_guest_script_uses_requested_partition_for_list_and_run() -> None:
    script = MODULE.build_guest_script(partition="hash:2/3")
    assert script.count("--partition hash:2/3") == 2
    assert "--partition hash:1/1" not in script


def test_guest_script_rejects_invalid_partition() -> None:
    import pytest

    for partition in ("hash:0/3", "hash:4/3", "hash:1/0", "hash:1/3; touch /tmp/x"):
        with pytest.raises(ValueError):
            MODULE.build_guest_script(partition=partition)


def test_guest_script_samples_memory_around_nextest_run() -> None:
    """soldr#3136: memory evidence must bracket the suite and stop with it."""
    script = MODULE.build_guest_script()
    run = script.index("nextest run $REUSE_ARGS \\")
    start = script.index("MEM_SAMPLER_PID=$!")
    stop = script.index('kill "$MEM_SAMPLER_PID" 2>/dev/null')
    assert script.index("mem_sample() {") < start < run < stop
    assert (
        f"( while :; do sleep {MODULE.MEM_SAMPLE_SECS} >/dev/null 2>&1; mem_sample; done ) &"
    ) in script
    # Outside the continued nextest command, which comments would split.
    assert script.index('echo $? > "$WORK/nextest-run.rc"') < stop


def _mem_sample_functions(script: str) -> str:
    start = script.index("na() {")
    end = script.index("\n}\n", script.index("mem_sample() {")) + len("\n}\n")
    return script[start:end]


def _run_mem_sample(tmp_path: Path, stub_dir: Path) -> str:
    runner = tmp_path / "run.sh"
    runner.write_text(
        _mem_sample_functions(MODULE.build_guest_script()) + "mem_sample\n",
        encoding="utf-8",
    )
    # Stubs shadow `sysctl`/`ps`; the text tools resolve from the real PATH.
    path = f"{stub_dir}{os.pathsep}{_env.get(EnvKey.PATH, '')}"
    result = run_captured(
        ["sh", str(runner)],
        capture_output=True,
        text=True,
        check=True,
        env=_env.child_env({}, values={EnvKey.PATH: path}),
    )
    return result.stdout.strip()


def _stub(stub_dir: Path, name: str, body: str) -> None:
    tool = stub_dir / name
    tool.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
    tool.chmod(0o755)


def test_mem_sample_reports_macos_memory_probes(tmp_path: Path) -> None:
    """One line: free memory, per-process aggregates, then top RSS."""
    stubs = tmp_path / "stubs"
    stubs.mkdir()
    _stub(
        stubs,
        "sysctl",
        'case "$2" in\n'
        "  vm.page_free_count) echo 2560 ;;\n"
        "  hw.pagesize) echo 4096 ;;\n"
        "  kern.memorystatus_vm_pressure_level) echo 4 ;;\n"
        "  vm.page_speculative_count) echo 256 ;;\n"
        "  vm.page_purgeable_count) echo 512 ;;\n"
        "  vm.page_pageable_external_count) echo 25600 ;;\n"
        "  vm.compressor_bytes_used) echo 314572800 ;;\n"
        "  vm.swapusage) echo 'total = 2048.00M  used = 1024.00M  free = 1024.00M' ;;\n"
        "  vm.loadavg) echo '{ 3.10 2.00 1.50 }' ;;\n"
        "  *) exit 1 ;;\n"
        "esac",
    )
    _stub(
        stubs,
        "ps",
        "printf '%s\\n' "
        "'2097152 /usr/bin/rustc' "
        "'204800 /tmp/h1/.soldr/broker/soldr-broker' "
        "'153600 /tmp/h2/.soldr/broker/soldr-broker' "
        "'10240 soldr-daemon' "
        "'512000 /Volumes/Work/soldr' "
        "'4096 /Volumes/Work/.soldr/bin/rustup' "
        "'2048 /bin/sh'",
    )
    line = _run_mem_sample(tmp_path, stubs)
    assert "\n" not in line
    assert line.startswith("[mem] t=")
    assert "free=10M" in line
    assert "pressure=4" in line
    assert "reclaim_spec/purge/ext=1/2/100M" in line
    assert "comp=300M" in line
    assert (
        "procs=7 daemon=1/10M broker=2/350M soldr=1/500M rustup=1/4M cargo=0/0M rustc=1/2048M"
    ) in line
    assert "top=[rustc:2048M soldr:500M soldr-broker:200M ]" in line
    assert "swap_used=1024.00M" in line
    assert "load=[ 3.10 2.00 1.50 ]" in line
    # The aggregates precede top/swap/load so a truncated sample keeps them.
    assert line.index("procs=") < line.index("top=") < line.index("load=")


def test_mem_sample_degrades_to_na_when_probes_fail(tmp_path: Path) -> None:
    """A Recovery guest missing a tool or sysctl key still prints a line."""
    stubs = tmp_path / "stubs"
    stubs.mkdir()
    _stub(stubs, "sysctl", "exit 1")
    _stub(stubs, "ps", "exit 1")
    line = _run_mem_sample(tmp_path, stubs)
    assert line.startswith("[mem] t=")
    assert "reclaim_spec/purge/ext=//M" in line, line
    for probe in (
        "free=n/a",
        "pressure=n/a",
        "comp=n/a",
        "procs=n/a",
        "top=[n/a]",
        "swap_used=n/a",
        "load=[n/a]",
    ):
        assert probe in line, line


def _command_substitutions(script: str) -> list[str]:
    """Every `$( ... )` span, matched by parenthesis depth."""
    spans = []
    start = script.find("$(")
    while start != -1:
        depth, index = 0, start + 1
        while index < len(script):
            if script[index] == "(":
                depth += 1
            elif script[index] == ")":
                depth -= 1
                if depth == 0:
                    break
            index += 1
        spans.append(script[start : index + 1])
        start = script.find("$(", start + 2)
    return spans


def test_no_case_statement_inside_a_command_substitution() -> None:
    """Recovery's bash 3.2 cannot parse `case` inside `$( )`.

    `bash -n` here is bash 5, which accepts it, so only a replay could catch
    it: run 34853028731 died in `nextest_run` with `syntax error near
    unexpected token ;;` and no suite ran at all.
    """
    script = MODULE.build_guest_script()
    offenders = [span for span in _command_substitutions(script) if "case " in span]
    assert not offenders, offenders


def test_build_guest_script_is_valid_posix_sh_syntax() -> None:
    """`bash -n` catches gross syntax breakage even though this is /bin/sh."""
    script = MODULE.build_guest_script()
    result = run_captured(
        ["bash", "-n", "/dev/stdin"],
        input=script,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stderr


def test_parse_summary_splits_status_and_detail() -> None:
    text = "arch=pass:x86_64\nversion=fail:not soldr\n"
    results = {r.name: r for r in MODULE.parse_summary(text)}
    assert results["arch"] == MODULE.CheckResult("arch", True, "x86_64")
    assert results["version"] == MODULE.CheckResult("version", False, "not soldr")


def test_parse_summary_flags_malformed_lines() -> None:
    results = {r.name: r for r in MODULE.parse_summary("garbage line with no equals\n")}
    assert results["summary_line_1"].passed is False


def _passing_summary_lines() -> list[str]:
    return [f"{name}=pass:ok" for name in MODULE.CHECKS]


def test_verify_collected_matches_the_shared_recovery_contract(tmp_path: Path) -> None:
    assert_recovery_verify_collected_contract(
        MODULE, tmp_path, passing_lines=_passing_summary_lines()
    )


def test_main_emit_guest_script_writes_the_output_file(tmp_path: Path) -> None:
    output = tmp_path / "recovery-run.sh"
    rc = MODULE.main(["emit-guest-script", "--output", str(output)])
    assert rc == 0
    assert output.read_text(encoding="utf-8").startswith("#!/bin/sh")


def _contract_document() -> dict:
    """The executor contract exactly as the emitted JSON document carries it."""
    return json.loads(json.dumps(MODULE.executor_contract().to_dict()))


def test_executor_contract_owns_every_3084_handoff_edge() -> None:
    """soldr#3084 may close only when soldr#3294 owns every sharp edge."""
    contract = _contract_document()

    assert contract["schema_version"] == 2
    assert contract["superseded_issue"] == "soldr#3084"
    assert contract["owner_issue"] == "soldr#3294"
    assert contract["target"] == "x86_64-apple-darwin"
    assert contract["backend"] == "macos-recovery"
    assert contract["readiness"] == {
        "default_enabled": False,
        "blocked_by": ["soldr#3088", "soldr#3136"],
        "unavailable_action": "fail-closed-with-no-run-guidance",
    }
    assert contract["nextest"]["argv_prefix"] == [
        "$SOLDR_BIN",
        "replay-nextest",
        "--runner",
        "$NEXTEST_BIN",
        "--",
        "nextest",
    ]
    assert contract["nextest"]["archive"] == "tests.tar.zst"
    assert contract["nextest"]["inventory_arguments"] == [
        "--archive-file=$WORK/tests.tar.zst",
        "--extract-to=$WORK/extract",
        "--workspace-remap=$WORK/workspace",
        "--profile=target-run",
        "--message-format=json-pretty",
    ]
    assert contract["nextest"]["reuse_arguments"] == {
        "preferred": [
            "--binaries-metadata=$REUSE_BIN_META",
            "--cargo-metadata=$REUSE_CARGO_META",
            "--target-dir-remap=$WORK/extract/target",
        ],
        "fallback": [
            "--archive-file=$WORK/tests.tar.zst",
            "--extract-to=$WORK/extract",
            "--extract-overwrite",
        ],
    }
    assert contract["nextest"]["selection_filter"] == {
        "source_file": "$WORK/filter.txt",
        "expression_variable": "$FILTER",
        "argument": "-E",
    }
    assert contract["nextest"]["selected_list_arguments"] == [
        "$REUSE_ARGS",
        "--workspace-remap=$WORK/workspace",
        "--profile=target-run",
        "--partition=$REPLAY_PARTITION",
        "-E=$FILTER",
        "--message-format=json-pretty",
    ]
    assert contract["nextest"]["run_arguments"] == [
        "$REUSE_ARGS",
        "--workspace-remap=$WORK/workspace",
        "--profile=target-run",
        "--partition=$REPLAY_PARTITION",
        "-E=$FILTER",
        "--no-fail-fast",
    ]
    assert contract["nextest"]["zero_tests_is_failure"] is True
    assert contract["required_guest_env"] == {
        "HOME": "$WORK/home",
        "TMPDIR": "$WORK/tmp",
        "SOLDR_BIN": "/tmp/soldr",
        "SOLDR_INTERNAL_DAEMON_EXE": "$WORK/soldr-daemon",
        "NEXTEST_BIN": "$WORK/cargo-nextest",
        "SOLDR_TEST_FIXTURES_DIR": "$WORK/fixtures",
        "SOLDR_TEST_WORKSPACE_ROOT": "$WORK/workspace",
        "SOLDR_USE_SYSTEM_CMAKE": "1",
        "SOLDR_TARGET_WARN_FREE_GB": "1",
        "SOLDR_TARGET_BLOCK_FREE_GB": "1",
        "RUSTUP_TOOLCHAIN": "channel-from-toolchain-ensure",
        "CARGO_HOME": "$WORK/cargo-home",
        "RUSTUP_HOME": "$WORK/rustup-home",
        "PATH": "$WORK/shims:$WORK/cargo-home/bin:$PATH",
    }
    assert set(contract["required_share_files"]) == set(MODULE.REPLAY_SHARE_FILES)
    assert contract["capabilities"] == {
        "shell": "bash-3.2-posix-sh",
        "execution_model": "one-script-per-boot-no-command-exec",
        "python3": False,
        "git": False,
        "dyld_shared_cache": False,
        "system_c_compiler": False,
        "xcrun": False,
        "sdk": False,
        "preinstalled_rust_toolchain": False,
        "toolchain_provisioning": "soldr-managed-during-guest-script",
        "isolated_toolchain_homes": False,
        "tmp_storage": "ramdisk-bounded-by-guest-memory",
        "scratch_storage": "formatted-qcow2-with-tmp-fallback",
        "workspace_source_staged": True,
        "fixtures_staged": True,
    }


def test_executor_contract_matches_the_emitted_guest_program() -> None:
    contract = _contract_document()
    script = MODULE.build_guest_script()

    for name, value in contract["required_guest_env"].items():
        if value == "channel-from-toolchain-ensure":
            assert f'{name}="$CHANNEL"' in script
        else:
            assert f'{name}="{value}"' in script or f"{name}={value}" in script
        assert any(
            name in line.strip().removeprefix("export ").split()
            for line in script.splitlines()
            if line.strip().startswith("export ")
        )

    inventory = "\n".join(MODULE._stage_nextest_list_all())
    selected = "\n".join(MODULE._stage_nextest_list_selected("hash:2/3"))
    run = "\n".join(MODULE._stage_nextest_run("hash:2/3"))

    def assert_arguments(block: str, arguments: list[str]) -> None:
        for argument in arguments:
            argument = argument.replace("$REPLAY_PARTITION", "hash:2/3")
            if argument == "$REUSE_ARGS":
                assert "nextest " in block and "$REUSE_ARGS" in block
            elif "=" not in argument:
                assert argument in block
            else:
                option, value = argument.split("=", maxsplit=1)
                assert f'{option} "{value}"' in block or f"{option} {value}" in block

    assert (
        '"$SOLDR_BIN" replay-nextest --runner "$NEXTEST_BIN" -- nextest list'
        in inventory
    )
    assert_arguments(inventory, contract["nextest"]["inventory_arguments"])
    for reuse_arguments in contract["nextest"]["reuse_arguments"].values():
        assert_arguments(inventory, reuse_arguments)

    filter_contract = contract["nextest"]["selection_filter"]
    for block in (selected, run):
        assert f'FILTER=$(cat "{filter_contract["source_file"]}")' in block
        assert (
            f'{filter_contract["argument"]} "{filter_contract["expression_variable"]}"'
            in block
        )
    assert_arguments(selected, contract["nextest"]["selected_list_arguments"])
    assert_arguments(run, contract["nextest"]["run_arguments"])
    assert contract["result_gate"] == {
        "guest_exit_code_must_be_zero": True,
        "all_checks_must_pass": list(MODULE.CHECKS),
        "requires_inventory": True,
        "requires_junit": True,
        "diagnostics_are_always_collected": True,
    }


def test_main_describe_executor_writes_stable_json(tmp_path: Path) -> None:
    output = tmp_path / "executor-contract.json"
    rc = MODULE.main(["describe-executor", "--output", str(output)])
    assert rc == 0
    assert json.loads(output.read_text(encoding="utf-8")) == _contract_document()


def test_main_verify_collected_delegates_to_verify_collected(tmp_path: Path) -> None:
    collected = write_collected_recovery_summary(
        tmp_path / "collected", _passing_summary_lines()
    )
    rc = MODULE.main(
        [
            "verify-collected",
            "--collected",
            str(collected),
            "--guest-exit-code",
            "0",
        ]
    )
    assert rc == 0


# --------------------------------------------------------------------------
# verify_replay_artifacts / --manifest wiring (soldr#3078)
# --------------------------------------------------------------------------

_TARGET = "x86_64-pc-windows-msvc"

_PACKAGE = "demo"
_BINARY = "native"


def _build_fake_repo_root(tmp_path: Path) -> Path:
    """A self-contained fixture repo root, isolated from the real crates/
    tree -- `validate_source_ownership` scans *every* crate it finds, so
    pointing it at the real `REPO_ROOT` with a manifest that only covers one
    dummy classification fails on every real host-sensitive test source the
    manifest does not mention. Mirrors
    `test_target_run_ownership.test_inverse_guard_requires_explicit_classification_but_not_replay`'s
    fixture shape."""
    root = tmp_path / "fake-repo"
    tests_dir = root / "crates" / _PACKAGE / "tests" / _BINARY
    tests_dir.mkdir(parents=True)
    (tests_dir / "main.rs").write_text("mod process;\n", encoding="utf-8")
    (tests_dir / "process.rs").write_text(
        "#[test]\nfn kills_tree() {}\n", encoding="utf-8"
    )
    return root


def _write_manifest(path: Path) -> None:
    path.write_text(
        json.dumps(
            {
                "schema_version": 2,
                "policy_issue": "soldr#2999",
                "source_classifications": [
                    {
                        "id": "demo-native",
                        "package": _PACKAGE,
                        "binary": _BINARY,
                        "disposition": "target-replay",
                        "reason": "test fixture",
                        "modules": ["process"],
                    }
                ],
                "replay_selectors": [
                    {
                        "id": "demo-process-module",
                        "source_id": "demo-native",
                        "test_prefix": "process::",
                        "reason": "test fixture",
                    }
                ],
            }
        ),
        encoding="utf-8",
    )


def _write_all_list(path: Path, *, matched: bool) -> None:
    test_name = "process::kills_tree" if matched else "unrelated::not_owned"
    path.write_text(
        json.dumps(
            {
                "test-count": 1,
                "rust-suites": {
                    "suite-0": {
                        "package-name": _PACKAGE,
                        "binary-name": _BINARY,
                        "testcases": {test_name: {"ignored": False}},
                    }
                },
            }
        ),
        encoding="utf-8",
    )


def _write_list_json(path: Path) -> None:
    path.write_text(
        json.dumps(
            {
                "test-count": 1,
                "rust-suites": {
                    "suite-0": {
                        "package-name": _PACKAGE,
                        "binary-name": _BINARY,
                        "testcases": {"process::kills_tree": {"ignored": False}},
                    }
                },
            }
        ),
        encoding="utf-8",
    )


def _write_junit(path: Path) -> None:
    path.write_text(
        '<?xml version="1.0"?>\n'
        '<testsuites><testsuite name="s" tests="1" failures="0" errors="0" '
        'skipped="0"/></testsuites>\n',
        encoding="utf-8",
    )


def test_verify_replay_artifacts_passes_for_a_consistent_replay(
    tmp_path: Path,
) -> None:
    manifest = tmp_path / "manifest.json"
    _write_manifest(manifest)
    repo_root = _build_fake_repo_root(tmp_path)
    collected = tmp_path / "collected"
    collected.mkdir()
    _write_all_list(collected / "all-list.json", matched=True)
    _write_list_json(collected / "list.json")
    _write_junit(collected / "junit.xml")

    rc = MODULE.verify_replay_artifacts(
        collected, manifest=manifest, repo_root=repo_root, target=_TARGET
    )
    assert rc == 0


def test_verify_replay_artifacts_fails_when_all_list_is_missing(
    tmp_path: Path,
) -> None:
    manifest = tmp_path / "manifest.json"
    _write_manifest(manifest)
    repo_root = _build_fake_repo_root(tmp_path)
    collected = tmp_path / "collected"
    collected.mkdir()
    _write_list_json(collected / "list.json")
    _write_junit(collected / "junit.xml")

    try:
        MODULE.verify_replay_artifacts(
            collected, manifest=manifest, repo_root=repo_root, target=_TARGET
        )
        raise AssertionError("expected SystemExit")
    except SystemExit as error:
        assert "all-list.json" in str(error)


def test_verify_replay_artifacts_fails_on_a_stale_selector(tmp_path: Path) -> None:
    """A selector matching zero tests in the guest's own inventory is the
    exact staleness case `build_selection` exists to catch -- verified here
    post-collection since the guest had no inventory to check it against."""
    manifest = tmp_path / "manifest.json"
    _write_manifest(manifest)
    repo_root = _build_fake_repo_root(tmp_path)
    collected = tmp_path / "collected"
    collected.mkdir()
    _write_all_list(collected / "all-list.json", matched=False)
    _write_list_json(collected / "list.json")
    _write_junit(collected / "junit.xml")

    try:
        MODULE.verify_replay_artifacts(
            collected, manifest=manifest, repo_root=repo_root, target=_TARGET
        )
        raise AssertionError("expected SystemExit")
    except SystemExit as error:
        assert "ownership" in str(error)


def test_verify_replay_artifacts_fails_when_junit_is_missing(tmp_path: Path) -> None:
    manifest = tmp_path / "manifest.json"
    _write_manifest(manifest)
    repo_root = _build_fake_repo_root(tmp_path)
    collected = tmp_path / "collected"
    collected.mkdir()
    _write_all_list(collected / "all-list.json", matched=True)
    _write_list_json(collected / "list.json")

    try:
        MODULE.verify_replay_artifacts(
            collected, manifest=manifest, repo_root=repo_root, target=_TARGET
        )
        raise AssertionError("expected SystemExit")
    except SystemExit as error:
        assert "coverage summary" in str(error)


def test_main_verify_collected_runs_replay_artifacts_when_manifest_is_given(
    tmp_path: Path,
) -> None:
    manifest = tmp_path / "manifest.json"
    _write_manifest(manifest)
    repo_root = _build_fake_repo_root(tmp_path)
    collected = write_collected_recovery_summary(
        tmp_path / "collected", _passing_summary_lines()
    )
    _write_all_list(collected / "all-list.json", matched=True)
    _write_list_json(collected / "list.json")
    _write_junit(collected / "junit.xml")

    rc = MODULE.main(
        [
            "verify-collected",
            "--collected",
            str(collected),
            "--guest-exit-code",
            "0",
            "--manifest",
            str(manifest),
            "--repo-root",
            str(repo_root),
            "--target",
            _TARGET,
        ]
    )
    assert rc == 0


def test_main_verify_collected_requires_repo_root_and_target_with_manifest(
    tmp_path: Path,
) -> None:
    manifest = tmp_path / "manifest.json"
    _write_manifest(manifest)
    collected = write_collected_recovery_summary(
        tmp_path / "collected", _passing_summary_lines()
    )

    try:
        MODULE.main(
            [
                "verify-collected",
                "--collected",
                str(collected),
                "--guest-exit-code",
                "0",
                "--manifest",
                str(manifest),
            ]
        )
        raise AssertionError("expected SystemExit")
    except SystemExit:
        pass


def test_guest_phase_timing_runs_under_posix_sh(tmp_path: Path) -> None:
    """Execute the generated phase functions with a deterministic clock."""
    script = MODULE.build_guest_script().split("stage_start core", 1)[0]
    script = script.replace("/tmp/results", str(tmp_path))
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    date = bin_dir / "date"
    date.write_text(
        '#!/bin/sh\nif [ -e "$DATE_STATE" ]; then echo 105; else : > "$DATE_STATE"; echo 100; fi\n',
        encoding="utf-8",
    )
    date.chmod(0o755)
    guest = tmp_path / "phase-test.sh"
    guest.write_text(
        script + "\nstage_start toolchain\nstage_end toolchain\n", encoding="utf-8"
    )
    with (tmp_path / "phase-output.log").open("w", encoding="utf-8") as output:
        subprocess.run(
            ["sh", str(guest)],
            env=_env.child_env(
                values={
                    EnvKey.PATH: f"{bin_dir}:{_env.require(EnvKey.PATH)}",
                    EnvKey.DATE_STATE: str(tmp_path / "date-state"),
                }
            ),
            stdout=output,
            stderr=subprocess.STDOUT,
            check=True,
        )
    lines = (tmp_path / "phase-times.tsv").read_text(encoding="utf-8").splitlines()
    assert lines == [
        "stage\tevent\tunix_time\tduration_seconds",
        "toolchain\tstart\t100\t",
        "toolchain\tend\t105\t5",
    ]


def test_toolchain_stage_exposes_the_bootstrapped_rustup(tmp_path: Path) -> None:
    """soldr#3846: the guest has no system rustup; after `toolchain ensure`
    the rustup soldr bootstrapped into its own root must be reachable by the
    tests even after isolation strips PATH entries in the outer soldr root."""
    script = "\n".join(MODULE._stage_toolchain())
    ensure = script.index("toolchain ensure --json")
    homes = script.index("export CARGO_HOME RUSTUP_HOME")
    link = script.index("toolchain link --shim-dir")
    path = script.index('PATH="$WORK/shims:$WORK/cargo-home/bin:$PATH"')
    assert ensure < homes < link < path
    assert 'CARGO_HOME="$WORK/cargo-home"' in script
    assert 'RUSTUP_HOME="$WORK/rustup-home"' in script

    home = tmp_path / "home"
    cargo_bin = home / ".soldr" / "cargo" / "bin"
    cargo_bin.mkdir(parents=True)
    (home / ".soldr" / "rustup").mkdir()
    _stub(
        cargo_bin,
        "rustup",
        '[ -d "$CARGO_HOME" ] && [ -d "$RUSTUP_HOME" ] || exit 1\n'
        'printf "installed-toolchain\\n"\n',
    )
    soldr = tmp_path / "soldr"
    _stub(
        tmp_path,
        "soldr",
        'case "$2" in\n'
        'ensure) echo \'{"channel":"1.98.1"}\' ;;\n'
        'link) mkdir -p "$WORK/shims" ;;\n'
        "esac\n",
    )
    (tmp_path / "workspace").mkdir()
    isolated_home = tmp_path / "isolated-home"
    isolated_home.mkdir()
    guest = tmp_path / "toolchain-test.sh"
    guest.write_text(
        "stage_start() { :; }\nstage_end() { :; }\n"
        'record() { [ "$2" != fail ] || exit 1; }\n'
        "EXTRACT_WORKSPACE_OK=0\n"
        + script
        # Model the wrapper removing the outer soldr root from PATH and
        # changing HOME. Homes remain explicit, as in the real guest.
        + '\n[ "$TOOLCHAIN_LINK_OK" -eq 0 ] || exit 1\n'
        + 'case "$CARGO_HOME:$RUSTUP_HOME" in *"$HOME/.soldr"*) exit 1 ;; esac\n'
        + 'PATH="$WORK/shims:$WORK/cargo-home/bin"\n'
        + 'HOME="$WORK/isolated-home"\n'
        + "export HOME PATH SOLDR_TEST_FORBID_TOOLCHAIN_INSTALL=1\n"
        + "rustup which rustc\n",
        encoding="utf-8",
    )
    result = run_captured(
        ["sh", str(guest)],
        capture_output=True,
        text=True,
        env=_env.child_env(
            values={
                EnvKey.HOME: str(home),
                EnvKey.WORK: str(tmp_path),
                EnvKey.SOLDR_BIN: str(soldr),
            }
        ),
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == "installed-toolchain"


def test_recovery_filter_drops_tests_that_need_git_only_in_the_guest() -> None:
    """Paired-worker discovery runs ``git``, which the guest does not have. The
    other contributor-mode tests stay in the replay; these three run on the
    real macOS Intel archive lane."""

    source = (
        Path(__file__).resolve().parent.parent
        / "crates/soldr-cli/tests/cargo_front_door/contributor_mode.rs"
    ).read_text(encoding="utf-8")
    suffix = MODULE.recovery_filter_suffix()
    assert MODULE.RECOVERY_GIT_TESTS == (
        "contributor_mode::opted_in_build_warns_once_when_the_paired_worker_is_missing",
        "contributor_mode::strict_lint_fails_when_registered_worker_discovery_is_unavailable",
        "contributor_mode::strict_lint_names_the_missing_registration_and_local_opt_out",
    )
    for name in MODULE.RECOVERY_GIT_TESTS:
        assert f"fn {name.rsplit('::', 1)[1]}()" in source
        assert f" and not test(={name})" in suffix
    assert _contract_document()["capabilities"]["git"] is False


def test_recovery_filter_drops_native_link_tests_only_in_the_guest() -> None:
    """soldr#3846, soldr#5395: the guest cannot link a native executable (no cc,
    no SDK, no managed LLVM for x86_64 macOS), so tests that must link are
    filtered out of the Recovery replay -- and only there."""

    contributor_source = (
        Path(__file__).resolve().parent.parent
        / "crates/soldr-cli/tests/cargo_front_door/contributor_mode.rs"
    ).read_text(encoding="utf-8")
    suffix = MODULE.recovery_filter_suffix()
    assert (
        " and not test(=cold_first_compile::bare_check_verb_cold_on_an_explicit_root)"
        in suffix
    )
    broker_loss = (
        "contributor_mode::"
        "unreachable_broker_during_build_fails_fast_and_no_cache_allows_build"
    )
    assert broker_loss in MODULE.RECOVERY_NATIVE_LINK_TESTS
    assert f"fn {broker_loss.rsplit('::', 1)[1]}()" in contributor_source
    assert f" and not test(={broker_loss})" in suffix
    script = MODULE.build_guest_script()
    reads = script.count('FILTER=$(cat "$WORK/filter.txt")')
    wrapper = f'FILTER="($FILTER){suffix}"'
    # Every stage that reads the lane filter (list and run) must apply it.
    assert reads >= 2
    assert script.count(wrapper) == reads
    contract = _contract_document()
    assert contract["capabilities"]["system_c_compiler"] is False
    assert contract["capabilities"]["sdk"] is False


# --------------------------------------------------------------------------
# soldr#5450: pre-teardown evidence collection, first-error preservation,
# redaction, missing-artifact handling, and failure annotations
# --------------------------------------------------------------------------

_FAKE_RECOVERY_TOKEN = "ghp_fedcba9876543210fedcba9876543210fedc"
_FAKE_RECOVERY_BEARER = "Bearer topsecretrecoveryvalue12345"


def _guest_preamble(tmp_path: Path) -> str:
    """Extract the helper functions from the emitted guest script."""
    script = MODULE.build_guest_script().split("stage_start core", 1)[0]
    return script.replace("/tmp/results", str(tmp_path / "results"))


def _noisy_payload(sentinel: str, *, include_secret: bool = False) -> str:
    secret_line = (
        f"Authorization: {_FAKE_RECOVERY_BEARER} token={_FAKE_RECOVERY_TOKEN}\n"
        if include_secret
        else ""
    )
    noise = "\n".join(
        f"trailing-noise-line-{idx:03d} xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
        for idx in range(40)
    )
    return f"{sentinel}\n{secret_line}{noise}\n"


def test_guest_help_failure_preserves_first_error_and_collects_help_out(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """Simulate guest `soldr --help` failing with a first-line sentinel + noise."""
    sentinel = "SENTINEL_HELP_FIRST_ERROR: dyld Library not loaded"
    results_dir = tmp_path / "results"
    work_dir = tmp_path / "work"
    work_dir.mkdir()
    help_out = tmp_path / "help.out"
    fake_soldr = tmp_path / "soldr"
    _stub(
        tmp_path,
        "soldr",
        'if [ "$1" = "--version" ]; then\n'
        '  echo "soldr 0.9.99"\n'
        "  exit 0\n"
        "fi\n"
        f"cat <<'EOF'\n{_noisy_payload(sentinel, include_secret=True)}EOF\n"
        "exit 2\n",
    )
    core_stage = (
        "\n".join(MODULE._stage_core_smoke())
        .replace("fetch soldr /tmp/soldr x", "record fetch_soldr pass")
        .replace("/tmp/soldr", str(fake_soldr))
        .replace("/tmp/help.out", str(help_out))
    )
    collect_stage = (
        "\n".join(MODULE._stage_collect_results())
        .replace("/tmp/results", str(results_dir))
        .replace("/tmp/help.out", str(help_out))
    )
    runner = tmp_path / "run-help-fail.sh"
    runner.write_text(
        _guest_preamble(tmp_path)
        + f'WORK="{work_dir}"\nNEXTEST_TARGET_DIR="{work_dir}/extract/target"\n'
        + core_stage
        + "\n"
        + collect_stage
        + '\nexit "$FAIL"\n',
        encoding="utf-8",
    )
    res = run_captured(["sh", str(runner)], capture_output=True, text=True, check=False)
    assert res.returncode == 1
    summary_text = (results_dir / "summary.txt").read_text(encoding="utf-8")
    assert sentinel in summary_text
    assert (results_dir / "help.out").is_file()
    assert sentinel in (results_dir / "help.out").read_text(encoding="utf-8")

    # Fill remaining checks as skipped/passed so `help` is the initiating failure.
    summary_lines = [line for line in summary_text.splitlines() if line.strip()] + [
        f"{name}=pass:ok"
        for name in MODULE.CHECKS
        if name not in {"arch", "fetch_soldr", "version", "help"}
    ]
    (results_dir / "summary.txt").write_text(
        "\n".join(summary_lines) + "\n", encoding="utf-8"
    )

    try:
        MODULE.verify_collected(
            results_dir,
            guest_exit_code=str(res.returncode),
            target="x86_64-apple-darwin",
            diagnostic_artifact="target-run-x86_64-apple-darwin-all-recovery-diagnostics",
        )
        raise AssertionError("expected SystemExit")
    except SystemExit as err:
        msg = str(err)

    captured = capsys.readouterr()
    combined = msg + "\n" + captured.out + "\n" + captured.err
    assert "::error title=" in combined
    assert sentinel in combined
    assert "x86_64-apple-darwin" in combined
    assert "target-run-x86_64-apple-darwin-all-recovery-diagnostics" in combined
    assert "help.out" in combined
    assert "guest script exit code '1'" in combined
    assert _FAKE_RECOVERY_TOKEN not in combined
    assert _FAKE_RECOVERY_BEARER not in combined
    # Collected evidence file on disk was also redacted before upload.
    redacted_help = (results_dir / "help.out").read_text(encoding="utf-8")
    assert _FAKE_RECOVERY_TOKEN not in redacted_help
    assert _FAKE_RECOVERY_BEARER not in redacted_help
    assert "[REDACTED]" in redacted_help


def test_guest_toolchain_link_failure_preserves_first_error_and_collects_link_json(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """Simulate `soldr toolchain link` failing with first-line sentinel + noise."""
    sentinel = "SENTINEL_LINK_FIRST_ERROR: failed to materialize rustc shim"
    results_dir = tmp_path / "results"
    work_dir = tmp_path / "work"
    home_dir = tmp_path / "home"
    (work_dir / "workspace").mkdir(parents=True)
    (home_dir / ".soldr" / "cargo" / "bin").mkdir(parents=True)
    (home_dir / ".soldr" / "rustup").mkdir(parents=True)
    fake_soldr = tmp_path / "soldr"
    _stub(
        tmp_path,
        "soldr",
        'case "$2" in\n'
        '  ensure) echo \'{"channel":"1.100.1"}\'; exit 0 ;;\n'
        "  link)\n"
        f"    cat <<'EOF'\n{_noisy_payload(sentinel)}EOF\n"
        "    exit 3\n"
        "    ;;\n"
        "esac\n",
    )
    collect_stage = "\n".join(MODULE._stage_collect_results()).replace(
        "/tmp/results", str(results_dir)
    )
    runner = tmp_path / "run-link-fail.sh"
    runner.write_text(
        _guest_preamble(tmp_path)
        + f'WORK="{work_dir}"\nHOME="{home_dir}"\nSOLDR_BIN="{fake_soldr}"\n'
        + 'EXTRACT_WORKSPACE_OK=0\nNEXTEST_TARGET_DIR="$WORK/extract/target"\n'
        + "\n".join(MODULE._stage_toolchain())
        + "\n"
        + collect_stage
        + '\nexit "$FAIL"\n',
        encoding="utf-8",
    )
    res = run_captured(["sh", str(runner)], capture_output=True, text=True, check=False)
    assert res.returncode == 1
    summary_text = (results_dir / "summary.txt").read_text(encoding="utf-8")
    assert sentinel in summary_text
    assert (results_dir / "toolchain-link.json").is_file()
    assert sentinel in (results_dir / "toolchain-link.json").read_text(encoding="utf-8")

    summary_lines = [
        f"{name}=pass:ok"
        for name in MODULE.CHECKS
        if name not in {"toolchain_ensure", "toolchain_link", "nextest_run"}
    ]
    summary_lines.extend(line for line in summary_text.splitlines() if line.strip())
    summary_lines.append("nextest_run=fail:skipped: toolchain_link not ready")
    (results_dir / "summary.txt").write_text(
        "\n".join(summary_lines) + "\n", encoding="utf-8"
    )

    try:
        MODULE.verify_collected(
            results_dir,
            guest_exit_code="1",
            target="x86_64-apple-darwin",
            diagnostic_artifact="target-run-x86_64-apple-darwin-all-recovery-diagnostics",
        )
        raise AssertionError("expected SystemExit")
    except SystemExit as err:
        msg = str(err)

    captured = capsys.readouterr()
    combined = msg + "\n" + captured.out + "\n" + captured.err
    assert "toolchain_link" in combined
    assert sentinel in combined
    assert "toolchain-link.json" in combined
    assert "target-run-x86_64-apple-darwin-all-recovery-diagnostics" in combined
    assert "x86_64-apple-darwin" in combined


def test_guest_selected_inventory_failure_preserves_first_line_beyond_400_bytes(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """Simulate `nextest_list_selected` failing with first-line sentinel + >2 KiB noise."""
    sentinel = "SENTINEL_SELECT_FIRST_ERROR: invalid filterset expression near token"
    results_dir = tmp_path / "results"
    work_dir = tmp_path / "work"
    work_dir.mkdir()
    (work_dir / "filter.txt").write_text("package(soldr-cli)", encoding="utf-8")
    fake_soldr = tmp_path / "soldr"
    _stub(
        tmp_path,
        "soldr",
        f"cat >&2 <<'EOF'\n{_noisy_payload(sentinel)}EOF\nexit 96\n",
    )
    collect_stage = "\n".join(MODULE._stage_collect_results()).replace(
        "/tmp/results", str(results_dir)
    )
    runner = tmp_path / "run-select-fail.sh"
    runner.write_text(
        _guest_preamble(tmp_path)
        + f'WORK="{work_dir}"\nSOLDR_BIN="{fake_soldr}"\nNEXTEST_BIN="{fake_soldr}"\n'
        + 'LIST_ALL_OK=0\nFETCH_FILTER_OK=0\nREUSE_ARGS="--archive-file $WORK/tests.tar.zst"\n'
        + 'NEXTEST_TARGET_DIR="$WORK/extract/target"\n'
        + "\n".join(MODULE._stage_nextest_list_selected("hash:1/1"))
        + "\n"
        + collect_stage
        + '\nexit "$FAIL"\n',
        encoding="utf-8",
    )
    res = run_captured(["sh", str(runner)], capture_output=True, text=True, check=False)
    assert res.returncode == 1
    summary_text = (results_dir / "summary.txt").read_text(encoding="utf-8")
    # Previously `tail -c 400` dropped the first-line sentinel when >400 bytes of noise followed.
    assert sentinel in summary_text
    assert (results_dir / "list.stderr").is_file()
    assert sentinel in (results_dir / "list.stderr").read_text(encoding="utf-8")

    summary_lines = [
        f"{name}=pass:ok"
        for name in MODULE.CHECKS
        if name not in {"nextest_list_selected", "nextest_run"}
    ]
    summary_lines.extend(line for line in summary_text.splitlines() if line.strip())
    summary_lines.append("nextest_run=fail:skipped: nextest_list_selected not ready")
    (results_dir / "summary.txt").write_text(
        "\n".join(summary_lines) + "\n", encoding="utf-8"
    )

    try:
        MODULE.verify_collected(
            results_dir,
            guest_exit_code="1",
            target="x86_64-apple-darwin",
            diagnostic_artifact="target-run-x86_64-apple-darwin-all-recovery-diagnostics",
        )
        raise AssertionError("expected SystemExit")
    except SystemExit as err:
        msg = str(err)

    captured = capsys.readouterr()
    combined = msg + "\n" + captured.out + "\n" + captured.err
    assert "nextest_list_selected" in combined
    assert sentinel in combined
    assert "list.stderr" in combined
    assert "target-run-x86_64-apple-darwin-all-recovery-diagnostics" in combined


def test_verify_collected_handles_missing_evidence_file_and_skipped_outcome(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """Missing evidence files report cleanly; skipped guest steps do not mask earlier failures."""
    collected = write_collected_recovery_summary(
        tmp_path / "missing-evidence",
        [f"{name}=pass:ok" for name in MODULE.CHECKS if name != "toolchain_link"]
        + ["toolchain_link=fail:soldr toolchain link exited 5: first-summary-err"],
    )
    try:
        MODULE.verify_collected(
            collected,
            guest_exit_code="1",
            target="x86_64-apple-darwin",
            diagnostic_artifact="target-run-x86_64-apple-darwin-all-recovery-diagnostics",
        )
        raise AssertionError("expected SystemExit")
    except SystemExit as err:
        msg = str(err)

    combined = msg + "\n" + capsys.readouterr().err
    assert "first-summary-err" in combined
    assert "toolchain-link.json" in combined
    assert "missing" in combined.lower()
    assert "target-run-x86_64-apple-darwin-all-recovery-diagnostics" in combined

    # Skipped guest step returns 0 without emitting an error annotation.
    rc = MODULE.verify_collected(
        tmp_path / "nonexistent",
        guest_exit_code="",
        target="x86_64-apple-darwin",
        diagnostic_artifact="target-run-x86_64-apple-darwin-all-recovery-diagnostics",
        guest_step_outcome="skipped",
    )
    assert rc == 0
    assert "::error" not in capsys.readouterr().err


def test_verify_collected_missing_summary_and_success_redaction(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """Missing summary annotates cleanly; passing run redacts env.txt and emits no error."""
    empty_dir = tmp_path / "empty-collected"
    empty_dir.mkdir()
    summary_md = tmp_path / "step-summary.md"
    try:
        MODULE.verify_collected(
            empty_dir,
            guest_exit_code="1",
            target="x86_64-apple-darwin",
            diagnostic_artifact="target-run-x86_64-apple-darwin-all-recovery-diagnostics",
            github_summary=summary_md,
        )
        raise AssertionError("expected SystemExit")
    except SystemExit as err:
        msg = str(err)

    err_out = capsys.readouterr().err
    assert "::error title=" in err_out
    assert "never wrote results" in msg
    assert "target-run-x86_64-apple-darwin-all-recovery-diagnostics" in err_out
    assert (
        "target-run-x86_64-apple-darwin-all-recovery-diagnostics"
        in summary_md.read_text(encoding="utf-8")
    )

    passing = write_collected_recovery_summary(
        tmp_path / "passing-collected", _passing_summary_lines()
    )
    (passing / "env.txt").write_text(
        f"SOLDR_GITHUB_TOKEN={_FAKE_RECOVERY_TOKEN}\n", encoding="utf-8"
    )
    rc = MODULE.verify_collected(
        passing,
        guest_exit_code="0",
        target="x86_64-apple-darwin",
        diagnostic_artifact="target-run-x86_64-apple-darwin-all-recovery-diagnostics",
    )
    assert rc == 0
    assert "::error" not in capsys.readouterr().err
    redacted_env = (passing / "env.txt").read_text(encoding="utf-8")
    assert _FAKE_RECOVERY_TOKEN not in redacted_env
    assert "[REDACTED]" in redacted_env

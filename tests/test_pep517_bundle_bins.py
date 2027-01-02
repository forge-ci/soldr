"""soldr#3239: `[tool.soldr.pep517] bundle-bins` stages Cargo bins into the wheel."""

from __future__ import annotations

import base64
import contextlib
import csv
import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import types
import unittest
import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable
from unittest import mock

from _pep517_fakes import (
    FakeHost,
    fake_deps,
    maturin_subcommand,
    option_value,
)
from conftest import load_script_module

from soldr import _ConfigSettings, _env
from soldr._env import EnvKey
from soldr._pep517_deps import Pep517Deps, RunStreaming

SRC = Path(__file__).parents[1] / "src" / "soldr"
WHEEL_NAME = "demo-0.1.0-cp310-abi3-linux_x86_64.whl"
PYPROJECT = """\
[build-system]
requires = ["soldr"]
build-backend = "soldr"

[project]
name = "demo"
# a comment with # and [brackets] = "noise"

[tool.soldr.pep517]
bundle-bins = [
  { bin = "demo-cli", package = "demo" },  # installed onto PATH
  { bin = "helper", dest = 'platlib/demo/_bin' },
]

[tool.maturin]
module-name = "demo._native"
"""


def _helper() -> Any:
    return load_script_module(SRC / "_bundle_bins.py", "soldr_test_bundle_bins")


def _record_hash(data: bytes) -> str:
    digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=")
    return f"sha256={digest.decode()}"


def _write_wheel(path: Path, *, purelib: bool = False) -> None:
    files = {
        "demo/__init__.py": b"from ._native import *\n",
        "demo/_native.abi3.so": b"\x7fELF extension",
        "demo-0.1.0.dist-info/METADATA": b"Metadata-Version: 2.1\nName: demo\n",
        "demo-0.1.0.dist-info/WHEEL": (
            "Wheel-Version: 1.0\nRoot-Is-Purelib: "
            + ("true" if purelib else "false")
            + "\nTag: cp310-abi3-linux_x86_64\n"
        ).encode(),
    }
    with zipfile.ZipFile(path, "w") as wheel:
        rows = []
        for name, data in files.items():
            wheel.writestr(name, data)
            rows.append(f"{name},{_record_hash(data)},{len(data)}")
        rows.append("demo-0.1.0.dist-info/RECORD,,")
        wheel.writestr("demo-0.1.0.dist-info/RECORD", "\n".join(rows) + "\n")


class ConfigTest(unittest.TestCase):
    def setUp(self) -> None:
        self.helper = _helper()

    def _read(self, text: str) -> list[Any]:
        with tempfile.TemporaryDirectory() as raw:
            pyproject = Path(raw) / "pyproject.toml"
            pyproject.write_text(text, encoding="utf-8")
            return self.helper.read_bundle_bins(pyproject)

    def test_reads_entries_with_default_dest(self) -> None:
        self.assertEqual(
            self._read(PYPROJECT),
            [
                self.helper.BundleBin(bin="demo-cli", package="demo", dest="scripts"),
                self.helper.BundleBin(bin="helper", dest="platlib/demo/_bin"),
            ],
        )

    def test_python310_fallback_parser_matches_tomllib(self) -> None:
        """3.10 has no tomllib; the narrow parser must agree on the documented shape."""
        self.assertEqual(
            self.helper._fallback_entries(PYPROJECT),
            [
                {"bin": "demo-cli", "package": "demo"},
                {"bin": "helper", "dest": "platlib/demo/_bin"},
            ],
        )
        with mock.patch.dict(sys.modules, {"tomllib": None}):
            fallback = self._read(PYPROJECT)
        self.assertEqual(fallback, self._read(PYPROJECT))

    def test_fallback_parser_accepts_single_line_array(self) -> None:
        text = '[tool.soldr.pep517]\nbundle-bins = [{ bin = "x" }]\n[other]\nbundle-bins = [{ bin = "y" }]\n'
        self.assertEqual(self.helper._fallback_entries(text), [{"bin": "x"}])

    def test_absent_configuration_is_empty(self) -> None:
        self.assertEqual(
            self._read('[tool.soldr.pep517]\ndelegate-backend = "x"\n'), []
        )
        with tempfile.TemporaryDirectory() as raw:
            self.assertEqual(
                self.helper.read_bundle_bins(Path(raw) / "missing.toml"), []
            )

    def test_invalid_entries_are_refused_by_name(self) -> None:
        cases = {
            'bundle-bins = "demo"': "array of tables",
            'bundle-bins = ["demo"]': "must be a table",
            'bundle-bins = [{ package = "demo" }]': "needs `bin`",
            'bundle-bins = [{ bin = "demo", target = "x" }]': "unknown key(s) target",
            'bundle-bins = [{ bin = "demo", dest = "bin" }]': "<scheme>",
            'bundle-bins = [{ bin = "demo", dest = "scripts/../x" }]': "<scheme>",
            'bundle-bins = [{ bin = "demo", dest = "platlib//x" }]': "<scheme>",
            'bundle-bins = [{ bin = "demo", dest = "platlib\\\\x" }]': "<scheme>",
            'bundle-bins = [{ bin = "../demo" }]': "needs `bin`",
        }
        for body, message in cases.items():
            with self.subTest(body=body):
                with self.assertRaises(self.helper.BundleBinsError) as raised:
                    self._read(f"[tool.soldr.pep517]\n{body}\n")
                self.assertIn(message, str(raised.exception))


class BuildTest(unittest.TestCase):
    def setUp(self) -> None:
        self.helper = _helper()

    def test_command_uses_blessed_build_surface(self) -> None:
        entry = self.helper.BundleBin(bin="demo-cli", package="demo")
        self.assertEqual(
            self.helper.cargo_build_command(
                entry,
                manifest_path=Path("crates/demo/Cargo.toml"),
                profile_args=["--profile", "dev"],
                target_args=["--target", "aarch64-apple-darwin"],
            ),
            [
                "soldr",
                "build",
                "--bin",
                "demo-cli",
                "--message-format=json-render-diagnostics",
                "--package",
                "demo",
                "--manifest-path",
                str(Path("crates/demo/Cargo.toml")),
                "--profile",
                "dev",
                "--target",
                "aarch64-apple-darwin",
            ],
        )

    def test_executable_is_taken_from_the_matching_bin_artifact(self) -> None:
        stdout = "\n".join(
            [
                "warning: noise",
                '{"reason":"compiler-artifact","target":{"name":"demo-cli","kind":["lib"]},"executable":null}',
                '{"reason":"compiler-artifact","target":{"name":"other","kind":["bin"]},"executable":"/t/other"}',
                '{"reason":"compiler-artifact","target":{"name":"demo-cli","kind":["bin"]},"executable":"/t/demo-cli"}',
                '{"reason":"build-finished","success":true}',
            ]
        )
        self.assertEqual(
            self.helper.executable_from_messages(stdout, "demo-cli"),
            Path("/t/demo-cli"),
        )
        with self.assertRaises(self.helper.BundleBinsError):
            self.helper.executable_from_messages(stdout, "missing")

    def test_failed_build_names_the_bin(self) -> None:
        entry = self.helper.BundleBin(bin="demo-cli")

        def run(*_args: Any, **_kwargs: Any) -> Any:
            return subprocess.CompletedProcess([], 101, stdout="")

        with self.assertRaises(self.helper.BundleBinsError) as raised:
            self.helper.build_bundle_bin(entry, ["soldr", "build"], {}, run=run)
        self.assertIn("exited with 101", str(raised.exception))
        self.assertIn("demo-cli", str(raised.exception))

    def test_successful_build_returns_the_reported_file(self) -> None:
        entry = self.helper.BundleBin(bin="demo-cli")
        with tempfile.TemporaryDirectory() as raw:
            executable = Path(raw) / "demo-cli"
            executable.write_bytes(b"bin")
            message = json.dumps(
                {
                    "reason": "compiler-artifact",
                    "target": {"name": "demo-cli", "kind": ["bin"]},
                    "executable": str(executable),
                }
            )

            def run(command: Any, **kwargs: Any) -> Any:
                self.assertEqual(kwargs["env"], {"K": "V"})
                self.assertTrue(kwargs["capture_stdout"])
                return subprocess.CompletedProcess(command, 0, stdout=message)

            self.assertEqual(
                self.helper.build_bundle_bin(entry, ["soldr"], {"K": "V"}, run=run),
                executable,
            )


class WheelTest(unittest.TestCase):
    def setUp(self) -> None:
        self.helper = _helper()

    def test_arcname_follows_wheel_install_schemes(self) -> None:
        arcname = self.helper.wheel_arcname
        self.assertEqual(
            arcname("demo-0.1.0", "scripts", "x", False), "demo-0.1.0.data/scripts/x"
        )
        self.assertEqual(
            arcname("demo-0.1.0", "platlib/demo/_bin", "x", False), "demo/_bin/x"
        )
        self.assertEqual(
            arcname("demo-0.1.0", "platlib/demo", "x", True),
            "demo-0.1.0.data/platlib/demo/x",
        )
        self.assertEqual(arcname("demo-0.1.0", "purelib", "x", True), "x")
        self.assertEqual(
            arcname("demo-0.1.0", "data/share", "x", False),
            "demo-0.1.0.data/data/share/x",
        )

    def test_added_bins_are_executable_and_recorded(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            wheel = Path(raw) / WHEEL_NAME
            _write_wheel(wheel)
            cli = Path(raw) / "demo-cli"
            cli.write_bytes(b"\x7fELF cli")
            helper_bin = Path(raw) / "helper.exe"
            helper_bin.write_bytes(b"MZ helper")
            added = self.helper.add_files_to_wheel(
                wheel,
                [
                    (self.helper.BundleBin(bin="demo-cli"), cli),
                    (
                        self.helper.BundleBin(bin="helper", dest="platlib/demo/_bin"),
                        helper_bin,
                    ),
                ],
            )
            self.assertEqual(
                added, ["demo-0.1.0.data/scripts/demo-cli", "demo/_bin/helper.exe"]
            )
            with zipfile.ZipFile(wheel) as archive:
                self.assertIsNone(archive.testzip())
                names = archive.namelist()
                self.assertEqual(names[-1], "demo-0.1.0.dist-info/RECORD")
                for name in added:
                    self.assertEqual(
                        (archive.getinfo(name).external_attr >> 16) & 0o777, 0o755
                    )
                self.assertEqual(archive.read("demo/_bin/helper.exe"), b"MZ helper")
                rows = list(csv.reader(io.StringIO(archive.read(names[-1]).decode())))
                recorded = {row[0]: row for row in rows}
                self.assertEqual(set(recorded), set(names))
                self.assertEqual(recorded["demo-0.1.0.dist-info/RECORD"][1:], ["", ""])
                for name in names[:-1]:
                    data = archive.read(name)
                    self.assertEqual(
                        recorded[name][1:], [_record_hash(data), str(len(data))]
                    )
            self.assertEqual(
                sorted(p.name for p in Path(raw).iterdir()),
                sorted([WHEEL_NAME, "demo-cli", "helper.exe"]),
            )

    def test_collision_is_refused_without_touching_the_wheel(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            wheel = Path(raw) / WHEEL_NAME
            _write_wheel(wheel)
            before = wheel.read_bytes()
            clash = Path(raw) / "__init__.py"
            clash.write_bytes(b"x")
            with self.assertRaises(self.helper.BundleBinsError):
                self.helper.add_files_to_wheel(
                    wheel,
                    [(self.helper.BundleBin(bin="x", dest="platlib/demo"), clash)],
                )
            self.assertEqual(wheel.read_bytes(), before)


class SoldrWheelCliTest(unittest.TestCase):
    """zackees/soldr#3468: `soldr wheel` runs this module's `stage` CLI after
    maturin, so the native wheel verb and the PEP 517 backend bundle bins
    through one implementation."""

    def setUp(self) -> None:
        self.helper = _helper()

    def _stage(self, argv: "list[str]") -> "tuple[int, list[list[str]], Path]":
        calls: "list[list[str]]" = []
        raw = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, raw, True)
        root = Path(raw)
        (root / "pyproject.toml").write_text(PYPROJECT, encoding="utf-8")
        wheel = root / WHEEL_NAME
        _write_wheel(wheel)

        from soldr._async_process import (
            AsyncCommandOutcome,
            CleanupState,
            PartialOutputStatus,
            PipeDrainState,
            TerminationReason,
        )
        from soldr._soldr_client import AsyncSoldrClient

        async def fake_transport(plan: Any) -> AsyncCommandOutcome:
            command = list(plan.argv)
            calls.append(command)
            bin_name = command[command.index("--bin") + 1]
            executable = root / bin_name
            executable.write_bytes(b"built " + bin_name.encode())
            message = json.dumps(
                {
                    "reason": "compiler-artifact",
                    "target": {"name": bin_name, "kind": ["bin"]},
                    "executable": str(executable),
                }
            )
            return AsyncCommandOutcome(
                reason=TerminationReason.COMPLETED,
                returncode=0,
                stdout=message.encode("utf-8"),
                stderr=b"",
                partial=PartialOutputStatus(
                    stdout=PipeDrainState.COMPLETE,
                    stderr=PipeDrainState.COMPLETE,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=0.01,
            )

        client = AsyncSoldrClient(transport=fake_transport)
        code = self.helper.main(
            [
                "stage",
                "--wheel",
                str(wheel),
                "--pyproject",
                str(root / "pyproject.toml"),
                *argv,
            ],
            client=client,
        )
        return code, calls, wheel

    def test_stage_builds_every_bin_with_the_given_soldr_target_and_profile(
        self,
    ) -> None:
        code, calls, wheel = self._stage(
            [
                "--soldr",
                "/opt/soldr",
                "--manifest-path",
                "crates/demo/Cargo.toml",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--profile-arg=--release",
            ]
        )
        self.assertEqual(code, 0)
        self.assertEqual(
            calls[0],
            [
                "/opt/soldr",
                "build",
                "--bin",
                "demo-cli",
                "--message-format=json-render-diagnostics",
                "--package",
                "demo",
                "--manifest-path",
                "crates/demo/Cargo.toml",
                "--release",
                "--target",
                "x86_64-unknown-linux-gnu",
            ],
        )
        self.assertEqual(len(calls), 2)
        with zipfile.ZipFile(wheel) as archive:
            names = archive.namelist()
            self.assertIn("demo-0.1.0.data/scripts/demo-cli", names)
            self.assertIn("demo/_bin/helper", names)
            record = archive.read("demo-0.1.0.dist-info/RECORD").decode()
        self.assertIn("demo-0.1.0.data/scripts/demo-cli,sha256=", record)

    def test_stage_without_target_or_profile_builds_the_host_dev_bin(self) -> None:
        code, calls, _wheel = self._stage([])
        self.assertEqual(code, 0)
        self.assertEqual(calls[0][0], "soldr")
        self.assertNotIn("--target", calls[0])
        self.assertNotIn("--release", calls[0])
        self.assertNotIn("--manifest-path", calls[0])

    def test_stage_reports_a_failed_bin_build_and_exits_nonzero(self) -> None:
        raw = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, raw, True)
        root = Path(raw)
        (root / "pyproject.toml").write_text(PYPROJECT, encoding="utf-8")
        wheel = root / WHEEL_NAME
        _write_wheel(wheel)
        before = wheel.read_bytes()

        from soldr._async_process import (
            AsyncCommandOutcome,
            CleanupState,
            PartialOutputStatus,
            PipeDrainState,
            TerminationReason,
        )
        from soldr._soldr_client import AsyncSoldrClient

        async def fake_transport(_plan: Any) -> AsyncCommandOutcome:
            return AsyncCommandOutcome(
                reason=TerminationReason.COMPLETED,
                returncode=101,
                stdout=b"",
                stderr=b"",
                partial=PartialOutputStatus(
                    stdout=PipeDrainState.COMPLETE,
                    stderr=PipeDrainState.COMPLETE,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=0.01,
            )

        client = AsyncSoldrClient(transport=fake_transport)
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code = self.helper.main(
                [
                    "stage",
                    "--wheel",
                    str(wheel),
                    "--pyproject",
                    str(root / "pyproject.toml"),
                ],
                client=client,
            )
        self.assertEqual(code, 1)
        self.assertIn("demo-cli", stderr.getvalue())
        self.assertEqual(wheel.read_bytes(), before)


@dataclass(frozen=True)
class BinBuildCall:
    """One recorded `build_bundle_bin` invocation."""

    entry: Any
    command: list[str]
    rustc_wrapper: str | None
    pyo3_python: str | None


class _BackendHarness(unittest.TestCase):
    """A loaded backend over a scratch project; `_build` runs one hook."""

    def setUp(self) -> None:
        self.backend = load_script_module(
            SRC / "__init__.py", "soldr_bundle_bins_backend"
        )
        self.helper = self.backend._sibling_module("_bundle_bins")
        self.scratch = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.scratch, ignore_errors=True)
        self.root = self.scratch / "project"
        self.root.mkdir()
        (self.root / "pyproject.toml").write_text(PYPROJECT, encoding="utf-8")
        (self.root / "Cargo.toml").write_text(
            "[package]\nname = 'demo'\n", encoding="utf-8"
        )
        self.out = self.scratch / "out"
        self.out.mkdir()

        # The backend finds its project by walking up from the working directory.
        previous_cwd = os.getcwd()
        os.chdir(self.root)
        self.addCleanup(os.chdir, previous_cwd)
        patcher = _env.patch(
            {
                EnvKey.SOLDR_CACHE_DIR: str(self.scratch / "cache"),
                EnvKey.SOLDR_PEP517_STABLE_TARGET_DIR: "0",
                EnvKey.SOLDR_PEP517_WHEEL_CACHE: "off",
                EnvKey.SOLDR_PEP517_STATS: "off",
            },
            remove=[EnvKey.SOLDR_PEP517_PROFILE, EnvKey.PYO3_PYTHON],
        )
        patcher.start()
        self.addCleanup(patcher.stop)
        self.host = FakeHost("linux", "x86_64")

    def _deps(
        self,
        run_streaming: RunStreaming | None = None,
        *,
        calls: list[BinBuildCall] | None = None,
    ) -> Pep517Deps:
        """Real prep_env over fakes. SOLDR_CACHE_DIR is set, so no root query runs."""

        def build_bin(entry: Any, command: list[str], env: dict[str, str]) -> Path:
            if calls is not None:
                calls.append(
                    BinBuildCall(
                        entry,
                        command,
                        env.get("RUSTC_WRAPPER"),
                        env.get("PYO3_PYTHON"),
                    )
                )
            path = self.scratch / entry.bin
            path.write_bytes(entry.bin.encode())
            return path

        return fake_deps(
            prep_env=self.backend._prep_env,
            run_streaming=run_streaming or self._wheel_only,
            build_bundle_bin=build_bin,
            host_platform=lambda: self.host,
        )

    def _wheel_only(self, cmd: list[str], *, env: dict[str, str]) -> None:
        """maturin for a wheel build: writes the wheel into `--out`."""
        subcommand = maturin_subcommand(cmd)
        if subcommand != "build-wheel":
            raise AssertionError(f"unexpected maturin subcommand {subcommand!r}")
        _write_wheel(Path(option_value(cmd, "--out")) / WHEEL_NAME)

    def _build(
        self, hook: Callable[..., str], config_settings: _ConfigSettings = None
    ) -> list[BinBuildCall]:
        """Run one internal hook with fakes; return the bin builds it made."""
        calls: list[BinBuildCall] = []
        result = hook(self._deps(calls=calls), str(self.out), config_settings, None)
        self.assertEqual(result, WHEEL_NAME)
        return calls


class BackendIntegrationTest(_BackendHarness):
    """The native maturin hooks build and stage configured bins."""

    def test_wheel_bundles_each_bin_with_maturins_profile_and_interpreter(self) -> None:
        calls = self._build(
            self.backend._hook_build_wheel, {"--target": "x86_64-unknown-linux-gnu"}
        )
        self.assertEqual([call.entry.bin for call in calls], ["demo-cli", "helper"])
        command = calls[0].command
        self.assertEqual(command[:4], ["soldr", "build", "--bin", "demo-cli"])
        self.assertIn("--package", command)
        self.assertEqual(
            command[-4:], ["--profile", "dev", "--target", "x86_64-unknown-linux-gnu"]
        )
        self.assertEqual(
            calls[0].rustc_wrapper, _env.get(EnvKey.RUSTC_WRAPPER, "soldr")
        )
        self.assertIsNone(
            calls[0].pyo3_python,
            "a cross target must not inherit the host interpreter",
        )
        with zipfile.ZipFile(self.out / WHEEL_NAME) as archive:
            self.assertEqual(
                archive.read("demo-0.1.0.data/scripts/demo-cli"), b"demo-cli"
            )
            self.assertEqual(archive.read("demo/_bin/helper"), b"helper")

    def test_maturin_default_profile_is_mirrored_when_soldr_profile_is_disabled(
        self,
    ) -> None:
        _env.set_value(EnvKey.SOLDR_PEP517_PROFILE, "none")
        wheel_call = self._build(self.backend._hook_build_wheel)[0]
        self.assertEqual(wheel_call.command[-1], "--release")
        self.assertEqual(wheel_call.pyo3_python, sys.executable)
        editable_command = self._build(self.backend._hook_build_editable)[0].command
        self.assertNotIn("--release", editable_command)
        self.assertNotIn("--profile", editable_command)

    def test_manifest_path_follows_tool_maturin(self) -> None:
        (self.root / "pyproject.toml").write_text(
            PYPROJECT.replace(
                'module-name = "demo._native"',
                'module-name = "demo._native"\nmanifest-path = "crates/demo/Cargo.toml"',
            ),
            encoding="utf-8",
        )
        command = self._build(self.backend._hook_build_wheel, {"profile": "release"})[
            0
        ].command
        manifest = command[command.index("--manifest-path") + 1]
        self.assertEqual(
            Path(manifest), self.root.resolve() / "crates" / "demo" / "Cargo.toml"
        )
        self.assertEqual(command[-2:], ["--profile", "release"])

    def test_build_sdist_patches_the_trimmed_workspace(self) -> None:
        # soldr#3239 / zackees/soldr#3444: `build_sdist` must patch a
        # maturin-trimmed root Cargo.toml back so `demo-cli` (no Cargo
        # dependency edge to the `demo` extension crate named by
        # `manifest-path`) survives as a workspace member.
        (self.root / "pyproject.toml").write_text(
            PYPROJECT.replace('package = "demo"', 'package = "demo-cli"'),
            encoding="utf-8",
        )
        sdist_name = "demo-0.1.0.tar.gz"

        def maturin(cmd: list[str], *, env: dict[str, str]) -> None:
            del env
            self.assertEqual(maturin_subcommand(cmd), "write-sdist")
            root_cargo = '[workspace]\nmembers = [\n    "crates/demo",\n]\n'
            extension_cargo = '[package]\nname = "demo"\n'
            cli_cargo = '[package]\nname = "demo-cli"\n\n[[bin]]\nname = "demo-cli"\npath = "src/main.rs"\n'
            with tarfile.open(self.out / sdist_name, "w:gz") as archive:
                for name, text in (
                    ("demo-0.1.0/Cargo.toml", root_cargo),
                    ("demo-0.1.0/crates/demo/Cargo.toml", extension_cargo),
                    ("demo-0.1.0/crates/demo-cli/Cargo.toml", cli_cargo),
                ):
                    data = text.encode("utf-8")
                    info = tarfile.TarInfo(name)
                    info.size = len(data)
                    archive.addfile(info, io.BytesIO(data))

        result = self.backend._hook_build_sdist(
            self._deps(maturin), str(self.out), None
        )
        self.assertEqual(result, sdist_name)
        with tarfile.open(self.out / sdist_name, "r:gz") as archive:
            extracted = archive.extractfile("demo-0.1.0/Cargo.toml")
            assert extracted is not None
            text = extracted.read().decode("utf-8")
        import tomllib

        parsed = tomllib.loads(text)
        self.assertIn("crates/demo-cli", parsed["workspace"]["members"])
        self.assertIn("crates/demo", parsed["workspace"]["members"])

    def test_no_backend_function_is_shadowed_by_a_sibling_module(self) -> None:
        """Importing `soldr.<name>` rebinds the package attribute `<name>`.

        A backend function named like a sibling module is replaced by that
        module the first time the submodule loads, so a second hook call in the
        same process fails with "'module' object is not callable".
        """
        siblings = {path.stem for path in SRC.glob("*.py")} - {"__init__"}
        shadowed = sorted(
            name
            for name in siblings
            if isinstance(getattr(self.backend, name, None), types.FunctionType)
        )
        self.assertEqual(shadowed, [])

    def test_delegate_backend_and_bundle_bins_are_mutually_exclusive(self) -> None:
        delegate: Any = types.ModuleType("pep517_bundle_delegate")
        delegate.build_wheel = lambda *_args, **_kwargs: WHEEL_NAME
        (self.root / "pyproject.toml").write_text(
            PYPROJECT.replace(
                "[tool.soldr.pep517]\n",
                '[tool.soldr.pep517]\ndelegate-backend = "pep517_bundle_delegate"\n',
            ),
            encoding="utf-8",
        )
        with mock.patch.dict(sys.modules, {"pep517_bundle_delegate": delegate}):
            with self.assertRaises(RuntimeError) as raised:
                self.backend._hook_build_wheel(self._deps(), str(self.out), None, None)
        self.assertIn("bundle-bins", str(raised.exception))

    def test_projects_without_bundle_bins_are_untouched(self) -> None:
        (self.root / "pyproject.toml").write_text(
            "[project]\nname = 'demo'\n", encoding="utf-8"
        )
        self.assertEqual(self._build(self.backend._hook_build_wheel), [])
        with zipfile.ZipFile(self.out / WHEEL_NAME) as archive:
            self.assertFalse(any(".data/" in name for name in archive.namelist()))


class SdistWorkspacePatchTest(unittest.TestCase):
    """soldr#3239 / zackees/soldr#3444: reproduce and fix the sdist-then-wheel
    failure when a `bundle-bins` package isn't a Cargo dependency of the
    extension crate, so maturin's trimmed sdist workspace drops it."""

    def setUp(self) -> None:
        tempdir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tempdir, ignore_errors=True)
        self.sdist = tempdir / "demo-0.1.0.tar.gz"

    def _write_sdist(self, *, trimmed: bool) -> None:
        # `trimmed=True` is what maturin's sdist writer produces today for
        # the reported bug: `demo-cli` has no Cargo dependency edge to
        # `demo-py` (the `manifest-path` crate), so it is dropped from
        # `[workspace] members`. `trimmed=False` is the already-fixed shape.
        root_cargo = """\
[workspace]
resolver = "3"
members = [
    "crates/demo-py",
]

[workspace.package]
version = "0.1.0"
edition = "2021"
"""
        if not trimmed:
            root_cargo = root_cargo.replace(
                'members = [\n    "crates/demo-py",\n]',
                'members = [\n    "crates/demo-py",\n    "crates/demo-cli",\n]',
            )
        extension_cargo = """\
[package]
name = "demo-py"
version = "0.1.0"
edition = "2021"
"""
        cli_cargo = """\
[package]
name = "demo-cli"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "demo-cli"
path = "src/main.rs"
"""
        with tarfile.open(self.sdist, "w:gz") as archive:
            for name, text in (
                ("demo-0.1.0/Cargo.toml", root_cargo),
                ("demo-0.1.0/crates/demo-py/Cargo.toml", extension_cargo),
                ("demo-0.1.0/crates/demo-cli/Cargo.toml", cli_cargo),
            ):
                data = text.encode("utf-8")
                info = tarfile.TarInfo(name)
                info.size = len(data)
                archive.addfile(info, io.BytesIO(data))

    def _entries(self) -> Any:
        bundle_bin = _helper().BundleBin
        return [bundle_bin(bin="demo-cli", package="demo-cli")]

    def _root_cargo_toml(self) -> str:
        with tarfile.open(self.sdist, "r:gz") as archive:
            extracted = archive.extractfile("demo-0.1.0/Cargo.toml")
            assert extracted is not None
            return extracted.read().decode("utf-8")

    def test_dropped_package_reproduces_and_is_not_a_workspace_member(self) -> None:
        # RED: this is exactly what maturin's sdist writer produces today --
        # `demo-cli` has no Cargo dependency edge to `demo-py` (the
        # `manifest-path` crate), so it is trimmed from `[workspace] members`
        # even though its files were copied into the sdist. A later
        # `soldr build --package demo-cli --manifest-path
        # <sdist>/crates/demo-py/Cargo.toml` would fail with "package ID
        # specification `demo-cli` did not match any packages", matching the
        # reproduction in zackees/soldr#3444.
        self._write_sdist(trimmed=True)
        import tomllib

        parsed = tomllib.loads(self._root_cargo_toml())
        self.assertNotIn("crates/demo-cli", parsed["workspace"]["members"])

    def test_patch_adds_the_missing_bundle_bins_package(self) -> None:
        self._write_sdist(trimmed=True)
        helper = _helper()
        added = helper.patch_sdist_workspace_members(self.sdist, self._entries())
        self.assertEqual(added, ["crates/demo-cli"])
        import tomllib

        parsed = tomllib.loads(self._root_cargo_toml())
        self.assertIn("crates/demo-cli", parsed["workspace"]["members"])
        self.assertIn("crates/demo-py", parsed["workspace"]["members"])
        # The extension crate's own Cargo.toml is untouched.
        with tarfile.open(self.sdist, "r:gz") as archive:
            extension = archive.extractfile("demo-0.1.0/crates/demo-py/Cargo.toml")
            assert extension is not None
            self.assertIn('name = "demo-py"', extension.read().decode("utf-8"))

    def test_already_present_member_is_left_alone(self) -> None:
        self._write_sdist(trimmed=False)
        helper = _helper()
        added = helper.patch_sdist_workspace_members(self.sdist, self._entries())
        self.assertEqual(added, [])

    def test_no_bundle_bins_entries_is_a_noop(self) -> None:
        self._write_sdist(trimmed=True)
        helper = _helper()
        added = helper.patch_sdist_workspace_members(self.sdist, [])
        self.assertEqual(added, [])
        import tomllib

        parsed = tomllib.loads(self._root_cargo_toml())
        self.assertNotIn("crates/demo-cli", parsed["workspace"]["members"])


if __name__ == "__main__":
    unittest.main()

MUSL_PYPROJECT = """\
[tool.soldr.pep517]
bundle-bins = [
  { bin = "demo-cli", package = "demo", features = ["wheel", "tls/vendored"], linux-libc = "musl" },
  { bin = "helper" },
]
"""


def _elf64(*, interpreter: bytes | None = None, needed: bool = False) -> bytes:
    """A minimal ELF64 image: PT_DYNAMIC (as static-pie keeps), optionally a
    PT_INTERP and a DT_NEEDED entry."""
    import struct

    headers, payload = [], b""
    base = 64 + 56 * (2 if interpreter else 1)
    if interpreter is not None:
        headers.append(
            struct.pack("<IIQQQQQQ", 3, 4, base, 0, 0, len(interpreter) + 1, 0, 1)
        )
        payload += interpreter + b"\0"
    dynamic = (struct.pack("<qQ", 1, 0) if needed else b"") + struct.pack("<qQ", 0, 0)
    headers.append(
        struct.pack("<IIQQQQQQ", 2, 6, base + len(payload), 0, 0, len(dynamic), 0, 8)
    )
    ident = b"\x7fELF" + bytes([2, 1, 1]) + bytes(9)
    header = ident + struct.pack(
        "<HHIQQQIHHHHHH", 3, 62, 1, 0, 64, 0, 0, 64, 56, len(headers), 64, 0, 0
    )
    return header + b"".join(headers) + payload + dynamic


class MuslBundleBinTest(unittest.TestCase):
    """A bundled CLI can carry Cargo features and be a static musl executable
    while the PyO3 extension keeps the interpreter's glibc (bosn)."""

    def setUp(self) -> None:
        self.helper = _helper()

    def _read(self, text: str) -> list[Any]:
        with tempfile.TemporaryDirectory() as raw:
            pyproject = Path(raw) / "pyproject.toml"
            pyproject.write_text(text, encoding="utf-8")
            return self.helper.read_bundle_bins(pyproject)

    def test_features_and_linux_libc_parse_with_and_without_tomllib(self) -> None:
        expected = [
            self.helper.BundleBin(
                bin="demo-cli",
                package="demo",
                features=("wheel", "tls/vendored"),
                linux_libc=self.helper.LinuxLibc.MUSL,
            ),
            self.helper.BundleBin(bin="helper"),
        ]
        self.assertEqual(self._read(MUSL_PYPROJECT), expected)
        with mock.patch.dict(sys.modules, {"tomllib": None}):
            self.assertEqual(self._read(MUSL_PYPROJECT), expected)

    def test_invalid_features_and_libc_are_refused(self) -> None:
        cases = {
            'bundle-bins = [{ bin = "d", features = "wheel" }]': "array of Cargo feature",
            'bundle-bins = [{ bin = "d", features = ["a b"] }]': "array of Cargo feature",
            'bundle-bins = [{ bin = "d", linux-libc = "glibc" }]': "must be one of musl",
        }
        for body, message in cases.items():
            with self.subTest(body=body):
                with self.assertRaises(self.helper.BundleBinsError) as raised:
                    self._read(f"[tool.soldr.pep517]\n{body}\n")
                self.assertIn(message, str(raised.exception))

    def test_command_passes_features_and_retargets_only_linux(self) -> None:
        musl = self.helper.BundleBin(
            bin="demo-cli", features=("wheel",), linux_libc=self.helper.LinuxLibc.MUSL
        )
        plain = self.helper.BundleBin(bin="helper")
        retarget = self.helper.entry_target_args
        self.assertEqual(
            retarget(musl, ["--target", "aarch64-unknown-linux-gnu"]),
            ["--target", "aarch64-unknown-linux-musl"],
        )
        for darwin in (
            ["--target", "aarch64-apple-darwin"],
            ["--target", "x86_64-pc-windows-msvc"],
        ):
            self.assertEqual(retarget(musl, darwin), darwin)
        self.assertEqual(
            retarget(plain, ["--target", "x86_64-unknown-linux-gnu"]),
            ["--target", "x86_64-unknown-linux-gnu"],
        )
        self.assertEqual(retarget(plain, []), [])
        linux_host = self.helper.HostPlatform(platform="linux", machine="x86_64")
        self.assertEqual(
            retarget(musl, [], linux_host), ["--target", "x86_64-unknown-linux-musl"]
        )
        darwin_host = self.helper.HostPlatform(platform="darwin", machine="arm64")
        self.assertEqual(retarget(musl, [], darwin_host), [])
        command = self.helper.cargo_build_command(
            musl,
            manifest_path=None,
            profile_args=["--release"],
            target_args=["--target", "x86_64-unknown-linux-gnu"],
        )
        self.assertEqual(
            command[5:],
            [
                "--features",
                "wheel",
                "--release",
                "--target",
                "x86_64-unknown-linux-musl",
            ],
        )

    def test_a_musl_bin_must_be_static(self) -> None:
        entry = self.helper.BundleBin(
            bin="demo-cli", linux_libc=self.helper.LinuxLibc.MUSL
        )
        command = ["soldr", "build", "--target", "x86_64-unknown-linux-musl"]
        with tempfile.TemporaryDirectory() as raw:
            executable = Path(raw) / "demo-cli"
            message = json.dumps(
                {
                    "reason": "compiler-artifact",
                    "target": {"name": "demo-cli", "kind": ["bin"]},
                    "executable": str(executable),
                }
            )

            def run(argv: Any, **_kwargs: Any) -> Any:
                return subprocess.CompletedProcess(argv, 0, stdout=message)

            executable.write_bytes(_elf64())
            self.assertEqual(
                self.helper.build_bundle_bin(entry, command, {}, run=run), executable
            )
            for image, reason in (
                (
                    _elf64(interpreter=b"/lib64/ld-linux-x86-64.so.2"),
                    "dynamically linked",
                ),
                (_elf64(needed=True), "needs a shared library"),
            ):
                executable.write_bytes(image)
                with self.assertRaises(self.helper.BundleBinsError) as raised:
                    self.helper.build_bundle_bin(entry, command, {}, run=run)
                self.assertIn(reason, str(raised.exception))


class RenameTest(unittest.TestCase):
    """`rename` stages a bin under another name (bosn's `bosn-native` -> `bosn`)."""

    def setUp(self) -> None:
        self.helper = _helper()

    def test_rename_keeps_only_the_windows_suffix(self) -> None:
        entry = self.helper.BundleBin(bin="tool-native", rename="tool")
        self.assertEqual(entry.staged_name(Path("/t/tool-native")), "tool")
        self.assertEqual(entry.staged_name(Path("/t/tool-native.exe")), "tool.exe")
        plain = self.helper.BundleBin(bin="tool.v2")
        self.assertEqual(plain.staged_name(Path("/t/tool.v2")), "tool.v2")
        self.assertEqual(
            self.helper.BundleBin(bin="a.b", rename="c").staged_name(Path("/t/a.b")),
            "c",
        )

    def test_renamed_bin_is_staged_under_its_new_name(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            wheel = Path(raw) / WHEEL_NAME
            _write_wheel(wheel)
            built = Path(raw) / "tool-native"
            built.write_bytes(b"cli")
            entry = self.helper.BundleBin(bin="tool-native", rename="tool")
            self.helper.bundle_into_wheel(wheel, [entry], lambda _entry: built)
            with zipfile.ZipFile(wheel) as archive:
                self.assertEqual(archive.read("demo-0.1.0.data/scripts/tool"), b"cli")
                self.assertNotIn(
                    "demo-0.1.0.data/scripts/tool-native", archive.namelist()
                )

    def test_rename_must_be_a_plain_name(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            pyproject = Path(raw) / "pyproject.toml"
            pyproject.write_text(
                '[tool.soldr.pep517]\nbundle-bins = [{ bin = "t", rename = "../x" }]\n',
                encoding="utf-8",
            )
            with self.assertRaises(self.helper.BundleBinsError) as raised:
                self.helper.read_bundle_bins(pyproject)
        self.assertIn("plain executable name", str(raised.exception))


class MuslBackendTest(_BackendHarness):
    """The backend gives a host-interpreter PyO3 config only to host bins."""

    def setUp(self) -> None:
        super().setUp()
        (self.root / "pyproject.toml").write_text(
            PYPROJECT.replace(
                '{ bin = "demo-cli", package = "demo" }',
                '{ bin = "demo-cli", package = "demo", features = ["wheel"], linux-libc = "musl" }',
            ),
            encoding="utf-8",
        )

    def test_host_wheel_builds_the_musl_bin_without_the_host_interpreter(self) -> None:
        # The host is a fake: a Linux x86_64 machine, whatever this one is.
        calls = self._build(self.backend._hook_build_wheel)
        musl, helper = calls[0], calls[1]
        self.assertEqual(musl.command[-2:], ["--target", "x86_64-unknown-linux-musl"])
        self.assertIn("--features", musl.command)
        self.assertIsNone(musl.pyo3_python, "a musl bin is a cross build for PyO3")
        self.assertEqual(helper.pyo3_python, sys.executable)
        self.assertNotIn("--target", helper.command)

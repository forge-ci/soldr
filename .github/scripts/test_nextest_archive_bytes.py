import json
import tempfile
import unittest
from pathlib import Path

from _script_loader import load_sibling_script

nextest_archive_bytes = load_sibling_script("nextest_archive_bytes")


def _tree(root: Path) -> Path:
    """A miniature extracted archive: two test binaries plus byproducts."""
    deps = root / "target" / "debug" / "deps"
    deps.mkdir(parents=True)
    (deps / "soldr_cli-abc123").write_bytes(b"0" * 4096)
    (deps / "isolated_daemon-def456.exe").write_bytes(b"0" * 2048)
    (deps / "soldr_cli-abc123.d").write_bytes(b"0" * 16)
    (deps / "libsoldr_core-1.rlib").write_bytes(b"0" * 32)
    (root / "target" / "debug" / "build.log").write_bytes(b"0" * 8)
    return root


class ClassificationTests(unittest.TestCase):
    def test_deps_executables_are_test_binaries(self) -> None:
        self.assertTrue(
            nextest_archive_bytes.is_test_binary(
                Path("target/debug/deps/soldr_cli-abc123")
            )
        )
        self.assertTrue(
            nextest_archive_bytes.is_test_binary(
                Path("target/debug/deps/soldr_cli-abc123.exe")
            )
        )

    def test_byproducts_are_not_test_binaries(self) -> None:
        for name in ["soldr_cli-abc.d", "libx-1.rlib", "x.rmeta", "x.pdb", "x.o"]:
            self.assertFalse(
                nextest_archive_bytes.is_test_binary(Path("target/debug/deps") / name),
                name,
            )

    def test_files_outside_deps_are_not_test_binaries(self) -> None:
        """Packaged `soldr` binaries and build-script outputs ride along in
        the archive; counting them would inflate the count without changing
        the byte story soldr#2931 is asking about."""
        self.assertFalse(
            nextest_archive_bytes.is_test_binary(Path("package/soldr.exe"))
        )

    def test_build_dir_layout_executables_are_test_binaries(self) -> None:
        """soldr#5014 / soldr#4777: Cargo build-dir layout places test binaries
        under ``<profile>/build/<pkg>/<hash>/out/<bin>``, not ``deps/``."""
        self.assertTrue(
            nextest_archive_bytes.is_test_binary(
                Path(
                    "target/x86_64-unknown-linux-musl/ci-nextest/build/"
                    "soldr-cli/a1b2c3d4e5f60708/out/broker-a1b2c3d4e5f60708"
                )
            )
        )
        self.assertTrue(
            nextest_archive_bytes.is_test_binary(
                Path(
                    "target/x86_64-pc-windows-msvc/ci-nextest/build/"
                    "soldr-cli/a1b2c3d4e5f60708/out/broker-a1b2c3d4e5f60708.exe"
                )
            )
        )

    def test_build_dir_excludes_build_scripts_and_byproducts(self) -> None:
        base = Path(
            "target/x86_64-unknown-linux-musl/ci-nextest/build/"
            "soldr-cli/a1b2c3d4e5f60708/out"
        )
        for name in [
            "build_script_build",
            "build_script_build-deadbeef",
            "build_script_build.exe",
            "build-script-build",
            "broker-abc.d",
            "broker-abc.pdb",
            "libsoldr.rlib",
            "libsoldr.rmeta",
            "libsoldr.so",
            "libsoldr.a",
            "soldr.lib",
            "soldr.exp",
            "soldr.ilk",
        ]:
            self.assertFalse(
                nextest_archive_bytes.is_test_binary(base / name),
                name,
            )
        # Legacy Cargo build-script OUT_DIR has only one segment between
        # `build/` and `out/` (`build/<pkg>-<hash>/out/<file>`).
        self.assertFalse(
            nextest_archive_bytes.is_test_binary(
                Path("target/debug/build/ring-deadbeef/out/generated_helper")
            )
        )


def _build_dir_tree(
    root: Path,
    *,
    with_metadata: bool = True,
    windows_metadata_paths: bool = False,
) -> Path:
    """Extracted archive using Cargo's #4777 build-dir layout."""
    triple = (
        "x86_64-pc-windows-msvc"
        if windows_metadata_paths
        else "x86_64-unknown-linux-musl"
    )
    ext = ".exe" if windows_metadata_paths else ""
    out_dir = (
        root
        / "target"
        / triple
        / "ci-nextest"
        / "build"
        / "soldr-cli"
        / "0123456789abcdef"
        / "out"
    )
    out_dir.mkdir(parents=True)
    broker_rel = (
        f"{triple}/ci-nextest/build/soldr-cli/0123456789abcdef/"
        f"out/broker-0123456789abcdef{ext}"
    )
    unit_rel = (
        f"{triple}/ci-nextest/build/soldr-cli/0123456789abcdef/"
        f"out/soldr_cli-0123456789abcdef{ext}"
    )
    (out_dir / f"broker-0123456789abcdef{ext}").write_bytes(b"b" * 8192)
    (out_dir / f"soldr_cli-0123456789abcdef{ext}").write_bytes(b"u" * 4096)
    (out_dir / "broker-0123456789abcdef.d").write_bytes(b"d" * 64)
    (out_dir / f"build_script_build{ext}").write_bytes(b"s" * 1024)
    # Non-test binary carried in out/ (authoritative metadata excludes it).
    (out_dir / f"soldr{ext}").write_bytes(b"n" * 2048)

    if with_metadata:
        meta_dir = root / "target" / "nextest"
        meta_dir.mkdir(parents=True)
        if windows_metadata_paths:
            target_dir = r"C:\a\soldr\soldr\target"
            broker_path = target_dir + "\\" + broker_rel.replace("/", "\\")
            unit_path = target_dir + "\\" + unit_rel.replace("/", "\\")
        else:
            target_dir = "/__w/soldr/soldr/target"
            broker_path = broker_rel
            unit_path = f"{target_dir}/{unit_rel}"
        metadata = {
            "rust-build-meta": {"target-directory": target_dir},
            "rust-binaries": {
                "soldr-cli::broker": {
                    "kind": "test",
                    "binary-path": broker_path,
                },
                "soldr-cli": {
                    "kind": "lib",
                    "binary-path": unit_path,
                },
            },
        }
        (meta_dir / "binaries-metadata.json").write_text(
            json.dumps(metadata), encoding="utf-8"
        )
    return root


class BuildDirAttributionTests(unittest.TestCase):
    def test_metadata_authoritatively_classifies_build_dir_binaries(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            summary = nextest_archive_bytes.summarize(
                nextest_archive_bytes.scan(_build_dir_tree(Path(raw))),
                archive_bytes=2048,
            )
        self.assertEqual(summary["test_binary_count"], 2)
        self.assertEqual(summary["test_binary_bytes"], 8192 + 4096)
        paths = [entry["path"] for entry in summary["test_binaries"]]
        self.assertEqual(
            paths,
            [
                "target/x86_64-unknown-linux-musl/ci-nextest/build/soldr-cli/"
                "0123456789abcdef/out/broker-0123456789abcdef",
                "target/x86_64-unknown-linux-musl/ci-nextest/build/soldr-cli/"
                "0123456789abcdef/out/soldr_cli-0123456789abcdef",
            ],
        )
        rendered = nextest_archive_bytes.render_markdown(summary, top=30)
        self.assertIn("broker-0123456789abcdef", rendered)
        self.assertNotIn("build_script_build", rendered)

    def test_metadata_handles_windows_backslash_paths(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            summary = nextest_archive_bytes.summarize(
                nextest_archive_bytes.scan(
                    _build_dir_tree(Path(raw), windows_metadata_paths=True)
                ),
                archive_bytes=2048,
            )
        self.assertEqual(summary["test_binary_count"], 2)
        self.assertEqual(summary["test_binary_bytes"], 8192 + 4096)

    def test_build_dir_fallback_without_metadata_excludes_build_scripts(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            summary = nextest_archive_bytes.summarize(
                nextest_archive_bytes.scan(
                    _build_dir_tree(Path(raw), with_metadata=False)
                ),
                archive_bytes=2048,
            )
        paths = {entry["path"] for entry in summary["test_binaries"]}
        self.assertIn(
            "target/x86_64-unknown-linux-musl/ci-nextest/build/soldr-cli/"
            "0123456789abcdef/out/broker-0123456789abcdef",
            paths,
        )
        self.assertFalse(any("build_script_build" in p for p in paths))
        self.assertFalse(any(p.endswith(".d") for p in paths))

    def test_archive_bytes_flag_works_after_archive_deletion(self) -> None:
        """soldr#4020 removes the compressed .tar.zst after verified reuse
        extraction; passing --archive-bytes preserves the compression ratio."""
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            _build_dir_tree(root / "extracted")
            report = root / "bytes.json"
            status = nextest_archive_bytes.main(
                [
                    "--extract-dir",
                    str(root / "extracted"),
                    "--archive",
                    str(root / "already-removed.tar.zst"),
                    "--archive-bytes",
                    "4096",
                    "--json",
                    str(report),
                ]
            )
            self.assertEqual(status, 0)
            payload = json.loads(report.read_text(encoding="utf-8"))
            self.assertEqual(payload["archive_bytes"], 4096)
            self.assertIsNotNone(payload["extracted_over_archive"])


class SummaryTests(unittest.TestCase):
    def test_totals_and_ordering(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            summary = nextest_archive_bytes.summarize(
                nextest_archive_bytes.scan(_tree(Path(raw))), archive_bytes=1024
            )
        self.assertEqual(summary["test_binary_count"], 2)
        self.assertEqual(summary["test_binary_bytes"], 4096 + 2048)
        self.assertEqual(summary["file_count"], 5)
        sizes = [entry["size"] for entry in summary["test_binaries"]]
        self.assertEqual(sizes, sorted(sizes, reverse=True))
        self.assertGreater(summary["extracted_over_archive"], 0)

    def test_an_empty_tree_does_not_divide_by_zero(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            summary = nextest_archive_bytes.summarize(
                nextest_archive_bytes.scan(Path(raw)), archive_bytes=None
            )
        self.assertEqual(summary["extracted_bytes"], 0)
        self.assertIsNone(summary["extracted_over_archive"])
        self.assertIsNone(summary["test_binary_share"])


class MarkdownTests(unittest.TestCase):
    def test_the_step_summary_names_the_binaries(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            summary = nextest_archive_bytes.summarize(
                nextest_archive_bytes.scan(_tree(Path(raw))), archive_bytes=1024
            )
        rendered = nextest_archive_bytes.render_markdown(summary, top=10)
        self.assertIn("Nextest archive byte attribution", rendered)
        self.assertIn("Test binaries", rendered)
        self.assertIn("soldr_cli-abc123", rendered)


class MainTests(unittest.TestCase):
    def test_main_writes_json_and_summary_and_never_fails(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            _tree(root / "extracted")
            archive = root / "tests.tar.zst"
            archive.write_bytes(b"0" * 512)
            report = root / "bytes.json"
            step_summary = root / "summary.md"
            status = nextest_archive_bytes.main(
                [
                    "--extract-dir",
                    str(root / "extracted"),
                    "--archive",
                    str(archive),
                    "--json",
                    str(report),
                    "--summary",
                    str(step_summary),
                ]
            )
            self.assertEqual(status, 0)
            payload = json.loads(report.read_text(encoding="utf-8"))
            self.assertEqual(payload["test_binary_count"], 2)
            self.assertIn("byte attribution", step_summary.read_text(encoding="utf-8"))

    def test_a_missing_extraction_directory_is_not_fatal(self) -> None:
        """The diagnostic runs with `always()` after a run that may have died
        before extraction. It must never be the reason a lane is red."""
        self.assertEqual(
            nextest_archive_bytes.main(["--extract-dir", "/definitely/not/here"]), 0
        )

    def test_an_empty_extract_dir_argument_is_not_fatal(self) -> None:
        self.assertEqual(nextest_archive_bytes.main(["--extract-dir", ""]), 0)


if __name__ == "__main__":
    unittest.main()

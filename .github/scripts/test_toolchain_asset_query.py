#!/usr/bin/env python3
"""Unit tests for toolchain_asset_query.py."""

from __future__ import annotations

import hashlib
import json
import unittest
import urllib.error
from pathlib import Path
from typing import Any
from unittest import mock

from _script_loader import load_script_module, network_faults

SCRIPT = Path(__file__).with_name("toolchain_asset_query.py")
taq = load_script_module(SCRIPT, "toolchain_asset_query")


def parsed(raw: dict) -> Any:
    return taq.parse_manifest(raw, "https://example.test/manifest.json")


def sample_manifest() -> dict:
    return {
        "kind": "Catalog",
        "tool": "demo",
        "channels": {"latest-stable": "v1.2.3"},
        "releases": [
            {
                "version": "v1.2.3",
                "platforms": [
                    {
                        "platform": {"os": "linux", "arch": "x86_64", "libc": "glibc"},
                        "asset": {
                            "filename": "demo-linux-gnu.tar.xz",
                            "size_bytes": 1,
                            "sha256": "0" * 64,
                            "urls": ["https://example.test/demo-linux-gnu.tar.xz"],
                        },
                    },
                    {
                        "platform": {"os": "linux", "arch": "x86_64", "libc": "musl"},
                        "asset": {
                            "filename": "demo-linux-musl.tar.xz",
                            "size_bytes": 1,
                            "sha256": "1" * 64,
                            "urls": ["https://example.test/demo-linux-musl.tar.xz"],
                        },
                    },
                    {
                        "platform": {"os": "windows", "arch": "x86_64", "abi": "msvc"},
                        "asset": {
                            "filename": "demo-windows.zip",
                            "size_bytes": 1,
                            "sha256": "2" * 64,
                            "urls": ["https://example.test/demo-windows.zip"],
                        },
                    },
                    {
                        "platform": {"os": "darwin", "arch": "universal2"},
                        "asset": {
                            "filename": "demo-darwin-universal2.tar.gz",
                            "size_bytes": 1,
                            "sha256": "3" * 64,
                            "urls": [
                                "https://example.test/demo-darwin-universal2.tar.gz"
                            ],
                        },
                    },
                    {
                        "platform": {"os": "darwin", "arch": "aarch64"},
                        "asset": {
                            "filename": "demo-darwin-arm64.tar.gz",
                            "size_bytes": 3,
                            "sha256": "4" * 64,
                            "parts": [
                                {
                                    "number": 1,
                                    "size_bytes": 1,
                                    "sha256": "5" * 64,
                                    "urls": ["https://example.test/part-1"],
                                },
                                {
                                    "number": 2,
                                    "size_bytes": 2,
                                    "sha256": "6" * 64,
                                    "urls": ["https://example.test/part-2"],
                                },
                            ],
                        },
                    },
                ],
            }
        ],
    }


class ToolchainAssetQueryTests(unittest.TestCase):
    def test_resolve_metadata_follows_verified_root_descriptor(self) -> None:
        catalog = json.dumps(sample_manifest()).encode()
        index = json.dumps(
            {
                "kind": "Index",
                "schema_version": 1,
                "tools": {
                    "demo": {
                        "descriptor": {
                            "url": "generations/source-test/demo/manifest.json",
                            "size_bytes": len(catalog),
                            "sha256": hashlib.sha256(catalog).hexdigest(),
                        }
                    }
                },
            }
        ).encode()
        with mock.patch.object(
            taq, "fetch_bytes", side_effect=[index, catalog]
        ) as fetch:
            metadata = taq.resolve_metadata(
                tool="demo",
                origin="https://example.test/catalogue",
                tool_manifest_url_override=None,
                platform="linux",
                arch="x86_64",
                extra="gnu",
                version="1.2.3",
            )

        self.assertEqual(
            [call.args[0] for call in fetch.call_args_list],
            [
                "https://example.test/catalogue/manifest.json",
                "https://example.test/catalogue/generations/source-test/demo/manifest.json",
            ],
        )
        self.assertEqual(metadata["sha256"], "0" * 64)

    def test_root_descriptor_digest_mismatch_fails_closed(self) -> None:
        index = json.dumps(
            {
                "schema_version": 1,
                "tools": {
                    "demo": {
                        "descriptor": {
                            "url": "demo/manifest.json",
                            "size_bytes": 2,
                            "sha256": "0" * 64,
                        }
                    }
                },
            }
        ).encode()
        with (
            mock.patch.object(taq, "fetch_bytes", side_effect=[index, b"{}"]),
            self.assertRaisesRegex(SystemExit, "sha256 mismatch"),
        ):
            taq.load_tool_manifest("https://example.test", "demo")

    def test_single_multipart_chunk_preserves_multipart_transport(self) -> None:
        manifest = sample_manifest()
        asset = manifest["releases"][0]["platforms"][0]["asset"]
        asset["parts"] = [
            {
                "number": 1,
                "size_bytes": asset["size_bytes"],
                "sha256": asset["sha256"],
                "urls": ["https://example.test/part"],
            }
        ]
        del asset["urls"]
        release = taq.find_release(parsed(manifest), "latest")

        selected = taq.find_asset(
            release, taq.platform_candidates("linux", "x86_64", "gnu")
        )
        self.assertEqual(selected.urls, [])
        self.assertEqual(selected.parts[0].urls, ["https://example.test/part"])

    def test_latest_uses_channel(self) -> None:
        release = taq.find_release(parsed(sample_manifest()), "latest")
        self.assertEqual(release.version, "v1.2.3")

    def test_version_accepts_bare_or_v_prefixed(self) -> None:
        payload = parsed(sample_manifest())
        self.assertEqual(taq.find_release(payload, "1.2.3").version, "v1.2.3")
        self.assertEqual(taq.find_release(payload, "v1.2.3").version, "v1.2.3")

    def test_linux_gnu_prefers_glibc_then_musl(self) -> None:
        candidates = taq.platform_candidates("linux", "x86_64", "gnu")
        self.assertEqual(
            candidates,
            [
                taq.Platform(os="linux", arch="x86_64", libc="glibc"),
                taq.Platform(os="linux", arch="x86_64", libc="musl"),
            ],
        )

    def test_default_linux_prefers_glibc(self) -> None:
        release = taq.find_release(parsed(sample_manifest()), "latest")
        url = taq.find_asset_url(
            release, taq.platform_candidates("linux", "x86_64", None)
        )
        self.assertTrue(url.endswith("demo-linux-gnu.tar.xz"))

    def test_darwin_arch_can_fallback_to_universal2(self) -> None:
        release = taq.find_release(parsed(sample_manifest()), "latest")
        url = taq.find_asset_url(
            release, taq.platform_candidates("darwin", "x86_64", None)
        )
        self.assertTrue(url.endswith("demo-darwin-universal2.tar.gz"))

    def test_json_metadata_includes_digest_and_platform(self) -> None:
        metadata = taq.find_asset(
            taq.find_release(parsed(sample_manifest()), "latest"),
            taq.platform_candidates("linux", "x86_64", "gnu"),
        )
        self.assertEqual(metadata.sha256, "0" * 64)
        self.assertEqual(metadata.platform.libc, "glibc")

    def test_json_metadata_preserves_multipart_transport(self) -> None:
        metadata = taq.find_asset(
            taq.find_release(parsed(sample_manifest()), "latest"),
            taq.platform_candidates("darwin", "aarch64", None),
        )
        self.assertEqual(metadata.urls, [])
        self.assertEqual([part.number for part in metadata.parts], [1, 2])
        with self.assertRaisesRegex(SystemExit, "multipart"):
            taq.find_asset_url(
                taq.find_release(parsed(sample_manifest()), "latest"),
                taq.platform_candidates("darwin", "aarch64", None),
            )

    def test_metadata_rejects_filename_escape_shapes(self) -> None:
        for filename in (
            "../outside.tar.gz",
            "/tmp/outside.tar.gz",
            "nested/outside.tar.gz",
            "nested\\outside.zip",
            "C:\\outside.zip",
            ".",
            "..",
        ):
            manifest = sample_manifest()
            manifest["releases"][0]["platforms"][0]["asset"]["filename"] = filename
            release = taq.find_release(parsed(manifest), "latest")
            with self.assertRaisesRegex(SystemExit, "unsafe filename"):
                taq.find_asset(
                    release,
                    taq.platform_candidates("linux", "x86_64", "gnu"),
                )

    def test_manifest_fetch_rejects_unsafe_url_before_network(self) -> None:
        for url in (
            "http://example.test/manifest.json",
            "https://user:secret@example.test/manifest.json",
        ):
            with self.assertRaisesRegex(SystemExit, "credential-free absolute HTTPS"):
                taq.fetch_json(url)

    def test_manifest_fetch_error_redacts_signed_query(self) -> None:
        secret = "manifest-token-must-not-leak"
        url = f"https://example.test/manifest.json?token={secret}"
        with (
            mock.patch.object(
                taq,
                "HTTP",
                network_faults.canned_client(
                    urllib.error.URLError(f"transport included {secret}")
                ),
            ),
            self.assertRaisesRegex(SystemExit, "network error") as raised,
        ):
            taq.fetch_json(url)
        self.assertNotIn(secret, str(raised.exception))

    def test_default_origin_fails_over_on_404_but_not_on_bad_content(self) -> None:
        origins = ["https://a.example/t", "https://b.example/t"]
        loaded = taq.LoadedManifest(
            "https://b.example/t/demo.json", parsed(sample_manifest())
        )
        calls: list[str] = []

        def unavailable_then_ok(origin: str, _tool: str) -> Any:
            calls.append(origin)
            if origin == origins[0]:
                raise taq.NetworkFetchError("HTTP 404", failover=True)
            return loaded

        with (
            mock.patch.object(
                taq, "toolchain_origins", return_value=origins
            ) as resolve,
            mock.patch.object(
                taq, "load_tool_manifest", side_effect=unavailable_then_ok
            ),
            mock.patch("sys.stderr"),
        ):
            result = taq._load_manifest(  # pylint: disable=protected-access
                tool="demo", origin=None, tool_manifest_url_override=None
            )
        resolve.assert_called_once_with(None)
        self.assertIs(result, loaded)
        self.assertEqual(calls, origins)

        calls.clear()

        def corrupt(origin: str, _tool: str) -> Any:
            calls.append(origin)
            raise SystemExit("catalogue descriptor sha256 mismatch for demo")

        with (
            mock.patch.object(taq, "toolchain_origins", return_value=origins),
            mock.patch.object(taq, "load_tool_manifest", side_effect=corrupt),
            self.assertRaisesRegex(SystemExit, "sha256 mismatch"),
        ):
            taq._load_manifest(  # pylint: disable=protected-access
                tool="demo", origin=None, tool_manifest_url_override=None
            )
        self.assertEqual(calls, origins[:1])

    def test_http_errors_classify_failover(self) -> None:
        for code, failover in ((404, True), (503, True), (403, False)):
            with (
                mock.patch.object(
                    taq,
                    "HTTP",
                    network_faults.canned_client(
                        network_faults.Reply(http_status=code)
                    ),
                ),
                self.assertRaises(taq.NetworkFetchError) as raised,
            ):
                taq.fetch_bytes("https://example.test/manifest.json")
            self.assertEqual(raised.exception.failover, failover, code)


if __name__ == "__main__":
    unittest.main()

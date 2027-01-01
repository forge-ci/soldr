"""Tests for the extracted release support-binary staging gate (soldr#2469)."""

from __future__ import annotations

import hashlib
import io
import json
import tarfile
import zipfile
from dataclasses import dataclass
from pathlib import Path

import pytest
from conftest import load_script_module
from network_faults import Action, Fault, FaultServer, Reply, Script

REPO_ROOT = Path(__file__).parents[1]
SCRIPTS = REPO_ROOT / ".github" / "scripts"
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "auto-release.yml"
CONTRACT = REPO_ROOT / "ci" / "canonical-targets.json"

support = load_script_module(
    SCRIPTS / "fetch_release_support_binaries.py", "fetch_release_support_binaries"
)


NO_REQUESTS = support.HttpClient(
    transport=lambda request, *, timeout: pytest.fail("unexpected download")
)


def publication_fetch(client: object) -> object:
    return support.PublicationFetch(client, "https://example.invalid", float("inf"))


def catalog_of(document: object) -> object:
    return support.ToolCatalog("https://example.invalid/crgx.json", document)


def zip_with(path: str, contents: bytes) -> bytes:
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr(path, contents)
    return buffer.getvalue()


def tar_with(path: str, contents: bytes) -> bytes:
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
        member = tarfile.TarInfo(path)
        member.size = len(contents)
        archive.addfile(member, io.BytesIO(contents))
    return buffer.getvalue()


class TestTargetPlatformMapping:
    def test_every_release_target_has_an_exact_toolchain_mapping(self) -> None:
        targets = json.loads(CONTRACT.read_text(encoding="utf-8"))["targets"]
        for target in targets:
            if target["release"]["status"] != "included":
                continue
            mapping = support.platform_for_target(target["triple"])
            assert mapping.os
            assert mapping.arch

    def test_unknown_target_fails_with_the_target_name(self) -> None:
        with pytest.raises(support.SupportBinaryError, match="made-up-target"):
            support.platform_for_target("made-up-target")

    def test_windows_gets_an_executable_suffix(self) -> None:
        assert support.binary_suffix("x86_64-pc-windows-msvc") == ".exe"
        assert support.binary_suffix("x86_64-unknown-linux-gnu") == ""


class TestCatalogueIntegrity:
    def test_signed_download_failure_never_logs_query_token(
        self, tmp_path: Path, capsys: pytest.CaptureFixture[str]
    ) -> None:
        secret = "release-token-must-not-leak"
        url = f"https://example.invalid/tool.zip?token={secret}"

        with FaultServer({"https://example.invalid/tool.zip": [Fault.RESET]}) as server:
            with pytest.raises(support.SupportBinaryError) as raised:
                support.download_verified(
                    server.client(), [url], "0" * 64, tmp_path / "tool.zip"
                )

        output = capsys.readouterr()
        assert secret in server.request_heads[0]
        for text in (output.out, output.err, str(raised.value), *server.log):
            assert secret not in text

    def test_descriptor_digest_mismatch_is_rejected_before_json_is_trusted(
        self,
    ) -> None:
        url = "https://example.invalid/catalogues/crgx.json"
        index = {
            "tools": {
                "crgx": {
                    "descriptor": {
                        "url": "catalogues/crgx.json",
                        "sha256": "0" * 64,
                    }
                }
            }
        }

        with FaultServer({url: [Reply(b'{"releases": []}')]}) as server:
            fetch = publication_fetch(server.client())
            with pytest.raises(support.SupportBinaryError, match="sha256 mismatch"):
                support.load_tool_catalog(fetch, index, "crgx", "#47")
        assert server.hits[url] == 1

    @pytest.mark.parametrize("digest", ["", "not-a-sha256"])
    def test_missing_or_malformed_descriptor_digest_is_rejected_before_download(
        self, digest: str
    ) -> None:
        index = {
            "tools": {
                "crgx": {
                    "descriptor": {"url": "catalogues/crgx.json", "sha256": digest}
                }
            }
        }

        with pytest.raises(support.SupportBinaryError, match="lacks a valid sha256"):
            support.load_tool_catalog(
                publication_fetch(NO_REQUESTS), index, "crgx", "#47"
            )

    def test_fetch_checks_asset_before_extracting(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        archive = zip_with("bin/crgx", b"crgx")
        catalog = catalog_of(
            {
                "releases": [
                    {
                        "version": "v1.2.3",
                        "platforms": [
                            {
                                "platform": support.platform_for_target(
                                    "x86_64-unknown-linux-gnu"
                                ).to_dict(),
                                "asset": {
                                    "filename": "crgx.zip",
                                    "urls": ["https://example.invalid/crgx.zip"],
                                    "sha256": "0" * 64,
                                    "size_bytes": len(archive),
                                },
                            }
                        ],
                    }
                ]
            }
        )
        monkeypatch.setattr(
            support,
            "extract_archive",
            lambda *_args: pytest.fail("must not extract a digest mismatch"),
        )

        url = "https://example.invalid/crgx.zip"
        with (
            FaultServer({url: [Reply(archive)]}) as server,
            pytest.raises(support.SupportBinaryError, match="sha256 mismatch"),
        ):
            support.fetch_tool(
                client=server.client(),
                loaded=catalog,
                target="x86_64-unknown-linux-gnu",
                tool="crgx",
                version="1.2.3",
                output_dir=tmp_path / "package",
                driver=tmp_path / "soldr",
                issue_url="#47",
                github_env=tmp_path / "github-env",
            )
        assert server.hits[url] == 1


class TestStaging:
    def test_multipart_asset_is_reconstructed_and_verified(
        self, tmp_path: Path
    ) -> None:
        archive = zip_with("release/bin/crgx", b"multipart")
        split = len(archive) // 2
        chunks = [archive[:split], archive[split:]]
        asset = {
            "filename": "crgx.zip",
            "sha256": hashlib.sha256(archive).hexdigest(),
            "size_bytes": len(archive),
            "parts": [
                {
                    "number": number,
                    "sha256": hashlib.sha256(chunk).hexdigest(),
                    "size_bytes": len(chunk),
                    "urls": [f"https://parts.invalid/{number}"],
                }
                for number, chunk in enumerate(chunks, start=1)
            ],
        }
        catalog = {
            "releases": [
                {
                    "version": "v1.2.3",
                    "platforms": [
                        {
                            "platform": support.platform_for_target(
                                "x86_64-unknown-linux-gnu"
                            ).to_dict(),
                            "asset": asset,
                        }
                    ],
                }
            ]
        }
        package = tmp_path / "package"
        package.mkdir()
        github_env = tmp_path / "github-env"
        github_env.touch()

        script: dict[str, list[Action]] = {
            f"https://parts.invalid/{number}": [Reply(chunk)]
            for number, chunk in enumerate(chunks, start=1)
        }
        with FaultServer(script) as server:
            support.fetch_tool(
                client=server.client(),
                loaded=catalog_of(catalog),
                target="x86_64-unknown-linux-gnu",
                tool="crgx",
                version="1.2.3",
                output_dir=package,
                driver=tmp_path / "soldr",
                issue_url="#47",
                github_env=github_env,
            )

        assert (package / "crgx").read_bytes() == b"multipart"

    def test_multipart_part_over_publication_limit_is_rejected(
        self, tmp_path: Path
    ) -> None:
        asset = {
            "filename": "crgx.zip",
            "sha256": "0" * 64,
            "size_bytes": 1,
            "parts": [
                {
                    "number": 1,
                    "sha256": "1" * 64,
                    "size_bytes": support.MAX_PART_BYTES + 1,
                    "urls": ["https://parts.invalid/1"],
                }
            ],
        }

        with pytest.raises(support.SupportBinaryError, match="invalid size_bytes"):
            support.download_catalogued_asset(NO_REQUESTS, asset, tmp_path / "crgx.zip")

    @pytest.mark.parametrize(
        ("field", "value", "message"),
        [
            ("asset_size", 0, "asset has invalid size_bytes"),
            ("asset_size", True, "asset has invalid size_bytes"),
            ("part_number", True, "non-contiguous parts"),
            ("part_size", 0, "part 1 has invalid size_bytes"),
            ("part_size", True, "part 1 has invalid size_bytes"),
        ],
    )
    def test_multipart_requires_exact_positive_integers(
        self,
        field: str,
        value: object,
        message: str,
        tmp_path: Path,
    ) -> None:
        parts = [
            {
                "number": 1,
                "sha256": "1" * 64,
                "size_bytes": 1,
                "urls": ["https://parts.invalid/1"],
            }
        ]
        asset = {
            "filename": "crgx.zip",
            "sha256": "0" * 64,
            "size_bytes": 1,
            "parts": parts,
        }
        if field == "asset_size":
            asset["size_bytes"] = value
        elif field == "part_number":
            parts[0]["number"] = value
        else:
            parts[0]["size_bytes"] = value

        with pytest.raises(support.SupportBinaryError, match=message):
            support.download_catalogued_asset(NO_REQUESTS, asset, tmp_path / "crgx.zip")

    def test_verified_zip_stages_preferred_bin_and_writes_provenance(
        self, tmp_path: Path
    ) -> None:
        archive = zip_with("release/bin/crgx", b"preferred")
        digest = hashlib.sha256(archive).hexdigest()
        platform = support.platform_for_target("x86_64-unknown-linux-gnu").to_dict()
        catalog = {
            "releases": [
                {
                    "version": "v1.2.3",
                    "platforms": [
                        {
                            "platform": platform,
                            "asset": {
                                "filename": "crgx.zip",
                                "urls": [
                                    "https://primary.invalid/crgx.zip",
                                    "https://fallback.invalid/crgx.zip",
                                ],
                                "sha256": digest,
                                "size_bytes": len(archive),
                            },
                        }
                    ],
                }
            ]
        }
        package = tmp_path / "package"
        package.mkdir()
        github_env = tmp_path / "github-env"
        github_env.touch()

        primary, fallback = (
            f"https://{host}.invalid/crgx.zip" for host in ("primary", "fallback")
        )
        with FaultServer({fallback: [Reply(archive)]}) as server:
            support.fetch_tool(
                client=server.client(),
                loaded=catalog_of(catalog),
                target="x86_64-unknown-linux-gnu",
                tool="crgx",
                version="1.2.3",
                output_dir=package,
                driver=tmp_path / "soldr",
                issue_url="#47",
                github_env=github_env,
            )

        assert (package / "crgx").read_bytes() == b"preferred"
        assert server.hits == {primary: 1, fallback: 1}
        assert (
            github_env.read_text(encoding="utf-8")
            == "CRGX_SOURCE_COMMIT=soldr-toolchain:v1.2.3\n"
        )

    def test_cargo_chef_provenance_uses_its_distinct_environment_variable(
        self, tmp_path: Path
    ) -> None:
        github_env = tmp_path / "github-env"
        github_env.touch()

        support.write_source_commit(github_env, "cargo-chef", "v0.1.73")

        assert (
            github_env.read_text(encoding="utf-8")
            == "CARGO_CHEF_SOURCE_COMMIT=soldr-toolchain:v0.1.73\n"
        )


@dataclass(frozen=True)
class Origin:
    """One complete soldr-toolchain publication, tagged by its origin name."""

    name: str

    @property
    def base(self) -> str:
        return f"https://{self.name}.invalid"

    def catalogue_url(self, tool: str) -> str:
        return f"{self.base}/catalogues/{tool}.json"

    def archive_url(self, tool: str) -> str:
        return f"{self.base}/assets/{tool}.zip"

    def script(self) -> Script:
        pins = {
            "crgx": support.CRGX_VERSION,
            "cargo-chef": support.CARGO_CHEF_VERSION,
        }
        served = Script()
        index = support.JsonDict()
        for tool, pin in pins.items():
            archive = zip_with(f"bin/{tool}", f"{tool} from {self.name}".encode())
            version = support.read_pinned_version(REPO_ROOT, pin).removeprefix("v")
            asset = {
                "filename": f"{tool}.zip",
                "urls": [self.archive_url(tool)],
                "sha256": hashlib.sha256(archive).hexdigest(),
                "size_bytes": len(archive),
            }
            platform = support.platform_for_target(TARGET).to_dict()
            release = {
                "version": f"v{version}",
                "platforms": [{"platform": platform, "asset": asset}],
            }
            catalogue = json.dumps({"releases": [release]}).encode()
            index[tool] = {
                "descriptor": {
                    "url": f"catalogues/{tool}.json",
                    "sha256": hashlib.sha256(catalogue).hexdigest(),
                }
            }
            served[self.catalogue_url(tool)] = [Reply(catalogue)]
            served[self.archive_url(tool)] = [Reply(archive)]
        served[f"{self.base}/manifest.json"] = [
            Reply(json.dumps({"tools": index}).encode())
        ]
        return served


TARGET = "x86_64-unknown-linux-gnu"
PRIMARY = Origin("primary")
LEGACY = Origin("legacy")


class TestNetworkFailures:
    """The whole script against a local server that breaks connections."""

    @pytest.fixture
    def run(self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(
            support, "toolchain_origins", lambda _explicit: [PRIMARY.base, LEGACY.base]
        )
        github_env = tmp_path / "github-env"
        github_env.touch()

        def run_script(server: FaultServer) -> int:
            argv = ["--target", TARGET, "--driver", str(tmp_path / "soldr")]
            argv += ["--package-dir", str(tmp_path / "package")]
            argv += ["--github-env", str(github_env)]
            return support.main(argv, server.client())

        return run_script

    @pytest.mark.parametrize(
        "fault",
        [Fault.RESET, Fault.RESET_MID_BODY, Fault.TRUNCATE, Reply(http_status=502)],
    )
    @pytest.mark.parametrize(
        "url",
        [
            f"{PRIMARY.base}/manifest.json",
            PRIMARY.catalogue_url("crgx"),
            PRIMARY.archive_url("crgx"),
        ],
    )
    def test_one_failure_of_any_file_is_survived_on_the_same_origin(
        self, url: str, fault: Action, run, tmp_path: Path
    ) -> None:
        script = PRIMARY.script() | LEGACY.script()
        script[url].insert(0, fault)
        with FaultServer(script) as server:
            assert run(server) == 0
        assert server.hits[url] == 2
        assert not any(LEGACY.base in hit for hit in server.hits)
        assert (tmp_path / "package/crgx").read_bytes() == b"crgx from primary"

    def test_a_dead_catalogue_moves_the_whole_publication(
        self, run, tmp_path: Path
    ) -> None:
        script = PRIMARY.script() | LEGACY.script()
        script[PRIMARY.catalogue_url("cargo-chef")] = [Fault.RESET]
        with FaultServer(script) as server:
            assert run(server) == 0
        for tool in ("crgx", "cargo-chef"):
            staged = (tmp_path / "package" / tool).read_bytes()
            assert staged == f"{tool} from legacy".encode()
            assert server.hits[PRIMARY.archive_url(tool)] == 0

    def test_a_lasting_outage_names_the_failure(
        self, run, capsys: pytest.CaptureFixture[str]
    ) -> None:
        script = PRIMARY.script() | LEGACY.script()
        for origin in (PRIMARY, LEGACY):
            script[origin.catalogue_url("crgx")] = [Fault.RESET]
        with FaultServer(script) as server:
            assert run(server) == 1
        error = capsys.readouterr().err
        assert "GET legacy.invalid/catalogues/crgx.json failed: kind=reset" in error
        assert "attempt=5/5 elapsed=" in error

    def test_a_permanent_404_is_not_retried(self, run) -> None:
        script = PRIMARY.script()
        del script[PRIMARY.archive_url("crgx")]
        with FaultServer(script) as server:
            assert run(server) == 1
        assert server.hits[PRIMARY.archive_url("crgx")] == 1
        assert not server.waits

    @pytest.mark.parametrize(
        "url", [PRIMARY.catalogue_url("crgx"), PRIMARY.archive_url("crgx")]
    )
    def test_a_wrong_digest_is_fatal_without_retry_or_failover(
        self, url: str, run, capsys: pytest.CaptureFixture[str]
    ) -> None:
        script = PRIMARY.script() | LEGACY.script()
        script[url] = [Reply(b"substituted")]
        with FaultServer(script) as server:
            assert run(server) == 1
        assert "sha256 mismatch" in capsys.readouterr().err
        assert server.hits[url] == 1 and not server.waits
        assert not any(LEGACY.base in hit for hit in server.hits)


class TestArchiveSafety:
    def test_zip_path_traversal_is_rejected_before_extraction(
        self, tmp_path: Path
    ) -> None:
        archive = tmp_path / "malicious.zip"
        archive.write_bytes(zip_with("../outside", b"not allowed"))
        extract_dir = tmp_path / "extract"
        extract_dir.mkdir()

        with pytest.raises(support.SupportBinaryError, match="unsafe path"):
            support.extract_archive(
                archive,
                extract_dir,
                "x86_64-unknown-linux-gnu",
                tmp_path / "soldr",
            )

        assert not (tmp_path / "outside").exists()

    def test_tar_path_traversal_is_rejected_before_extraction(
        self, tmp_path: Path
    ) -> None:
        archive = tmp_path / "malicious.tar.gz"
        archive.write_bytes(tar_with("../outside", b"not allowed"))
        extract_dir = tmp_path / "extract"
        extract_dir.mkdir()

        with pytest.raises(support.SupportBinaryError, match="unsafe path"):
            support.extract_archive(
                archive,
                extract_dir,
                "x86_64-unknown-linux-gnu",
                tmp_path / "soldr",
            )

        assert not (tmp_path / "outside").exists()


def test_workflow_invokes_the_script_instead_of_inlining_the_gate() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert ".github/scripts/fetch_release_support_binaries.py" in workflow
    assert "def platform_for_target(target: str)" not in workflow
    assert "def fetch_tool(tool: str, version: str)" not in workflow

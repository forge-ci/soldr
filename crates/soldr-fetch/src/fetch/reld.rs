//! Pinned on-demand bootstrap for the `reld` linker (soldr#3276).
//!
//! `reld` is a host executable used by Cargo's linker invocation. Explicit
//! selection must therefore resolve one verified binary before Cargo starts,
//! rather than relying on ambient `PATH` state.

use std::path::PathBuf;

use crate::core::{SoldrError, SoldrPaths, TargetTriple};
use crate::platform::host::facts::{HostArch, HostOs};

/// The release soldr installs when a project explicitly selects `reld`.
pub const MANAGED_RELD_VERSION: &str = "0.2.3";

/// Explicit local development override. It must name an absolute executable.
pub const RELD_BIN_ENV_VAR: &str = "SOLDR_RELD_BIN";

/// Overrides the `https://github.com/zackees/reld/releases/download` prefix
/// used to build the release download URL. Test-only seam (soldr#3276 §2):
/// lets an integration test point `ensure_reld` at a local HTTP fixture
/// instead of live GitHub, while going through the exact same
/// download -> verify -> extract -> stamp -> reuse path production uses.
/// This does not weaken trust: the sha256 pin is still enforced by
/// `download_and_extract_with_pin`, it is just supplied by the caller
/// instead of the built-in release table (see `ensure_reld_from`).
pub const RELD_BASE_URL_ENV_VAR: &str = "SOLDR_RELD_BASE_URL_OVERRIDE";

pub(crate) struct ReleaseAsset {
    pub(crate) triple: &'static str,
    pub(crate) extension: &'static str,
    pub(crate) sha256: &'static str,
    /// Install directory stem under `bin/` (`<cache_name>-<version>`).
    pub(crate) cache_name: &'static str,
    /// Files extracted flat beside `reld`; the first is the executable.
    pub(crate) files: &'static [&'static str],
}

/// The static musl build: no in-process COFF engine, so reld links COFF
/// through its subprocess bridge. `reld-link` is its link.exe entry point.
const STATIC_FILES: &[&str] = &["reld", "reld-link"];

/// The glibc builds also ship reld's in-process COFF engine
/// (`libllvm_ld.so`, loaded from beside `reld`) and its licences (soldr#4281).
const GLIBC_FILES: &[&str] = &[
    "reld",
    "reld-link",
    "libllvm_ld.so",
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "LICENSE-LLVM.txt",
    "LICENSE-llvm-ld.txt",
    "LICENSE-LIBXML2.txt",
    "LICENSE-MIMALLOC.txt",
    "NOTICE",
    "PROVENANCE-llvm-ld.md",
];

/// reld's macOS builds load the engine as `libllvm_ld.dylib` (soldr#4298).
const MACOS_FILES: &[&str] = &[
    "reld",
    "reld-link",
    "libllvm_ld.dylib",
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "LICENSE-LLVM.txt",
    "LICENSE-llvm-ld.txt",
    "LICENSE-LIBXML2.txt",
    "LICENSE-MIMALLOC.txt",
    "NOTICE",
    "PROVENANCE-llvm-ld.md",
];

/// reld's Windows builds load the engine as `llvm_ld.dll` (soldr#4298).
/// Extensionless names take `.exe` on Windows, so only the licences that
/// carry an extension are listed.
const WINDOWS_FILES: &[&str] = &[
    "reld",
    "reld-link",
    "llvm_ld.dll",
    "LICENSE-LLVM.txt",
    "LICENSE-llvm-ld.txt",
    "LICENSE-LIBXML2.txt",
    "LICENSE-MIMALLOC.txt",
    "PROVENANCE-llvm-ld.md",
];

/// The glibc reld 0.2.3 needs: `reld` uses GLIBC_2.39 symbols.
const GLIBC_FLOOR: (u32, u32) = (2, 39);

fn glibc_at_least(version: Option<&str>, floor: (u32, u32)) -> bool {
    let Some(version) = version else {
        return false;
    };
    let mut parts = version.trim().split('.').map(str::parse::<u32>);
    match (parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= floor,
        _ => false,
    }
}

/// Resolve a verified host executable for an explicit `reld` selection.
pub async fn ensure_reld(paths: &SoldrPaths) -> Result<PathBuf, SoldrError> {
    if let Some(path) = reld_bin_from_env()? {
        return Ok(path);
    }

    let asset = release_asset_for(
        crate::platform::host::facts::os(),
        crate::platform::host::facts::arch(),
        crate::platform::host::facts::glibc_version().as_deref(),
    )?;
    let base_url_override = soldr_core::core::EnvKey::SoldrReldBaseUrlOverride
        .var()
        .ok()
        .filter(|value| !value.trim().is_empty());
    if base_url_override.is_none() {
        // soldr#4319: serve a complete reld bundle from SOLDR_TOOLCHAIN_LOWER
        // before checking writable cache or touching the network.
        let binary = managed_binary_path(paths, &asset);
        for lower_binary in super::toolchain_lower::bin_candidates(paths, &binary) {
            if asset
                .files
                .iter()
                .all(|name| lower_binary.with_file_name(installed_name(name)).is_file())
            {
                return Ok(lower_binary);
            }
        }
        super::toolchain_lower::record_lower_miss(paths, "reld", asset.cache_name, &binary);
    }
    let base_url = base_url_override
        .unwrap_or_else(|| "https://github.com/zackees/reld/releases/download".to_string());
    ensure_reld_from(paths, &base_url, &asset).await
}

/// Core of [`ensure_reld`] with the release base URL and asset (name +
/// pinned sha256) injected, so both production and tests share the exact
/// download/verify/extract/stamp/reuse logic.
pub(crate) async fn ensure_reld_from(
    paths: &SoldrPaths,
    base_url: &str,
    asset: &ReleaseAsset,
) -> Result<PathBuf, SoldrError> {
    ensure_reld_from_with_backoff(paths, base_url, asset, super::retry::FETCH_INITIAL_BACKOFF).await
}

async fn ensure_reld_from_with_backoff(
    paths: &SoldrPaths,
    base_url: &str,
    asset: &ReleaseAsset,
    initial_backoff: std::time::Duration,
) -> Result<PathBuf, SoldrError> {
    let host = TargetTriple::host()?;
    let binary = managed_binary_path(paths, asset);
    // Reuse only a complete install: one from an older soldr kept only
    // `reld`, without `reld-link` or the COFF engine (soldr#4281).
    if asset
        .files
        .iter()
        .all(|name| binary.with_file_name(installed_name(name)).is_file())
    {
        return Ok(binary);
    }
    if asset.files == STATIC_FILES
        && TargetTriple::from_triple(asset.triple).is_ok_and(TargetTriple::is_linux_musl)
    {
        eprintln!(
            "soldr: note: host glibc is older than {}.{} (or unknown); installing the static reld, so COFF links use reld's subprocess bridge (soldr#4281)",
            GLIBC_FLOOR.0, GLIBC_FLOOR.1
        );
    }

    let asset_name = format!(
        "reld-v{MANAGED_RELD_VERSION}-{}.{}",
        asset.triple, asset.extension
    );
    let url = format!("{base_url}/v{MANAGED_RELD_VERSION}/{asset_name}");
    eprintln!("soldr: fetching reld v{MANAGED_RELD_VERSION} ({asset_name})...");
    // This bootstrap bypasses the repository-fetch retry loop.
    let resolved = super::retry::with_backoff_params(
        "reld",
        super::retry::FETCH_ATTEMPTS,
        initial_backoff,
        super::retry::FETCH_TOTAL_BUDGET,
        || {
            super::archive::download_and_extract_with_pin(
                paths,
                asset.cache_name,
                MANAGED_RELD_VERSION,
                &url,
                &host,
                asset.files,
                Some((&asset_name, asset.sha256)),
            )
        },
    )
    .await?;
    if !resolved.is_file() {
        return Err(SoldrError::Archive(format!(
            "reld archive did not produce an executable at {}",
            resolved.display()
        )));
    }
    eprintln!("soldr: downloaded reld v{MANAGED_RELD_VERSION}");
    Ok(resolved)
}

fn reld_bin_from_env() -> Result<Option<PathBuf>, SoldrError> {
    let Some(value) = soldr_core::core::EnvKey::SoldrReldBin.get_os() else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "{RELD_BIN_ENV_VAR} must be an absolute path, got {}",
                path.display()
            ),
        });
    }
    if !path.is_file() {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "{RELD_BIN_ENV_VAR} does not name a file: {}",
                path.display()
            ),
        });
    }
    Ok(Some(path))
}

/// The archive extractor appends the host executable suffix to every
/// extensionless name; payloads such as `libllvm_ld.so` keep theirs.
fn installed_name(name: &str) -> String {
    super::archive::with_binary_ext(name, std::env::consts::EXE_SUFFIX)
}

fn managed_binary_path(paths: &SoldrPaths, asset: &ReleaseAsset) -> PathBuf {
    paths
        .bin
        .join(format!("{}-{MANAGED_RELD_VERSION}", asset.cache_name))
        .join(format!("reld{}", std::env::consts::EXE_SUFFIX))
}

/// The install directory name under `bin/`, the pinned URL and the pinned
/// sha256 for the running host (toolchain asset enumeration).
pub(super) fn managed_host_install() -> Result<(String, String, &'static str), SoldrError> {
    let asset = release_asset_for(
        crate::platform::host::facts::os(),
        crate::platform::host::facts::arch(),
        crate::platform::host::facts::glibc_version().as_deref(),
    )?;
    let name = format!(
        "reld-v{MANAGED_RELD_VERSION}-{}.{}",
        asset.triple, asset.extension
    );
    Ok((
        format!("{}-{MANAGED_RELD_VERSION}", asset.cache_name),
        format!("https://github.com/zackees/reld/releases/download/v{MANAGED_RELD_VERSION}/{name}"),
        asset.sha256,
    ))
}

fn release_asset_for(
    os: HostOs,
    arch: HostArch,
    glibc: Option<&str>,
) -> Result<ReleaseAsset, SoldrError> {
    let asset = match (os, arch) {
        (HostOs::Linux, HostArch::X86_64) if glibc_at_least(glibc, GLIBC_FLOOR) => ReleaseAsset {
            triple: "x86_64-unknown-linux-gnu",
            extension: "tar.gz",
            cache_name: "reld-glibc",
            files: GLIBC_FILES,
            sha256: "33927b4b243c418ce81094ccb0741ddd4d06cf77fc2b56d29d9cc8a6b8ff297d",
        },
        // Prefer the static musl release on Linux x86_64 so the bootstrap does
        // not depend on a runner's glibc version.
        (HostOs::Linux, HostArch::X86_64) => ReleaseAsset {
            triple: "x86_64-unknown-linux-musl",
            extension: "tar.gz",
            cache_name: "reld",
            files: STATIC_FILES,
            sha256: "f65044bdb26a10b273948277c1cd960511f69a0eba9ba9c0c0dfa4e61aed5eb1",
        },
        (HostOs::Linux, HostArch::Aarch64) => ReleaseAsset {
            triple: "aarch64-unknown-linux-gnu",
            extension: "tar.gz",
            cache_name: "reld-glibc",
            files: GLIBC_FILES,
            sha256: "45e89ee11e838f66f37cf6cd5fe35178d296219cd3a0d92172e1740cb75df3f1",
        },
        (HostOs::MacOs, HostArch::X86_64) => ReleaseAsset {
            triple: "x86_64-apple-darwin",
            extension: "tar.gz",
            cache_name: "reld",
            files: MACOS_FILES,
            sha256: "073565e1fff66671ab27bbc83f4fe31b9dd6bcdc2163ce1e06b6eb5f7b185e8f",
        },
        (HostOs::MacOs, HostArch::Aarch64) => ReleaseAsset {
            triple: "aarch64-apple-darwin",
            extension: "tar.gz",
            cache_name: "reld",
            files: MACOS_FILES,
            sha256: "d688c529eda43a18bed4477d0aa5fb7bd1982caf84b2689e850e5f88317e20d8",
        },
        (HostOs::Windows, HostArch::X86_64) => ReleaseAsset {
            triple: "x86_64-pc-windows-msvc",
            extension: "zip",
            cache_name: "reld",
            files: WINDOWS_FILES,
            sha256: "be053e50da77dfecd559d764bd4f3659da3e84a278b425849ee95c5de50f699f",
        },
        (HostOs::Windows, HostArch::Aarch64) => ReleaseAsset {
            triple: "aarch64-pc-windows-msvc",
            extension: "zip",
            cache_name: "reld",
            files: WINDOWS_FILES,
            sha256: "eba79aa6c769fd825f3f842838c88bcbb0bbf5b715c19a16b05c4bd377261a4d",
        },
        (os, arch) => {
            return Err(SoldrError::UnsupportedPlatform(format!(
                "reld v{MANAGED_RELD_VERSION} has no managed asset for host {arch:?} on {os:?}"
            )));
        }
    };
    Ok(asset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::SoldrPaths;
    use kernal_api::archive::streaming;
    use kernal_api::hash::Sha256Hasher;
    use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
    use kernal_api::rt::tokio::net::TcpListener;
    use std::io::Write as _;

    /// Serialised: these tests mutate process env (`SOLDR_TRUST_MODE`,
    /// `SOLDR_CHECKSUMS_FILE`).
    use soldr_core::test_util::TEST_PROCESS_ENV_LOCK as ENV_LOCK;

    fn runtime() -> kernal_api::rt::tokio::runtime::Runtime {
        kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime")
    }

    /// Build a `tar.gz` archive containing one executable named `reld`
    /// (plus the platform's exe suffix) with the given body, mirroring the
    /// on-disk shape a real release asset extracts into.
    fn build_fixture_archive(body: &[u8]) -> Vec<u8> {
        let mut builder = streaming::TarBuilder::new(Vec::new());
        let mut header = streaming::TarHeader::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        let name = format!("reld{}", std::env::consts::EXE_SUFFIX);
        builder
            .append_data(&mut header, &name, body)
            .expect("append fixture reld binary");
        let tar_bytes = builder.into_inner().expect("finish tar");

        let mut gz = streaming::GzEncoder::new(Vec::new(), streaming::GzipCompression::default());
        gz.write_all(&tar_bytes).expect("write tar into gzip");
        gz.finish().expect("finish gzip")
    }

    /// Serve `body` for GET requests. Returns the local HTTP fixture base.
    async fn serve_once(body: Vec<u8>) -> (String, std::sync::Arc<std::sync::atomic::AtomicU32>) {
        serve_with_initial_status(body, "200 OK").await
    }

    async fn serve_with_initial_status(
        body: Vec<u8>,
        initial_status: &'static str,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicU32>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("addr");
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let hits_clone = hits.clone();
        kernal_api::rt::tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let attempt = hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let status = if attempt == 0 {
                    initial_status
                } else {
                    "200 OK"
                };
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{address}"), hits)
    }

    fn fetch_after_initial_status(status: &'static str) -> (Result<PathBuf, SoldrError>, u32) {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let body = build_fixture_archive(b"fixture reld");
        let sha256 = Sha256Hasher::digest(&body).to_hex();
        let asset = ReleaseAsset {
            triple: "test-fixture",
            extension: "tar.gz",
            cache_name: "reld",
            files: &["reld"],
            sha256: Box::leak(sha256.into_boxed_str()),
        };
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let rt = runtime();
        let (base_url, hits) = rt.block_on(serve_with_initial_status(body, status));
        let result = rt.block_on(ensure_reld_from_with_backoff(
            &paths,
            &base_url,
            &asset,
            std::time::Duration::from_millis(10),
        ));
        if let Ok(path) = &result {
            assert_eq!(
                std::fs::read(path).expect("installed reld"),
                b"fixture reld"
            );
        }
        (result, hits.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[test]
    fn ensure_reld_from_retries_504_and_installs_verified_asset() {
        let (result, hits) = fetch_after_initial_status("504 Gateway Timeout");
        assert!(
            result.is_ok(),
            "transient asset failure must recover: {result:?}"
        );
        assert_eq!(
            hits, 2,
            "one failed download followed by one successful download"
        );
    }

    #[test]
    fn ensure_reld_from_does_not_retry_404() {
        let (result, hits) = fetch_after_initial_status("404 Not Found");
        let error = result.expect_err("missing asset must fail");
        assert!(matches!(&error, SoldrError::ReleaseNotFound(_)), "{error}");
        assert!(error.to_string().contains("404"), "{error}");
        assert_eq!(hits, 1, "a missing asset must not be retried");
    }

    /// soldr#3276 §2/§3: `ensure_reld_from` against a local HTTP fixture
    /// (no live GitHub) proves the full download -> verify -> extract ->
    /// stamp -> reuse path, that a second call performs no network access,
    /// and that `SOLDR_TRUST_MODE=strict` passes on the built-in-style pin
    /// supplied here (the pin -- not the trust-mode env var -- is what
    /// `download_and_extract_with_pin` enforces; strict mode must not
    /// additionally require a `SOLDR_CHECKSUMS_FILE` entry for it).
    #[test]
    fn ensure_reld_from_downloads_verifies_and_reuses_without_a_second_fetch() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous_trust_mode = soldr_core::core::EnvKey::SoldrTrustMode.get_os();
        soldr_core::core::EnvKey::SoldrTrustMode.set_var("strict");

        let body = b"#!/bin/sh\necho fake-reld\n".to_vec();
        let sha256 = Sha256Hasher::digest(build_fixture_archive(&body)).to_hex();
        let asset = ReleaseAsset {
            triple: "test-fixture",
            extension: "tar.gz",
            cache_name: "reld",
            files: &["reld"],
            sha256: Box::leak(sha256.into_boxed_str()),
        };

        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());

        let rt = runtime();
        let (base_url, hits) = rt.block_on(serve_once(build_fixture_archive(&body)));

        let first = rt
            .block_on(ensure_reld_from(&paths, &base_url, &asset))
            .expect("first fetch succeeds under strict trust mode with a matching pin");
        assert!(first.is_file(), "resolved reld path must exist: {first:?}");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "first call must hit the network exactly once"
        );

        // Second call reuses the stamped managed install; the server is
        // still listening, so a network hit here would show up in `hits`.
        let second = rt
            .block_on(ensure_reld_from(&paths, &base_url, &asset))
            .expect("second fetch reuses the managed install");
        assert_eq!(second, first);
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "second call must perform no network access"
        );

        match previous_trust_mode {
            Some(value) => soldr_core::core::EnvKey::SoldrTrustMode.set_var(value),
            None => soldr_core::core::EnvKey::SoldrTrustMode.remove_var(),
        }
    }

    /// A pin mismatch is a hard error even under strict mode's default
    /// (permissive) counterpart -- the manifest-style pin passed to
    /// `download_and_extract_with_pin` is always enforced, matching the
    /// "explicit reld never falls back silently" acceptance criterion.
    #[test]
    fn ensure_reld_from_rejects_a_body_that_does_not_match_the_pin() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let body = b"unexpected content".to_vec();
        let asset = ReleaseAsset {
            triple: "test-fixture",
            extension: "tar.gz",
            cache_name: "reld",
            files: &["reld"],
            sha256: "0000000000000000000000000000000000000000000000000000000000000",
        };

        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());

        let rt = runtime();
        let (base_url, _hits) = rt.block_on(serve_once(build_fixture_archive(&body)));

        let result = rt.block_on(ensure_reld_from(&paths, &base_url, &asset));
        assert!(result.is_err(), "sha256 mismatch must be a hard error");
    }

    #[test]
    fn release_assets_cover_supported_hosts_and_prefer_static_linux_x64() {
        let linux = release_asset_for(HostOs::Linux, HostArch::X86_64, None).expect("linux x64");
        assert_eq!(linux.triple, "x86_64-unknown-linux-musl");
        assert_eq!(linux.extension, "tar.gz");
        assert_eq!(linux.sha256.len(), 64);

        let windows =
            release_asset_for(HostOs::Windows, HostArch::Aarch64, None).expect("windows arm");
        assert_eq!(windows.triple, "aarch64-pc-windows-msvc");
        assert_eq!(windows.extension, "zip");

        let mac = release_asset_for(HostOs::MacOs, HostArch::Aarch64, None).expect("mac arm");
        assert_eq!(mac.triple, "aarch64-apple-darwin");
    }

    #[test]
    fn unknown_host_is_rejected() {
        assert!(release_asset_for(HostOs::Linux, HostArch::Unknown("riscv64"), None).is_err());
    }

    /// soldr#4281: only the glibc archives ship `libllvm_ld.so`, reld's
    /// in-process COFF engine. Hosts with glibc >= 2.39 get that archive
    /// and its library; older hosts keep the static build.
    #[test]
    fn linux_x64_with_new_glibc_gets_the_in_process_coff_engine() {
        for glibc in ["2.39", "2.40", "3.0"] {
            let asset = release_asset_for(HostOs::Linux, HostArch::X86_64, Some(glibc)).unwrap();
            assert_eq!(asset.triple, "x86_64-unknown-linux-gnu", "glibc {glibc}");
            assert_eq!(
                asset.sha256,
                "33927b4b243c418ce81094ccb0741ddd4d06cf77fc2b56d29d9cc8a6b8ff297d"
            );
            assert_eq!(asset.files[0], "reld");
            assert!(asset.files.contains(&"libllvm_ld.so"));
            assert!(asset.files.contains(&"LICENSE-LLVM.txt"));
            assert!(asset.files.contains(&"reld-link"));
            assert_ne!(asset.cache_name, "reld", "must not reuse a static install");
        }
    }

    #[test]
    fn linux_x64_with_old_or_unknown_glibc_keeps_the_static_build() {
        for glibc in [None, Some("2.35"), Some("2.38"), Some("garbage")] {
            let asset = release_asset_for(HostOs::Linux, HostArch::X86_64, glibc).unwrap();
            assert_eq!(asset.triple, "x86_64-unknown-linux-musl", "glibc {glibc:?}");
            assert_eq!(asset.files, STATIC_FILES);
            assert!(
                asset.files.contains(&"reld-link"),
                "MSVC links need reld-link"
            );
            assert_eq!(asset.cache_name, "reld");
        }
    }

    #[test]
    fn linux_arm64_glibc_archive_keeps_its_coff_engine() {
        let asset = release_asset_for(HostOs::Linux, HostArch::Aarch64, Some("2.39")).unwrap();
        assert_eq!(asset.triple, "aarch64-unknown-linux-gnu");
        assert!(asset.files.contains(&"libllvm_ld.so"));
        assert_ne!(asset.cache_name, "reld");
    }

    /// The whole file list is extracted flat beside `reld`.
    #[test]
    fn ensure_reld_from_installs_the_coff_engine_beside_reld() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut builder = streaming::TarBuilder::new(Vec::new());
        for (name, body) in [
            ("reld-v0.2.3-x/reld", b"reld".as_slice()),
            ("reld-v0.2.3-x/libllvm_ld.so", b"engine".as_slice()),
            ("reld-v0.2.3-x/LICENSE-LLVM.txt", b"llvm".as_slice()),
        ] {
            let mut header = streaming::TarHeader::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, name, body).unwrap();
        }
        let mut gz = streaming::GzEncoder::new(Vec::new(), streaming::GzipCompression::default());
        gz.write_all(&builder.into_inner().unwrap()).unwrap();
        let body = gz.finish().unwrap();
        let asset = ReleaseAsset {
            triple: "test-fixture",
            extension: "tar.gz",
            sha256: Box::leak(Sha256Hasher::digest(&body).to_hex().into_boxed_str()),
            cache_name: "reld-glibc",
            files: &["reld", "libllvm_ld.so", "LICENSE-LLVM.txt"],
        };
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let rt = runtime();
        let (base_url, _hits) = rt.block_on(serve_once(body));
        let reld = rt
            .block_on(ensure_reld_from(&paths, &base_url, &asset))
            .unwrap();
        assert_eq!(
            reld.file_name().unwrap(),
            format!("reld{}", std::env::consts::EXE_SUFFIX).as_str()
        );
        assert_eq!(
            std::fs::read(reld.with_file_name("libllvm_ld.so")).unwrap(),
            b"engine"
        );
        assert!(reld.with_file_name("LICENSE-LLVM.txt").is_file());
    }

    /// An install from an older soldr that kept only `reld` is completed,
    /// not reused, so `reld-link` and the COFF engine appear.
    #[test]
    fn an_install_missing_listed_files_is_refreshed() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut builder = streaming::TarBuilder::new(Vec::new());
        for name in ["d/reld", "d/reld-link"] {
            let mut header = streaming::TarHeader::new_gnu();
            header.set_size(4);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, name, b"new!".as_slice())
                .unwrap();
        }
        let mut gz = streaming::GzEncoder::new(Vec::new(), streaming::GzipCompression::default());
        gz.write_all(&builder.into_inner().unwrap()).unwrap();
        let body = gz.finish().unwrap();
        let asset = ReleaseAsset {
            triple: "test-fixture",
            extension: "tar.gz",
            sha256: Box::leak(Sha256Hasher::digest(&body).to_hex().into_boxed_str()),
            cache_name: "reld",
            files: &["reld", "reld-link"],
        };
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let old = managed_binary_path(&paths, &asset);
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"old").unwrap();
        let rt = runtime();
        let (base_url, hits) = rt.block_on(serve_once(body));
        let reld = rt
            .block_on(ensure_reld_from(&paths, &base_url, &asset))
            .unwrap();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(reld
            .with_file_name(format!("reld-link{}", std::env::consts::EXE_SUFFIX))
            .is_file());
    }

    /// soldr#4298: reld's macOS and Windows archives ship the in-process
    /// COFF engine too; soldr must install it beside reld, and every listed
    /// name must resolve to a file the archive really contains.
    #[test]
    fn macos_and_windows_assets_install_the_coff_engine() {
        for (os, arch, engine, ext) in [
            (HostOs::MacOs, HostArch::X86_64, "libllvm_ld.dylib", ""),
            (HostOs::MacOs, HostArch::Aarch64, "libllvm_ld.dylib", ""),
            (HostOs::Windows, HostArch::X86_64, "llvm_ld.dll", ".exe"),
            (HostOs::Windows, HostArch::Aarch64, "llvm_ld.dll", ".exe"),
        ] {
            let asset = release_asset_for(os, arch, None).unwrap();
            assert_eq!(&asset.files[..2], ["reld", "reld-link"], "{os:?} {arch:?}");
            assert!(asset.files.contains(&engine), "{os:?} {arch:?}");
            assert!(asset.files.contains(&"LICENSE-LLVM.txt"), "{os:?} {arch:?}");
            for name in asset.files {
                let installed = super::super::archive::with_binary_ext(name, ext);
                let is_exe = *name == "reld" || *name == "reld-link";
                assert!(
                    is_exe || installed == *name,
                    "{os:?}: data file {name} would be looked up as {installed}"
                );
            }
        }
    }
}

//! Exact compiler ABI and content pins from soldr-toolchain#243.
use super::{archive, manifest_lookup, toolchain_lower, trust::sha256_of};
use crate::core::{SoldrError, SoldrPaths, TargetTriple};
use std::path::{Path, PathBuf};

/// Part of the run-trampoline fingerprint even before the first download.
pub const PINS: &str = include_str!("forge-pins.json");
const TOOL: &str = "rustc-codegen-forge";

/// The plugin's file name inside a bundle, as the host's dynamic loader
/// names it (soldr-toolchain#257, soldr#5161).
fn lib(host: &str) -> Option<&'static str> {
    let parsed = TargetTriple::from_triple(host).ok()?;
    if parsed.is_linux_gnu() {
        Some("librustc_codegen_forge.so")
    } else if parsed.is_darwin() {
        Some("librustc_codegen_forge.dylib")
    } else if parsed.is_windows_msvc() {
        Some("rustc_codegen_forge.dll")
    } else {
        None
    }
}

#[derive(serde::Deserialize)]
struct Pin {
    /// Upstream Forge release the catalogue bundle was produced from.
    /// Kept in the pin row so the asset name can never disagree with the
    /// digests beside it (soldr#5147).
    version: String,
    host: String,
    commit: String,
    archive: String,
    plugin: String,
}

fn pin(host: &str, commit: &str) -> Option<Pin> {
    let pins: Vec<Pin> = serde_json::from_str(PINS).expect("Forge pins");
    pins.into_iter()
        .find(|p| p.host == host && p.commit == commit)
}

/// The soldr-toolchain catalogue name of a pin's bundle and its cache identity.
fn asset_name(pin: &Pin) -> (String, String) {
    let version = format!("{}-{}-{}", pin.version, pin.commit, pin.host);
    let name = format!("{TOOL}-{version}.tar.gz");
    (version, name)
}

fn verify(path: &Path, digest: &str) -> Result<(), SoldrError> {
    if sha256_of(&std::fs::read(path)?) != digest {
        return Err(SoldrError::IntegrityVerification {
            message: format!("Forge plugin SHA-256 mismatch at {}", path.display()),
        });
    }
    Ok(())
}

/// Return the immutable plugin path and digest, or None for an unsupported compiler.
/// A corrupt installation is an error even in auto mode.
pub async fn resolve(
    paths: &SoldrPaths,
    host: &str,
    commit: &str,
) -> Result<Option<(PathBuf, String)>, SoldrError> {
    let (Some(pin), Some(lib)) = (pin(host, commit), lib(host)) else {
        return Ok(None);
    };
    let (version, name) = asset_name(&pin);
    let key = &pin.plugin;
    let dir = paths.bin.join(format!("{TOOL}-{key}"));
    for root in toolchain_lower::bin_candidates(paths, &dir)
        .into_iter()
        .chain([dir.clone()])
    {
        let path = root.join(lib);
        if path.is_file() {
            verify(&path, &pin.plugin)?;
            return Ok(Some((path, pin.plugin)));
        }
    }
    toolchain_lower::record_lower_miss(paths, TOOL, &version, &dir);
    let manifest = manifest_lookup::get_or_fetch().await;
    let rows = manifest.lookup_asset(&name);
    // Offline and restricted catalogues can omit a supported plugin.
    // Only absence permits auto fallback. Never ignore a conflicting pin.
    if rows.is_empty() {
        return Ok(None);
    }
    if rows.len() != 1 || rows[0].sha256 != pin.archive {
        return Err(SoldrError::Catalogue {
            message: format!(
                "expected one verified Forge catalogue entry for {name} with SHA-256 {}",
                pin.archive
            ),
        });
    }
    let path = archive::extract_catalogue_asset_with_pin(
        paths,
        TOOL,
        key,
        rows[0],
        &TargetTriple::from_triple(host)?,
        &[lib, "LICENSE-MIT", "LICENSE-APACHE", "manifest.json"],
    )
    .await?;
    verify(&path, &pin.plugin)?;
    Ok(Some((path, pin.plugin)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_compiler_host_and_payload_are_required() {
        let host = "x86_64-unknown-linux-gnu";
        let commit = "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf";
        assert!(pin(host, commit).is_some());
        assert!(pin(host, &commit[..9]).is_none());
        assert!(pin("x86_64-unknown-linux-musl", commit).is_none());
        let dir =
            kernal_api::fs::TemporaryDirectory::in_directory(std::env::temp_dir(), "forge-test-")
                .unwrap();
        let path = dir.path().join("librustc_codegen_forge.so");
        std::fs::write(&path, b"first").unwrap();
        let digest = sha256_of(b"first");
        verify(&path, &digest).unwrap();
        std::fs::write(&path, b"other").unwrap();
        assert!(verify(&path, &digest).is_err());
    }

    /// soldr-toolchain names the plugin inside each bundle as the host's
    /// loader does (forge_codegen.lib); a mismatch fails extraction.
    #[test]
    fn plugin_file_name_follows_the_host_loader() {
        for (host, name) in [
            ("x86_64-unknown-linux-gnu", "librustc_codegen_forge.so"),
            ("aarch64-unknown-linux-gnu", "librustc_codegen_forge.so"),
            ("aarch64-apple-darwin", "librustc_codegen_forge.dylib"),
            ("x86_64-pc-windows-msvc", "rustc_codegen_forge.dll"),
        ] {
            assert_eq!(lib(host), Some(name), "{host}");
        }
        assert_eq!(lib("x86_64-unknown-linux-musl"), None);
    }

    /// Every pin row names one published bundle of a single upstream
    /// release, and every supported host carries every compiler. A digest
    /// bump that leaves the version behind would make `auto` silently fall
    /// back to LLVM, because the catalogue lookup would miss (soldr#5147).
    #[test]
    fn pins_name_one_release_for_every_host_and_compiler() {
        let pins: Vec<Pin> = serde_json::from_str(PINS).unwrap();
        let version = &pins[0].version;
        assert_eq!(version, "v0.2.3");
        let hosts = [
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "aarch64-apple-darwin",
            "x86_64-pc-windows-msvc",
        ];
        let commits = [
            "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf",
            "58cf8f9c35b355199727627d07ae34a4e2846d67",
            "8eb778d04094d3af4b26580cab327e0413eb1e02",
        ];
        assert_eq!(pins.len(), hosts.len() * commits.len());
        for host in hosts {
            for commit in commits {
                let row = pin(host, commit).expect("pin for every host and compiler");
                assert_eq!(&row.version, version, "{host} {commit}");
                assert_ne!(row.archive, row.plugin);
                assert!(lib(host).is_some(), "{host} has a plugin file name");
                let (cache, name) = asset_name(&row);
                assert_eq!(cache, format!("{version}-{commit}-{host}"));
                assert_eq!(
                    name,
                    format!("rustc-codegen-forge-{version}-{commit}-{host}.tar.gz")
                );
            }
        }
    }
}

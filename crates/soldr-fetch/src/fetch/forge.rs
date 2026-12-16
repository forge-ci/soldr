//! Exact compiler ABI and content pins from soldr-toolchain#243.
use super::{archive, manifest_lookup, toolchain_lower, trust::sha256_of};
use crate::core::{SoldrError, SoldrPaths, TargetTriple};
use std::path::{Path, PathBuf};

/// Part of the run-trampoline fingerprint even before the first download.
pub const PINS: &str = include_str!("forge-pins.json");
const LIB: &str = "librustc_codegen_forge.so";
const TOOL: &str = "rustc-codegen-forge";

#[derive(serde::Deserialize)]
struct Pin {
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

fn verify(path: &Path, digest: &str) -> Result<(), SoldrError> {
    if sha256_of(&std::fs::read(path)?) != digest {
        return Err(SoldrError::Other(format!(
            "Forge plugin SHA-256 mismatch at {}",
            path.display()
        )));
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
    let Some(pin) = pin(host, commit) else {
        return Ok(None);
    };
    let version = format!("v0.2.0-{commit}-{host}");
    let name = format!("{TOOL}-{version}.tar.gz");
    let key = &pin.plugin;
    let dir = paths.bin.join(format!("{TOOL}-{key}"));
    for root in toolchain_lower::bin_candidates(paths, &dir)
        .into_iter()
        .chain([dir.clone()])
    {
        let path = root.join(LIB);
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
        return Err(SoldrError::Other(format!(
            "expected one verified Forge catalogue entry for {name} with SHA-256 {}",
            pin.archive
        )));
    }
    let path = archive::extract_catalogue_asset_with_pin(
        paths,
        TOOL,
        key,
        rows[0],
        &TargetTriple::from_triple(host)?,
        &[LIB, "LICENSE-MIT", "LICENSE-APACHE", "manifest.json"],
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
        let path = dir.path().join(LIB);
        std::fs::write(&path, b"first").unwrap();
        let digest = sha256_of(b"first");
        verify(&path, &digest).unwrap();
        std::fs::write(&path, b"other").unwrap();
        assert!(verify(&path, &digest).is_err());
    }
}

//! Pinned Linux Tailscale distribution used by the tailnet bootstrap.

use std::path::{Path, PathBuf};

use crate::core::{Arch, Os, SoldrError, SoldrPaths, TargetTriple};

const VERSION: &str = "1.104.7";

struct Package {
    arch: &'static str,
    archive: &'static str,
    client: &'static str,
    daemon: &'static str,
}

fn package(target: &TargetTriple) -> Result<Package, SoldrError> {
    match (target.os, target.arch) {
        (Os::Linux, Arch::X86_64) => Ok(Package {
            arch: "amd64",
            archive: "e56693ff74a64f2591b7e819c280635a100aae1ddfb0ef058fcd052b7cd8d16c",
            client: "6ff883f468ded6221ba16a34c09cbf8ba4488bf889bf6575e040684677e1a02c",
            daemon: "38f0ffb0f156ca3ebad33c420bea626933e877be54c38c66cfa155dfa84540af",
        }),
        (Os::Linux, Arch::Aarch64) => Ok(Package {
            arch: "arm64",
            archive: "d6bed2720310b328b861f943d7b4016c5358a9bad60575eb51e8143b79068484",
            client: "362426a7417d85879cb76ae767375b1e839996cc63d5d2ebccd5b8bfdc736ec8",
            daemon: "bd34e19b71fdbb11a6e603ac69af5e4d360ea983d0d9f93ff0a7210afff52ad5",
        }),
        _ => Err(SoldrError::UnsupportedPlatform(format!(
            "tailnet bootstrap does not support {target}"
        ))),
    }
}

#[derive(Debug)]
pub struct Tailscale {
    pub client: PathBuf,
    pub daemon: PathBuf,
}

/// Install the pinned distribution and check both executables, including
/// those from a cached installation, before returning any path to execute.
pub async fn ensure(paths: &SoldrPaths) -> Result<Tailscale, SoldrError> {
    let target = TargetTriple::host()?;
    let package = package(&target)?;
    let asset = format!("tailscale_{VERSION}_{}.tgz", package.arch);
    let url = format!("https://pkgs.tailscale.com/stable/{asset}");
    let client = super::archive::download_and_extract_with_pin(
        paths,
        "tailscale",
        VERSION,
        &url,
        &target,
        &["tailscale", "tailscaled"],
        Some((&asset, package.archive)),
    )
    .await?;
    let daemon = client.with_file_name("tailscaled");
    verify_binary(&client, package.client)?;
    verify_binary(&daemon, package.daemon)?;
    Ok(Tailscale { client, daemon })
}

fn verify_binary(path: &Path, expected: &str) -> Result<(), SoldrError> {
    let actual = kernal_api::hash::sha256_file(path, 128 * 1024 * 1024)?.to_hex();
    if actual == expected {
        return Ok(());
    }
    Err(SoldrError::IntegrityVerification {
        message: format!(
            "tailscale executable SHA-256 mismatch at {} (expected {expected}, got {actual})",
            path.display()
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_a_tampered_executable() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let binary = scratch.path().join("tailscaled");
        let original = b"original executable";
        let pin = super::super::trust::sha256_of(original);
        std::fs::write(&binary, original).unwrap();
        verify_binary(&binary, &pin).unwrap();
        std::fs::write(&binary, b"tampered executable").unwrap();
        assert!(verify_binary(&binary, &pin).is_err());
    }
}

//! Cache complete Rustup-registered lower images keyed by a verified distribution recipe.

use super::{
    acquire, existing, invalid, is_digest, lock_path, maintenance, prepare, seal_tree, stage,
    try_publish, update_stats, walk, Profile,
};
use crate::core::{scope::LOWER_TOOLCHAIN_STAMP, SoldrError};
use crate::fetch::{stream_download, trust::sha256_of};
use crate::platform::fs::{links, permissions};
use crate::platform::host::facts::{os, HostOs};
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);

/// Identity of a complete profile and component set for one verified release.
pub struct RustupImage {
    profile: Profile,
    manifest_hash: String,
}

impl RustupImage {
    /// Look up the release through the configured Rustup distribution origin.
    pub async fn resolve(
        origin: &str,
        channel: &str,
        host: &str,
        profile: &str,
        components: &[String],
        targets: &[String],
    ) -> Result<Self, SoldrError> {
        let url = format!(
            "{}/dist/channel-rust-{channel}.toml",
            origin.trim_end_matches('/')
        );
        let checksum_url = format!("{url}.sha256");
        let client = stream_download::control_http_client("Rustup distribution manifest")?;
        let (manifest, checksum) = kernal_api::rt::tokio::try_join!(
            fetch_text(&client, &url),
            fetch_text(&client, &checksum_url),
        )?;
        let manifest_hash = sha256_of(manifest.as_bytes());
        if checksum.split_whitespace().next() != Some(manifest_hash.as_str()) {
            return Err(invalid("Rustup manifest checksum mismatch").into());
        }
        let parsed: toml::Value = toml::from_str(&manifest).map_err(io::Error::other)?;
        let package = parsed
            .get("pkg")
            .and_then(|packages| packages.get("rustc"))
            .and_then(|package| package.get("target"))
            .and_then(|target| target.get(host))
            .ok_or_else(|| invalid("Rustup manifest has no host compiler archive"))?;
        let archive_hash = ["zst_hash", "xz_hash", "hash"]
            .into_iter()
            .filter_map(|key| package.get(key).and_then(toml::Value::as_str))
            .find(|hash| is_digest(hash))
            .ok_or_else(|| invalid("Rustup manifest has no host compiler checksum"))?;
        let options = serde_json::to_string(&(
            origin,
            channel,
            host,
            profile,
            components,
            targets,
            &manifest_hash,
        ))
        .map_err(io::Error::from)?;
        Ok(Self {
            profile: Profile::new(archive_hash, "rustup-lower/1", options),
            manifest_hash,
        })
    }

    /// Materialize a verified lower image while holding its shared lease.
    pub fn install_from_shared(
        &self,
        root: &Path,
        home: &Path,
        name: &str,
    ) -> Result<Option<i32>, SoldrError> {
        let key = self.profile.key();
        let Ok(lease) = maintenance::try_lease_tree(root, &key, Some(&self.profile)) else {
            return Ok(None);
        };
        install_private(lease.path(), home, name)
    }

    /// Materialize a complete image, invoking Rustup in a private home on a miss.
    /// The installer retains the authority for component verification and registration.
    pub fn install(
        self,
        root: &Path,
        home: &Path,
        name: &str,
        install: impl FnOnce(&Path) -> Result<i32, SoldrError>,
    ) -> Result<Option<i32>, SoldrError> {
        if let Err(error) = prepare(root) {
            eprintln!(
                "soldr: Rustup image cache unavailable at {}: {error}",
                root.display()
            );
            return Ok(None);
        }
        let key = self.profile.key();
        let entry = root.join("v1").join(&key);
        let _lock = match acquire(&lock_path(root, &key)) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => return Err(error.into()),
            Err(error) => {
                eprintln!(
                    "soldr: Rustup image cache unavailable at {}: {error}",
                    root.display()
                );
                return Ok(None);
            }
        };
        let stamp = existing(root, &entry, &key, &self.profile, true)?;
        let hit = stamp.is_some();
        let mut stamp = match stamp {
            Some(stamp) => stamp,
            None => {
                let _staging_lease = super::super::proxy::quota::lease_blocking(root)?;
                let staging = stage(root)?;
                let rustup = kernal_api::fs::TemporaryDirectory::new_in(staging.path())?;
                let status = install(rustup.path())?;
                if status != 0 {
                    return Ok(Some(status));
                }

                // Rustup records the first 20 hex digits of the manifest digest
                // after verifying the full sidecar hash and installing the packages.
                let hash = fs::read_to_string(rustup.path().join("update-hashes").join(name))?;
                if hash.trim() != &self.manifest_hash[..20] {
                    return Err(invalid("Rustup installed a different release manifest").into());
                }
                let source = rustup.path().join("toolchains").join(name);
                if !is_plain_tree(&source)? {
                    return Ok(None);
                }
                let toolchains = staging.path().join("tree/toolchains");
                fs::create_dir_all(&toolchains)?;
                fs::write(source.join(LOWER_TOOLCHAIN_STAMP), b"")?;
                fs::rename(source, toolchains.join(name))?;
                rustup.close()?;
                let stamp = seal_tree(staging.path(), self.profile)?;
                if !try_publish(staging.path(), &entry)? {
                    return install_private(&staging.path().join("tree"), home, name);
                }
                stamp
            }
        };

        let result = install_private(&entry.join("tree"), home, name)?;
        if result.is_none() {
            return Ok(None);
        }
        if hit {
            stamp.last_access = stamp.last_access.max(super::now());
            super::write_json(&entry.join("stamp.json"), &stamp)?;
        }
        update_stats(root, |stats| {
            stats.extract_hits = stats.extract_hits.saturating_add(u64::from(hit));
            stats.extract_misses = stats.extract_misses.saturating_add(u64::from(!hit));
            stats.bytes_materialized = stats.bytes_materialized.saturating_add(stamp.bytes);
        });
        Ok(result)
    }
}

fn install_private(tree: &Path, home: &Path, name: &str) -> Result<Option<i32>, SoldrError> {
    let toolchains = home.join("toolchains");
    fs::create_dir_all(&toolchains)?;
    let destination = toolchains.join(name);
    let staging = kernal_api::fs::TemporaryDirectory::new_in(home)?;
    let source = tree.join("toolchains").join(name);
    copy_private(&source, staging.path())?;
    match fs::rename(staging.path(), &destination) {
        Ok(()) => Ok(Some(0)),
        Err(_) if destination.is_dir() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn fetch_text(client: &kernal_api::http::Client, url: &str) -> Result<String, SoldrError> {
    let safe_url = stream_download::safe_asset_url(url);
    let response = stream_download::send_control_request_with_timeout(
        stream_download::get_request(client, url),
        &safe_url,
        DOWNLOAD_TIMEOUT,
    )
    .await?;
    if response.status() != 200 {
        return Err(SoldrError::network_status(
            response.status(),
            format!("{safe_url}: HTTP {}", response.status()),
        ));
    }
    stream_download::read_control_text(response, &safe_url, DOWNLOAD_TIMEOUT).await
}

fn is_plain_tree(source: &Path) -> Result<bool, SoldrError> {
    let mut supported = true;
    walk(source, source, &mut |_, _, metadata| {
        supported &=
            !links::is_link_or_reparse(metadata) && (metadata.is_dir() || metadata.is_file());
        Ok(())
    })?;
    Ok(supported)
}

fn copy_private(source: &Path, destination: &Path) -> Result<(), SoldrError> {
    walk(source, source, &mut |relative, path, metadata| {
        let target = destination.join(relative);
        if links::is_link_or_reparse(metadata) {
            return Err(invalid("unexpected link in cached Rustup image").into());
        }
        if metadata.is_dir() {
            fs::create_dir_all(&target)?;
        } else {
            kernal_api::platform::fs::copy_file(path, &target)?;
            if os() == HostOs::Windows {
                maintenance::clear_readonly_file(&target, metadata.permissions())?;
            } else {
                let mode = permissions::mode(path).map(|mode| mode | 0o200);
                permissions::restore_mode(&target, mode)?;
            }
        }
        Ok(())
    })
}

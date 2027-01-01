//! A rustup channel manifest turned into a download plan (soldr#4852).
//!
//! rustup has no dry run and no machine-readable plan. What it will download
//! is nevertheless fully determined by the dated channel manifest: for every
//! `[pkg.<name>.target.<triple>]` the manifest gives an `xz_url` and its
//! sha256 (`xz_hash`). This module computes, for a channel, host, profile,
//! components and targets, the archives rustup would fetch.
//!
//! [`plan_from_manifest`] is pure: manifest text in, plan out, no network.
//! [`fetch_manifest`] is the one function here that touches the network.
//!
//! The plan exists so archives can be fetched ahead of rustup (soldr#4853).
//! That is safe even if this plan is wrong: rustup keys its download cache
//! by content hash, so an archive rustup does not want is never read. A
//! mistaken plan wastes bytes; it cannot corrupt an install. rustup remains
//! the installer.

use serde::Serialize;

use crate::core::{Sha256Hex, SoldrError, TargetSpec};

use super::stream_download::{
    asset_http_client, get_request, send_asset_request, stream_response_to_temp_file,
    ASSET_HEADER_TIMEOUT, ASSET_IDLE_TIMEOUT,
};

/// The public Rust dist server. `RUSTUP_DIST_SERVER` replaces this prefix,
/// in the manifest URL and in every archive URL, exactly as rustup does.
pub const PUBLIC_DIST_SERVER: &str = "https://static.rust-lang.org";

/// Version of the [`RustupPlan`] JSON shape.
pub const PLAN_SCHEMA_VERSION: u32 = 1;

/// What to plan for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRequest {
    pub channel: String,
    /// Host triple the toolchain runs on.
    pub host: TargetSpec,
    /// rustup profile; `None` means `minimal`, which is what soldr installs.
    pub profile: Option<String>,
    /// Components beyond the profile (`clippy`, `rustfmt`, `rust-src`, ...).
    pub components: Vec<String>,
    /// Extra targets whose `rust-std` to install.
    pub targets: Vec<TargetSpec>,
}

/// One archive rustup would download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedArchive {
    pub package: String,
    pub target: String,
    pub url: String,
    /// Validated sha256 of the `.tar.xz`; also the file name rustup uses for it
    /// under `<RUSTUP_HOME>/downloads/`.
    pub sha256: Sha256Hex,
}

/// The archives for one request, in install order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RustupPlan {
    pub schema_version: u32,
    pub channel: String,
    /// The manifest's own `date`.
    pub manifest_date: Option<String>,
    pub host: String,
    pub profile: String,
    pub archives: Vec<PlannedArchive>,
}

fn dist_root(dist_server: Option<&str>) -> &str {
    dist_server
        .map(|server| server.trim_end_matches('/'))
        .filter(|server| !server.is_empty())
        .unwrap_or(PUBLIC_DIST_SERVER)
}

/// The channel manifest URL for `channel`: `nightly-2026-08-15` is the dated
/// `dist/2026-08-15/channel-rust-nightly.toml`; `stable`, `beta`, `nightly`
/// and versions (`1.85.0`) are `dist/channel-rust-<channel>.toml`. A channel
/// carrying a host suffix is rejected: pass the bare channel.
pub fn manifest_url(channel: &str, dist_server: Option<&str>) -> Result<String, SoldrError> {
    let root = dist_root(dist_server);
    let (name, date) = match channel.split_once('-') {
        None => (channel, None),
        Some((name, date)) => (name, Some(date)),
    };
    let is_date = |date: &str| {
        let parts: Vec<&str> = date.split('-').collect();
        parts.len() == 3
            && [4, 2, 2]
                .iter()
                .zip(&parts)
                .all(|(len, part)| part.len() == *len && part.bytes().all(|b| b.is_ascii_digit()))
    };
    let is_version = name.split('.').count() >= 2
        && name
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    match (name, date) {
        ("stable" | "beta" | "nightly", None) => {
            Ok(format!("{root}/dist/channel-rust-{name}.toml"))
        }
        ("stable" | "beta" | "nightly", Some(date)) if is_date(date) => {
            Ok(format!("{root}/dist/{date}/channel-rust-{name}.toml"))
        }
        (_, None) if is_version => Ok(format!("{root}/dist/channel-rust-{name}.toml")),
        _ => Err(SoldrError::InvalidConfiguration {
            message: format!(
                "cannot derive a channel manifest URL from `{channel}`; expected stable, beta, \
                 nightly, <name>-YYYY-MM-DD or a version such as 1.85.0"
            ),
        }),
    }
}

fn table<'a>(value: &'a toml::Value, path: &[&str]) -> Option<&'a toml::Value> {
    path.iter().try_fold(value, |value, key| value.get(key))
}

/// A manifest rename (`clippy` -> `clippy-preview`), or the name unchanged.
fn renamed(manifest: &toml::Value, name: &str) -> String {
    table(manifest, &["renames", name, "to"])
        .and_then(toml::Value::as_str)
        .unwrap_or(name)
        .to_string()
}

/// `(pkg, target)` pairs listed under `pkg.rust.target.<host>.<list>`.
fn rust_pairs(manifest: &toml::Value, host: &str, list: &str) -> Vec<(String, String)> {
    table(manifest, &["pkg", "rust", "target", host, list])
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some((
                entry.get("pkg")?.as_str()?.to_string(),
                entry.get("target")?.as_str()?.to_string(),
            ))
        })
        .collect()
}

/// Compute the plan from manifest text. Pure.
///
/// - The profile's components are those of `[profiles].<profile>` that the
///   host's `rust` package lists as a component (so `rust-mingw` drops out
///   on Linux), each with the target the manifest gives it.
/// - An extra component may be a component or an extension of the host's
///   `rust` package; a host-specific build wins over a `*` one.
/// - Each extra target adds its `rust-std`.
///
/// Anything the manifest does not offer for this host is an error naming it,
/// never a silently shorter plan.
pub fn plan_from_manifest(
    manifest_text: &str,
    request: &PlanRequest,
    dist_server: Option<&str>,
) -> Result<RustupPlan, SoldrError> {
    let fail = |message: String| SoldrError::Catalogue {
        message: format!("rustup plan: {message}"),
    };
    let manifest: toml::Value = toml::from_str(manifest_text)
        .map_err(|error| fail(format!("channel manifest is not valid TOML: {error}")))?;
    let host_owned = request.host.triple();
    let host = host_owned.as_str();
    let profile = request.profile.as_deref().unwrap_or("minimal");
    let components = rust_pairs(&manifest, host, "components");
    if components.is_empty() {
        return Err(fail(format!(
            "the manifest for {} has no `rust` package for host {host}",
            request.channel
        )));
    }
    let mut selectable = components.clone();
    selectable.extend(rust_pairs(&manifest, host, "extensions"));

    let profile_names = table(&manifest, &["profiles", profile])
        .and_then(toml::Value::as_array)
        .ok_or_else(|| fail(format!("the manifest has no profile `{profile}`")))?;
    let mut wanted: Vec<(String, String)> = Vec::new();
    let mut want = |pair: (String, String)| {
        if !wanted.contains(&pair) {
            wanted.push(pair);
        }
    };
    for name in profile_names.iter().filter_map(toml::Value::as_str) {
        let name = renamed(&manifest, name);
        for pair in components.iter().filter(|(pkg, _)| *pkg == name) {
            want(pair.clone());
        }
    }
    for component in &request.components {
        let name = renamed(&manifest, component);
        let pair = selectable
            .iter()
            .find(|(pkg, target)| *pkg == name && target == host)
            .or_else(|| {
                selectable
                    .iter()
                    .find(|(pkg, target)| *pkg == name && target == "*")
            })
            .ok_or_else(|| {
                fail(format!(
                    "component `{component}` is not available for {} on {host}",
                    request.channel
                ))
            })?;
        want(pair.clone());
    }
    for target in &request.targets {
        let target_triple = target.triple();
        let pair = ("rust-std".to_string(), target_triple.clone());
        if !selectable.contains(&pair) {
            return Err(fail(format!(
                "target `{target_triple}` has no rust-std for {} on {host}",
                request.channel
            )));
        }
        want(pair);
    }

    let root = dist_root(dist_server);
    let mut archives = Vec::with_capacity(wanted.len());
    for (package, target) in wanted {
        archives.push(resolve_planned_archive(
            &manifest,
            &request.channel,
            root,
            package,
            target,
        )?);
    }
    Ok(RustupPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        channel: request.channel.clone(),
        manifest_date: manifest
            .get("date")
            .and_then(toml::Value::as_str)
            .map(str::to_string),
        host: host_owned,
        profile: profile.to_string(),
        archives,
    })
}

fn resolve_planned_archive(
    manifest: &toml::Value,
    channel: &str,
    root: &str,
    package: String,
    target: String,
) -> Result<PlannedArchive, SoldrError> {
    let entry = table(manifest, &["pkg", &package, "target", &target]);
    let text = |key: &str| {
        entry
            .and_then(|entry| entry.get(key))
            .and_then(toml::Value::as_str)
    };
    let available = entry
        .and_then(|entry| entry.get("available"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false);
    let (Some(url), Some(sha256), true) = (text("xz_url"), text("xz_hash"), available) else {
        return Err(SoldrError::Catalogue {
            message: format!(
                "rustup plan: {package} for {target} is not available in the manifest for {channel}"
            ),
        });
    };
    let url = match url.strip_prefix(PUBLIC_DIST_SERVER) {
        Some(rest) => format!("{root}{rest}"),
        None => url.to_string(),
    };
    let sha256 = Sha256Hex::parse_ascii_case_insensitive(sha256).map_err(|_| {
        SoldrError::IntegrityVerification {
            message: format!(
                "rustup plan: {package} for {target} in {channel} has invalid xz_hash `{sha256}`"
            ),
        }
    })?;
    Ok(PlannedArchive {
        package,
        target,
        url,
        sha256,
    })
}

/// The sha256 a `.sha256` sidecar names: its first whitespace-separated token.
pub fn sidecar_digest(sidecar: &str) -> Option<&str> {
    sidecar
        .split_whitespace()
        .next()
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
}

async fn fetch_text(url: &str) -> Result<(String, String), SoldrError> {
    let client = asset_http_client("rustup channel manifest")?;
    let response = send_asset_request(get_request(&client, url), url, ASSET_HEADER_TIMEOUT)
        .await
        .map_err(|error| {
            error.map_network_message(|message| {
                format!("rustup plan: GET {url}: network error: {message}")
            })
        })?;
    let downloaded = stream_response_to_temp_file(response, url, ASSET_IDLE_TIMEOUT).await?;
    let text =
        std::fs::read_to_string(downloaded.path()).map_err(|error| SoldrError::Catalogue {
            message: format!("rustup plan: {url} is not text: {error}"),
        })?;
    Ok((text, downloaded.sha256().to_string()))
}

/// Download the channel manifest at `url` and check it against its
/// `.sha256` sidecar, as rustup does. A mismatch is an error.
pub async fn fetch_manifest(url: &str) -> Result<String, SoldrError> {
    let (manifest, digest) = fetch_text(url).await?;
    let (sidecar, _) = fetch_text(&format!("{url}.sha256")).await?;
    let expected = sidecar_digest(&sidecar).ok_or_else(|| SoldrError::IntegrityVerification {
        message: format!("rustup plan: {url}.sha256 does not contain a sha256"),
    })?;
    if !expected.eq_ignore_ascii_case(&digest) {
        return Err(SoldrError::IntegrityVerification {
            message: format!(
                "rustup plan: {url} has sha256 {digest}, but its .sha256 sidecar says {expected}"
            ),
        });
    }
    Ok(manifest)
}

/// Fetch the manifest for `request.channel` and plan from it.
pub async fn fetch_plan(
    request: &PlanRequest,
    dist_server: Option<&str>,
) -> Result<RustupPlan, SoldrError> {
    let url = manifest_url(&request.channel, dist_server)?;
    let manifest = fetch_manifest(&url).await?;
    plan_from_manifest(&manifest, request, dist_server)
}

#[cfg(test)]
#[path = "rustup_plan_tests.rs"]
mod tests;

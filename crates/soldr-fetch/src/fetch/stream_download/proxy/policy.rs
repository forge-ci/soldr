//! The fleet and standalone URL-cache policy format.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_yaml_ng::Mapping;

use super::routes::{Route, Routes};

const DEFAULT_GC_INTERVAL: u64 = 900;
const GIB: u64 = 1 << 30;
const DEFAULT_MAX_BYTES: u64 = 300 * GIB;
pub(super) const DEFAULT_TIER: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quotas {
    pub tiers: BTreeMap<String, u64>,
    pub interval_secs: u64,
    pub tree_max_bytes: Option<u64>,
}

impl Default for Quotas {
    fn default() -> Self {
        Self {
            tiers: BTreeMap::new(),
            interval_secs: DEFAULT_GC_INTERVAL,
            tree_max_bytes: None,
        }
    }
}

#[derive(Deserialize)]
struct Fleet {
    url_cache: UrlCache,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UrlCache {
    version: Option<u64>,
    listen: Option<std::net::SocketAddr>,
    storage: Option<Storage>,
    quota_gib: Option<u64>,
    tree_max_bytes: Option<u64>,
    gc_interval_s: Option<u64>,
    #[serde(default)]
    tiers: BTreeMap<String, Tier>,
    routes: Mapping,
    #[serde(default)]
    hosts: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Storage {
    path: PathBuf,
    device: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tier {
    max_bytes: u64,
}

pub fn tier_store<'a>(root: &'a Path, tier: Option<&str>) -> std::borrow::Cow<'a, Path> {
    match tier {
        Some(tier) if tier != DEFAULT_TIER => {
            std::borrow::Cow::Owned(root.join("tiers").join(tier))
        }
        _ => std::borrow::Cow::Borrowed(root),
    }
}

pub(super) fn parse(text: &str) -> Result<Routes, String> {
    let Fleet { url_cache } = serde_yaml_ng::from_str(text).map_err(|error| error.to_string())?;
    let version = url_cache.version.unwrap_or(0);
    if !matches!(url_cache.version, None | Some(1)) {
        return Err(format!(
            "unsupported proxy policy version {version} (expected 1)"
        ));
    }
    if url_cache.version.is_none()
        && (!url_cache.tiers.is_empty() || url_cache.tree_max_bytes.is_some())
    {
        return Err("tiers require proxy policy version 1".to_owned());
    }
    if url_cache.listen.is_some_and(|address| address.port() == 0) {
        return Err("listen must specify a nonzero port".to_owned());
    }
    if let Some(storage) = url_cache.storage {
        if storage.path.as_os_str().is_empty() || storage.device != "nvme" {
            return Err("storage requires a path and device: nvme".to_owned());
        }
    }
    if url_cache.tree_max_bytes == Some(0) {
        return Err("tree_max_bytes must be positive".to_owned());
    }
    let interval_secs = url_cache.gc_interval_s.unwrap_or(DEFAULT_GC_INTERVAL);
    if u32::try_from(interval_secs).is_err() || interval_secs == 0 {
        return Err("gc_interval_s must be a positive 32-bit number of seconds".to_owned());
    }
    let mut tiers = BTreeMap::new();
    for (name, tier) in url_cache.tiers {
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || name.starts_with('-')
            || tier.max_bytes == 0
        {
            return Err(format!(
                "invalid tier {name:?}: use a lowercase name and positive max_bytes"
            ));
        }
        tiers.insert(name, tier.max_bytes);
    }
    if let Some(gib) = url_cache.quota_gib {
        let bytes = gib
            .checked_mul(GIB)
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| "quota_gib must be positive and fit in bytes".to_owned())?;
        if tiers.insert(DEFAULT_TIER.to_owned(), bytes).is_some() {
            return Err("quota_gib conflicts with tiers.default".to_owned());
        }
    }
    parse_routes(
        url_cache.routes,
        url_cache.hosts,
        url_cache.version.is_some(),
        Quotas {
            tiers,
            interval_secs,
            tree_max_bytes: url_cache.tree_max_bytes,
        },
    )
}

fn parse_routes(
    route_table: Mapping,
    host_table: BTreeMap<String, String>,
    versioned: bool,
    mut quotas: Quotas,
) -> Result<Routes, String> {
    let mut routes = Vec::new();
    let mut hosts = std::collections::BTreeSet::new();
    for (name, value) in route_table {
        let name = name
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "route names must be nonempty strings".to_owned())?;
        let route: Route =
            serde_yaml_ng::from_value(value).map_err(|error| format!("route {name:?}: {error}"))?;
        if !route.prefix.split_once('/').is_some_and(|(host, _)| {
            host.contains('.')
                && host.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'.' | b'-')
                })
        }) {
            return Err(format!(
                "route {name:?} prefix must be a host followed by a slash"
            ));
        }
        if let Some(tier) = &route.tier {
            if !versioned || !quotas.tiers.contains_key(tier) {
                return Err(format!("route {name:?} references unknown tier {tier:?}"));
            }
        } else if versioned && !quotas.tiers.contains_key(DEFAULT_TIER) {
            return Err(format!(
                "route {name:?} must name a tier or define tiers.default"
            ));
        }
        let (host, _) = route
            .prefix
            .split_once('/')
            .expect("validated route prefix");
        if host_table
            .get(host)
            .is_some_and(|route_name| route_name == name)
        {
            hosts.insert(host.to_owned());
        }
        routes.push(route);
    }
    if hosts.len() != host_table.len() {
        return Err("hosts must map an origin hostname to a route for that origin".to_owned());
    }
    if routes.is_empty() {
        return Err("routes must contain at least one entry".to_owned());
    }
    if versioned {
        // Unmatched requests that carry an explicit digest use the root store.
        quotas
            .tiers
            .entry(DEFAULT_TIER.to_owned())
            .or_insert(DEFAULT_MAX_BYTES);
    }
    Ok(Routes {
        routes,
        hosts,
        quotas,
    })
}

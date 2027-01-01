//! Compiled-in offline fallback `toolchain-channels.v1.json` manifest and
//! version-comparison helpers (soldr#5421, soldr#5422).

use std::cmp::Ordering;

use kernal_api::hash::Sha256Hasher;

use super::ToolchainChannelsManifest;

/// Compiled-in offline fallback manifest so airgapped/offline hosts resolve
/// cleanly without network access.
///
/// Kept aligned with `known_tools` (`cargo-dylint`/`dylint-link` 6.8.0,
/// `DYLINT_DRIVER_NIGHTLY = nightly-2026-11-13`, `cargo-nextest` 0.9.140,
/// `cargo-chef` 0.1.73) and includes the legacy 6.6.0 and
/// `6.2.0-nightly-2026-08-15` bundles so multi-bundle workspaces resolve cleanly offline too.
const EMBEDDED_TOOLCHAIN_CHANNELS_JSON: &str = r#"{
  "schema_version": 1,
  "revision": "embedded-2027-01-01",
  "default_channel": "floating",
  "channels": {
    "floating": {
      "rust": {
        "channel": "1.100.1",
        "msrv_train": "1.100"
      },
      "dylint_bundle": "6.8.0-nightly-2026-11-13",
      "tools": {
        "cargo_nextest": "0.9.140",
        "cargo_chef": "0.1.73"
      }
    },
    "canary": {
      "rust": {
        "channel": "1.101.0",
        "msrv_train": "1.101"
      },
      "dylint_bundle": "6.8.0-nightly-2026-11-13",
      "tools": {
        "cargo_nextest": "0.9.140",
        "cargo_chef": "0.1.73"
      }
    }
  },
  "dylint_bundles": {
    "6.8.0-nightly-2026-11-13": {
      "cargo_dylint_version": "6.8.0",
      "dylint_link_version": "6.8.0",
      "dylint_linting_version": "6.8.0",
      "dylint_testing_version": "6.8.0",
      "nightly": "nightly-2026-11-13",
      "rustc_release": "1.102.0-nightly",
      "min_supported_rust_train": "1.98",
      "max_supported_rust_train": "1.102",
      "status": "active",
      "driver_assets": {}
    },
    "6.6.0-nightly-2026-11-13": {
      "cargo_dylint_version": "6.6.0",
      "dylint_link_version": "6.6.0",
      "dylint_linting_version": "6.6.0",
      "dylint_testing_version": "6.6.0",
      "nightly": "nightly-2026-11-13",
      "rustc_release": "1.102.0-nightly",
      "min_supported_rust_train": "1.98",
      "max_supported_rust_train": "1.102",
      "status": "legacy",
      "driver_assets": {}
    },
    "6.2.0-nightly-2026-08-15": {
      "cargo_dylint_version": "6.2.0",
      "dylint_link_version": "6.2.0",
      "dylint_linting_version": "6.2.0",
      "dylint_testing_version": "6.2.0",
      "nightly": "nightly-2026-08-15",
      "rustc_release": "1.99.0-nightly",
      "min_supported_rust_train": "1.95",
      "max_supported_rust_train": "1.99",
      "status": "legacy",
      "driver_assets": {}
    }
  }
}"#;

/// Raw JSON text of the compiled-in offline default manifest.
#[must_use]
pub const fn embedded_toolchain_channels_json() -> &'static str {
    EMBEDDED_TOOLCHAIN_CHANNELS_JSON
}

/// Parsed and validated compiled-in offline default manifest.
#[must_use]
pub fn embedded_toolchain_channels_manifest() -> ToolchainChannelsManifest {
    ToolchainChannelsManifest::parse_and_validate(EMBEDDED_TOOLCHAIN_CHANNELS_JSON.as_bytes())
        .expect("embedded toolchain-channels.v1.json must always be valid")
}

/// Lowercase hex SHA-256 digest of the compiled-in offline default manifest.
#[must_use]
pub fn embedded_toolchain_channels_sha256() -> String {
    sha256_hex(EMBEDDED_TOOLCHAIN_CHANNELS_JSON.as_bytes())
}

/// Compute lowercase hex SHA-256 of arbitrary bytes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256Hasher::digest(bytes))
}

/// Choose the newer of two three-part semver channels (`max_semver(a, b)`).
///
/// Used on offline/floating fallback so an older compiled-in or stale-cached
/// floor never downgrades a repository below its own `rust-toolchain.toml`
/// floor. If either side is not a three-part semver string, returns `candidate`.
#[must_use]
pub fn max_semver_channel(candidate: &str, floor: &str) -> String {
    match compare_three_part(candidate, floor) {
        Some(Ordering::Less) => floor.trim().to_string(),
        Some(Ordering::Equal | Ordering::Greater) | None => candidate.trim().to_string(),
    }
}

/// Strip an optional host triple suffix from a dated nightly channel
/// (`nightly-YYYY-MM-DD[-<host>]` -> `nightly-YYYY-MM-DD`).
#[must_use]
pub fn canonical_dated_nightly(channel: &str) -> &str {
    channel
        .get(..18)
        .filter(|prefix| prefix.starts_with("nightly-"))
        .unwrap_or(channel)
}

/// Compare two `major.minor` (or `major.minor.patch[-suffix]`) strings by
/// `(major, minor)`.
#[must_use]
pub fn compare_major_minor(left: &str, right: &str) -> Option<Ordering> {
    Some(parse_major_minor(left)?.cmp(&parse_major_minor(right)?))
}

/// Extract `(major, minor)` from `"1.101"`, `"1.101.0"`, or `"1.102.0-nightly"`.
#[must_use]
pub fn parse_major_minor(raw: &str) -> Option<(u32, u32)> {
    let head = raw.trim().split('-').next()?;
    let mut parts = head.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Extract `"major.minor"` train string from a release channel.
#[must_use]
pub fn major_minor_train(raw: &str) -> Option<String> {
    let (major, minor) = parse_major_minor(raw)?;
    Some(format!("{major}.{minor}"))
}

pub(super) fn compare_three_part(left: &str, right: &str) -> Option<Ordering> {
    Some(parse_three_part(left)?.cmp(&parse_three_part(right)?))
}

pub(super) fn parse_three_part(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

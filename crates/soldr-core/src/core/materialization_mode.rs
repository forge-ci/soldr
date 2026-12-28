//! Cache-hit delivery mode resolution for the embedded zccache service.
//!
//! Resolves the `ZCCACHE_MODE` (`AUTO`, `LINK`, `COPY`, `REFLINK`, or
//! `REFLINK_OR_LINK_OR_COPY`) forwarded to the cargo child process.
//!
//! # Precedence
//! 1. `SOLDR_ZCCACHE_MODE` (also populated by `--zccache-mode`).
//! 2. `[zccache] mode` in `config.toml`.
//! 3. Caller's `ZCCACHE_MODE` (forwarded unchanged for explicit modes).
//! 4. Unset.
//!
//! When the resolved mode is `AUTO` or unset, soldr probes the
//! `(cache_dir, target_dir)` pair once via
//! `soldr_platform::fs::delivery_probe::probe_delivery_capability` and emits an
//! explicit `REFLINK` or `COPY` (hardlink-capable pairs resolve to `COPY` so
//! rustc never attempts to overwrite read-only store inodes). Explicit `LINK`,
//! `COPY`, `REFLINK`, and `REFLINK_OR_LINK_OR_COPY` values are forwarded
//! unchanged; see [`ResolvedZccacheMode::child_env_value`] and
//! [`child_env_value_for`].
//!
//! Unlike [`crate::core::jobs`], unrecognized values at any tier fail before
//! the build starts so delivery-mode guarantees are never silently downgraded.

use serde::Deserialize;
use std::fmt;

/// soldr's own spelling of the mode knob. `--zccache-mode` publishes it.
pub const SOLDR_ZCCACHE_MODE_ENV_VAR: &str = "SOLDR_ZCCACHE_MODE";

/// The variable zccache itself reads, per request.
pub const ZCCACHE_MODE_ENV_VAR: &str = "ZCCACHE_MODE";

/// How the embedded zccache delivers a cache hit to its output path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZccacheMode {
    /// zccache's own default. As of zccache 1.15.0 this means reflink, else
    /// an independent copy, for Rust outputs — it never hardlinks a Rust
    /// artifact (zccache#1791/#1792); C/C++ outputs keep the older
    /// reflink → hardlink → copy chain. Soldr's resolver never injects
    /// `AUTO` itself: it probes the cache-to-target directory pair once and
    /// injects the concrete [`Self::Reflink`], [`Self::Link`], or
    /// [`Self::Copy`] answer instead (soldr#3440), whether the resolved
    /// mode was `AUTO` or nothing was configured at all.
    Auto,
    /// Hardlink eligible outputs.
    Link,
    /// Always an independent, writable byte copy.
    Copy,
    /// An independent copy-on-write clone; a copy where the volume cannot.
    Reflink,
    /// Reflink, else hardlink (when the output may share an inode), else
    /// copy — the former meaning of `AUTO` before zccache#1792, now its own
    /// explicit spelling. Ships in zccache 1.15.0; soldr accepts and
    /// forwards it unchanged as an explicit user/soldr value but never
    /// injects it itself.
    ReflinkOrLinkOrCopy,
}

impl ZccacheMode {
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::Link,
        Self::Copy,
        Self::Reflink,
        Self::ReflinkOrLinkOrCopy,
    ];

    /// The canonical spelling zccache documents and soldr injects.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::Link => "LINK",
            Self::Copy => "COPY",
            Self::Reflink => "REFLINK",
            Self::ReflinkOrLinkOrCopy => "REFLINK_OR_LINK_OR_COPY",
        }
    }

    /// Case- and whitespace-insensitive. Empty means unset (`Ok(None)`);
    /// anything else that is not a mode is [`UnknownZccacheMode`].
    pub fn parse(raw: &str) -> Result<Option<Self>, UnknownZccacheMode> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Self::ALL
            .into_iter()
            .find(|mode| trimmed.eq_ignore_ascii_case(mode.as_str()))
            .map(Some)
            .ok_or(UnknownZccacheMode)
    }
}

/// A value that names none of the five modes. [`resolve_zccache_mode_from`]
/// attaches the offending tier and value as [`InvalidZccacheMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownZccacheMode;

impl fmt::Display for ZccacheMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `[zccache]` section of `config.toml`.
///
/// ```toml
/// [zccache]
/// mode = "reflink"
/// ```
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct ZccacheModeConfig {
    /// Cache-hit delivery mode. `None` falls through to the next tier.
    #[serde(default)]
    pub mode: Option<String>,
    /// Size cap for the embedded zccache artifact store, in gibibytes
    /// (soldr#4028, soldr#5768). `None` (the default) and `0` defer to
    /// zccache's volume-aware dynamic budget (5% of the volume, clamped to
    /// 40–200 GiB); any positive value sets an explicit fixed GiB cap. The
    /// `ZCCACHE_CACHE_SIZE_BYTES` / `ZCCACHE_CACHE_SIZE_PERCENT` env vars
    /// outrank this key.
    #[serde(default)]
    pub max_size_gb: Option<u64>,
}

/// Default embedded zccache artifact-store cap in GiB (soldr#4028, soldr#5768).
/// `0` delegates unset `[zccache].max_size_gb` to zccache's volume-aware
/// dynamic budget (5% of volume capacity, clamped to 40–200 GiB) so large
/// multi-worktree workstations are not artificially crushed to 25 GiB and
/// forced into mid-build mass evictions. Explicit positive `max_size_gb` values
/// in `config.toml` still take precedence.
pub const DEFAULT_ZCCACHE_MAX_SIZE_GB: u64 = 0;

impl ZccacheModeConfig {
    /// Configured artifact-store cap in bytes. `None` means "defer to
    /// zccache's dynamic volume-aware default" (unset or `max_size_gb = 0`).
    pub fn max_size_bytes(&self) -> Option<u64> {
        match self.max_size_gb.unwrap_or(DEFAULT_ZCCACHE_MAX_SIZE_GB) {
            0 => None,
            gb => Some(gb.saturating_mul(1024 * 1024 * 1024)),
        }
    }
}

/// Where a resolved mode came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZccacheModeSource {
    SoldrEnv,
    Config,
    ZccacheEnv,
}

impl ZccacheModeSource {
    pub fn describe(self) -> &'static str {
        match self {
            Self::SoldrEnv => "SOLDR_ZCCACHE_MODE (or --zccache-mode)",
            Self::Config => "config.toml [zccache].mode",
            Self::ZccacheEnv => "ZCCACHE_MODE",
        }
    }

    /// Whether soldr owns this value and must put it on the cargo child.
    /// The user's own `ZCCACHE_MODE` already reaches zccache unaided.
    pub fn soldr_owned(self) -> bool {
        !matches!(self, Self::ZccacheEnv)
    }
}

/// The resolved mode plus where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedZccacheMode {
    pub mode: ZccacheMode,
    pub source: ZccacheModeSource,
}

impl ResolvedZccacheMode {
    /// The value soldr must set as `ZCCACHE_MODE` on the cargo child, if
    /// any. `probe` is called at most once, and only when the resolved mode
    /// is [`ZccacheMode::Auto`]: an explicit `LINK`/`COPY`/`REFLINK`/
    /// `REFLINK_OR_LINK_OR_COPY` never needs to probe the filesystem to
    /// decide. `probe` must return one of [`ZccacheMode::Reflink`],
    /// [`ZccacheMode::Link`], or [`ZccacheMode::Copy`] — the caller (the
    /// cache-to-target delivery capability probe) never has a reason to
    /// answer `Auto` or `ReflinkOrLinkOrCopy`.
    ///
    /// `AUTO` is decided regardless of `self.source`: even the user's own
    /// literal `ZCCACHE_MODE=AUTO` means "let the tool decide", so soldr's
    /// probed answer applies there too (zccache#1792). Any other mode keeps
    /// the original rule: only a soldr-owned source is injected; the user's
    /// own explicit `ZCCACHE_MODE` already reaches zccache unaided.
    pub fn child_env_mode(self, probe: impl FnOnce() -> ZccacheMode) -> Option<ZccacheMode> {
        if self.mode == ZccacheMode::Auto {
            return Some(probe());
        }
        self.source.soldr_owned().then_some(self.mode)
    }

    pub fn child_env_value(self, probe: impl FnOnce() -> ZccacheMode) -> Option<&'static str> {
        self.child_env_mode(probe).map(ZccacheMode::as_str)
    }
}

/// [`ResolvedZccacheMode::child_env_mode`], extended to the "nothing
/// configured at all" case: unset also means "soldr decides" (zccache#1792).
pub fn child_env_mode_for(
    resolved: Option<ResolvedZccacheMode>,
    probe: impl FnOnce() -> ZccacheMode,
) -> Option<ZccacheMode> {
    match resolved {
        None => Some(probe()),
        Some(resolved) => resolved.child_env_mode(probe),
    }
}

/// [`ResolvedZccacheMode::child_env_value`], extended to the "nothing
/// configured at all" case: unset also means "soldr decides" (zccache#1792).
/// `probe` is called at most once, only when a probe-driven decision is
/// actually needed.
pub fn child_env_value_for(
    resolved: Option<ResolvedZccacheMode>,
    probe: impl FnOnce() -> ZccacheMode,
) -> Option<&'static str> {
    child_env_mode_for(resolved, probe).map(ZccacheMode::as_str)
}

/// A configured value that is not one of the five modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidZccacheMode {
    pub source: ZccacheModeSource,
    pub value: String,
}

impl fmt::Display for InvalidZccacheMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = ZccacheMode::ALL
            .iter()
            .map(|mode| mode.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        write!(
            f,
            "soldr: invalid {} value {:?}: expected one of {names}",
            self.source.describe(),
            self.value
        )
    }
}

impl std::error::Error for InvalidZccacheMode {}

/// Resolve the mode from an explicit set of inputs. Pure, so the precedence
/// is unit-testable without touching the process environment.
pub fn resolve_zccache_mode_from(
    soldr_env: Option<&str>,
    config: Option<&str>,
    zccache_env: Option<&str>,
) -> Result<Option<ResolvedZccacheMode>, InvalidZccacheMode> {
    let tiers = [
        (soldr_env, ZccacheModeSource::SoldrEnv),
        (config, ZccacheModeSource::Config),
        (zccache_env, ZccacheModeSource::ZccacheEnv),
    ];
    for (value, source) in tiers {
        let Some(value) = value else { continue };
        match ZccacheMode::parse(value) {
            Ok(Some(mode)) => return Ok(Some(ResolvedZccacheMode { mode, source })),
            Ok(None) => continue,
            Err(UnknownZccacheMode) => {
                return Err(InvalidZccacheMode {
                    source,
                    value: value.to_string(),
                })
            }
        }
    }
    Ok(None)
}

/// [`resolve_zccache_mode_from`] against the live environment and the
/// caller's parsed config.
pub fn resolve_zccache_mode(
    config: Option<&str>,
) -> Result<Option<ResolvedZccacheMode>, InvalidZccacheMode> {
    let soldr = crate::core::EnvKey::SoldrZccacheMode.var().ok();
    let zccache = crate::core::EnvKey::ZccacheMode.var().ok();
    resolve_zccache_mode_from(soldr.as_deref(), config, zccache.as_deref())
}

#[cfg(test)]
#[path = "materialization_mode_tests.rs"]
mod tests;

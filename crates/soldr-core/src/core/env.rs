//! Central typed environment-variable registry (soldr#4200).
//!
//! Every environment-variable key soldr owns or reads is declared once here via
//! [`env_keys!`], generating [`EnvKey`], [`EnvKey::ALL`], typed accessors,
//! child-process [`CommandEnvExt`] helpers, and the deterministic JSON schema
//! exported by `soldr env list --json` (compatible with `ci-lint` rule GEN-035).

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use super::env_flag::{flag, flag_value, foreign_flag, foreign_flag_value, is_off_value};

/// Who defines the variable's value space (mirrors `core::env_flag` and GEN-035).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvOwner {
    /// Defined by soldr or its embedded zccache (`SOLDR_*`, `ZCCACHE_*`).
    Owned,
    /// Defined by an external tool or platform (`RUSTUP_*`, `CARGO_*`, `CI`, ...).
    Foreign,
}

impl EnvOwner {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owned => "owned",
            Self::Foreign => "foreign",
        }
    }
}

/// Whether the variable is part of soldr's user-facing surface or internal plumbing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvVisibility {
    Public,
    Internal,
}

impl EnvVisibility {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Internal => "internal",
        }
    }
}

/// Declared value type for schema export and live validation (`soldr env list`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvValueKind {
    Bool,
    String,
    Path,
    Int,
    Float,
    DurationSecs,
    DurationMs,
    List,
    Enum,
}

impl EnvValueKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::String => "string",
            Self::Path => "path",
            Self::Int => "int",
            Self::Float => "float",
            Self::DurationSecs => "duration_secs",
            Self::DurationMs => "duration_ms",
            Self::List => "list",
            Self::Enum => "enum",
        }
    }
}

/// Verdict-key classification for environment variables (soldr#4952).
///
/// Every [`EnvKey`] carries an explicit classification so a new `SOLDR_*` or
/// `ZCCACHE_*` setting cannot silently perturb verdict keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VerdictKeyClass {
    /// Affects check semantics directly; hashed verbatim.
    Semantic,
    /// Carries a machine/checkout path; normalized against known roots before hashing.
    Path,
    /// Scheduling, logging, diagnostics, or runtime plumbing; never enters a verdict key.
    Ignore,
}

impl VerdictKeyClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Semantic => "semantic",
            Self::Path => "path",
            Self::Ignore => "ignore",
        }
    }
}

/// Static metadata for one declared [`EnvKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvKeyMeta {
    pub name: &'static str,
    pub symbol: &'static str,
    pub kind: EnvValueKind,
    pub default: Option<&'static str>,
    pub owner: EnvOwner,
    pub visibility: EnvVisibility,
    pub help: &'static str,
}

/// Typed parse failure returned by [`EnvKey::get`] and [`EnvKey::validate_raw`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid value for {name}={raw:?} (expected {expected})", name = self.key.name())]
pub struct EnvParseError {
    pub key: EnvKey,
    pub raw: String,
    pub expected: &'static str,
}

/// Parse an environment variable's raw string into a typed Rust value.
pub trait EnvValue: Sized {
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError>;
}

impl EnvValue for bool {
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        match key.meta().owner {
            EnvOwner::Foreign => Ok(foreign_flag_value(raw)),
            EnvOwner::Owned => {
                if flag_value(raw) {
                    Ok(true)
                } else if is_off_value(raw) {
                    Ok(false)
                } else {
                    Err(EnvParseError {
                        key,
                        raw: raw.to_string(),
                        expected: "1/true/yes/on or 0/false/no/off",
                    })
                }
            }
        }
    }
}

impl EnvValue for String {
    fn parse_env(_key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        Ok(raw.to_string())
    }
}

impl EnvValue for PathBuf {
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        if raw.trim().is_empty() {
            return Err(EnvParseError {
                key,
                raw: raw.to_string(),
                expected: "non-empty path",
            });
        }
        Ok(PathBuf::from(raw))
    }
}

macro_rules! impl_int_env_value {
    ($($ty:ty => $label:literal),* $(,)?) => {
        $(
            impl EnvValue for $ty {
                fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
                    raw.trim().parse::<$ty>().map_err(|_| EnvParseError {
                        key,
                        raw: raw.to_string(),
                        expected: $label,
                    })
                }
            }
        )*
    };
}

impl_int_env_value!(
    u16 => "unsigned 16-bit integer",
    u32 => "unsigned 32-bit integer",
    u64 => "unsigned 64-bit integer",
    usize => "non-negative integer",
    i64 => "signed 64-bit integer",
);

impl EnvValue for f64 {
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        raw.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| EnvParseError {
                key,
                raw: raw.to_string(),
                expected: "finite floating-point number",
            })
    }
}

impl EnvValue for Duration {
    #[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        let count = raw.trim().parse::<u64>().map_err(|_| EnvParseError {
            key,
            raw: raw.to_string(),
            expected: match key.meta().kind {
                EnvValueKind::DurationMs => "non-negative milliseconds",
                _ => "non-negative seconds",
            },
        })?;
        Ok(match key.meta().kind {
            EnvValueKind::DurationMs => Duration::from_millis(count),
            _ => Duration::from_secs(count),
        })
    }
}

impl EnvValue for Vec<String> {
    fn parse_env(_key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        Ok(raw
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect())
    }
}

/// Child-process environment mutation through typed [`EnvKey`] symbols.
pub trait CommandEnvExt {
    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self;
    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self;
}

impl CommandEnvExt for Command {
    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self {
        self.env(key.name(), value)
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.env_remove(key.name())
    }
}

/// Async children get the same typed surface as blocking ones.
impl CommandEnvExt for kernal_api::rt::tokio::process::Command {
    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self {
        self.env(key.name(), value)
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.env_remove(key.name())
    }
}

macro_rules! env_owner_tok {
    (owned) => {
        $crate::core::env::EnvOwner::Owned
    };
    (foreign) => {
        $crate::core::env::EnvOwner::Foreign
    };
}

macro_rules! env_vis_tok {
    (public) => {
        $crate::core::env::EnvVisibility::Public
    };
    (internal) => {
        $crate::core::env::EnvVisibility::Internal
    };
}

macro_rules! env_default_tok {
    () => {
        None
    };
    ($val:literal) => {
        Some($val)
    };
}

/// Declarative registry table generating [`EnvKey`], [`EnvKey::ALL`], and metadata.
macro_rules! env_keys {
    (
        $(
            $variant:ident = $name:literal : $kind:ident $(= $default:literal)? , $owner:ident , $vis:ident , $help:literal ;
        )*
    ) => {
        /// Every declared environment variable key known to soldr (soldr#4200).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum EnvKey {
            $( $variant, )*
        }

        impl EnvKey {
            /// Exhaustive list of every registered key in canonical sorted order.
            pub const ALL: &'static [EnvKey] = &[
                $( EnvKey::$variant, )*
            ];

            /// Exact environment-variable name (e.g. `"SOLDR_CACHE_DIR"`).
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $( Self::$variant => $name, )*
                }
            }

            /// Rust enum variant identifier (e.g. `"SoldrCacheDir"`).
            #[must_use]
            pub const fn symbol(self) -> &'static str {
                match self {
                    $( Self::$variant => stringify!($variant), )*
                }
            }

            /// Full static metadata for this key.
            #[must_use]
            pub const fn meta(self) -> EnvKeyMeta {
                match self {
                    $(
                        Self::$variant => EnvKeyMeta {
                            name: $name,
                            symbol: stringify!($variant),
                            kind: EnvValueKind::$kind,
                            default: env_default_tok!($($default)?),
                            owner: env_owner_tok!($owner),
                            visibility: env_vis_tok!($vis),
                            help: $help,
                        },
                    )*
                }
            }

            /// Look up a registered key by its exact uppercase name.
            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $( $name => Some(Self::$variant), )*
                    _ => None,
                }
            }
        }
    };
}

include!("env_keys.rs");

impl EnvKey {
    /// Verdict-key classification for this variable (soldr#4952, soldr#5136).
    #[must_use]
    pub fn verdict_class(self) -> VerdictKeyClass {
        if matches!(
            self,
            Self::Rustflags
                | Self::CargoEncodedRustflags
                | Self::Rustdocflags
                | Self::CargoEncodedRustdocflags
                | Self::RustupToolchain
                | Self::RustcBootstrap
                | Self::CargoBuildTarget
                | Self::CargoBuildRustflags
                | Self::CargoBuildRustdocflags
                | Self::CargoResolverFeatureUnification
                | Self::SoldrLinker
                | Self::SoldrCodegenUnits
                | Self::CargoProfileDevCodegenUnits
                | Self::CargoProfileDevDebug
                | Self::CargoProfileDevIncremental
                | Self::CargoProfileDevLto
                | Self::CargoProfileDevOptLevel
                | Self::CargoProfileDevRustflags
                | Self::CargoProfileReleaseRustflags
                | Self::CargoProfileReleaseSplitDebuginfo
                | Self::CargoProfileTestDebug
                | Self::CargoUnstableProfileRustflags
                | Self::SoldrGnuLinuxSysroot
                | Self::SoldrGnuLinuxToolchainRoot
                | Self::SoldrMuslLinuxSysroot
                | Self::SoldrMuslLinuxToolchainRoot
        ) {
            return VerdictKeyClass::Semantic;
        }
        let meta = self.meta();
        if matches!(meta.kind, EnvValueKind::Path)
            && !matches!(self, Self::CargoTargetDir | Self::CargoBuildTargetDir)
            && !matches!(meta.owner, EnvOwner::Owned)
            && !meta.name.starts_with("SOLDR_")
            && !meta.name.starts_with("ZCCACHE_")
        {
            return VerdictKeyClass::Path;
        }
        VerdictKeyClass::Ignore
    }

    /// True when `os` equals this key's exact name (for scans over env maps).
    #[must_use]
    pub fn matches(self, os: &OsStr) -> bool {
        os == OsStr::new(self.name())
    }

    /// Read the raw OS value from the current process environment.
    #[must_use]
    pub fn get_os(self) -> Option<OsString> {
        std::env::var_os(self.name())
    }

    /// Read the raw value as UTF-8, with exactly `std::env::var`'s contract.
    ///
    /// Prefer [`EnvKey::get`] for parsed values; this is the typed drop-in for
    /// call sites that need the `VarError` distinction (missing vs non-UTF-8).
    pub fn var(self) -> Result<String, std::env::VarError> {
        std::env::var(self.name())
    }

    /// Set this key in the current process environment (`std::env::set_var`).
    pub fn set_var<V: AsRef<OsStr>>(self, value: V) {
        std::env::set_var(self.name(), value);
    }

    /// Remove this key from the current process environment
    /// (`std::env::remove_var`).
    pub fn remove_var(self) {
        std::env::remove_var(self.name());
    }

    /// Parse a caller-supplied raw string into `T` without touching process env.
    pub fn get_from<T: EnvValue>(self, raw: Option<&str>) -> Result<Option<T>, EnvParseError> {
        match raw {
            Some(value) => T::parse_env(self, value).map(Some),
            None => Ok(None),
        }
    }

    /// Read and parse this key from the process environment.
    pub fn get<T: EnvValue>(self) -> Result<Option<T>, EnvParseError> {
        match std::env::var(self.name()) {
            Ok(raw) => T::parse_env(self, &raw).map(Some),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(os)) => Err(EnvParseError {
                key: self,
                raw: os.to_string_lossy().into_owned(),
                expected: "valid UTF-8",
            }),
        }
    }

    /// Read as a boolean flag using `core::env_flag` (`owned` -> `flag`,
    /// `foreign` -> `foreign_flag`).
    #[must_use]
    pub fn flag(self) -> bool {
        match self.meta().owner {
            EnvOwner::Owned => flag(self.name()),
            EnvOwner::Foreign => foreign_flag(self.name()),
        }
    }

    /// Closed set of accepted lowercase values for [`EnvValueKind::Enum`] keys
    /// (soldr#5136).
    #[must_use]
    #[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
    pub fn allowed_enum_values(self) -> Option<&'static [&'static str]> {
        match self {
            Self::ForgeNodeCache => Some(&["", "0", "1"]),
            Self::SoldrAdmissionPriority => Some(&[
                "high",
                "interactive",
                "gate",
                "normal",
                "background",
                "low",
                "bg",
            ]),
            Self::SoldrCodegenBackend => Some(&["auto", "forge", "llvm"]),
            Self::SoldrLinker => Some(crate::core::linker_kind::LinkerKind::ALLOWED_VALUES),
            Self::SoldrTrustMode => Some(&["", "permissive", "strict"]),
            Self::SoldrZccacheMode | Self::ZccacheMode => Some(&[
                "",
                "auto",
                "link",
                "copy",
                "reflink",
                "reflink_or_link_or_copy",
            ]),
            _ => None,
        }
    }

    /// Validate a raw string against this key's declared [`EnvValueKind`].
    pub fn validate_raw(self, raw: &str) -> Result<(), EnvParseError> {
        match self.meta().kind {
            EnvValueKind::Bool => <bool as EnvValue>::parse_env(self, raw).map(|_| ()),
            EnvValueKind::String => Ok(()),
            EnvValueKind::Enum => {
                if let Some(allowed) = self.allowed_enum_values() {
                    let trimmed = raw.trim();
                    if allowed.iter().any(|v| trimmed.eq_ignore_ascii_case(v)) {
                        Ok(())
                    } else {
                        Err(EnvParseError {
                            key: self,
                            raw: raw.to_owned(),
                            expected: "one of the declared enum values for this key",
                        })
                    }
                } else {
                    Ok(())
                }
            }
            EnvValueKind::Path => <PathBuf as EnvValue>::parse_env(self, raw).map(|_| ()),
            EnvValueKind::Int => <i64 as EnvValue>::parse_env(self, raw).map(|_| ()),
            EnvValueKind::Float => <f64 as EnvValue>::parse_env(self, raw).map(|_| ()),
            EnvValueKind::DurationSecs | EnvValueKind::DurationMs => {
                <Duration as EnvValue>::parse_env(self, raw).map(|_| ())
            }
            EnvValueKind::List => <Vec<String> as EnvValue>::parse_env(self, raw).map(|_| ()),
        }
    }
}

/// The whole process environment, read in one pass (ENV-002 snapshot access).
///
/// Whole-environment enumeration has no key to type: forwarding, filtering
/// or hashing the inherited environment goes through this snapshot instead
/// of a scattered `std::env::vars_os()`.
#[must_use]
pub fn snapshot_vars_os() -> std::env::VarsOs {
    std::env::vars_os()
}

/// Legacy external-zccache binary variable retained for compatibility tests.
/// The normal cache route uses Soldr IPC and the embedded service.
pub const ZCCACHE_BINARY_ENV_VAR: &str = "SOLDR_ZCCACHE_BIN";

/// Obsolete wrapper settings can only be scrubbed from child commands.
/// Neither is a supported setting in the configuration registry.
pub enum RetiredCacheKey {
    Binary,
    LocalDir,
}

impl RetiredCacheKey {
    pub fn remove_from(self, command: &mut Command) {
        command.env_remove(match self {
            Self::Binary => ZCCACHE_BINARY_ENV_VAR,
            Self::LocalDir => "SOLDR_ZCCACHE_LOCAL_DIR",
        });
    }
}

/// Seed the stale wrapper path for compatibility tests of cache cleanup.
#[doc(hidden)]
pub fn seed_stale_wrapper_for_test(command: &mut Command) {
    command.env(ZCCACHE_BINARY_ENV_VAR, "/old/zccache");
}

/// A broker overlay name admitted by one of the two daemon policies.
/// Retain the original casing for persisted labels and OS environment entries.
pub struct DaemonEnvKey<'a>(&'a OsStr);

impl<'a> DaemonEnvKey<'a> {
    const HOME: &[EnvKey] = &[
        EnvKey::Home,
        EnvKey::Userprofile,
        EnvKey::Appdata,
        EnvKey::Localappdata,
        EnvKey::XdgConfigHome,
        EnvKey::XdgRuntimeDir,
        EnvKey::Tmpdir,
    ];
    const CACHE: &[EnvKey] = &[
        EnvKey::ZccacheInnerTrace,
        EnvKey::ZccacheMaxParallelCompiles,
        EnvKey::ZccacheStagingDir,
        EnvKey::ZccacheCacheSizeBytes,
        EnvKey::ZccacheCacheSizePercent,
        EnvKey::ZccacheLockWatchdog,
        EnvKey::ZccacheSharedDir,
        EnvKey::ZccacheStagedReflinkDir,
    ];

    /// Only the caller's home identity may override the broker's user baseline.
    pub fn home(name: &'a OsStr) -> Option<Self> {
        Self::HOME
            .iter()
            .any(|key| name.eq_ignore_ascii_case(OsStr::new(key.name())))
            .then_some(Self(name))
    }

    /// The broker carries home identity and the caller's Soldr namespace.
    pub fn broker(name: &'a OsStr) -> Option<Self> {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("SOLDR_")
        {
            Some(Self(name))
        } else {
            Self::home(name)
        }
    }

    /// Accept version-independent Soldr labels and the daemon's cache settings.
    pub fn route(name: &'a OsStr) -> Option<Self> {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        (upper.starts_with("SOLDR_") || Self::CACHE.iter().any(|key| key.name() == upper))
            .then_some(Self(name))
    }

    pub fn set_on(self, command: &mut Command, value: impl AsRef<OsStr>) {
        command.env(self.0, value);
    }
}

/// Clear all inherited environment variables on `command` except `PATH`.
/// Explicit child settings can then be layered on without leaking other
/// caller options.
pub fn clear_command_to_path_only(command: &mut Command) {
    command
        .env_clear()
        .env_key(EnvKey::Path, EnvKey::Path.get_os().unwrap_or_default());
}

/// Replay a prepared command's explicit changes, including removals.
/// This does not modify arguments or the working directory.
pub fn copy_command_env(source: &Command, destination: &mut Command) {
    apply_command_env(source.get_envs(), destination);
}

pub(crate) fn apply_command_env<'a>(
    entries: impl IntoIterator<Item = (&'a OsStr, Option<&'a OsStr>)>,
    destination: &mut Command,
) {
    for (key, value) in entries {
        match value {
            Some(value) => destination.env(key, value),
            None => destination.env_remove(key),
        };
    }
}

/// Temporarily hide selected inherited entries during single-threaded setup.
/// Preserve OS strings verbatim and restore them when the guard drops.
#[derive(Default)]
#[must_use]
pub struct HiddenEnvironment(Vec<(OsString, OsString)>);

impl HiddenEnvironment {
    pub fn hide(keys: &[EnvKey], prefix: &str) -> Self {
        let mut entries: Vec<_> = keys.iter().map(|key| OsString::from(key.name())).collect();
        entries.extend(
            snapshot_vars_os()
                .map(|(key, _)| key)
                .filter(|key| key.to_string_lossy().starts_with(prefix)),
        );
        entries.sort();
        entries.dedup();
        let mut guard = Self::default();
        for key in entries {
            if let Some(value) = std::env::var_os(&key) {
                std::env::remove_var(&key);
                guard.0.push((key, value));
            }
        }
        guard
    }
}

impl Drop for HiddenEnvironment {
    fn drop(&mut self) {
        for (key, value) in self.0.iter().rev() {
            std::env::set_var(key, value);
        }
    }
}

/// Remove matching entries inherited from this process, including non-Unicode
/// names. Only observed keys can be forwarded to the command for removal.
pub fn remove_inherited_where(
    command: &mut Command,
    mut predicate: impl FnMut(&OsStr, &OsStr) -> bool,
) {
    for (name, value) in snapshot_vars_os() {
        if predicate(&name, &value) {
            command.env_remove(name);
        }
    }
}

/// Remove every environment variable from `command` — both overrides already
/// queued on `command` and inherited process variables — whose `(name, value)`
/// matches `predicate`.
pub fn remove_env_where(command: &mut Command, mut predicate: impl FnMut(&OsStr, &OsStr) -> bool) {
    let from_command: Vec<OsString> = command
        .get_envs()
        .filter_map(|(name, value)| {
            let value = value?;
            predicate(name, value).then(|| name.to_os_string())
        })
        .collect();
    for name in from_command {
        command.env_remove(name);
    }
    remove_inherited_where(command, predicate);
}

/// [`snapshot_vars_os`] as UTF-8 pairs: like `std::env::vars()`, it panics
/// on a non-Unicode name or value.
#[must_use]
pub fn snapshot_vars() -> std::env::Vars {
    std::env::vars()
}

/// Deterministic JSON schema matching `docs/env.json` and `ci-lint` GEN-035.
#[must_use]
pub fn render_registry_schema_json() -> String {
    let entries: Vec<serde_json::Value> = EnvKey::ALL
        .iter()
        .map(|key| {
            let meta = key.meta();
            serde_json::json!({
                "name": meta.name,
                "symbol": meta.symbol,
                "type": meta.kind.as_str(),
                "kind": meta.kind.as_str(),
                "default": meta.default,
                "owner": meta.owner.as_str(),
                "visibility": meta.visibility.as_str(),
                "verdict_class": key.verdict_class().as_str(),
                "help": meta.help,
            })
        })
        .collect();
    let doc = serde_json::json!({
        "schema_version": 1,
        "keys": entries,
    });
    let mut rendered =
        serde_json::to_string_pretty(&doc).expect("serializing static env registry never fails");
    rendered.push('\n');
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn snapshots_enumerate_the_same_environment_as_std() {
        // Hold the shared process-env barrier so concurrent unit tests
        // mutating process-global env cannot race between the two snapshots.
        let _lock = crate::test_util::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ours: BTreeSet<_> = snapshot_vars_os().collect();
        let std_view: BTreeSet<_> = std::env::vars_os().collect();
        assert_eq!(ours, std_view);
        let utf8 = |pairs: &BTreeSet<(std::ffi::OsString, std::ffi::OsString)>| {
            pairs
                .iter()
                .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v.to_str()?.to_owned())))
                .collect::<BTreeSet<_>>()
        };
        if ours.len() == utf8(&ours).len() {
            assert_eq!(snapshot_vars().collect::<BTreeSet<_>>(), utf8(&ours));
        }
    }

    #[test]
    fn registry_names_are_unique_sorted_and_round_trip() {
        let mut seen = BTreeSet::new();
        let mut prev: Option<&str> = None;
        for &key in EnvKey::ALL {
            let name = key.name();
            assert!(
                seen.insert(name),
                "duplicate env key declared in EnvKey::ALL: {name}"
            );
            if let Some(prev_name) = prev {
                assert!(
                    prev_name < name,
                    "EnvKey::ALL must stay sorted: {prev_name} came before {name}"
                );
            }
            prev = Some(name);
            assert_eq!(EnvKey::from_name(name), Some(key));
            assert!(key.matches(OsStr::new(name)));
            assert!(!key.matches(OsStr::new("SOLDR_DEFINITELY_NOT_THIS_KEY")));
        }
    }

    #[test]
    fn typed_reads_validate_and_return_errors_on_invalid_values() {
        assert_eq!(
            EnvKey::SoldrAdaptiveAdmission
                .get_from::<bool>(Some("true"))
                .unwrap(),
            Some(true)
        );
        assert_eq!(
            EnvKey::SoldrAdaptiveAdmission
                .get_from::<bool>(Some("off"))
                .unwrap(),
            Some(false)
        );
        assert!(
            EnvKey::SoldrAdaptiveAdmission
                .get_from::<bool>(Some("maybe"))
                .is_err(),
            "owned bool must reject invalid spellings loudly"
        );
        assert_eq!(
            EnvKey::RustcBootstrap
                .get_from::<bool>(Some("serde"))
                .unwrap(),
            Some(true),
            "foreign bool preserves open value space (RUSTC_BOOTSTRAP=serde)"
        );
        assert_eq!(
            EnvKey::SoldrCompileReplyTimeoutSecs
                .get_from::<Duration>(Some("1800"))
                .unwrap(),
            Some(Duration::from_secs(1800))
        );
        assert!(EnvKey::SoldrCompileReplyTimeoutSecs
            .get_from::<Duration>(Some("nope"))
            .is_err());
        assert_eq!(
            EnvKey::SoldrJobs.get_from::<usize>(Some("8")).unwrap(),
            Some(8)
        );
        assert!(EnvKey::SoldrJobs.get_from::<usize>(Some("many")).is_err());
        assert_eq!(
            EnvKey::SoldrResolverOrder
                .get_from::<Vec<String>>(Some("github, binstall, quickinstall"))
                .unwrap(),
            Some(vec![
                "github".to_string(),
                "binstall".to_string(),
                "quickinstall".to_string()
            ])
        );
    }

    #[test]
    fn command_env_ext_sets_and_removes_typed_keys() {
        let mut cmd = Command::new("true");
        cmd.env_key(EnvKey::SoldrCacheDir, "/tmp/soldr")
            .env_remove_key(EnvKey::ZccacheDisable);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(
            envs.iter()
                .any(|(k, v)| EnvKey::SoldrCacheDir.matches(k)
                    && *v == Some(OsStr::new("/tmp/soldr")))
        );
        assert!(envs
            .iter()
            .any(|(k, v)| EnvKey::ZccacheDisable.matches(k) && v.is_none()));
    }

    #[test]
    fn schema_json_is_valid_and_contains_every_registered_key() {
        let json = render_registry_schema_json();
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(parsed["schema_version"], 1);
        let keys = parsed["keys"].as_array().expect("keys array");
        assert_eq!(keys.len(), EnvKey::ALL.len());
    }

    #[test]
    fn enum_env_keys_validate_allowed_values_and_reject_unknown() {
        assert!(EnvKey::SoldrLinker.validate_raw("reld").is_ok());
        assert!(EnvKey::SoldrLinker.validate_raw("rust-lld").is_ok());
        assert!(EnvKey::SoldrLinker.validate_raw("bogus-linker").is_err());

        assert!(EnvKey::SoldrCodegenBackend.validate_raw("forge").is_ok());
        assert!(EnvKey::SoldrCodegenBackend.validate_raw("llvm").is_ok());
        assert!(EnvKey::SoldrCodegenBackend
            .validate_raw("cranelift")
            .is_err());

        assert!(EnvKey::SoldrTrustMode.validate_raw("strict").is_ok());
        assert!(EnvKey::SoldrTrustMode.validate_raw("permissive").is_ok());
        assert!(EnvKey::SoldrTrustMode.validate_raw("relaxed").is_err());

        assert!(EnvKey::SoldrZccacheMode.validate_raw("REFLINK").is_ok());
        assert!(EnvKey::SoldrZccacheMode.validate_raw("symlink").is_err());

        assert_eq!(EnvKey::Rustflags.verdict_class(), VerdictKeyClass::Semantic);
        assert_eq!(
            EnvKey::SoldrLinker.verdict_class(),
            VerdictKeyClass::Semantic
        );
        assert_eq!(
            EnvKey::CargoTargetDir.verdict_class(),
            VerdictKeyClass::Ignore
        );
    }
}

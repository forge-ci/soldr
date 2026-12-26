//! Shared closed-set domain enums across soldr crates (soldr#5420).
//!
//! Parse once at CLI/config/wire edges into these enums, and carry typed
//! values everywhere inside. Every enum serializes as its exact canonical
//! wire string so JSON/TOML compatibility is preserved byte-for-byte.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

use super::SoldrError;

/// Shared human-vs-JSON CLI output format selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputFormat {
    Human,
    Json,
}

impl OutputFormat {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Json => "json",
        }
    }

    /// Lenient CLI parser accepting `"human"`, `"text"`, or `"json"`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "human" | "text" => Some(Self::Human),
            "json" => Some(Self::Json),
            _ => None,
        }
    }

    /// Strict parser accepting only `"human"` or `"json"`.
    #[must_use]
    pub fn parse_strict(value: &str) -> Option<Self> {
        match value.trim() {
            "human" => Some(Self::Human),
            "json" => Some(Self::Json),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_json(self) -> bool {
        matches!(self, Self::Json)
    }
}

impl fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OutputFormat {
    type Err = SoldrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| SoldrError::InvalidConfiguration {
            message: format!("unknown output format {s:?}; expected human or json"),
        })
    }
}

impl Serialize for OutputFormat {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for OutputFormat {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown output format {raw:?}; expected human or json"
            ))
        })
    }
}

/// Cache lookup outcome for a compilation unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheOutcome {
    Hit,
    Miss,
}

impl CacheOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Miss => "miss",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "hit" => Some(Self::Hit),
            "miss" => Some(Self::Miss),
            _ => None,
        }
    }
}

impl fmt::Display for CacheOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CacheOutcome {
    type Err = SoldrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| SoldrError::InvalidConfiguration {
            message: format!("unknown cache outcome {s:?}; expected hit or miss"),
        })
    }
}

impl Serialize for CacheOutcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CacheOutcome {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown cache outcome {raw:?}; expected hit or miss"
            ))
        })
    }
}

/// Active compile caching backend reported by daemon status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompileBackend {
    Embedded,
    External,
    Direct,
    None,
}

impl CompileBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::External => "external",
            Self::Direct => "direct",
            Self::None => "none",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "embedded" => Some(Self::Embedded),
            "external" => Some(Self::External),
            "direct" => Some(Self::Direct),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

impl fmt::Display for CompileBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CompileBackend {
    type Err = SoldrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| SoldrError::InvalidConfiguration {
            message: format!("unknown compile backend {s:?}"),
        })
    }
}

impl Serialize for CompileBackend {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CompileBackend {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown compile backend {raw:?}")))
    }
}

/// Source of the zccache runtime surfaced by `soldr status` / `soldr cache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ZccacheBinarySource {
    InProcess,
    Embedded,
    Pinned,
    Local,
    Managed,
    None,
}

impl ZccacheBinarySource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProcess => "in-process",
            Self::Embedded => "embedded",
            Self::Pinned => "pinned",
            Self::Local => "local",
            Self::Managed => "managed",
            Self::None => "none",
        }
    }
}

impl fmt::Display for ZccacheBinarySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ZccacheBinarySource {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Installed shim flavor emitted by `soldr shims`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShimKind {
    MulticallSoldr,
}

impl ShimKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MulticallSoldr => "multicall-soldr",
        }
    }
}

impl fmt::Display for ShimKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ShimKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Filesystem materialization strategy used for a managed shim binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkMode {
    Hardlink,
    Copy,
    Reflink,
    HardlinkOrCopy,
    Trampoline,
    Symlink,
}

impl LinkMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hardlink => "hardlink",
            Self::Copy => "copy",
            Self::Reflink => "reflink",
            Self::HardlinkOrCopy => "hardlink-or-copy",
            Self::Trampoline => "trampoline",
            Self::Symlink => "symlink",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "hardlink" => Some(Self::Hardlink),
            "copy" => Some(Self::Copy),
            "reflink" => Some(Self::Reflink),
            "hardlink-or-copy" => Some(Self::HardlinkOrCopy),
            "trampoline" => Some(Self::Trampoline),
            "symlink" => Some(Self::Symlink),
            _ => None,
        }
    }
}

impl fmt::Display for LinkMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for LinkMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for LinkMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown link mode {raw:?}")))
    }
}

/// Rustc codegen backend policy (`SOLDR_CODEGEN_BACKEND`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CodegenBackend {
    #[default]
    Auto,
    Forge,
    Llvm,
}

impl CodegenBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Forge => "forge",
            Self::Llvm => "llvm",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "auto" => Some(Self::Auto),
            "forge" => Some(Self::Forge),
            "llvm" => Some(Self::Llvm),
            _ => None,
        }
    }
}

impl fmt::Display for CodegenBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CodegenBackend {
    type Err = SoldrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| SoldrError::InvalidConfiguration {
            message: format!("invalid SOLDR_CODEGEN_BACKEND={s}, expected auto, forge or llvm"),
        })
    }
}

impl Serialize for CodegenBackend {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CodegenBackend {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown codegen backend {raw:?}")))
    }
}

/// Clang C/C++ driver frontend mode (`soldr cc --driver-mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriverMode {
    Gcc,
    Cl,
}

impl DriverMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gcc => "gcc",
            Self::Cl => "cl",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "gcc" => Some(Self::Gcc),
            "cl" => Some(Self::Cl),
            _ => None,
        }
    }
}

impl fmt::Display for DriverMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DriverMode {
    type Err = SoldrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| SoldrError::InvalidConfiguration {
            message: format!("unknown --driver-mode {s:?}; expected gcc or cl"),
        })
    }
}

impl Serialize for DriverMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Classification of a `soldr ci-test` execution stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CiTestStage {
    NonCompiling,
    Compiler,
    Test,
    Policy,
}

impl CiTestStage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NonCompiling => "non-compiling",
            Self::Compiler => "compiler",
            Self::Test => "test",
            Self::Policy => "policy",
        }
    }
}

impl fmt::Display for CiTestStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for CiTestStage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Kind of step emitted by `soldr lint attest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LintAttestStep {
    ClientWork,
}

impl LintAttestStep {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientWork => "client-work",
        }
    }
}

impl fmt::Display for LintAttestStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for LintAttestStep {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Outcome reported by `soldr cache gc --json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheGcOutcome {
    Ran,
    DaemonLive,
}

impl CacheGcOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ran => "ran",
            Self::DaemonLive => "daemon_live",
        }
    }
}

impl fmt::Display for CacheGcOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for CacheGcOutcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Classification of a reverse `CargoStateAudit` anomaly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReverseAnomalyClassification {
    MtimeSkewFalseDirty,
    EnvNoiseFalseDirty,
    PathLeakFalseDirty,
    CargoDirtyDespiteZccacheHit,
}

impl ReverseAnomalyClassification {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MtimeSkewFalseDirty => "mtime_skew_false_dirty",
            Self::EnvNoiseFalseDirty => "env_noise_false_dirty",
            Self::PathLeakFalseDirty => "path_leak_false_dirty",
            Self::CargoDirtyDespiteZccacheHit => "cargo_dirty_despite_zccache_hit",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "mtime_skew_false_dirty" => Some(Self::MtimeSkewFalseDirty),
            "env_noise_false_dirty" => Some(Self::EnvNoiseFalseDirty),
            "path_leak_false_dirty" => Some(Self::PathLeakFalseDirty),
            "cargo_dirty_despite_zccache_hit" => Some(Self::CargoDirtyDespiteZccacheHit),
            _ => None,
        }
    }
}

impl fmt::Display for ReverseAnomalyClassification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ReverseAnomalyClassification {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ReverseAnomalyClassification {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| {
            serde::de::Error::custom(format!("unknown reverse anomaly classification {raw:?}"))
        })
    }
}

/// Alias for compile-jobs configuration source ([`super::jobs::JobsSource`]).
pub type CompileJobsSource = super::jobs::JobsSource;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_format_roundtrips_json_and_str() {
        assert_eq!(OutputFormat::parse("human"), Some(OutputFormat::Human));
        assert_eq!(OutputFormat::parse("text"), Some(OutputFormat::Human));
        assert_eq!(OutputFormat::parse("json"), Some(OutputFormat::Json));
        assert_eq!(OutputFormat::parse("xml"), None);
        assert_eq!(OutputFormat::parse_strict("text"), None);
        assert_eq!(
            serde_json::to_string(&OutputFormat::Json).unwrap(),
            "\"json\""
        );
        let back: OutputFormat = serde_json::from_str("\"human\"").unwrap();
        assert_eq!(back, OutputFormat::Human);
    }

    #[test]
    fn domain_enums_preserve_exact_wire_strings() {
        assert_eq!(
            serde_json::to_string(&CacheOutcome::Hit).unwrap(),
            "\"hit\""
        );
        assert_eq!(
            serde_json::to_string(&CompileBackend::Embedded).unwrap(),
            "\"embedded\""
        );
        assert_eq!(
            serde_json::to_string(&ShimKind::MulticallSoldr).unwrap(),
            "\"multicall-soldr\""
        );
        assert_eq!(
            serde_json::to_string(&LinkMode::HardlinkOrCopy).unwrap(),
            "\"hardlink-or-copy\""
        );
        assert_eq!(
            serde_json::to_string(&CodegenBackend::Forge).unwrap(),
            "\"forge\""
        );
        assert_eq!(
            serde_json::to_string(&ZccacheBinarySource::InProcess).unwrap(),
            "\"in-process\""
        );
        assert_eq!(
            serde_json::to_string(&CiTestStage::NonCompiling).unwrap(),
            "\"non-compiling\""
        );
        assert_eq!(
            serde_json::to_string(&LintAttestStep::ClientWork).unwrap(),
            "\"client-work\""
        );
        assert_eq!(
            serde_json::to_string(&CacheGcOutcome::DaemonLive).unwrap(),
            "\"daemon_live\""
        );
        assert_eq!(
            serde_json::to_string(&ReverseAnomalyClassification::MtimeSkewFalseDirty).unwrap(),
            "\"mtime_skew_false_dirty\""
        );
    }
}

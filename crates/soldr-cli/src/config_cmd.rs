//! `soldr config` (soldr#3696, soldr#5657): read and write `~/.soldr/config.toml`.
//!
//! Keys are parsed once at the edge into the exhaustive typed [`ConfigKey`]
//! enum mapped directly to [`SoldrConfig`] fields, and values are validated
//! into [`ConfigValue`] before mutating the TOML document. Edits go through
//! `toml_edit` so comments and layout survive, and every `set` is validated by
//! the one real loader (`SoldrConfig`) before the file is atomically replaced.

use std::path::Path;
use std::str::FromStr;

use crate::core::materialization_mode::ZccacheMode;
use crate::core::{LinkerKind, SoldrConfig, SoldrError, SoldrPaths};

#[derive(Debug, Clone, clap::Subcommand)]
pub enum ConfigSubcommand {
    /// Print every key set in config.toml as `key = value` (default)
    List,
    /// Print the value of one dotted key (exit 1 when unset)
    Get { key: String },
    /// Set one dotted key; the value is validated against the key's typed schema
    Set { key: String, value: String },
    /// Print the path of config.toml
    Path,
}

/// Exhaustive typed key address for every setting in [`SoldrConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigKey {
    /// Top-level scalar `linker = "<LinkerKind>"`
    Linker,
    /// Top-level scalar `gnu_linux_sysroot = "<path>"` (alias `gnu-linux-sysroot`)
    GnuLinuxSysroot,
    /// `[gc].allowlist_roots`
    GcAllowlistRoots,
    /// `[auto_gc].enabled`
    AutoGcEnabled,
    /// `[auto_gc].trigger_free_gb`
    AutoGcTriggerFreeGb,
    /// `[auto_gc].target_free_gb`
    AutoGcTargetFreeGb,
    /// `[auto_gc].trigger_free_percent`
    AutoGcTriggerFreePercent,
    /// `[auto_gc].target_free_percent`
    AutoGcTargetFreePercent,
    /// `[auto_gc].min_age_secs`
    AutoGcMinAgeSecs,
    /// `[auto_gc].stale_target_days`
    AutoGcStaleTargetDays,
    /// `[auto_gc].dedupe_targets`
    AutoGcDedupeTargets,
    /// `[auto_gc].max_total_gb`
    AutoGcMaxTotalGb,
    /// `[cook].auto_hydrate`
    CookAutoHydrate,
    /// `[cook].max_total_gb`
    CookMaxTotalGb,
    /// `[cook].max_age_days`
    CookMaxAgeDays,
    /// `[cook].keep_per_origin`
    CookKeepPerOrigin,
    /// `[cook].zstd_level`
    CookZstdLevel,
    /// `[cook].zstd_long_window`
    CookZstdLongWindow,
    /// `[pins].<tool>`
    Pin { tool: String },
    /// `[jobs].max_parallel_compiles`
    JobsMaxParallelCompiles,
    /// `[jobs].adaptive`
    JobsAdaptive,
    /// `[jobs].adaptive_ceiling`
    JobsAdaptiveCeiling,
    /// `[jobs].adaptive_memory_reserve_bytes`
    JobsAdaptiveMemoryReserveBytes,
    /// `[jobs].adaptive_memory_per_slot_bytes`
    JobsAdaptiveMemoryPerSlotBytes,
    /// `[jobs].exclusive_below_available_gib`
    JobsExclusiveBelowAvailableGib,
    /// `[zccache].mode`
    ZccacheMode,
    /// `[zccache].max_size_gb`
    ZccacheMaxSizeGb,
    /// `[install].source_ttl_days`
    InstallSourceTtlDays,
    /// `[install].source_max_gb`
    InstallSourceMaxGb,
    /// `[prune].enabled`
    PruneEnabled,
    /// `[prune].idle_secs`
    PruneIdleSecs,
}

/// Typed value validated for a [`ConfigKey`] before TOML rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigValue {
    String(String),
    Bool(bool),
    U64(u64),
    U32(u32),
    U8(u8),
    I32(i32),
    Usize(usize),
    StringList(Vec<String>),
    Linker(LinkerKind),
    ZccacheMode(ZccacheMode),
}

impl ConfigValue {
    fn to_toml_value(&self) -> toml_edit::Value {
        match self {
            Self::String(s) => toml_edit::Value::from(s.as_str()),
            Self::Bool(b) => toml_edit::Value::from(*b),
            Self::U64(n) => toml_edit::Value::from(*n as i64),
            Self::U32(n) => toml_edit::Value::from(i64::from(*n)),
            Self::U8(n) => toml_edit::Value::from(i64::from(*n)),
            Self::I32(n) => toml_edit::Value::from(i64::from(*n)),
            Self::Usize(n) => toml_edit::Value::from(*n as i64),
            Self::StringList(items) => {
                let mut arr = toml_edit::Array::new();
                for item in items {
                    arr.push(item.as_str());
                }
                toml_edit::Value::Array(arr)
            }
            Self::Linker(kind) => toml_edit::Value::from(kind.as_str()),
            Self::ZccacheMode(mode) => toml_edit::Value::from(mode.as_str()),
        }
    }
}

/// Expected value shape for a [`ConfigKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigValueKind {
    String,
    Bool,
    U64,
    U32,
    U8,
    I32,
    Usize,
    StringList,
    Linker,
    ZccacheMode,
}

/// Storage location inside `config.toml`: top-level scalar or `[section].field`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigLocation<'a> {
    RootScalar {
        canonical: &'a str,
        aliases: &'a [&'a str],
    },
    SectionField {
        section: &'a str,
        field: &'a str,
    },
}

const KNOWN_SECTIONS_HELP: &str =
    "linker, gnu-linux-sysroot, gc, auto_gc, cook, pins, jobs, zccache, install, prune";

fn invalid_config(message: impl Into<String>) -> SoldrError {
    SoldrError::InvalidConfiguration {
        message: message.into(),
    }
}

impl ConfigKey {
    /// Parse a dotted CLI key into a typed [`ConfigKey`].
    ///
    /// Rejects unknown sections, unknown fields, and subkeys under scalar
    /// top-level settings (e.g. `linker.sysroot`) with actionable diagnostics
    /// before touching the TOML document.
    pub fn parse(raw: &str) -> Result<Self, SoldrError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(invalid_config(format!("invalid config key `{raw}`")));
        }
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.iter().any(|p| p.trim().is_empty()) {
            return Err(invalid_config(format!("invalid config key `{raw}`")));
        }
        match parts.as_slice() {
            ["linker"] => Ok(Self::Linker),
            ["linker", rest @ ..] => {
                let suffix = rest.join(".");
                let hint = if suffix.contains("sysroot") {
                    "; did you mean `gnu-linux-sysroot`?"
                } else {
                    ""
                };
                Err(invalid_config(format!(
                    "config key `linker` is a scalar setting (default, ld, mold, rust-lld, reld, fast), \
                     not a table section, so `{raw}` is invalid{hint}"
                )))
            }
            ["gnu-linux-sysroot" | "gnu_linux_sysroot"] => Ok(Self::GnuLinuxSysroot),
            ["gnu-linux-sysroot" | "gnu_linux_sysroot", ..] => Err(invalid_config(format!(
                "config key `gnu-linux-sysroot` is a scalar setting, not a table section, so `{raw}` is invalid"
            ))),
            ["gc", "allowlist_roots"] => Ok(Self::GcAllowlistRoots),
            ["auto_gc", "enabled"] => Ok(Self::AutoGcEnabled),
            ["auto_gc", "trigger_free_gb"] => Ok(Self::AutoGcTriggerFreeGb),
            ["auto_gc", "target_free_gb"] => Ok(Self::AutoGcTargetFreeGb),
            ["auto_gc", "trigger_free_percent"] => Ok(Self::AutoGcTriggerFreePercent),
            ["auto_gc", "target_free_percent"] => Ok(Self::AutoGcTargetFreePercent),
            ["auto_gc", "min_age_secs"] => Ok(Self::AutoGcMinAgeSecs),
            ["auto_gc", "stale_target_days"] => Ok(Self::AutoGcStaleTargetDays),
            ["auto_gc", "dedupe_targets"] => Ok(Self::AutoGcDedupeTargets),
            ["auto_gc", "max_total_gb"] => Ok(Self::AutoGcMaxTotalGb),
            ["cook", "auto_hydrate"] => Ok(Self::CookAutoHydrate),
            ["cook", "max_total_gb"] => Ok(Self::CookMaxTotalGb),
            ["cook", "max_age_days"] => Ok(Self::CookMaxAgeDays),
            ["cook", "keep_per_origin"] => Ok(Self::CookKeepPerOrigin),
            ["cook", "zstd_level"] => Ok(Self::CookZstdLevel),
            ["cook", "zstd_long_window"] => Ok(Self::CookZstdLongWindow),
            ["pins", tool] => Ok(Self::Pin {
                tool: (*tool).to_string(),
            }),
            ["jobs", "max_parallel_compiles"] => Ok(Self::JobsMaxParallelCompiles),
            ["jobs", "adaptive"] => Ok(Self::JobsAdaptive),
            ["jobs", "adaptive_ceiling"] => Ok(Self::JobsAdaptiveCeiling),
            ["jobs", "adaptive_memory_reserve_bytes"] => Ok(Self::JobsAdaptiveMemoryReserveBytes),
            ["jobs", "adaptive_memory_per_slot_bytes"] => {
                Ok(Self::JobsAdaptiveMemoryPerSlotBytes)
            }
            ["jobs", "exclusive_below_available_gib"] => Ok(Self::JobsExclusiveBelowAvailableGib),
            ["zccache", "mode"] => Ok(Self::ZccacheMode),
            ["zccache", "max_size_gb"] => Ok(Self::ZccacheMaxSizeGb),
            ["install", "source_ttl_days"] => Ok(Self::InstallSourceTtlDays),
            ["install", "source_max_gb"] => Ok(Self::InstallSourceMaxGb),
            ["prune", "enabled"] => Ok(Self::PruneEnabled),
            ["prune", "idle_secs"] => Ok(Self::PruneIdleSecs),
            [section @ ("gc" | "auto_gc" | "cook" | "pins" | "jobs" | "zccache" | "install"
            | "prune")] => Err(invalid_config(format!(
                "`{section}` is a table section; specify a dotted key such as `{section}.<field>`"
            ))),
            [section @ ("gc" | "auto_gc" | "cook" | "pins" | "jobs" | "zccache" | "install"
            | "prune"), ..] => Err(invalid_config(format!(
                "unknown config key `{raw}` under section `{section}`"
            ))),
            _ => Err(invalid_config(format!(
                "unknown config key `{raw}` (known keys/sections: {KNOWN_SECTIONS_HELP})"
            ))),
        }
    }

    fn location(&self) -> ConfigLocation<'_> {
        let field = |section, field| ConfigLocation::SectionField { section, field };
        match self {
            Self::Linker => ConfigLocation::RootScalar {
                canonical: "linker",
                aliases: &[],
            },
            Self::GnuLinuxSysroot => ConfigLocation::RootScalar {
                canonical: "gnu_linux_sysroot",
                aliases: &["gnu-linux-sysroot"],
            },
            Self::GcAllowlistRoots => field("gc", "allowlist_roots"),
            Self::AutoGcEnabled => field("auto_gc", "enabled"),
            Self::AutoGcTriggerFreeGb => field("auto_gc", "trigger_free_gb"),
            Self::AutoGcTargetFreeGb => field("auto_gc", "target_free_gb"),
            Self::AutoGcTriggerFreePercent => field("auto_gc", "trigger_free_percent"),
            Self::AutoGcTargetFreePercent => field("auto_gc", "target_free_percent"),
            Self::AutoGcMinAgeSecs => field("auto_gc", "min_age_secs"),
            Self::AutoGcStaleTargetDays => field("auto_gc", "stale_target_days"),
            Self::AutoGcDedupeTargets => field("auto_gc", "dedupe_targets"),
            Self::AutoGcMaxTotalGb => field("auto_gc", "max_total_gb"),
            Self::CookAutoHydrate => field("cook", "auto_hydrate"),
            Self::CookMaxTotalGb => field("cook", "max_total_gb"),
            Self::CookMaxAgeDays => field("cook", "max_age_days"),
            Self::CookKeepPerOrigin => field("cook", "keep_per_origin"),
            Self::CookZstdLevel => field("cook", "zstd_level"),
            Self::CookZstdLongWindow => field("cook", "zstd_long_window"),
            Self::Pin { tool } => field("pins", tool.as_str()),
            Self::JobsMaxParallelCompiles => field("jobs", "max_parallel_compiles"),
            Self::JobsAdaptive => field("jobs", "adaptive"),
            Self::JobsAdaptiveCeiling => field("jobs", "adaptive_ceiling"),
            Self::JobsAdaptiveMemoryReserveBytes => field("jobs", "adaptive_memory_reserve_bytes"),
            Self::JobsAdaptiveMemoryPerSlotBytes => field("jobs", "adaptive_memory_per_slot_bytes"),
            Self::JobsExclusiveBelowAvailableGib => field("jobs", "exclusive_below_available_gib"),
            Self::ZccacheMode => field("zccache", "mode"),
            Self::ZccacheMaxSizeGb => field("zccache", "max_size_gb"),
            Self::InstallSourceTtlDays => field("install", "source_ttl_days"),
            Self::InstallSourceMaxGb => field("install", "source_max_gb"),
            Self::PruneEnabled => field("prune", "enabled"),
            Self::PruneIdleSecs => field("prune", "idle_secs"),
        }
    }

    const fn value_kind(&self) -> ConfigValueKind {
        match self {
            Self::Linker => ConfigValueKind::Linker,
            Self::GnuLinuxSysroot | Self::Pin { .. } => ConfigValueKind::String,
            Self::GcAllowlistRoots => ConfigValueKind::StringList,
            Self::AutoGcEnabled
            | Self::AutoGcDedupeTargets
            | Self::CookAutoHydrate
            | Self::JobsAdaptive
            | Self::PruneEnabled => ConfigValueKind::Bool,
            Self::AutoGcTriggerFreeGb
            | Self::AutoGcTargetFreeGb
            | Self::AutoGcMinAgeSecs
            | Self::AutoGcStaleTargetDays
            | Self::AutoGcMaxTotalGb
            | Self::CookMaxTotalGb
            | Self::CookMaxAgeDays
            | Self::JobsAdaptiveMemoryReserveBytes
            | Self::JobsAdaptiveMemoryPerSlotBytes
            | Self::JobsExclusiveBelowAvailableGib
            | Self::ZccacheMaxSizeGb
            | Self::InstallSourceTtlDays
            | Self::InstallSourceMaxGb
            | Self::PruneIdleSecs => ConfigValueKind::U64,
            Self::CookKeepPerOrigin | Self::CookZstdLongWindow => ConfigValueKind::U32,
            Self::AutoGcTriggerFreePercent | Self::AutoGcTargetFreePercent => ConfigValueKind::U8,
            Self::CookZstdLevel => ConfigValueKind::I32,
            Self::JobsMaxParallelCompiles | Self::JobsAdaptiveCeiling => ConfigValueKind::Usize,
            Self::ZccacheMode => ConfigValueKind::ZccacheMode,
        }
    }

    /// Parse and validate a CLI string `raw_value` for this key.
    pub fn parse_value(&self, key_label: &str, raw_value: &str) -> Result<ConfigValue, SoldrError> {
        let unwrapped = unwrap_toml_string(raw_value);
        match self.value_kind() {
            ConfigValueKind::String => Ok(ConfigValue::String(unwrapped)),
            ConfigValueKind::Bool => unwrapped
                .trim()
                .parse::<bool>()
                .map(ConfigValue::Bool)
                .map_err(|_| {
                    invalid_config(format!(
                        "refusing to set `{key_label}` = {raw_value}: expected boolean (`true` or `false`)"
                    ))
                }),
            ConfigValueKind::U64 => parse_toml_u64(key_label, raw_value).map(ConfigValue::U64),
            ConfigValueKind::U32 => parse_toml_u64(key_label, raw_value)
                .and_then(|v| {
                    u32::try_from(v).map_err(|_| {
                        invalid_config(format!(
                            "refusing to set `{key_label}` = {raw_value}: out of range for u32"
                        ))
                    })
                })
                .map(ConfigValue::U32),
            ConfigValueKind::U8 => parse_toml_u64(key_label, raw_value)
                .and_then(|v| {
                    u8::try_from(v).map_err(|_| {
                        invalid_config(format!(
                            "refusing to set `{key_label}` = {raw_value}: expected integer 0..=255"
                        ))
                    })
                })
                .map(ConfigValue::U8),
            ConfigValueKind::I32 => unwrapped
                .trim()
                .parse::<i32>()
                .map(ConfigValue::I32)
                .map_err(|_| {
                    invalid_config(format!(
                        "refusing to set `{key_label}` = {raw_value}: expected signed 32-bit integer"
                    ))
                }),
            ConfigValueKind::Usize => parse_toml_u64(key_label, raw_value)
                .and_then(|v| {
                    usize::try_from(v).map_err(|_| {
                        invalid_config(format!(
                            "refusing to set `{key_label}` = {raw_value}: out of range for usize"
                        ))
                    })
                })
                .map(ConfigValue::Usize),
            ConfigValueKind::StringList => parse_string_list(key_label, raw_value),
            ConfigValueKind::Linker => LinkerKind::from_str(&unwrapped)
                .map(ConfigValue::Linker)
                .map_err(|e| invalid_config(format!("refusing to set `{key_label}`: {e}"))),
            ConfigValueKind::ZccacheMode => match ZccacheMode::parse(&unwrapped) {
                Ok(Some(mode)) => Ok(ConfigValue::ZccacheMode(mode)),
                _ => Err(invalid_config(format!(
                    "refusing to set `{key_label}` = {raw_value}: expected one of AUTO, LINK, COPY, REFLINK, REFLINK_OR_LINK_OR_COPY"
                ))),
            },
        }
    }
}

fn unwrap_toml_string(raw: &str) -> String {
    if let Ok(toml_edit::Value::String(formatted)) = raw.parse::<toml_edit::Value>() {
        return formatted.value().clone();
    }
    raw.to_string()
}

fn parse_toml_u64(key_label: &str, raw_value: &str) -> Result<u64, SoldrError> {
    let val: u64 = raw_value.trim().parse().map_err(|_| {
        invalid_config(format!(
            "refusing to set `{key_label}` = {raw_value}: expected non-negative integer"
        ))
    })?;
    if i64::try_from(val).is_err() {
        return Err(invalid_config(format!(
            "refusing to set `{key_label}` = {raw_value}: exceeds TOML 64-bit signed integer maximum"
        )));
    }
    Ok(val)
}

fn parse_string_list(key_label: &str, raw_value: &str) -> Result<ConfigValue, SoldrError> {
    let parsed: toml_edit::Value = raw_value.parse().map_err(|e| {
        invalid_config(format!(
            "refusing to set `{key_label}` = {raw_value}: expected TOML array of strings ({e})"
        ))
    })?;
    let toml_edit::Value::Array(arr) = parsed else {
        return Err(invalid_config(format!(
            "refusing to set `{key_label}` = {raw_value}: expected TOML array of strings"
        )));
    };
    let mut out = Vec::with_capacity(arr.len());
    for elem in arr.iter() {
        let toml_edit::Value::String(s) = elem else {
            return Err(invalid_config(format!(
                "refusing to set `{key_label}` = {raw_value}: every array element must be a string"
            )));
        };
        out.push(s.value().clone());
    }
    Ok(ConfigValue::StringList(out))
}

fn read_doc(path: &Path) -> Result<toml_edit::DocumentMut, SoldrError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    text.parse::<toml_edit::DocumentMut>().map_err(|e| {
        invalid_config(format!(
            "failed to parse soldr config {}: {e}",
            path.display()
        ))
    })
}

fn render(item: &toml_edit::Item) -> String {
    match item.as_value() {
        Some(toml_edit::Value::String(s)) => s.value().clone(),
        Some(v) => v.clone().decorated("", "").to_string(),
        None => item.to_string().trim().to_string(),
    }
}

/// Value of dotted `key`, or `None` when it is not set in the file.
pub fn config_get(path: &Path, key: &str) -> Result<Option<String>, SoldrError> {
    let parsed_key = ConfigKey::parse(key)?;
    let doc = read_doc(path)?;
    match parsed_key.location() {
        ConfigLocation::RootScalar { canonical, aliases } => {
            if let Some(item) = doc.get(canonical) {
                return Ok(Some(render(item)));
            }
            for alias in aliases {
                if let Some(item) = doc.get(alias) {
                    return Ok(Some(render(item)));
                }
            }
            Ok(None)
        }
        ConfigLocation::SectionField { section, field } => {
            Ok(doc.get(section).and_then(|s| s.get(field)).map(render))
        }
    }
}

/// Set `key` to `value` via the exhaustive typed [`ConfigKey`] / [`ConfigValue`]
/// model, validate with [`SoldrConfig`], then atomically replace.
pub fn config_set(path: &Path, key: &str, value: &str) -> Result<(), SoldrError> {
    let parsed_key = ConfigKey::parse(key)?;
    let parsed_value = parsed_key.parse_value(key, value)?;
    let mut doc = read_doc(path)?;
    match parsed_key.location() {
        ConfigLocation::RootScalar { canonical, aliases } => {
            for alias in aliases {
                doc.as_table_mut().remove(alias);
            }
            doc.as_table_mut()
                .insert(canonical, toml_edit::value(parsed_value.to_toml_value()));
        }
        ConfigLocation::SectionField { section, field } => {
            let entry = doc
                .as_table_mut()
                .entry(section)
                .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
            let table = entry
                .as_table_mut()
                .ok_or_else(|| invalid_config(format!("`{section}` in `{key}` is not a table")))?;
            table.insert(field, toml_edit::value(parsed_value.to_toml_value()));
        }
    }
    let text = doc.to_string();
    toml::from_str::<SoldrConfig>(&text)
        .map_err(|e| invalid_config(format!("refusing to set `{key}` = {value}: {e}")))?;
    write_atomic(path, &text)
}

fn write_atomic(path: &Path, text: &str) -> Result<(), SoldrError> {
    let dir = path
        .parent()
        .ok_or_else(|| invalid_config(format!("config path {} has no parent", path.display())))?;
    std::fs::create_dir_all(dir)?;
    let mut tmp = kernal_api::fs::TemporaryFile::new_in(dir)?;
    std::io::Write::write_all(&mut tmp, text.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| SoldrError::Io(e.error))?;
    Ok(())
}

/// Every leaf key set in the file, in file order, as `(dotted key, value)`.
pub fn config_list(path: &Path) -> Result<Vec<(String, String)>, SoldrError> {
    fn walk(prefix: &str, table: &dyn toml_edit::TableLike, out: &mut Vec<(String, String)>) {
        for (k, item) in table.iter() {
            let key = if prefix.is_empty() {
                k.to_string()
            } else {
                format!("{prefix}.{k}")
            };
            match item.as_table_like() {
                Some(sub) => walk(&key, sub, out),
                None => out.push((key, render(item))),
            }
        }
    }
    let doc = read_doc(path)?;
    let mut out = Vec::new();
    walk("", doc.as_table(), &mut out);
    Ok(out)
}

pub fn run_config_command(command: Option<ConfigSubcommand>) -> Result<(), SoldrError> {
    let path = SoldrPaths::new()?.config_file;
    match command.unwrap_or(ConfigSubcommand::List) {
        ConfigSubcommand::List => {
            for (k, v) in config_list(&path)? {
                println!("{k} = {v}");
            }
        }
        ConfigSubcommand::Get { key } => match config_get(&path, &key)? {
            Some(v) => println!("{v}"),
            None => {
                eprintln!("soldr: config key `{key}` is not set in {}", path.display());
                soldr_platform::durability::flush_before_process_exit();
                std::process::exit(1);
            }
        },
        ConfigSubcommand::Set { key, value } => config_set(&path, &key, &value)?,
        ConfigSubcommand::Path => println!("{}", path.display()),
    }
    Ok(())
}

#[cfg(test)]
#[path = "config_cmd_tests.rs"]
mod tests;

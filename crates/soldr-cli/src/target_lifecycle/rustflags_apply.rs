//! Target-scoped RUSTFLAGS resolution and process-env delivery (`ADV-7-07`..`09`).

use crate::core::env_plan::{format_toml_string_array, CargoRustflagsDelivery};
use crate::core::{is_target_rustflags_key, EnvKey, EnvName, RustFlags, SoldrError, TargetEnvPlan};

pub(crate) fn target_triple_from_rustflags_key(key: &str) -> Option<String> {
    let segment = key
        .strip_prefix("CARGO_TARGET_")?
        .strip_suffix("_RUSTFLAGS")?;
    if let Some(&canonical) = crate::core::CANONICAL_TARGETS
        .iter()
        .find(|triple| triple.replace('-', "_").to_ascii_uppercase() == segment)
    {
        return Some(canonical.to_string());
    }
    let lowered = segment.to_ascii_lowercase().replace('_', "-");
    // ADV-7-09: preserve underscore-bearing Rust architectures and ABIs
    // (`x86_64`, `x86_64h`, `aarch64_be`, `arm64_32`, `thumbv8m.{base,main}`).
    let mut restored = if let Some(rest) = lowered.strip_prefix("x86-64h-") {
        format!("x86_64h-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("x86-64-") {
        format!("x86_64-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("aarch64-be-") {
        format!("aarch64_be-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("arm64-32-") {
        format!("arm64_32-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("thumbv8m-base-") {
        format!("thumbv8m.base-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("thumbv8m-main-") {
        format!("thumbv8m.main-{rest}")
    } else {
        lowered
    };
    if let Some(prefix) = restored.strip_suffix("-gnu-ilp32") {
        restored = format!("{prefix}-gnu_ilp32");
    }
    Some(restored)
}

pub(super) fn parse_toml_rustflags_value(value: &toml::Value) -> Option<RustFlags> {
    match value {
        toml::Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| RustFlags::from_whitespace(trimmed))
        }
        toml::Value::Array(values) => {
            // ADV-7-07: keep array elements structured via `from_argv` so
            // space-bearing flags (`["--remap-path-prefix", "/my wt=/src"]`)
            // are NEVER flattened through whitespace splitting.
            let tokens: Vec<String> = values
                .iter()
                .filter_map(toml::Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            (!tokens.is_empty()).then(|| RustFlags::from_argv(tokens))
        }
        toml::Value::Integer(_)
        | toml::Value::Float(_)
        | toml::Value::Boolean(_)
        | toml::Value::Datetime(_)
        | toml::Value::Table(_) => None,
    }
}

pub(super) fn cargo_config_rustflags_for_target(
    start_dir: &std::path::Path,
    target_triple: &str,
) -> Option<RustFlags> {
    let user_home = crate::core::NormalizedPath::user_home_dir()
        .ok()
        .map(|home| crate::core::NormalizedPath::canonicalize_or_new(home.as_path()));
    let current = crate::core::NormalizedPath::canonicalize_or_new(start_dir);
    for dir in current.as_path().ancestors() {
        if user_home
            .as_ref()
            .is_some_and(|home| home.as_path().starts_with(dir))
        {
            break;
        }
        let dir_norm = crate::core::NormalizedPath::new(dir);
        for relative in [".cargo/config.toml", ".cargo/config"] {
            let Ok(contents) = std::fs::read_to_string(dir_norm.join(relative).as_path()) else {
                continue;
            };
            let Ok(value) = toml::from_str::<toml::Value>(&contents) else {
                continue;
            };
            if let Some(flags) = value
                .get("target")
                .and_then(|targets| targets.get(target_triple))
                .and_then(|entry| entry.get("rustflags"))
                .and_then(parse_toml_rustflags_value)
            {
                return Some(flags);
            }
            if let Some(flags) = value
                .get("build")
                .and_then(|build| build.get("rustflags"))
                .and_then(parse_toml_rustflags_value)
            {
                return Some(flags);
            }
        }
    }
    None
}

/// Policy for ambient global `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS` when
/// applying target-scoped rustflags (`ADV-7-07`, `ADV-7-08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AmbientGlobalRustflagsAction {
    /// No `CARGO_TARGET_<T>_RUSTFLAGS` entries: leave ambient globals alone.
    LeaveGlobalsUntouched,
    /// Clear global `RUSTFLAGS` + `CARGO_ENCODED_RUSTFLAGS` so Cargo honors
    /// `CARGO_TARGET_<T>_RUSTFLAGS` (and any `--config target.<t>.rustflags`).
    ClearGlobalsForTargetScoped,
    /// Single-target process-env-only surface with space-bearing tokens:
    /// promote lossless `\x1f` `CARGO_ENCODED_RUSTFLAGS` and clear `RUSTFLAGS`
    /// plus the lossy `CARGO_TARGET_<T>_RUSTFLAGS` key.
    PromoteSpaceBearingEncoded,
}

fn validate_unknown_entries(unknown: &[(String, String)]) -> Result<(), SoldrError> {
    if !unknown.is_empty() {
        let _ = TargetEnvPlan::from_raw_entries(unknown)?;
    }
    Ok(())
}

pub(super) fn apply_resolved_plan(
    resolved: &TargetEnvPlan,
    unknown: &[(String, String)],
    allow_cargo_config_args: bool,
) -> Result<Vec<String>, SoldrError> {
    validate_unknown_entries(unknown)?;
    let deliveries = resolved.target_rustflags_deliveries();
    let has_space_bearing = deliveries
        .iter()
        .any(|d| matches!(d, CargoRustflagsDelivery::SpaceBearing { .. }));

    let action = if deliveries.is_empty() {
        AmbientGlobalRustflagsAction::LeaveGlobalsUntouched
    } else if has_space_bearing && !allow_cargo_config_args && deliveries.len() == 1 {
        AmbientGlobalRustflagsAction::PromoteSpaceBearingEncoded
    } else {
        AmbientGlobalRustflagsAction::ClearGlobalsForTargetScoped
    };

    let mut extra_cargo_args = Vec::new();
    match action {
        AmbientGlobalRustflagsAction::LeaveGlobalsUntouched => {
            resolved.apply_to_process();
        }
        AmbientGlobalRustflagsAction::PromoteSpaceBearingEncoded => {
            // Apply all non-target-rustflags entries first, then emit lossless
            // CARGO_ENCODED_RUSTFLAGS (`\x1f`) and clear RUSTFLAGS + lossy target key.
            for (key, value) in resolved.iter() {
                if !is_target_rustflags_key(key) {
                    key.set_var(value.render_for(key));
                }
            }
            if let Some(CargoRustflagsDelivery::SpaceBearing {
                key, encoded_0x1f, ..
            }) = deliveries.first()
            {
                EnvName::Target(key.clone()).remove_var();
                EnvKey::Rustflags.remove_var();
                EnvKey::CargoEncodedRustflags.set_var(encoded_0x1f);
            }
        }
        AmbientGlobalRustflagsAction::ClearGlobalsForTargetScoped => {
            // Apply every non-space-bearing entry directly; for space-bearing
            // target rustflags, carry via target-scoped `--config target.<t>.rustflags=[...]`
            // and unset the lossy `CARGO_TARGET_<T>_RUSTFLAGS` env var.
            for (key, value) in resolved.iter() {
                let space_bearing_entry = deliveries.iter().find_map(|d| match d {
                    CargoRustflagsDelivery::SpaceBearing {
                        key: delivery_key,
                        argv,
                        ..
                    } if EnvName::Target(delivery_key.clone()) == *key => Some(argv),
                    CargoRustflagsDelivery::TargetEnvVar { .. }
                    | CargoRustflagsDelivery::SpaceBearing { .. } => None,
                });
                if let Some(argv) = space_bearing_entry {
                    if let Some(triple) = target_triple_from_rustflags_key(key.name()) {
                        key.remove_var();
                        extra_cargo_args.push("--config".to_string());
                        extra_cargo_args.push(format!(
                            "target.{triple}.rustflags={}",
                            format_toml_string_array(argv)
                        ));
                    } else {
                        key.set_var(value.render_for(key));
                    }
                } else {
                    key.set_var(value.render_for(key));
                }
            }
            // soldr#5766 (META-02 / LINT-08) & ADV-7-08: ambient `RUSTFLAGS`
            // and `CARGO_ENCODED_RUSTFLAGS` were already folded into every
            // target rustflags entry above. Clear both globals so Cargo never
            // shadows `CARGO_TARGET_<T>_RUSTFLAGS`.
            EnvKey::CargoEncodedRustflags.remove_var();
            EnvKey::Rustflags.remove_var();
        }
    }
    Ok(extra_cargo_args)
}

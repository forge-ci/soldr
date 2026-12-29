//! Conservative fallback for stable rustc rejecting `-Zthreads=<N>`.
//!
//! The flag is deliberately handled only when it comes from an environment
//! variable that we can rewrite for a child process. Cargo config values are
//! opaque to the front door, so those failures remain failures with a hint.

use std::collections::BTreeMap;

use crate::core::{is_rustflags_key, EnvKey, EnvName, RustFlags};

pub(crate) const ATTEMPTED_ENV: &str = "SOLDR_INTERNAL_ZTHREADS_FALLBACK_ATTEMPTED";
const NIGHTLY_ONLY_DIAGNOSTIC: &str = "the option `Z` is only accepted on the nightly compiler";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FallbackPlan {
    pub(crate) value: String,
    /// `None` means remove the variable from the child environment.
    pub(crate) env: BTreeMap<String, Option<String>>,
}

pub(crate) fn diagnostic_matches(stderr: &str) -> bool {
    stderr.contains(NIGHTLY_ONLY_DIAGNOSTIC)
}

pub(crate) fn environment_mentions_zthreads() -> bool {
    crate::core::snapshot_vars().any(|(key, value)| {
        let Some(name) = parse_supported_key(&key) else {
            return false;
        };
        parse_flags_for_key(&name, &value).mentions_zthreads()
    })
}

pub(crate) fn plan_from_environment() -> Option<FallbackPlan> {
    if super::env_flag_truthy(ATTEMPTED_ENV)
        || super::foreign_env_flag(EnvKey::RustcBootstrap.name())
    {
        return None;
    }

    let mut env = BTreeMap::new();
    let mut value: Option<String> = None;
    let mut saw_other_z = false;

    for (key, raw) in crate::core::snapshot_vars() {
        let Some(name) = parse_supported_key(&key) else {
            continue;
        };
        let encoded = matches!(name, EnvName::Key(EnvKey::CargoEncodedRustflags));
        let stripped = parse_flags_for_key(&name, &raw).strip_zthreads();
        if stripped.has_other_z_flags {
            saw_other_z = true;
            continue;
        }
        if let Some(candidate) = stripped.removed_value {
            if value
                .as_deref()
                .is_some_and(|existing| existing != candidate)
            {
                saw_other_z = true;
                continue;
            }
            value = Some(candidate);
            let replacement = if stripped.flags.is_empty() {
                None
            } else if encoded {
                Some(stripped.flags.to_encoded_0x1f())
            } else {
                Some(stripped.flags.to_whitespace_lossy())
            };
            env.insert(key, replacement);
        }
    }

    if saw_other_z || value.is_none() || env.is_empty() {
        return None;
    }
    Some(FallbackPlan {
        value: value.expect("checked above"),
        env,
    })
}

pub(crate) fn render_warning(value: &str, github_actions: bool, use_color: bool) -> String {
    let message = format!(
        "soldr: stable Rust rejected -Zthreads={value}; retrying once without it. Build output is unchanged, but compilation may be slower."
    );
    if github_actions {
        format!("::warning::{message}")
    } else {
        crate::color_choice::paint(&message, crate::color_choice::YELLOW, use_color)
    }
}

pub(crate) fn render_config_hint() -> &'static str {
    "soldr: stable Rust rejected -Zthreads, but the flag was not supplied through a removable Rust flags environment variable; remove it from Cargo config or provide it via RUSTFLAGS/CARGO_ENCODED_RUSTFLAGS."
}

fn parse_supported_key(key: &str) -> Option<EnvName> {
    EnvName::parse(key).filter(is_rustflags_key)
}

fn parse_flags_for_key(name: &EnvName, raw: &str) -> RustFlags {
    if matches!(name, EnvName::Key(EnvKey::CargoEncodedRustflags)) {
        RustFlags::from_encoded_0x1f(raw)
    } else {
        RustFlags::from_whitespace(raw)
    }
}

//! Hashing inputs and cargo-target helpers used by `cargo_front_door`.

#[cfg(test)]
use kernal_api::hash::Sha256Hasher;
#[cfg(test)]
use serde::Serialize;

#[cfg(test)]
use super::profile_debug::CargoProfileDebugDefault;

pub(crate) use soldr_core::cargo_args::cargo_target_triple;

#[cfg(test)]
pub(crate) fn build_env_inputs(
    cargo_profile_debug_default: Option<&CargoProfileDebugDefault>,
) -> Vec<(String, String)> {
    let mut vars = sorted_env_vars(|name| {
        name == "CARGO_BUILD_TARGET"
            || name == "CARGO_TARGET_DIR"
            || (name.starts_with("CARGO_TARGET_") && name.ends_with("_LINKER"))
            || matches!(name, "CC" | "CXX" | "AR" | "RANLIB" | "LD")
            || ["CC_", "CXX_", "AR_", "RANLIB_", "LD_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            || name.starts_with("CARGO_PROFILE_")
            || name.starts_with("CARGO_CFG_")
    });
    if let Some(default) = cargo_profile_debug_default {
        if !vars.iter().any(|(name, _)| name == default.env_var.name()) {
            vars.push((
                default.env_var.name().to_string(),
                default.value.to_string(),
            ));
        }
        vars.sort_by(|a, b| a.0.cmp(&b.0));
    }
    vars
}

#[cfg(test)]
pub(super) fn sorted_env_vars<F>(include: F) -> Vec<(String, String)>
where
    F: Fn(&str) -> bool,
{
    let mut vars = crate::core::snapshot_vars()
        .filter(|(name, _)| include(name))
        .collect::<Vec<_>>();
    vars.sort_by(|a, b| a.0.cmp(&b.0));
    vars
}

#[cfg(test)]
pub(crate) fn stable_hash_json<T: Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    sha256_bytes(&bytes)
}

#[cfg(test)]
pub(crate) fn sha256_bytes(bytes: &[u8]) -> String {
    Sha256Hasher::digest(bytes).to_hex()
}

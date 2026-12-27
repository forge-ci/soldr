//! Which profile a cook's `cargo chef prepare` hydrates (soldr#4109).
//!
//! `prepare` takes no profile flag, so with only the argv to go on the hydrate
//! pre-flight resolves `dev` and restores a dev archive into a `--release` or
//! `--profile <name>` cook, which reads none of it. `soldr cook` publishes its
//! profile here first, the same way `SOLDR_COOK_HYDRATE_TARGET` carries its
//! target (soldr#3043).
//!
//! Only `cargo chef prepare` reads the value. A later cargo run keeps resolving
//! its own profile, so a dev build after a release cook still hydrates the dev
//! archive for itself.

use super::cook_hydrate::resolve_profile_name;
use soldr_core::cargo_args::{CargoSubcommand, ChefPhase, ParsedCargoInvocation};

/// Called by `soldr cook` before any phase.
pub(crate) fn publish_cook_profile(profile: &str) {
    crate::core::EnvKey::SoldrCookHydrateProfile.set_var(profile);
}

/// The profile whose archive this front-door run should hydrate: the enclosing
/// cook's for its `cargo chef prepare`, otherwise the one the argv names.
pub(super) fn hydrate_profile_name(args: &[String]) -> String {
    let is_chef_prepare = matches!(
        ParsedCargoInvocation::parse(args).subcommand,
        Some(CargoSubcommand::Chef(ChefPhase::Prepare))
    );
    if is_chef_prepare {
        if let Ok(profile) = crate::core::EnvKey::SoldrCookHydrateProfile.var() {
            if !profile.trim().is_empty() {
                return profile.trim().to_string();
            }
        }
    }
    resolve_profile_name(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_string()).collect()
    }

    /// `soldr cook --release` must not make its `cargo chef prepare` look up,
    /// and restore, the dev archive. Serialized on `TEST_PROCESS_ENV_LOCK`
    /// (`soldr#5506`) so concurrent process-env mutations never collide.
    #[test]
    fn chef_prepare_hydrates_the_profile_of_the_enclosing_cook() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _restore = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrCookHydrateProfile);
        let prepare = argv(&["chef", "prepare", "--recipe-path", "/tmp/recipe.json"]);

        // Outside a cook: dev, as before.
        assert_eq!(hydrate_profile_name(&prepare), "dev");

        publish_cook_profile("dev");
        assert_eq!(hydrate_profile_name(&prepare), "dev");
        publish_cook_profile("release");
        assert_eq!(hydrate_profile_name(&prepare), "release");
        publish_cook_profile("ci");
        assert_eq!(hydrate_profile_name(&prepare), "ci");

        // Every other invocation keeps resolving its own profile.
        publish_cook_profile("release");
        assert_eq!(hydrate_profile_name(&argv(&["build"])), "dev");
        assert_eq!(
            hydrate_profile_name(&argv(&["chef", "cook", "--profile", "ci"])),
            "ci"
        );

        publish_cook_profile("  ");
        assert_eq!(hydrate_profile_name(&prepare), "dev");
    }
}

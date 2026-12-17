//! Automatic codegen-unit selection for child Cargo (soldr#4014).
//!
//! The workspace manifest no longer pins `codegen-units = 1` in any profile.
//! A pin was a workaround for the amalgamated zccache crate fanning out into
//! many LLVM threads; that fan-out is now bounded by admission (zccache's
//! built-in exclusive classifier for its own amalgamated crate, plus the
//! codegen-thread term in `soldr-daemon`'s memory estimate), so ordinary
//! builds get Cargo's default.
//!
//! Single-unit codegen is selected per build intent instead:
//!
//! * `SOLDR_CODEGEN_UNITS=<n>` is the explicit opt-in. It sets
//!   `CARGO_PROFILE_<PROFILE>_CODEGEN_UNITS=<n>` for the profile this Cargo
//!   invocation selects.
//! * A shipping build -- `SOLDR_RELEASE_CI=1` (set only by the publishing
//!   lane) with the `release` profile -- gets one unit, so the published
//!   binary keeps its size without a manifest pin.
//! * Everything else gets Cargo's default.
//!
//! A caller-set `CARGO_PROFILE_<PROFILE>_CODEGEN_UNITS` always wins.

use crate::core::{CommandTargetEnvExt as _, EnvFamily, EnvKey, EnvName, TargetEnvKey};
use soldr_core::cargo_args::{CargoProfile, ParsedCargoInvocation};

/// Why a codegen-unit count was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    /// `SOLDR_CODEGEN_UNITS` asked for it.
    Explicit,
    /// A publishing (`SOLDR_RELEASE_CI=1`) release build.
    Shipping,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Selection {
    pub(super) env_var: TargetEnvKey,
    pub(super) units: u32,
    pub(super) reason: Reason,
}

/// Apply the selection to `command`. Returns what was injected, if anything.
pub(super) fn apply(command: &mut std::process::Command, args: &[String]) -> Option<Selection> {
    let selection = select(args, |key| key.var().ok());
    if let Some(selection) = &selection {
        command.env_target(&selection.env_var, selection.units.to_string());
    }
    selection
}

/// Pure selection over the Cargo args and an environment lookup.
pub(super) fn select(
    args: &[String],
    env: impl Fn(&EnvName) -> Option<String>,
) -> Option<Selection> {
    let profile = ParsedCargoInvocation::parse(args).effective_profile()?;
    let env_var = profile_codegen_units_env(&profile)?;
    if env(&EnvName::Target(env_var.clone())).is_some_and(|value| !value.trim().is_empty()) {
        return None;
    }
    if let Some(raw) =
        env(&EnvKey::SoldrCodegenUnits.into()).filter(|value| !value.trim().is_empty())
    {
        return match raw.trim().parse::<u32>() {
            Ok(units) if units >= 1 => Some(Selection {
                env_var,
                units,
                reason: Reason::Explicit,
            }),
            _ => {
                eprintln!(
                    "soldr: warning: ignoring SOLDR_CODEGEN_UNITS={raw:?}; expected a positive integer"
                );
                None
            }
        };
    }
    if profile == CargoProfile::Release
        && env(&EnvKey::SoldrReleaseCi.into()).as_deref() == Some("1")
    {
        return Some(Selection {
            env_var,
            units: 1,
            reason: Reason::Shipping,
        });
    }
    None
}

/// `CARGO_PROFILE_<NAME>_CODEGEN_UNITS`, using Cargo's env-config spelling.
fn profile_codegen_units_env(profile: &CargoProfile) -> Option<TargetEnvKey> {
    EnvFamily::CargoProfileCodegenUnits.try_with_segment(&profile.env_segment())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    fn select_with(list: &[&str], env: &[(&str, &str)]) -> Option<Selection> {
        let env: HashMap<String, String> = env
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        select(&args(list), |key| env.get(key.name()).cloned())
    }

    #[test]
    fn malformed_profile_is_left_to_cargo() {
        for arg in ["--profile=", "--profile=bad=value"] {
            assert_eq!(
                select_with(&["build", arg], &[("SOLDR_CODEGEN_UNITS", "4")]),
                None
            );
        }
    }

    #[test]
    fn ordinary_builds_keep_cargos_default() {
        assert_eq!(select_with(&["build"], &[]), None);
        assert_eq!(select_with(&["build", "--release"], &[]), None);
        assert_eq!(select_with(&["test", "--workspace"], &[]), None);
    }

    #[test]
    fn publishing_release_build_gets_one_unit() {
        let selection = select_with(&["build", "--release"], &[("SOLDR_RELEASE_CI", "1")])
            .expect("shipping build selects one unit");
        assert_eq!(
            selection.env_var.name(),
            "CARGO_PROFILE_RELEASE_CODEGEN_UNITS"
        );
        assert_eq!(selection.units, 1);
        assert_eq!(selection.reason, Reason::Shipping);
        let profile = select_with(
            &["build", "--profile=release", "-p", "soldr-cli"],
            &[("SOLDR_RELEASE_CI", "1")],
        );
        assert_eq!(profile.map(|selection| selection.units), Some(1));
    }

    #[test]
    fn publishing_lane_leaves_non_shipping_profiles_alone() {
        for list in [
            &["build"][..],
            &["build", "--profile", "ci-release"][..],
            &["test"][..],
        ] {
            assert_eq!(select_with(list, &[("SOLDR_RELEASE_CI", "1")]), None);
        }
    }

    #[test]
    fn explicit_opt_in_targets_the_selected_profile() {
        let cases = [
            (&["build"][..], "CARGO_PROFILE_DEV_CODEGEN_UNITS"),
            (&["test"][..], "CARGO_PROFILE_TEST_CODEGEN_UNITS"),
            (&["nextest", "run"][..], "CARGO_PROFILE_TEST_CODEGEN_UNITS"),
            (
                &["build", "--release"][..],
                "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
            ),
            (
                &["build", "--profile", "ci-nextest"][..],
                "CARGO_PROFILE_CI_NEXTEST_CODEGEN_UNITS",
            ),
        ];
        for (list, env_var) in cases {
            let selection = select_with(list, &[("SOLDR_CODEGEN_UNITS", "4")])
                .unwrap_or_else(|| panic!("{list:?} selects explicit units"));
            assert_eq!(selection.env_var.name(), env_var);
            assert_eq!(selection.units, 4);
            assert_eq!(selection.reason, Reason::Explicit);
        }
    }

    #[test]
    fn caller_set_cargo_profile_env_wins() {
        assert_eq!(
            select_with(
                &["build", "--release"],
                &[
                    ("SOLDR_RELEASE_CI", "1"),
                    ("SOLDR_CODEGEN_UNITS", "1"),
                    ("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "16"),
                ],
            ),
            None
        );
    }

    #[test]
    fn invalid_opt_in_is_ignored() {
        assert_eq!(
            select_with(&["build"], &[("SOLDR_CODEGEN_UNITS", "0")]),
            None
        );
        assert_eq!(
            select_with(&["build"], &[("SOLDR_CODEGEN_UNITS", "many")]),
            None
        );
    }

    #[test]
    fn non_compiling_subcommands_are_untouched() {
        assert_eq!(
            select_with(&["metadata"], &[("SOLDR_CODEGEN_UNITS", "1")]),
            None
        );
        assert_eq!(select_with(&["fmt"], &[("SOLDR_RELEASE_CI", "1")]), None);
    }

    /// forge-ci/soldr#5132: leading `--manifest-path`, `-r`, and nextest `--cargo-profile`.
    #[test]
    fn issue_5132_manifest_path_before_subcommand_short_r_and_cargo_profile() {
        let shipping = select_with(
            &["--manifest-path", "foo/Cargo.toml", "build", "--release"],
            &[("SOLDR_RELEASE_CI", "1")],
        )
        .expect("manifest-path before build --release must select shipping release");
        assert_eq!(
            shipping.env_var.name(),
            "CARGO_PROFILE_RELEASE_CODEGEN_UNITS"
        );
        assert_eq!(shipping.units, 1);
        assert_eq!(shipping.reason, Reason::Shipping);

        let short_r = select_with(&["build", "-r"], &[("SOLDR_RELEASE_CI", "1")])
            .expect("build -r must select shipping release");
        assert_eq!(
            short_r.env_var.name(),
            "CARGO_PROFILE_RELEASE_CODEGEN_UNITS"
        );

        let nextest = select_with(
            &["nextest", "run", "--cargo-profile", "ci-nextest"],
            &[("SOLDR_CODEGEN_UNITS", "4")],
        )
        .expect("nextest --cargo-profile must target ci-nextest");
        assert_eq!(
            nextest.env_var.name(),
            "CARGO_PROFILE_CI_NEXTEST_CODEGEN_UNITS"
        );
    }
}

//! Backwards-compatible `ParsedCargoInvocation` projection over
//! [`crate::cargo_args::CargoInvocation`].
//!
//! Kept so untouched workspace crates consuming the legacy stringly fields
//! continue compiling cleanly while migrated callers adopt [`CargoInvocation`].

use crate::cargo_args::{
    BuiltinCargoVerb, CargoInvocation, CargoProfile, CargoSubcommand, NextestVerb,
};

/// Backwards-compatible projection of [`CargoInvocation`] for callers that
/// still consume stringly `manifest_path`/`target_dir`/`targets` fields.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
pub struct ParsedCargoInvocation {
    /// Leading rustup `+toolchain` directive (without `+`), if present.
    pub toolchain: Option<String>,
    /// Index of the primary Cargo subcommand in `args`.
    pub subcommand_index: Option<usize>,
    /// Index of the nested subverb (`nextest run`/`archive`/`list`, `chef cook`/`prepare`).
    pub subverb_index: Option<usize>,
    /// Typed Cargo subcommand classification.
    pub subcommand: Option<CargoSubcommand>,
    /// Explicit profile selected by `--release`, `-r`, `--profile`, or `--cargo-profile`.
    pub explicit_profile: Option<CargoProfile>,
    /// True when an explicit `--profile` or `--cargo-profile` had an empty/missing value.
    pub malformed_profile: bool,
    /// True when `--debug` appeared in Cargo-level arguments (`cargo install --debug`).
    pub debug_flag: bool,
    /// `--manifest-path` value, if present before `--`.
    pub manifest_path: Option<String>,
    /// `-j` / `--jobs` value, if present before `--`.
    pub jobs: Option<String>,
    /// `--target-dir` value (includes `dylint`'s cargo-check slice after its first `--`).
    pub target_dir: Option<String>,
    /// Whether any `--target-dir` flag appeared in Cargo-level arguments.
    pub has_target_dir_flag: bool,
    /// Explicit `--target` values in argv order before `--` (ignoring empty `--target=`).
    pub targets: Vec<String>,
    /// For `cargo dylint ... -- <cargo-args>`, explicit `--target` values in the cargo-check slice.
    pub dylint_cargo_targets: Vec<String>,
    /// Whether any `--target` or `--target=` token appeared before `--`.
    pub explicit_target_flag: bool,
    /// Raw `--config` values before `--`.
    pub config_overrides: Vec<String>,
    /// Index of the passthrough `--` separator (for `dylint`, the second `--` if present).
    pub passthrough_index: Option<usize>,
    /// True when `nextest run` carries flags that suppress test execution
    /// (`--no-run`, `--list`, `--archive-file`, `-h`/`--help`, `-V`/`--version`).
    pub nextest_skips_execution: bool,
}

impl From<CargoInvocation> for ParsedCargoInvocation {
    fn from(inv: CargoInvocation) -> Self {
        let is_dylint = matches!(inv.subcommand, Some(CargoSubcommand::Dylint));
        let target_dir = inv
            .effective_target_dir()
            .map(|p| p.to_string_lossy().into_owned());
        Self {
            toolchain: inv.toolchain,
            subcommand_index: inv.subcommand_index,
            subverb_index: inv.subverb_index,
            subcommand: inv.subcommand,
            explicit_profile: inv.explicit_profile,
            malformed_profile: inv.malformed_profile,
            debug_flag: inv.debug_flag,
            manifest_path: inv.manifest_path.map(|p| p.to_string_lossy().into_owned()),
            jobs: inv.jobs,
            target_dir,
            has_target_dir_flag: inv.spans.target_dir_flag_present,
            targets: inv.targets.into_iter().map(|t| t.triple()).collect(),
            dylint_cargo_targets: inv
                .dylint_cargo_targets
                .into_iter()
                .map(|t| t.triple())
                .collect(),
            explicit_target_flag: inv.spans.explicit_target_flag_present,
            config_overrides: inv.config_overrides,
            passthrough_index: if is_dylint {
                inv.dylint_passthrough_separator
            } else {
                inv.passthrough_separator
            },
            nextest_skips_execution: inv.flags.nextest_skips_execution,
        }
    }
}

impl ParsedCargoInvocation {
    /// Parse a Cargo front-door argv once into structured fields.
    pub fn parse(args: &[String]) -> Self {
        CargoInvocation::parse(args).into()
    }

    /// Resolved Cargo profile honoring explicit flags, `install --debug`, and
    /// subcommand defaults.
    pub fn effective_profile(&self) -> Option<CargoProfile> {
        if self.malformed_profile {
            return None;
        }
        let subcommand = self.subcommand.as_ref()?;
        if !subcommand.compiles_with_profile() {
            return None;
        }
        if let Some(profile) = &self.explicit_profile {
            return Some(profile.clone());
        }
        if matches!(
            subcommand,
            CargoSubcommand::Builtin(BuiltinCargoVerb::Install)
        ) && self.debug_flag
        {
            return Some(CargoProfile::Dev);
        }
        subcommand.default_profile()
    }

    /// Targets applying to the Cargo build/check step (for `dylint`, falls back
    /// to targets in the cargo-check slice after the first `--`).
    pub fn effective_targets(&self) -> &[String] {
        if matches!(self.subcommand, Some(CargoSubcommand::Dylint)) && self.targets.is_empty() {
            &self.dylint_cargo_targets
        } else {
            &self.targets
        }
    }

    /// First effective `--target` value, if any.
    pub fn first_target(&self) -> Option<&str> {
        self.effective_targets().first().map(String::as_str)
    }

    /// Single pre-`--` `--target` value; returns `None` if zero or multiple targets.
    pub fn single_target(&self) -> Option<&str> {
        (self.targets.len() == 1).then(|| self.targets[0].as_str())
    }

    /// Raw subcommand token slice from the original `args`.
    pub fn raw_subcommand<'a>(&self, args: &'a [String]) -> Option<&'a str> {
        self.subcommand_index
            .and_then(|idx| args.get(idx))
            .map(String::as_str)
    }

    /// True when the invocation is `cargo nextest run` (or `nextest r`) and
    /// does not suppress execution (`--no-run`, `--list`, `--archive-file`, etc.).
    pub fn is_executing_nextest_run(&self) -> bool {
        matches!(
            self.subcommand,
            Some(CargoSubcommand::Nextest(NextestVerb::Run))
        ) && !self.nextest_skips_execution
    }
}

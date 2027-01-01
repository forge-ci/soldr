//! Canonical Cargo invocation parsing and span-indexed argument rewriting
//! shared across dispatch, hooks, lint, diagnostics, and attestations.

use std::path::{Path, PathBuf};

#[path = "cargo_args_compat.rs"]
mod compat;
#[path = "cargo_args_rewrite.rs"]
mod rewrite;

pub use crate::cargo_args_types::{
    BuiltinCargoVerb, CargoProfile, CargoSubcommand, ChefPhase, NextestVerb, NonEmptyString,
};
pub use compat::ParsedCargoInvocation;
pub use rewrite::{
    apply_canonical_scope, extract_config_args, insert_before_separator, insert_global_args,
    replace_workspace_with_packages, rewrite_targets, rewrite_targets_in_place, strip_flag,
    strip_glibc_floors, strip_glibc_floors_in_place, with_message_format, ArgSpan,
    CargoColorChoice, CargoFeatureFlags, CargoMessageFormat, CargoOfflineFlags, FlagValueStyle,
    InvocationFlags, InvocationSpans, PackageSelection, TargetArg, TargetKindSelection,
    WholeTargetKind,
};

use crate::core::TargetSpec;

/// Long option name shared by Clap and the early argument scanners.
/// Reserved for the test harness. Never emit this option in nested commands.
pub const TEST_CACHE_OPT_OUT: &str = "no-cache";

/// soldr's private `cargo dylint` option: check Clippy in the same compiler
/// pass. `=lib,bins` limits the repository's lint libraries, never Clippy.
pub const DYLINT_WITH_CLIPPY: &str = "--with-clippy";

/// Whether this argv is a Dylint pass that also runs Clippy.
#[must_use]
pub fn dylint_runs_clippy(args: &[String]) -> bool {
    first_cargo_subcommand(args) == Some("dylint")
        && args
            .iter()
            .take_while(|arg| *arg != "--")
            .filter_map(|arg| arg.strip_prefix(DYLINT_WITH_CLIPPY))
            .any(|rest| rest.is_empty() || rest.starts_with('='))
}

/// Recognize the private top-level switch, including misplaced uses in Cargo args.
pub fn is_test_cache_opt_out(arg: &str) -> bool {
    arg.strip_prefix("--") == Some(TEST_CACHE_OPT_OUT)
}

/// Complete, strongly-typed parse of a `cargo ...` argument vector.
///
/// Parses Cargo options strictly ahead of `passthrough_separator` (`--`),
/// recording exact argv spans so rewrite/splice helpers never mutate tokens
/// passed to child binaries, test harnesses, or rustc/clippy after `--`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CargoInvocation {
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
    /// True when `--no-cache` appeared before `--`.
    pub no_cache: bool,
    /// `--manifest-path` value, if present before `--`.
    pub manifest_path: Option<PathBuf>,
    /// `--target-dir` value before `--`.
    pub target_dir: Option<PathBuf>,
    /// For `cargo dylint ... -- <cargo-args>`, `--target-dir` in the cargo-check slice.
    pub dylint_cargo_target_dir: Option<PathBuf>,
    /// `-C <dir>` / `-C=<dir>` working-directory override before `--`.
    pub change_dir: Option<PathBuf>,
    /// `-j` / `--jobs` value before `--`.
    pub jobs: Option<String>,
    /// Typed `--target` values in argv order before `--` (ignoring empty `--target=`).
    pub targets: Vec<TargetSpec>,
    /// For `cargo dylint ... -- <cargo-args>`, typed `--target` values in the cargo-check slice.
    pub dylint_cargo_targets: Vec<TargetSpec>,
    /// Package / workspace / exclude selectors before `--`.
    pub packages: PackageSelection,
    /// Feature selection flags (`--features`, `-F`, `--all-features`, `--no-default-features`).
    pub features: CargoFeatureFlags,
    /// Target-kind selectors (`--lib`, `--bins`, `--bin`, `--tests`, `--test`, etc.).
    pub target_kinds: TargetKindSelection,
    /// Network and lockfile constraint flags (`--offline`, `--locked`, `--frozen`).
    pub offline: CargoOfflineFlags,
    /// Typed `--message-format` value before `--`.
    pub message_format: Option<CargoMessageFormat>,
    /// Typed `--color` value before `--`.
    pub color: Option<CargoColorChoice>,
    /// `--filter-platform` values before `--`.
    pub filter_platforms: Vec<String>,
    /// Raw `--config` values before `--`.
    pub config_overrides: Vec<String>,
    /// Exact index of the first `--` passthrough separator, if present.
    pub passthrough_separator: Option<usize>,
    /// For `cargo dylint ... -- <cargo-args> -- <rustc-args>`, index of the second `--`.
    pub dylint_passthrough_separator: Option<usize>,
    /// Additional boolean flags (`--fix`, nextest execution suppression).
    pub flags: InvocationFlags,
    /// Exact pre-`--` argv spans used by span-indexed rewriters.
    pub spans: InvocationSpans,
}

impl CargoInvocation {
    /// Parse a Cargo front-door argv once into strongly-typed fields and spans.
    pub fn parse(args: &[String]) -> Self {
        let mut out = Self::default();
        out.scan_leading_globals(args);
        let Some(sub_idx) = out.subcommand_index else {
            return out;
        };
        out.classify_subcommand(args, sub_idx);
        out.scan_subcommand_options(args, sub_idx);
        out
    }

    /// Resolved Cargo profile honoring explicit flags, `install --debug`, and
    /// subcommand defaults. Returns `None` for non-compiling subcommands or
    /// malformed explicit `--profile=` / `--cargo-profile=` flags.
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
    pub fn effective_targets(&self) -> &[TargetSpec] {
        if matches!(self.subcommand, Some(CargoSubcommand::Dylint)) && self.targets.is_empty() {
            &self.dylint_cargo_targets
        } else {
            &self.targets
        }
    }

    /// First effective `--target` value, if any.
    pub fn first_target(&self) -> Option<&TargetSpec> {
        self.effective_targets().first()
    }

    /// Single pre-`--` `--target` value; returns `None` if zero or multiple targets.
    pub fn single_target(&self) -> Option<&TargetSpec> {
        (self.targets.len() == 1).then(|| &self.targets[0])
    }

    /// Effective `--target-dir` (includes `dylint`'s cargo-check slice fallback).
    pub fn effective_target_dir(&self) -> Option<&Path> {
        self.target_dir
            .as_deref()
            .or(self.dylint_cargo_target_dir.as_deref())
    }

    /// Raw subcommand token slice from the original `args`.
    pub fn raw_subcommand<'a>(&self, args: &'a [String]) -> Option<&'a str> {
        self.subcommand_index
            .and_then(|idx| args.get(idx))
            .map(String::as_str)
    }

    /// Slice of arguments strictly after the first `--` separator.
    pub fn passthrough_args<'a>(&self, args: &'a [String]) -> &'a [String] {
        self.passthrough_separator
            .and_then(|idx| args.get(idx + 1..))
            .unwrap_or(&[])
    }

    /// True when the invocation is `cargo nextest run` (or `nextest r`) and
    /// does not suppress execution (`--no-run`, `--list`, `--archive-file`, etc.).
    pub fn is_executing_nextest_run(&self) -> bool {
        matches!(
            self.subcommand,
            Some(CargoSubcommand::Nextest(NextestVerb::Run))
        ) && !self.flags.nextest_skips_execution
    }

    /// True when any `--target` or `--target=` token appeared before `--`.
    pub fn has_explicit_target_flag(&self) -> bool {
        self.spans.explicit_target_flag_present
    }

    /// True when any `--target-dir` flag appeared (including `dylint` cargo slice).
    pub fn has_target_dir_flag(&self) -> bool {
        self.spans.target_dir_flag_present
    }

    /// True when any `-C` flag appeared before `--`.
    pub fn has_change_dir_flag(&self) -> bool {
        self.spans.change_dir_flag_present
    }

    /// True when any `--config` flag appeared before `--`.
    pub fn has_config_before_separator(&self) -> bool {
        !self.spans.config_flags.is_empty()
    }

    /// True when `--fix` appeared before `--`.
    pub fn has_fix_flag(&self) -> bool {
        self.flags.fix
    }

    /// True when `--workspace` / `--all` was selected without `-p`/`--package`/`--exclude`.
    pub fn selects_workspace_only(&self) -> bool {
        self.packages.selects_workspace_only()
    }

    fn scan_leading_globals(&mut self, args: &[String]) {
        let mut idx = 0;
        while idx < args.len() {
            let arg = args[idx].as_str();
            if arg == "--" {
                self.passthrough_separator = Some(idx);
                return;
            }
            if let Some(rest) = arg.strip_prefix('+').filter(|r| !r.is_empty()) {
                if self.toolchain.is_none() {
                    self.toolchain = Some(rest.to_string());
                }
                idx += 1;
                continue;
            }
            if let Some(step) = self.consume_profile_flag(args, idx, false) {
                idx += step;
                continue;
            }
            if let Some(step) = self.consume_cargo_option(args, idx, false) {
                idx += step;
                continue;
            }
            if cargo_global_arg_takes_value(arg) || skipped_option_takes_value(arg) {
                idx += if arg.contains('=') || !next_is_flag_value(args, idx) {
                    1
                } else {
                    2
                };
                continue;
            }
            if arg.starts_with('-') {
                idx += 1;
                continue;
            }
            self.subcommand_index = Some(idx);
            return;
        }
    }

    fn classify_subcommand(&mut self, args: &[String], sub_idx: usize) {
        let token = args[sub_idx].as_str();
        let classified = match token {
            "nextest" => {
                let verb_idx = first_nextest_verb_index(args, sub_idx);
                self.subverb_index = verb_idx;
                let verb = verb_idx
                    .and_then(|i| args.get(i))
                    .map_or(NextestVerb::None, |tok| NextestVerb::parse(tok));
                CargoSubcommand::Nextest(verb)
            }
            "chef" => {
                let phase_idx = first_chef_phase_index(args, sub_idx);
                self.subverb_index = phase_idx;
                let phase = phase_idx
                    .and_then(|i| args.get(i))
                    .map_or(ChefPhase::None, |tok| ChefPhase::parse(tok));
                CargoSubcommand::Chef(phase)
            }
            "watch" => {
                let inner = extract_watch_inner_subcommands(args, sub_idx)
                    .into_iter()
                    .map(|tok| CargoSubcommand::from_token(&tok))
                    .collect();
                CargoSubcommand::Watch { inner }
            }
            other => CargoSubcommand::from_token(other),
        };
        self.subcommand = Some(classified);
    }

    fn scan_subcommand_options(&mut self, args: &[String], sub_idx: usize) {
        let is_dylint = matches!(self.subcommand, Some(CargoSubcommand::Dylint));
        let is_nextest = matches!(self.subcommand, Some(CargoSubcommand::Nextest(_)));
        let mut idx = sub_idx + 1;
        let mut in_dylint_cargo_slice = false;

        while idx < args.len() {
            if Some(idx) == self.subverb_index {
                idx += 1;
                continue;
            }
            let arg = args[idx].as_str();
            if arg == "--" {
                if self.passthrough_separator.is_none() {
                    self.passthrough_separator = Some(idx);
                }
                if is_dylint && !in_dylint_cargo_slice {
                    in_dylint_cargo_slice = true;
                    idx += 1;
                    continue;
                }
                if is_dylint {
                    self.dylint_passthrough_separator = Some(idx);
                }
                break;
            }
            if in_dylint_cargo_slice {
                idx += self.consume_dylint_cargo_slice_flag(args, idx).unwrap_or(1);
                continue;
            }
            if is_nextest && self.consume_nextest_flag(args, idx, &mut idx) {
                continue;
            }
            if let Some(step) = self.consume_profile_flag(args, idx, is_nextest) {
                idx += step;
                continue;
            }
            if let Some(step) = self.consume_cargo_option(args, idx, false) {
                idx += step;
                continue;
            }
            if skipped_option_takes_value(arg) {
                idx += if arg.contains('=') || !next_is_flag_value(args, idx) {
                    1
                } else {
                    2
                };
                continue;
            }
            idx += 1;
        }
    }

    fn consume_dylint_cargo_slice_flag(&mut self, args: &[String], idx: usize) -> Option<usize> {
        if let Some(step) = self.consume_target_flag(args, idx, true) {
            return Some(step);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--target-dir") {
            self.spans.target_dir_flag_present = true;
            if !val.is_empty() {
                self.dylint_cargo_target_dir = Some(PathBuf::from(val));
            }
            return Some(step);
        }
        if args[idx] == "--target-dir" {
            self.spans.target_dir_flag_present = true;
            return Some(1);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--manifest-path") {
            if !val.is_empty() && self.manifest_path.is_none() {
                self.manifest_path = Some(PathBuf::from(val));
            }
            return Some(step);
        }
        if let Some((val, step)) = take_jobs_flag(args, idx) {
            if !val.is_empty() && self.jobs.is_none() {
                self.jobs = Some(val.to_string());
            }
            return Some(step);
        }
        None
    }

    fn consume_nextest_flag(&mut self, args: &[String], idx: usize, next_idx: &mut usize) -> bool {
        let arg = args[idx].as_str();
        match arg {
            "--no-run" | "--list" | "-h" | "--help" | "-V" | "--version" => {
                self.flags.nextest_skips_execution = true;
                *next_idx = idx + 1;
                true
            }
            "--archive-file" => {
                self.flags.nextest_skips_execution = true;
                *next_idx = idx + if next_is_flag_value(args, idx) { 2 } else { 1 };
                true
            }
            s if s.starts_with("--archive-file=") => {
                self.flags.nextest_skips_execution = true;
                *next_idx = idx + 1;
                true
            }
            // In cargo-nextest, `-P` / `--profile` selects a nextest config
            // profile, NOT the Cargo build profile (which is `--cargo-profile`).
            "-P" | "--profile" => {
                *next_idx = idx + if next_is_flag_value(args, idx) { 2 } else { 1 };
                true
            }
            s if s.starts_with("--profile=") || s.starts_with("-P=") => {
                *next_idx = idx + 1;
                true
            }
            _ => false,
        }
    }

    fn consume_profile_flag(
        &mut self,
        args: &[String],
        idx: usize,
        is_nextest: bool,
    ) -> Option<usize> {
        let arg = args[idx].as_str();
        if arg == "--release" || arg == "-r" {
            self.explicit_profile = Some(CargoProfile::Release);
            return Some(1);
        }
        let profile_flag = if is_nextest {
            "--cargo-profile"
        } else {
            "--profile"
        };
        if arg == profile_flag {
            if let Some(val) = args.get(idx + 1).filter(|v| *v != "--") {
                if let Some(parsed) = CargoProfile::parse(val) {
                    self.explicit_profile = Some(parsed);
                } else {
                    self.malformed_profile = true;
                }
                return Some(2);
            }
            self.malformed_profile = true;
            return Some(1);
        }
        if let Some(val) = arg
            .strip_prefix(profile_flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            if let Some(parsed) = CargoProfile::parse(val) {
                self.explicit_profile = Some(parsed);
            } else {
                self.malformed_profile = true;
            }
            return Some(1);
        }
        None
    }

    fn consume_cargo_option(
        &mut self,
        args: &[String],
        idx: usize,
        in_dylint_cargo_slice: bool,
    ) -> Option<usize> {
        if let Some(step) = self.consume_target_flag(args, idx, in_dylint_cargo_slice) {
            return Some(step);
        }
        if let Some(step) = self.consume_path_and_config_flag(args, idx) {
            return Some(step);
        }
        if let Some(step) = self.consume_package_flag(args, idx) {
            return Some(step);
        }
        if let Some(step) = self.consume_feature_flag(args, idx) {
            return Some(step);
        }
        if let Some(step) = self.consume_target_kind_flag(args, idx) {
            return Some(step);
        }
        self.consume_misc_flag(args, idx)
    }

    fn consume_path_and_config_flag(&mut self, args: &[String], idx: usize) -> Option<usize> {
        let arg = args[idx].as_str();
        if let Some((val, step)) = take_flag_value(args, idx, "--manifest-path") {
            if !val.is_empty() {
                self.manifest_path = Some(PathBuf::from(val));
            }
            return Some(step);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--target-dir") {
            self.spans.target_dir_flag_present = true;
            if !val.is_empty() {
                self.target_dir = Some(PathBuf::from(val));
            }
            return Some(step);
        }
        if arg == "--target-dir" {
            self.spans.target_dir_flag_present = true;
            return Some(1);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "-C") {
            self.spans.change_dir_flag_present = true;
            if !val.is_empty() {
                self.change_dir = Some(PathBuf::from(val));
            }
            return Some(step);
        }
        if arg == "-C" {
            self.spans.change_dir_flag_present = true;
            return Some(1);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--config") {
            self.config_overrides.push(val.to_string());
            self.spans.config_flags.push(ArgSpan::new(idx, idx + step));
            return Some(step);
        }
        if arg == "--config" {
            self.spans.config_flags.push(ArgSpan::new(idx, idx + 1));
            return Some(1);
        }
        if let Some((val, step)) = take_jobs_flag(args, idx) {
            if !val.is_empty() {
                self.jobs = Some(val.to_string());
            }
            return Some(step);
        }
        None
    }

    fn consume_package_flag(&mut self, args: &[String], idx: usize) -> Option<usize> {
        let arg = args[idx].as_str();
        if matches!(arg, "--workspace" | "--all") {
            self.packages.workspace = true;
            self.spans.workspace_flags.push(ArgSpan::new(idx, idx + 1));
            return Some(1);
        }
        if let Some((val, step)) = take_short_or_long_value(args, idx, "-p", "--package") {
            self.packages.has_package_flag = true;
            if !val.is_empty() {
                self.packages.packages.push(val.to_string());
            }
            return Some(step);
        }
        if matches!(arg, "-p" | "--package") {
            self.packages.has_package_flag = true;
            return Some(1);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--exclude") {
            self.packages.has_exclude_flag = true;
            if !val.is_empty() {
                self.packages.excludes.push(val.to_string());
            }
            return Some(step);
        }
        if arg == "--exclude" {
            self.packages.has_exclude_flag = true;
            return Some(1);
        }
        None
    }

    fn consume_feature_flag(&mut self, args: &[String], idx: usize) -> Option<usize> {
        let arg = args[idx].as_str();
        if arg == "--all-features" {
            self.features.all_features = true;
            return Some(1);
        }
        if arg == "--no-default-features" {
            self.features.no_default_features = true;
            return Some(1);
        }
        if let Some((val, step)) = take_short_or_long_value(args, idx, "-F", "--features") {
            self.features.features.push(val.to_string());
            return Some(step);
        }
        if matches!(arg, "-F" | "--features") {
            return Some(1);
        }
        None
    }

    fn consume_target_kind_flag(&mut self, args: &[String], idx: usize) -> Option<usize> {
        let arg = args[idx].as_str();
        let whole = match arg {
            "--lib" => Some(WholeTargetKind::Lib),
            "--bins" => Some(WholeTargetKind::Bins),
            "--tests" => Some(WholeTargetKind::Tests),
            "--benches" => Some(WholeTargetKind::Benches),
            "--examples" => Some(WholeTargetKind::Examples),
            "--all-targets" => Some(WholeTargetKind::AllTargets),
            "--doc" => Some(WholeTargetKind::Doc),
            _ => None,
        };
        if let Some(kind) = whole {
            self.target_kinds.whole.insert(kind);
            return Some(1);
        }
        for (flag, slot) in [
            ("--bin", &mut self.target_kinds.bin_names),
            ("--test", &mut self.target_kinds.test_names),
            ("--bench", &mut self.target_kinds.bench_names),
            ("--example", &mut self.target_kinds.example_names),
        ] {
            if let Some((val, step)) = take_flag_value(args, idx, flag) {
                self.target_kinds.has_non_lib_selector = true;
                if !val.is_empty() {
                    slot.push(val.to_string());
                }
                return Some(step);
            }
            if arg == flag {
                self.target_kinds.has_non_lib_selector = true;
                return Some(1);
            }
        }
        None
    }

    fn consume_misc_flag(&mut self, args: &[String], idx: usize) -> Option<usize> {
        let arg = args[idx].as_str();
        match arg {
            "--offline" => {
                self.offline.offline = true;
                return Some(1);
            }
            "--locked" => {
                self.offline.locked = true;
                return Some(1);
            }
            "--frozen" => {
                self.offline.frozen = true;
                return Some(1);
            }
            "--debug" => {
                self.debug_flag = true;
                return Some(1);
            }
            option if is_test_cache_opt_out(option) => {
                self.no_cache = true;
                return Some(1);
            }
            "--fix" => {
                self.flags.fix = true;
                return Some(1);
            }
            _ => {}
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--message-format") {
            if let Some(parsed) = CargoMessageFormat::parse(val) {
                self.message_format = Some(parsed);
            }
            return Some(step);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--color") {
            if let Some(parsed) = CargoColorChoice::parse(val) {
                self.color = Some(parsed);
            }
            return Some(step);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--filter-platform") {
            if !val.is_empty() {
                self.filter_platforms.push(val.to_string());
            }
            return Some(step);
        }
        None
    }

    fn consume_target_flag(
        &mut self,
        args: &[String],
        idx: usize,
        in_dylint_cargo_slice: bool,
    ) -> Option<usize> {
        let arg = args[idx].as_str();
        let dest = if in_dylint_cargo_slice {
            &mut self.dylint_cargo_targets
        } else {
            &mut self.targets
        };
        if let Some(value) = arg.strip_prefix("--target=") {
            if !in_dylint_cargo_slice {
                self.spans.explicit_target_flag_present = true;
            }
            if !value.is_empty() {
                let spec = TargetSpec::parse(value).ok();
                if let Some(parsed) = spec.clone() {
                    dest.push(parsed);
                }
                if !in_dylint_cargo_slice {
                    self.spans.target_args.push(TargetArg {
                        span: ArgSpan::new(idx, idx + 1),
                        style: FlagValueStyle::InlineEquals,
                        raw: value.to_string(),
                        spec,
                    });
                }
            }
            return Some(1);
        }
        if arg == "--target" {
            if !in_dylint_cargo_slice {
                self.spans.explicit_target_flag_present = true;
            }
            if let Some(value) = args
                .get(idx + 1)
                .filter(|v| !v.is_empty() && !v.starts_with('-'))
            {
                let spec = TargetSpec::parse(value).ok();
                if let Some(parsed) = spec.clone() {
                    dest.push(parsed);
                }
                if !in_dylint_cargo_slice {
                    self.spans.target_args.push(TargetArg {
                        span: ArgSpan::new(idx, idx + 2),
                        style: FlagValueStyle::Separate,
                        raw: value.clone(),
                        spec,
                    });
                }
                return Some(2);
            }
            return Some(1);
        }
        None
    }
}

fn take_flag_value<'a>(args: &'a [String], idx: usize, flag: &str) -> Option<(&'a str, usize)> {
    let arg = args[idx].as_str();
    if arg == flag {
        let value = args.get(idx + 1).filter(|v| *v != "--")?;
        return Some((value.as_str(), 2));
    }
    let value = arg.strip_prefix(flag)?.strip_prefix('=')?;
    Some((value, 1))
}

fn take_short_or_long_value<'a>(
    args: &'a [String],
    idx: usize,
    short: &str,
    long: &str,
) -> Option<(&'a str, usize)> {
    if let Some(pair) = take_flag_value(args, idx, long) {
        return Some(pair);
    }
    if let Some(pair) = take_flag_value(args, idx, short) {
        return Some(pair);
    }
    let rest = args[idx].strip_prefix(short).filter(|r| !r.is_empty())?;
    Some((rest, 1))
}

fn take_jobs_flag(args: &[String], idx: usize) -> Option<(&str, usize)> {
    take_short_or_long_value(args, idx, "-j", "--jobs")
}

fn skipped_option_takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "--exclude-from-test" | "-E" | "--filter-expr" | "--test-threads"
    ) || arg.starts_with("--exclude-from-test=")
        || arg.starts_with("-E=")
        || arg.starts_with("--filter-expr=")
        || arg.starts_with("--test-threads=")
}

fn next_is_flag_value(args: &[String], idx: usize) -> bool {
    args.get(idx + 1).is_some_and(|v| v != "--")
}

/// Locate the inner nextest verb (`run`, `archive`, `list`, ...) after `nextest`.
pub fn first_nextest_verb_index(args: &[String], nextest_idx: usize) -> Option<usize> {
    let mut skip_next = false;
    for (index, arg) in args.iter().enumerate().skip(nextest_idx + 1) {
        if arg == "--" {
            return None;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if nextest_global_arg_takes_value(arg) {
            skip_next = !arg.contains('=');
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return Some(index);
    }
    None
}

fn nextest_global_arg_takes_value(arg: &str) -> bool {
    matches!(arg, "--color" | "--config-file" | "--tool-config-file")
        || arg.starts_with("--color=")
        || arg.starts_with("--config-file=")
        || arg.starts_with("--tool-config-file=")
}

fn first_chef_phase_index(args: &[String], chef_idx: usize) -> Option<usize> {
    let mut skip_next = false;
    for (index, arg) in args.iter().enumerate().skip(chef_idx + 1) {
        if arg == "--" {
            return None;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if cargo_global_arg_takes_value(arg) {
            skip_next = !arg.contains('=');
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return Some(index);
    }
    None
}

fn extract_watch_inner_subcommands(args: &[String], watch_idx: usize) -> Vec<String> {
    let mut subcommands = Vec::new();
    let mut iter = args.iter().skip(watch_idx + 1);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        let value = if matches!(arg.as_str(), "--exec" | "--shell" | "-x" | "-s") {
            iter.next().map(String::as_str)
        } else {
            arg.strip_prefix("--exec=")
                .or_else(|| arg.strip_prefix("--shell="))
                .or_else(|| arg.strip_prefix("-x="))
                .or_else(|| arg.strip_prefix("-s="))
        };
        if let Some(sub) = value.and_then(inner_subcommand_from_exec_value) {
            subcommands.push(sub);
        }
    }
    subcommands
}

fn inner_subcommand_from_exec_value(value: &str) -> Option<String> {
    let mut tokens = value.split_whitespace();
    let mut first = tokens.next()?;
    if first == "cargo" {
        first = tokens.next()?;
    }
    while first.starts_with('+') && first.len() > 1 {
        first = tokens.next()?;
    }
    Some(first.to_string())
}

/// Return the first positional argument (skipping flags) of the cargo
/// front-door args, which is conventionally the cargo subcommand.
pub fn first_cargo_subcommand(args: &[String]) -> Option<&str> {
    first_cargo_subcommand_index(args).map(|idx| args[idx].as_str())
}

pub fn first_cargo_subcommand_index(args: &[String]) -> Option<usize> {
    let mut skip_next = false;
    for (idx, arg) in args.iter().enumerate() {
        if arg == "--" {
            break;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg.starts_with('+') && arg.len() > 1 {
            continue;
        }
        if cargo_global_arg_takes_value(arg) {
            skip_next = !arg.contains('=');
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return Some(idx);
    }
    None
}

pub fn cargo_global_arg_takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "-C" | "-Z"
            | "-j"
            | "--color"
            | "--config"
            | "--jobs"
            | "--manifest-path"
            | "--message-format"
            | "--target-dir"
    ) || arg.starts_with("-C=")
        || arg.starts_with("-Z=")
        || arg.starts_with("-j=")
        || arg.starts_with("--color=")
        || arg.starts_with("--config=")
        || arg.starts_with("--jobs=")
        || arg.starts_with("--manifest-path=")
        || arg.starts_with("--message-format=")
        || arg.starts_with("--target-dir=")
}

/// Extract the first `--target <value>` (either spelling) argument from a cargo
/// invocation's argv, stopping at `--` (except for `cargo dylint`, whose first
/// `--` enters the inner Cargo check options) and ignoring empty `--target=`.
pub fn target_arg_value(args: &[String]) -> Option<String> {
    CargoInvocation::parse(args)
        .first_target()
        .map(TargetSpec::triple)
}

/// Target options in argv order, excluding arguments forwarded after `--`.
pub fn cargo_target_options(
    args: &[String],
) -> impl Iterator<Item = (std::ops::Range<usize>, &str)> {
    let parsed = CargoInvocation::parse(args);
    let spans: Vec<ArgSpan> = parsed
        .spans
        .target_args
        .into_iter()
        .map(|t| t.span)
        .collect();
    spans.into_iter().filter_map(move |span| {
        let range = span.range();
        let value = if range.len() == 1 {
            args.get(range.start)?.strip_prefix("--target=")?
        } else {
            args.get(range.start + 1)?.as_str()
        };
        (!value.is_empty()).then_some((range, value))
    })
}

pub fn cargo_args_targets(args: &[String]) -> impl Iterator<Item = &str> {
    cargo_target_options(args).map(|(_, target)| target)
}

pub fn cargo_target_triple(args: &[String], host: &str) -> String {
    let mut targets = cargo_args_targets(args);
    match (targets.next(), targets.next()) {
        (Some(target), None) => target.to_owned(),
        (None, _) => crate::core::EnvKey::CargoBuildTarget
            .var()
            .unwrap_or_else(|_| host.to_owned()),
        // Completion telemetry has a single-target field. Leave it unset
        // for batches instead of attributing the work to the host.
        (Some(_), Some(_)) => String::new(),
    }
}

#[cfg(test)]
#[path = "cargo_args_tests.rs"]
mod tests;

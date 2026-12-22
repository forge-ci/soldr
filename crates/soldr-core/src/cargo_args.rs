//! Canonical Cargo invocation parsing shared across dispatch, hooks, lint, and attestations.

pub use crate::cargo_args_types::{
    BuiltinCargoVerb, CargoProfile, CargoSubcommand, ChefPhase, NextestVerb, NonEmptyString,
};

/// Canonical parse of a `cargo ...` argument vector.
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

impl ParsedCargoInvocation {
    /// Parse a Cargo front-door argv once into structured fields.
    pub fn parse(args: &[String]) -> Self {
        let mut out = Self {
            toolchain: None,
            subcommand_index: None,
            subverb_index: None,
            subcommand: None,
            explicit_profile: None,
            malformed_profile: false,
            debug_flag: false,
            manifest_path: None,
            jobs: None,
            target_dir: None,
            has_target_dir_flag: false,
            targets: Vec::new(),
            dylint_cargo_targets: Vec::new(),
            explicit_target_flag: false,
            config_overrides: Vec::new(),
            passthrough_index: None,
            nextest_skips_execution: false,
        };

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

    fn scan_leading_globals(&mut self, args: &[String]) {
        let mut idx = 0;
        while idx < args.len() {
            let arg = args[idx].as_str();
            if arg == "--" {
                self.passthrough_index = Some(idx);
                return;
            }
            if let Some(rest) = arg.strip_prefix('+').filter(|r| !r.is_empty()) {
                if self.toolchain.is_none() {
                    self.toolchain = Some(rest.to_string());
                }
                idx += 1;
                continue;
            }
            if let Some(step) = self.consume_shared_flag(args, idx, false) {
                idx += step;
                continue;
            }
            if cargo_global_arg_takes_value(arg) {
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
                if is_dylint && !in_dylint_cargo_slice {
                    in_dylint_cargo_slice = true;
                    idx += 1;
                    continue;
                }
                self.passthrough_index = Some(idx);
                break;
            }
            if is_nextest && self.consume_nextest_flag(args, idx, &mut idx) {
                continue;
            }
            if let Some(step) = self.consume_profile_flag(args, idx, is_nextest) {
                idx += step;
                continue;
            }
            if let Some(step) = self.consume_shared_flag(args, idx, in_dylint_cargo_slice) {
                idx += step;
                continue;
            }
            if arg == "--debug" {
                self.debug_flag = true;
                idx += 1;
                continue;
            }
            idx += 1;
        }
    }

    fn consume_nextest_flag(&mut self, args: &[String], idx: usize, next_idx: &mut usize) -> bool {
        let arg = args[idx].as_str();
        match arg {
            "--no-run" | "--list" | "-h" | "--help" | "-V" | "--version" => {
                self.nextest_skips_execution = true;
                *next_idx = idx + 1;
                true
            }
            "--archive-file" => {
                self.nextest_skips_execution = true;
                *next_idx = idx + if next_is_flag_value(args, idx) { 2 } else { 1 };
                true
            }
            s if s.starts_with("--archive-file=") => {
                self.nextest_skips_execution = true;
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

    fn consume_shared_flag(
        &mut self,
        args: &[String],
        idx: usize,
        in_dylint_cargo_slice: bool,
    ) -> Option<usize> {
        let arg = args[idx].as_str();
        if let Some(step) = self.consume_target_flag(args, idx, in_dylint_cargo_slice) {
            return Some(step);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--manifest-path") {
            if !val.is_empty() {
                self.manifest_path = Some(val.to_string());
            }
            return Some(step);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--target-dir") {
            self.has_target_dir_flag = true;
            if !val.is_empty() {
                self.target_dir = Some(val.to_string());
            }
            return Some(step);
        }
        if arg == "--target-dir" {
            self.has_target_dir_flag = true;
            return Some(1);
        }
        if let Some((val, step)) = take_flag_value(args, idx, "--config") {
            self.config_overrides.push(val.to_string());
            return Some(step);
        }
        if let Some((val, step)) = take_jobs_flag(args, idx) {
            if !val.is_empty() {
                self.jobs = Some(val.to_string());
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
                self.explicit_target_flag = true;
            }
            if !value.is_empty() {
                dest.push(value.to_string());
            }
            return Some(1);
        }
        if arg == "--target" {
            if !in_dylint_cargo_slice {
                self.explicit_target_flag = true;
            }
            if let Some(value) = args
                .get(idx + 1)
                .filter(|v| !v.is_empty() && !v.starts_with('-'))
            {
                dest.push(value.clone());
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

fn take_jobs_flag(args: &[String], idx: usize) -> Option<(&str, usize)> {
    let arg = args[idx].as_str();
    if let Some(pair) = take_flag_value(args, idx, "--jobs") {
        return Some(pair);
    }
    if let Some(pair) = take_flag_value(args, idx, "-j") {
        return Some(pair);
    }
    if let Some(rest) = arg.strip_prefix("-j").filter(|r| !r.is_empty()) {
        return Some((rest, 1));
    }
    None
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
    ParsedCargoInvocation::parse(args)
        .first_target()
        .map(str::to_owned)
}

/// Target options in argv order, excluding arguments forwarded after `--`.
pub fn cargo_target_options(
    args: &[String],
) -> impl Iterator<Item = (std::ops::Range<usize>, &str)> {
    let mut args = args
        .iter()
        .enumerate()
        .take_while(|(_, arg)| *arg != "--")
        .peekable();
    std::iter::from_fn(move || {
        while let Some((index, arg)) = args.next() {
            if let Some(value) = arg
                .strip_prefix("--target=")
                .filter(|value| !value.is_empty())
            {
                return Some((index..index + 1, value));
            }
            if arg == "--target"
                && args
                    .peek()
                    .is_some_and(|(_, value)| !value.is_empty() && !value.starts_with('-'))
            {
                if let Some((_, value)) = args.next() {
                    return Some((index..index + 2, value.as_str()));
                }
            }
        }
        None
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

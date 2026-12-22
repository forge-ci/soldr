//! Cargo subcommand sniffing and cacheability classification.
//!
//! Thin facade over [`soldr_core::cargo_args::ParsedCargoInvocation`] so all
//! front-door callers share a single canonical parser and subcommand table.
//! The helpers are all argv-only and intentionally do no I/O.

use soldr_core::cargo_args::{BuiltinCargoVerb, CargoSubcommand, ParsedCargoInvocation};

/// True when the cargo argv resolves to `cargo run` (or `cargo r`).
pub(super) fn is_cargo_run_invocation(args: &[String]) -> bool {
    matches!(
        ParsedCargoInvocation::parse(args).subcommand,
        Some(CargoSubcommand::Builtin(BuiltinCargoVerb::Run))
    )
}

pub(crate) use soldr_core::cargo_args::{
    cargo_global_arg_takes_value, first_cargo_subcommand, first_cargo_subcommand_index,
};

pub(crate) fn cargo_args_use_reserved_no_cache(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--no-cache" {
            return true;
        }
    }
    false
}

/// Strip Cargo's rustup-proxy `+toolchain` directive from the leading global
/// arg region and return the selected toolchain without the `+`.
///
/// soldr resolves and execs a concrete cargo binary instead of rustup's cargo
/// proxy, so forwarding `+nightly` would make cargo treat it as a subcommand.
/// The front door maps the directive to `RUSTUP_TOOLCHAIN` instead.
pub(super) fn strip_cargo_toolchain_directive(args: &[String]) -> (Vec<String>, Option<String>) {
    let mut cleaned = Vec::with_capacity(args.len());
    let mut toolchain = None;
    let mut skip_next = false;
    let mut before_subcommand = true;

    for arg in args {
        if !before_subcommand {
            cleaned.push(arg.clone());
            continue;
        }
        if skip_next {
            skip_next = false;
            cleaned.push(arg.clone());
            continue;
        }
        if arg == "--" {
            before_subcommand = false;
            cleaned.push(arg.clone());
            continue;
        }
        if let Some(rest) = arg.strip_prefix('+').filter(|rest| !rest.is_empty()) {
            if toolchain.is_none() {
                toolchain = Some(rest.to_string());
                continue;
            }
        }
        if cargo_global_arg_takes_value(arg) {
            skip_next = !arg.contains('=');
            cleaned.push(arg.clone());
            continue;
        }
        if arg.starts_with('-') {
            cleaned.push(arg.clone());
            continue;
        }
        before_subcommand = false;
        cleaned.push(arg.clone());
    }

    (cleaned, toolchain)
}

pub(crate) fn cargo_args_are_cacheable(args: &[String]) -> bool {
    let Some(subcommand) = ParsedCargoInvocation::parse(args).subcommand else {
        return false;
    };
    subcommand_engages_build_hooks(&subcommand)
}

fn subcommand_engages_build_hooks(subcommand: &CargoSubcommand) -> bool {
    match subcommand {
        CargoSubcommand::Watch { inner } => inner.iter().any(subcommand_engages_build_hooks),
        CargoSubcommand::Unknown(name) => crate::fetch::wraps_inner_cargo_build(name),
        other @ (CargoSubcommand::Builtin(_)
        | CargoSubcommand::Nextest(_)
        | CargoSubcommand::Chef(_)
        | CargoSubcommand::Dylint
        | CargoSubcommand::KnownTool(_)) => other.engages_build_hooks(),
    }
}

/// Return whether an unmediated Cargo invocation may write compiler outputs.
///
/// This is deliberately broader than [`cargo_args_are_cacheable`]. Unknown
/// cargo plugins default conservatively to "may compile".
pub(crate) fn cargo_args_may_compile_unmediated(args: &[String]) -> bool {
    let Some(subcommand) = ParsedCargoInvocation::parse(args).subcommand else {
        return false;
    };
    match &subcommand {
        CargoSubcommand::Unknown(name)
            if crate::fetch::lookup_by_cargo_subcommand(name).is_some() =>
        {
            crate::fetch::wraps_inner_cargo_build(name)
        }
        other @ (CargoSubcommand::Builtin(_)
        | CargoSubcommand::Nextest(_)
        | CargoSubcommand::Chef(_)
        | CargoSubcommand::Dylint
        | CargoSubcommand::Watch { .. }
        | CargoSubcommand::KnownTool(_)
        | CargoSubcommand::Unknown(_)) => other.may_compile_unmediated(),
    }
}

pub(crate) fn cargo_args_should_apply_rustfmt_shim(args: &[String]) -> bool {
    ParsedCargoInvocation::parse(args)
        .subcommand
        .as_ref()
        .is_some_and(CargoSubcommand::should_apply_rustfmt_shim)
}

pub(crate) fn cargo_args_specify_target(args: &[String]) -> bool {
    ParsedCargoInvocation::parse(args).explicit_target_flag
}

pub(crate) use soldr_core::cargo_args::cargo_args_targets;

/// Resolve a target only for consumers that require a single target.
pub(super) fn cargo_args_target(args: &[String]) -> Option<&str> {
    let mut targets = cargo_args_targets(args);
    let first = targets.next()?;
    targets.next().is_none().then_some(first)
}

/// Owned form of [`cargo_args_target`].
pub(super) fn cargo_args_target_value(args: &[String]) -> Option<String> {
    cargo_args_target(args).map(str::to_owned)
}

#[cfg(test)]
mod target_tests {
    use super::{cargo_args_target, cargo_args_target_value};

    fn argvec(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn handles_space_separated_and_equals_forms() {
        let space = argvec("xwin build --release --target aarch64-pc-windows-msvc");
        assert_eq!(cargo_args_target(&space), Some("aarch64-pc-windows-msvc"));
        let equals = argvec("xwin build --release --target=x86_64-pc-windows-msvc");
        assert_eq!(cargo_args_target(&equals), Some("x86_64-pc-windows-msvc"));
        assert_eq!(cargo_args_target(&argvec("xwin build --release")), None);
    }

    #[test]
    fn collects_targets_in_order_and_stops_at_separator() {
        let args = argvec("clippy --target first --target=second -- --target ignored");
        assert_eq!(
            super::cargo_args_targets(&args).collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(cargo_args_target(&args), None);
        let missing = argvec("clippy --target -- --target ignored");
        assert_eq!(super::cargo_args_targets(&missing).count(), 0);
    }

    /// soldr#3694: `--target` after `--` is a program argument, not cargo's.
    #[test]
    fn ignores_program_args_after_double_dash() {
        let args = argvec("run -- --target foo");
        assert_eq!(cargo_args_target(&args), None);
        assert_eq!(cargo_args_target_value(&args), None);
        assert_eq!(cargo_args_target(&argvec("run -- --target=foo")), None);
        let before = argvec("run --target bar -- --target foo");
        assert_eq!(cargo_args_target(&before), Some("bar"));
    }
}

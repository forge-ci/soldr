//! Cargo subcommand sniffing and cacheability classification.
//!
//! Thin facade over [`soldr_core::cargo_args::CargoInvocation`] so all
//! front-door callers share a single canonical parser and subcommand table.
//! The helpers are all argv-only and intentionally do no I/O.

use soldr_core::cargo_args::{
    BuiltinCargoVerb, CargoInvocation, CargoSubcommand, ChefPhase, NextestVerb,
};

/// Typed classification of a Cargo subcommand for daemon / broker attachment
/// (`soldr#5466`).
///
/// Pure non-compiling subcommands (`fmt`, `metadata`, `deny`, `audit`,
/// `machete`, `tree`, `locate-project`, `pkgid`, `verify-project`, etc.) never
/// invoke `rustc`, so attaching to `soldr-daemon` / registering the broker
/// service / sending `BuildSessionStart`/`BuildSessionEnd` IPC only adds cold
/// broker/daemon latency.
///
/// Compiling and unknown third-party subcommands conservatively attach to the
/// daemon so no `rustc` call goes uncached or unobserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CargoSubcommandKind {
    /// Subcommand may invoke `rustc` (or is an unknown plugin): attach to
    /// `soldr-daemon` / `zccache` broker and open a build session.
    Compiling,
    /// Pure non-compiling subcommand: bypass `soldr-daemon` / broker handshake
    /// and build-session IPC completely.
    NonCompiling,
}

impl CargoSubcommandKind {
    pub(crate) const fn attaches_to_daemon(self) -> bool {
        matches!(self, Self::Compiling)
    }
}

/// Classify a Cargo argv slice into [`CargoSubcommandKind`] (`soldr#5466`).
pub(crate) fn classify_subcommand_kind(args: &[String]) -> CargoSubcommandKind {
    let Some(subcommand) = CargoInvocation::parse(args).subcommand else {
        // Bare `cargo --version` / `cargo --help` / `cargo -V` has no subcommand
        // and never compiles.
        return CargoSubcommandKind::NonCompiling;
    };
    classify_parsed_subcommand(&subcommand)
}

/// Classify a parsed [`CargoSubcommand`] into [`CargoSubcommandKind`].
pub(crate) fn classify_parsed_subcommand(subcommand: &CargoSubcommand) -> CargoSubcommandKind {
    match subcommand {
        CargoSubcommand::Builtin(verb) => match verb {
            BuiltinCargoVerb::Fmt
            | BuiltinCargoVerb::Metadata
            | BuiltinCargoVerb::Tree
            | BuiltinCargoVerb::LocateProject
            | BuiltinCargoVerb::Pkgid
            | BuiltinCargoVerb::VerifyProject
            | BuiltinCargoVerb::Clean
            | BuiltinCargoVerb::Fetch
            | BuiltinCargoVerb::Update
            | BuiltinCargoVerb::Add
            | BuiltinCargoVerb::Remove
            | BuiltinCargoVerb::Config
            | BuiltinCargoVerb::GenerateLockfile
            | BuiltinCargoVerb::Help
            | BuiltinCargoVerb::Info
            | BuiltinCargoVerb::Init
            | BuiltinCargoVerb::Login
            | BuiltinCargoVerb::Logout
            | BuiltinCargoVerb::New
            | BuiltinCargoVerb::Owner
            | BuiltinCargoVerb::Report
            | BuiltinCargoVerb::Search
            | BuiltinCargoVerb::Uninstall
            | BuiltinCargoVerb::Vendor
            | BuiltinCargoVerb::Version
            | BuiltinCargoVerb::Yank => CargoSubcommandKind::NonCompiling,
            BuiltinCargoVerb::Build
            | BuiltinCargoVerb::Check
            | BuiltinCargoVerb::Test
            | BuiltinCargoVerb::Bench
            | BuiltinCargoVerb::Doc
            | BuiltinCargoVerb::Run
            | BuiltinCargoVerb::Rustc
            | BuiltinCargoVerb::Clippy
            | BuiltinCargoVerb::Fix
            | BuiltinCargoVerb::Install
            | BuiltinCargoVerb::Miri
            | BuiltinCargoVerb::Package
            | BuiltinCargoVerb::Publish => CargoSubcommandKind::Compiling,
        },
        CargoSubcommand::KnownTool(_) => {
            if subcommand.may_compile_unmediated() {
                CargoSubcommandKind::Compiling
            } else {
                // Known non-compiling tools (`deny`, `audit`, `machete`).
                CargoSubcommandKind::NonCompiling
            }
        }
        CargoSubcommand::Nextest(verb) => match verb {
            NextestVerb::ShowConfig => CargoSubcommandKind::NonCompiling,
            NextestVerb::Run
            | NextestVerb::Archive
            | NextestVerb::List
            | NextestVerb::SelfCmd
            | NextestVerb::Other(_)
            | NextestVerb::None => CargoSubcommandKind::Compiling,
        },
        CargoSubcommand::Chef(phase) => match phase {
            ChefPhase::Prepare | ChefPhase::Recipe => CargoSubcommandKind::NonCompiling,
            ChefPhase::Cook | ChefPhase::Other(_) | ChefPhase::None => {
                CargoSubcommandKind::Compiling
            }
        },
        CargoSubcommand::Watch { inner } => {
            if !inner.is_empty()
                && inner
                    .iter()
                    .all(|sub| classify_parsed_subcommand(sub) == CargoSubcommandKind::NonCompiling)
            {
                CargoSubcommandKind::NonCompiling
            } else {
                CargoSubcommandKind::Compiling
            }
        }
        CargoSubcommand::Dylint => CargoSubcommandKind::Compiling,
        CargoSubcommand::Unknown(name) => {
            if crate::fetch::lookup_by_cargo_subcommand(name).is_some()
                && !crate::fetch::wraps_inner_cargo_build(name)
            {
                CargoSubcommandKind::NonCompiling
            } else {
                CargoSubcommandKind::Compiling
            }
        }
    }
}

/// True when the cargo argv resolves to `cargo run` (or `cargo r`).
pub(super) fn is_cargo_run_invocation(args: &[String]) -> bool {
    matches!(
        CargoInvocation::parse(args).subcommand,
        Some(CargoSubcommand::Builtin(BuiltinCargoVerb::Run))
    )
}

pub(crate) use soldr_core::cargo_args::{
    cargo_global_arg_takes_value, first_cargo_subcommand, first_cargo_subcommand_index,
};

pub(crate) fn cargo_args_use_reserved_no_cache(args: &[String]) -> bool {
    CargoInvocation::parse(args).no_cache
}

/// Strip Cargo's rustup-proxy `+toolchain` directive from the leading global
/// arg region and return the selected toolchain without the `+`.
///
/// soldr resolves and execs a concrete cargo binary instead of rustup's cargo
/// proxy, so forwarding `+nightly` would make cargo treat it as a subcommand.
/// The front door maps the directive to `RUSTUP_TOOLCHAIN` instead.
pub(super) fn strip_cargo_toolchain_directive(args: &[String]) -> (Vec<String>, Option<String>) {
    let parsed = CargoInvocation::parse(args);
    let Some(toolchain) = parsed.toolchain else {
        return (args.to_vec(), None);
    };
    let leading_limit = parsed
        .subcommand_index
        .or(parsed.passthrough_separator)
        .unwrap_or(args.len());
    let directive = format!("+{toolchain}");
    let mut skip_next = false;
    let mut drop_idx = None;
    for (idx, arg) in args[..leading_limit].iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == &directive {
            drop_idx = Some(idx);
            break;
        }
        if cargo_global_arg_takes_value(arg) && !arg.contains('=') {
            skip_next = true;
        }
    }
    let cleaned = args
        .iter()
        .enumerate()
        .filter(|&(idx, _)| Some(idx) != drop_idx)
        .map(|(_, arg)| arg.clone())
        .collect();
    (cleaned, Some(toolchain))
}

pub(crate) fn cargo_args_are_cacheable(args: &[String]) -> bool {
    let Some(subcommand) = CargoInvocation::parse(args).subcommand else {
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
    let Some(subcommand) = CargoInvocation::parse(args).subcommand else {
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
    CargoInvocation::parse(args)
        .subcommand
        .as_ref()
        .is_some_and(CargoSubcommand::should_apply_rustfmt_shim)
}

pub(crate) fn cargo_args_specify_target(args: &[String]) -> bool {
    CargoInvocation::parse(args).has_explicit_target_flag()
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

    #[test]
    fn non_compiling_subcommands_bypass_daemon_attachment() {
        for cmd in [
            "fmt --all -- --check",
            "metadata --no-deps --format-version=1",
            "deny check bans",
            "audit --deny unsound",
            "machete --skip ./_vender/zccache",
            "tree -d",
            "locate-project",
            "pkgid soldr-cli",
            "verify-project",
            "--manifest-path Cargo.toml fmt -- --check",
            "--locked metadata",
            "--version",
            "nextest show-config test-groups",
            "chef prepare --recipe-path recipe.json",
            "watch -x fmt",
        ] {
            let kind = super::classify_subcommand_kind(&argvec(cmd));
            assert_eq!(
                kind,
                super::CargoSubcommandKind::NonCompiling,
                "expected `{cmd}` to bypass daemon attachment"
            );
            assert!(!kind.attaches_to_daemon());
        }
    }

    #[test]
    fn compiling_and_unknown_subcommands_still_attach_to_daemon() {
        for cmd in [
            "build -p soldr-cli",
            "b --release",
            "check --workspace",
            "c",
            "clippy --all-targets",
            "test -p soldr-cli",
            "t",
            "nextest run --workspace",
            "nextest archive --archive-file out.tar.zst",
            "dylint --all",
            "rustc --lib",
            "run --bin soldr",
            "bench",
            "doc --no-deps",
            "install --path .",
            "miri test",
            "xwin build --target x86_64-pc-windows-msvc",
            "zigbuild --target aarch64-unknown-linux-gnu",
            "watch -x check",
            "third-party-custom-plugin",
        ] {
            let kind = super::classify_subcommand_kind(&argvec(cmd));
            assert_eq!(
                kind,
                super::CargoSubcommandKind::Compiling,
                "expected `{cmd}` to attach to daemon"
            );
            assert!(kind.attaches_to_daemon());
        }
    }

    #[test]
    fn no_cache_flag_respects_flag_values_and_double_dash() {
        assert!(super::cargo_args_use_reserved_no_cache(&argvec(
            "--no-cache build"
        )));
        assert!(super::cargo_args_use_reserved_no_cache(&argvec(
            "build --no-cache"
        )));
        assert!(!super::cargo_args_use_reserved_no_cache(&argvec(
            "run -- --no-cache"
        )));
        assert!(!super::cargo_args_use_reserved_no_cache(&argvec(
            "build --manifest-path --no-cache"
        )));
    }

    #[test]
    fn strip_toolchain_directive_uses_cargo_invocation_boundaries() {
        assert_eq!(
            super::strip_cargo_toolchain_directive(&argvec("+nightly build --release")),
            (argvec("build --release"), Some("nightly".to_string()))
        );
        assert_eq!(
            super::strip_cargo_toolchain_directive(&argvec("--config +nightly +beta build")),
            (argvec("--config +nightly build"), Some("beta".to_string()))
        );
        assert_eq!(
            super::strip_cargo_toolchain_directive(&argvec("--config +nightly +nightly build")),
            (
                argvec("--config +nightly build"),
                Some("nightly".to_string())
            )
        );
        assert_eq!(
            super::strip_cargo_toolchain_directive(&argvec("build +nightly")),
            (argvec("build +nightly"), None)
        );
        assert_eq!(
            super::strip_cargo_toolchain_directive(&argvec("-- +nightly")),
            (argvec("-- +nightly"), None)
        );
    }
}

//! Pure argv allowlist deciding whether a top-level `soldr` invocation needs
//! eager front-door broker bring-up (`soldr#5683`).
//!
//! Separated from `broker_spawn.rs` so the pure classification rules stay
//! I/O-free and both files stay well below the LOC ceiling.

/// Whether a top-level `soldr` invocation needs the front door to eagerly
/// ensure the singleton broker is running before command dispatch (`soldr#5683`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BrokerFrontDoorNeed {
    /// Eagerly ensure the singleton broker is ready before command dispatch.
    Spawn,
    /// Pure read-only, administrative, or non-compiling invocation: never
    /// eagerly stage or spawn `soldr-broker`.
    Skip,
}

impl BrokerFrontDoorNeed {
    pub(crate) const fn needs_spawn(self) -> bool {
        matches!(self, Self::Spawn)
    }
}

/// Pure predicate: should this top-level invocation attempt to spawn the
/// broker as its allowlisted exception? `raw_args` is the full argv
/// (`raw_args[0]` is the program name), matching `run_main`'s shape.
///
/// Kept separate from the actual spawn so the wrapper-exclusion and
/// allowlist rules are unit-testable without spawning a process.
pub(crate) fn front_door_broker_spawn_eligible(raw_args: &[String]) -> bool {
    super::broker_enabled() && front_door_command_shape(raw_args)
}

/// The argv half of [`front_door_broker_spawn_eligible`]: does this
/// invocation need the front door to eagerly ensure a broker is running?
pub(crate) fn front_door_command_shape(raw_args: &[String]) -> bool {
    front_door_broker_need(raw_args).needs_spawn()
}

/// Pure argv classification deciding whether this top-level `soldr` command
/// needs eager broker front-door bring-up (`soldr#5683`).
///
/// Uses an explicit allowlist of compiling / daemon-bringing-up verbs rather
/// than a denylist so read-only and administrative commands (`version`,
/// `doctor`, `config`, `gc`, `toolchain`, `status`, `ci-test --explain-plan`,
/// non-compiling `cargo` verbs, etc.) never cold-hash, stage, or spawn a
/// throwaway `soldr-broker`.
pub(crate) fn front_door_broker_need(raw_args: &[String]) -> BrokerFrontDoorNeed {
    let Some((first_positional, cmd_and_tail)) = command_and_tail(raw_args) else {
        return BrokerFrontDoorNeed::Skip;
    };
    // A flag-shaped first argument (`--version`, `--help`, `-V`, `--as ...`)
    // is not a command; it either prints-and-exits or gets peeled off before
    // dispatch. Booting broker infrastructure for it is never right, and one
    // shape is actively harmful: `global_upgrade::probe_version` runs
    // `<global soldr> --version` as a child of EVERY invocation in a
    // `prefer_newer_global` checkout, so an eligible `--version` made even
    // read-only probes (`soldr broker status` under an isolated test HOME)
    // stage a broker image into that HOME, spawn `broker serve`, and then
    // find "a broker" running -- the target-run broker-absent test failures
    // on Windows (#2521 D). An `--as`-pinned invocation loses nothing: the
    // pinned soldr the trampoline execs applies this predicate to its own
    // argv, where the real command is the first positional again.
    if first_positional.starts_with('-') {
        return BrokerFrontDoorNeed::Skip;
    }
    // Explicit compiler paths are callbacks. Bare names are also native
    // commands; run_main captures verified callback lineage before its guard
    // stamps the environment and returns before this module for those calls.
    if crate::wrapper_role::explicit_callback(first_positional) {
        return BrokerFrontDoorNeed::Skip;
    }
    let tail = &cmd_and_tail[1..];
    match first_positional.as_str() {
        "cargo" => cargo_args_broker_need(tail),
        "build" | "build-from-source" | "wheel" | "blaze" | "ld" | "link" | "rustc"
        | "clippy-driver" | "rustdoc" | "rustfmt" | "rust-analyzer" | "session-start" => {
            if has_pre_separator_help_or_version(tail) {
                BrokerFrontDoorNeed::Skip
            } else {
                BrokerFrontDoorNeed::Spawn
            }
        }
        "test" | "ci-test" => {
            if ci_test_skips_broker(tail) {
                BrokerFrontDoorNeed::Skip
            } else {
                BrokerFrontDoorNeed::Spawn
            }
        }
        "cook" => {
            if has_pre_separator_help_or_version(tail)
                || has_pre_separator_flag(tail, "--prepare-only")
            {
                BrokerFrontDoorNeed::Skip
            } else {
                BrokerFrontDoorNeed::Spawn
            }
        }
        "dylint" => {
            if has_pre_separator_help_or_version(tail)
                || matches!(first_non_flag(tail), Some("store" | "prepare"))
            {
                BrokerFrontDoorNeed::Skip
            } else {
                BrokerFrontDoorNeed::Spawn
            }
        }
        "cc" | "c++" | "clang" | "clang++" => {
            if has_pre_separator_help_or_version(tail) || cc_requests_print(tail) {
                BrokerFrontDoorNeed::Skip
            } else {
                BrokerFrontDoorNeed::Spawn
            }
        }
        "exec" => {
            if tail.is_empty()
                || matches!(
                    tail.first().map(String::as_str),
                    Some("-h" | "--help" | "-V" | "--version")
                )
            {
                BrokerFrontDoorNeed::Skip
            } else {
                BrokerFrontDoorNeed::Spawn
            }
        }
        "install" => {
            if has_pre_separator_help_or_version(tail)
                || has_pre_separator_flag(tail, "--dry-run")
                || has_pre_separator_flag(tail, "--prebuilt")
            {
                BrokerFrontDoorNeed::Skip
            } else {
                BrokerFrontDoorNeed::Spawn
            }
        }
        "daemon" => {
            if !has_pre_separator_help_or_version(tail) && first_non_flag(tail) == Some("start") {
                BrokerFrontDoorNeed::Spawn
            } else {
                BrokerFrontDoorNeed::Skip
            }
        }
        other => {
            let (tool_name, version) = crate::parse_tool_spec(other);
            if tool_name == "maturin" {
                return if has_pre_separator_help_or_version(tail) {
                    BrokerFrontDoorNeed::Skip
                } else {
                    BrokerFrontDoorNeed::Spawn
                };
            }
            if matches!(version, crate::fetch::VersionSpec::Latest)
                && (crate::is_cargo_builtin_verb(&tool_name)
                    || crate::fetch::lookup_by_cargo_subcommand(&tool_name).is_some())
            {
                return cargo_args_broker_need(cmd_and_tail);
            }
            BrokerFrontDoorNeed::Skip
        }
    }
}

/// Interactive front-door shape for the soldr#3193 broker-leak toast: skips
/// flags, wrapper callbacks, and remedy/non-interactive control surfaces
/// without coupling the stderr toast to eager broker spawning.
pub(crate) fn front_door_toast_eligible(raw_args: &[String]) -> bool {
    let Some(first_positional) = first_command_positional(raw_args) else {
        return false;
    };
    if first_positional.starts_with('-') || crate::wrapper_role::explicit_callback(first_positional)
    {
        return false;
    }
    !matches!(
        first_positional.as_str(),
        "broker" | "replay-nextest" | "lint" | "attestation" | "proxy" | "ui"
    )
}

fn cargo_args_broker_need(args: &[String]) -> BrokerFrontDoorNeed {
    if has_pre_separator_help_or_version(args) {
        return BrokerFrontDoorNeed::Skip;
    }
    match crate::cargo_front_door::classify_subcommand_kind(args) {
        crate::cargo_front_door::CargoSubcommandKind::Compiling => BrokerFrontDoorNeed::Spawn,
        crate::cargo_front_door::CargoSubcommandKind::NonCompiling => BrokerFrontDoorNeed::Skip,
    }
}

fn has_pre_separator_help_or_version(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| matches!(arg.as_str(), "-h" | "--help" | "-V" | "--version"))
}

fn has_pre_separator_flag(args: &[String], flag: &str) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg.as_str() == flag)
}

fn ci_test_skips_broker(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            matches!(
                arg.as_str(),
                "--explain-plan" | "-h" | "--help" | "-V" | "--version"
            )
        })
}

fn cc_requests_print(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            matches!(
                arg.as_str(),
                "--print-cc"
                    | "--print-cxx"
                    | "--print-ar"
                    | "--print-linker"
                    | "--print-sysroot"
                    | "--print-rc"
                    | "--print-runtime-dlls"
                    | "--print-widl"
                    | "--print-dmg-tools"
            )
        })
}

fn first_non_flag(args: &[String]) -> Option<&str> {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .find(|arg| !arg.starts_with('-'))
        .map(String::as_str)
}

/// The first argument that names a command, skipping the global pre-verb
/// flags clap accepts before it.
///
/// `soldr --debug cargo build` (cold cache root) used to be the failure:
/// `raw_args[1]` was `--debug`, the flag-shaped check below declared the
/// invocation broker-free, no broker ever started, and every cacheable
/// wrapper compile hard-failed with "soldr broker is unreachable". Any
/// leading global flag (`--trust-inherited-soldr-env`, `--allow-unpinned`,
/// …) had the same effect. Only KNOWN global flags are skipped: an
/// unrecognized flag (`--version`, `-V`, `--help`) keeps the deliberate
/// no-spawn behavior the flag-shaped rule exists for.
///
/// `--zccache-mode <MODE>` and `--porcelain` were missing here (they are in
/// `replay_nextest::is_invocation`'s copy of this list), so
/// `soldr --zccache-mode copy cargo build` against a cold root read
/// `--zccache-mode` as the command, started no broker, and every compile
/// failed with "could not connect to the soldr daemon".
pub(crate) fn first_command_positional(raw_args: &[String]) -> Option<&String> {
    command_and_tail(raw_args).map(|(command, _)| command)
}

fn command_and_tail(raw_args: &[String]) -> Option<(&String, &[String])> {
    let mut index = 1;
    while let Some(arg) = raw_args.get(index) {
        match arg.as_str() {
            arg if soldr_core::cargo_args::is_test_cache_opt_out(arg) => index += 1,
            "--trust-inherited-soldr-env"
            | "--allow-unpinned"
            | "--timestamp-lines"
            | "--no-timestamp-lines"
            | "--no-cache-states"
            | "--porcelain"
            | "--debug" => {
                index += 1;
                continue;
            }
            "--zccache" | "--jobs" | "--zccache-mode" => {
                index += 2;
                continue;
            }
            value
                if value.starts_with("--zccache=")
                    || value.starts_with("--jobs=")
                    || value.starts_with("--zccache-mode=") =>
            {
                index += 1;
                continue;
            }
            _ => return Some((arg, &raw_args[index..])),
        }
    }
    None
}

/// Control/teardown commands that skip cold broker spawns when no daemon is
/// claimed, but still resurrect a killed broker when a live claimed daemon
/// occupies this root's route so the broker can re-adopt or flush it cleanly.
pub(super) fn is_live_daemon_recovery_command(raw_args: &[String]) -> bool {
    let Some((command, cmd_and_tail)) = command_and_tail(raw_args) else {
        return false;
    };
    let tail = &cmd_and_tail[1..];
    if has_pre_separator_help_or_version(tail) {
        return false;
    }
    let Some(subverb) = first_non_flag(tail) else {
        return false;
    };
    matches!(
        (command.as_str(), subverb),
        ("daemon", "stop" | "status")
            | ("cache", "shutdown" | "flush" | "gc")
            | ("zccache", "stop")
    )
}

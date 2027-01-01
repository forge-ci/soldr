//! Which Cargo steps may prove a Clippy gate.

use soldr_core::cargo_args::dylint_runs_clippy;
use soldr_core::cargo_args::{BuiltinCargoVerb, CargoInvocation, CargoSubcommand};

/// Whether `args` runs Clippy with warnings denied, alone or inside Dylint. A
/// combined pass always denies warnings.
pub(super) fn denies_clippy_warnings(outer: &CargoInvocation, args: &[String]) -> bool {
    let is_clippy = matches!(
        outer.subcommand,
        Some(CargoSubcommand::Builtin(BuiltinCargoVerb::Clippy))
    ) && args.first().map(String::as_str) == Some("clippy");
    let passthrough = outer.passthrough_args(args);
    let denies_warnings =
        passthrough.len() >= 2 && passthrough[0] == "-D" && passthrough[1] == "warnings";
    (is_clippy && denies_warnings) || dylint_runs_clippy(args)
}

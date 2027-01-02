//! One compiler pass for Clippy and the repository's Dylint libraries.
//!
//! soldr's prebuilt Dylint driver links Clippy, so a single
//! `soldr cargo dylint --with-clippy` checks a target for both lint families
//! where `soldr lint` otherwise compiles it twice. That is the default where
//! both use that driver's compiler. `[workspace.metadata.soldr.lint]
//! clippy_in_dylint = false` keeps a repository on two passes, and
//! `SOLDR_LINT_SEPARATE_CLIPPY=1` does so for one run.

use crate::cargo_metadata_soldr::{DylintTarget, LintConfig, LintStep};
use crate::core::{CommandEnvExt as _, EnvKey, NormalizedPath, SoldrError};
use crate::dylint_libraries::LibraryToolchainState;
use crate::fetch::DylintDriverVersion;
use crate::lint_cmd::attest_plan::scope::RustLintTool;
use crate::lint_steps::PlannedStep;
use soldr_core::cargo_args::DYLINT_WITH_CLIPPY;
use std::path::Path;

/// The first prebuilt driver that contains Clippy. An older one ignores the
/// switch and would report a clean Clippy run that never happened.
const FIRST_DRIVER_WITH_CLIPPY: DylintDriverVersion = DylintDriverVersion::new(6, 8, 0);

/// Which targets the repository's lint libraries check in a combined pass.
/// Clippy always checks every target Cargo selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LibraryScope {
    Everything,
    Only(Vec<DylintTarget>),
}

impl LibraryScope {
    fn parse(value: &str) -> Result<Self, SoldrError> {
        let mut kinds = Vec::new();
        for name in value.split(',') {
            let kind = DylintTarget::ALL
                .into_iter()
                .find(|kind| kind.name() == name)
                .ok_or_else(|| SoldrError::InvalidConfiguration {
                    message: format!("unknown target kind {name:?} in {DYLINT_WITH_CLIPPY}"),
                })?;
            kinds.push(kind);
        }
        if kinds.contains(&DylintTarget::AllTargets) {
            return Ok(Self::Everything);
        }
        Ok(Self::Only(kinds))
    }

    fn names(&self) -> Option<String> {
        match self {
            Self::Everything => None,
            Self::Only(kinds) => Some(
                kinds
                    .iter()
                    .map(|kind| kind.name())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        }
    }

    fn to_flag(&self) -> String {
        self.names().map_or_else(
            || DYLINT_WITH_CLIPPY.to_owned(),
            |names| format!("{DYLINT_WITH_CLIPPY}={names}"),
        )
    }
}

/// Remove soldr's private flag before Cargo sees the arguments.
pub(crate) fn strip_flag(
    args: &[String],
) -> Result<(Vec<String>, Option<LibraryScope>), SoldrError> {
    let end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let mut scope = None;
    let mut kept = Vec::with_capacity(args.len());
    for (index, arg) in args.iter().enumerate() {
        match arg.strip_prefix(DYLINT_WITH_CLIPPY) {
            Some("") if index < end => scope = Some(LibraryScope::Everything),
            Some(value) if index < end && value.starts_with('=') => {
                scope = Some(LibraryScope::parse(&value[1..])?);
            }
            _ => kept.push(arg.clone()),
        }
    }
    if scope.is_some() && crate::cargo_front_door::first_cargo_subcommand(&kept) != Some("dylint") {
        return Err(SoldrError::InvalidConfiguration {
            message: format!("{DYLINT_WITH_CLIPPY} applies only to `soldr cargo dylint`"),
        });
    }
    Ok((kept, scope))
}

/// Turn Clippy on in the driver this command will run.
pub(crate) fn apply_to_command(
    command: &mut std::process::Command,
    scope: &LibraryScope,
    driver: DylintDriverVersion,
) -> Result<(), SoldrError> {
    if driver < FIRST_DRIVER_WITH_CLIPPY {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "{DYLINT_WITH_CLIPPY} needs Dylint driver {FIRST_DRIVER_WITH_CLIPPY} or newer; \
                 this toolchain uses {driver}, which would skip Clippy silently"
            ),
        });
    }
    if EnvKey::SoldrAllowDylintDriverBuild.flag() {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "{DYLINT_WITH_CLIPPY} needs soldr's prebuilt driver; \
                 a driver built from source does not contain Clippy"
            ),
        });
    }
    require_clippy_in_drivers(command)?;
    command.env_key(EnvKey::DylintSoldrClippy, "1");
    match scope.names() {
        Some(names) => command.env_key(EnvKey::DylintSoldrLibraryTargets, names),
        None => command.env_remove_key(EnvKey::DylintSoldrLibraryTargets),
    };
    // The separate Clippy step denies warnings. The driver appends these
    // flags to every workspace crate it checks.
    let mut flags = EnvKey::DylintRustflags.var().unwrap_or_default();
    if !flags.is_empty() {
        flags.push(' ');
    }
    flags.push_str("-D warnings");
    command.env_key(EnvKey::DylintRustflags, flags);
    // Dylint alone is held to one frontend thread (soldr#4967, soldr#5304).
    // This pass replaces a Clippy pass, so it gets the width that one had.
    crate::zccache::apply_clippy_frontend_jobs(command);
    Ok(())
}

/// Check the driver on disk, not only the release soldr asked for.
///
/// `DYLINT_DRIVER_PATH` and `DYLINT_HOME` let a caller supply any build, and a
/// driver that does not know the switch passes as if Clippy had found nothing.
fn require_clippy_in_drivers(command: &std::process::Command) -> Result<(), SoldrError> {
    let env = |key| crate::toolchain_dir_name::effective_command_env(command, key);
    let drivers = env(EnvKey::DylintDriverPath)
        .map(NormalizedPath::new)
        .or_else(|| env(EnvKey::DylintHome).map(|home| NormalizedPath::new(home).join("drivers")));
    let channel = env(EnvKey::SoldrDylintToolchain).unwrap_or_default();
    let known = drivers
        .as_ref()
        .is_some_and(|dir| has_clippy_driver(dir.as_path(), &channel.to_string_lossy()));
    if known {
        return Ok(());
    }
    // Soldr's links would hide which directory to fix.
    let place = drivers.map_or_else(
        || "(none)".to_owned(),
        |dir| {
            let used = dir.join(channel.to_string_lossy().as_ref());
            NormalizedPath::try_canonicalize(used)
                .unwrap_or(dir)
                .to_string()
        },
    );
    Err(SoldrError::InvalidConfiguration {
        message: format!(
            "{DYLINT_WITH_CLIPPY}: the Dylint driver in {place} does not contain Clippy; \
             unset DYLINT_DRIVER_PATH and DYLINT_HOME to use soldr's prebuilt driver"
        ),
    })
}

/// Whether every driver installed for `channel` under `drivers` (and there is
/// at least one) knows the switch that turns Clippy on.
fn has_clippy_driver(drivers: &Path, channel: &str) -> bool {
    let switch = EnvKey::DylintSoldrClippy.name().as_bytes();
    let entries = |dir: &Path, prefix: &str| -> Vec<NormalizedPath> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
            .map(|entry| NormalizedPath::new(dir).join(entry.file_name()))
            .collect()
    };
    let installed = entries(drivers, channel);
    !installed.is_empty()
        && installed.iter().all(|toolchain| {
            // Linux and macOS have a launcher script next to the program.
            entries(toolchain.as_path(), "dylint-driver")
                .iter()
                .filter_map(|file| std::fs::read(file).ok())
                .any(|bytes| bytes.windows(switch.len()).any(|window| window == switch))
        })
}

/// How a lint plan runs Clippy next to Dylint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClippyPass {
    /// Its own compile of every target.
    Separate,
    /// Inside the Dylint pass wherever both check the same thing.
    InDylint,
}

/// What `soldr lint` uses in the workspace at `root`.
pub(crate) fn clippy_pass(config: &LintConfig, root: &Path) -> ClippyPass {
    let combined = config.steps.contains(&LintStep::Clippy)
        && config.steps.contains(&LintStep::Dylint)
        && !EnvKey::SoldrLintSeparateClippy.flag()
        // Dylint compiles nothing without a lint library, so Clippy would
        // not run either.
        && crate::dylint_libraries::toolchain_state(root)
            .is_ok_and(|state| !matches!(state, LibraryToolchainState::NoLibraries))
        && config
            .clippy_in_dylint
            .unwrap_or_else(|| shares_driver_compiler(root));
    if combined {
        ClippyPass::InDylint
    } else {
        ClippyPass::Separate
    }
}

/// Whether the workspace and its lint libraries both use the nightly whose
/// published driver contains Clippy. On any other pair, one pass would run a
/// different Clippy than the workspace's own, or none.
fn shares_driver_compiler(root: &Path) -> bool {
    let is_driver_nightly = |channel: Option<String>| {
        channel.is_some_and(|channel| {
            channel
                .strip_prefix(crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY)
                .is_some_and(|host| host.is_empty() || host.starts_with('-'))
        })
    };
    is_driver_nightly(crate::toolchain_floating::workspace_channel(root))
        && is_driver_nightly(crate::dylint_toolchain::lint_library_channel(root))
}

/// The Cargo selection of one lint step, with target kinds set apart.
struct Selection {
    args: Vec<String>,
    kinds: Vec<DylintTarget>,
    /// Every other flag with its value, sorted: the plans build Clippy's and
    /// Dylint's arguments in different orders, which Cargo does not care about.
    rest: Vec<Vec<String>>,
}

impl Selection {
    fn new(args: &[String]) -> Self {
        let (mut kinds, mut rest) = (Vec::new(), Vec::<Vec<String>>::new());
        for arg in args {
            match DylintTarget::ALL
                .into_iter()
                .find(|kind| kind.cargo_flag() == arg)
            {
                Some(kind) => kinds.push(kind),
                None => match rest.last_mut() {
                    Some(flag) if !arg.starts_with('-') => flag.push(arg.clone()),
                    _ => rest.push(vec![arg.clone()]),
                },
            }
        }
        rest.sort();
        Self {
            args: args.to_vec(),
            kinds,
            rest,
        }
    }

    fn covers(&self, other: &Self) -> bool {
        self.rest == other.rest
            && !other.kinds.is_empty()
            && (self.kinds.contains(&DylintTarget::AllTargets)
                || other.kinds.iter().all(|kind| self.kinds.contains(kind)))
    }
}

/// One argv that does the work of both, or `None` when they do not check the
/// same packages for the same targets under the standard warning policy.
pub(crate) fn fold_argv(clippy: &[String], dylint: &[String]) -> Option<Vec<String>> {
    let clippy = clippy.strip_prefix(&["clippy".to_owned()])?;
    let end = clippy.iter().position(|arg| arg == "--")?;
    if clippy[end + 1..] != ["-D", "warnings"] {
        return None;
    }
    let dylint =
        dylint.strip_prefix(&["dylint".to_owned(), "--all".to_owned(), "--".to_owned()])?;
    let (checked, library) = (Selection::new(&clippy[..end]), Selection::new(dylint));
    if !checked.covers(&library) {
        return None;
    }
    let scope = if library.kinds.contains(&DylintTarget::AllTargets)
        || checked
            .kinds
            .iter()
            .all(|kind| library.kinds.contains(kind))
    {
        LibraryScope::Everything
    } else {
        LibraryScope::Only(library.kinds)
    };
    let mut argv = vec![
        "dylint".to_owned(),
        scope.to_flag(),
        "--all".to_owned(),
        "--".to_owned(),
    ];
    argv.extend(checked.args);
    Some(argv)
}

/// Replace each Clippy/Dylint pair that can share a compiler with one step.
/// `view` exposes a step's kind and argv; `merge` builds the combined step
/// from the Dylint step, the Clippy step and the shared argv.
pub(crate) fn fold_pairs<T>(
    steps: Vec<T>,
    view: impl Fn(&T) -> Option<(LintStep, &[String])>,
    merge: impl Fn(T, &T, Vec<String>) -> T,
) -> Vec<T> {
    let mut slots: Vec<Option<T>> = steps.into_iter().map(Some).collect();
    for index in 0..slots.len() {
        let Some((LintStep::Clippy, clippy)) = slots[index].as_ref().and_then(&view) else {
            continue;
        };
        let found = slots.iter().enumerate().find_map(|(other, slot)| {
            let (LintStep::Dylint, dylint) = slot.as_ref().and_then(&view)? else {
                return None;
            };
            fold_argv(clippy, dylint).map(|argv| (other, argv))
        });
        let Some((other, argv)) = found else { continue };
        // The pair takes the earlier slot: plans put the longest step first.
        let (Some(clippy), Some(dylint)) = (slots[index].take(), slots[other].take()) else {
            continue;
        };
        slots[index.min(other)] = Some(merge(dylint, &clippy, argv));
    }
    slots.into_iter().flatten().collect()
}

/// [`fold_pairs`] for the steps `soldr lint` runs, after `--only` and `--skip`
/// have chosen them: a pass the caller left out must not come back with its
/// partner, and one the caller asked for must not leave with it.
pub(crate) fn fold_lint_steps(steps: Vec<PlannedStep>) -> Vec<PlannedStep> {
    fold_pairs(
        steps,
        |step| match step {
            PlannedStep::Cargo { args, .. } => {
                Some((RustLintTool::step_kind(args.first()?)?, args.as_slice()))
            }
            PlannedStep::Extra(_)
            | PlannedStep::Python(_)
            | PlannedStep::Ci(_)
            | PlannedStep::Check(_) => None,
        },
        |dylint, _, args| PlannedStep::Cargo {
            label: combined_label(dylint.label()),
            args,
        },
    )
}

pub(crate) fn combined_label(dylint_label: &str) -> String {
    dylint_label.replacen("dylint", "clippy+dylint", 1)
}

#[cfg(test)]
#[path = "clippy_in_dylint_tests.rs"]
mod tests;

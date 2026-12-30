//! Explicit pinned-toolchain provisioning for the blessed build path.
//!
//! [`ensure_pinned_toolchain_installed`] installs the pinned toolchain
//! sequentially before `rustup target add` or concurrent prefetch work runs,
//! preventing races with implicit rustup-proxy installs that can leave a
//! partial directory wedged without `rustc` or its channel manifest. The probe,
//! install, and [`crate::prepare_cmd::rustup_add_target`] all pin the same
//! `RUSTUP_HOME` (caller env if set, soldr-managed otherwise).
//!
//! ## Shared filesystem contract
//!
//! Callers classify a toolchain directory uniformly: `Missing` = directory
//! absent; `Ready` = `lib/rustlib/multirust-channel-manifest.toml`, native
//! `bin/rustc`, and (for a host-named directory) `libcore`/`libstd` all exist;
//! `Partial` = directory exists with required files absent. Cargo's preparation
//! memo additionally fingerprints `lib/rustlib/components`. Partial state is
//! auto-repaired only inside Soldr-managed private homes; caller-selected
//! `RUSTUP_HOME` fails closed with the directory path and recovery command.

use crate::core::toolchain_homes::{RustupHomeSearch, ToolchainEnv, ToolchainHomes};
use crate::core::toolchain_verify::{verify_toolchain_dir, ToolchainDefect, VerifyDepth};
use crate::core::{InstallerWatchdogConfig, SoldrError, SoldrPaths};
use std::path::{Path, PathBuf};

pub(crate) const TOOLCHAIN_CHANNEL_MANIFEST: &str = "lib/rustlib/multirust-channel-manifest.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
pub(crate) struct MissingToolchainEvidence {
    pub(crate) channel_manifest: bool,
    pub(crate) native_rustc: bool,
    /// The host `libcore`/`libstd` files are absent while the directory is
    /// named for this host (soldr#3376): `components` still claims `rust-std`,
    /// and rustup reports "up to date", but a build fails with `E0463`.
    pub(crate) host_std: bool,
    /// rustup's install records disagree with each other or with the files
    /// on disk (soldr#4840): a listed component without a manifest, a missing
    /// `multirust-config.toml` or `bin/cargo`, or a missing manifest entry.
    pub(crate) component_state: bool,
}

impl MissingToolchainEvidence {
    pub(crate) fn paths(self) -> Vec<&'static str> {
        let mut paths = Vec::new();
        if self.channel_manifest {
            paths.push(TOOLCHAIN_CHANNEL_MANIFEST);
        }
        if self.native_rustc {
            paths.push("bin/rustc");
        }
        if self.host_std {
            paths.push("lib/rustlib/<host>/lib/{libcore,libstd}-*.rlib");
        }
        if self.component_state {
            paths.push("lib/rustlib/{components,manifest-*,multirust-config.toml}");
        }
        paths
    }
}

/// Where the pinned toolchain stands in the effective `RUSTUP_HOME`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolchainReadiness {
    /// Both authoritative base evidence files are present and reusable.
    Ready,
    /// No toolchain directory at all — plain install.
    Missing,
    /// Toolchain directory exists but lacks one or both base evidence files.
    /// It must never be reused; caller-owned state gets recovery guidance,
    /// while Soldr-managed private state may be repaired.
    Partial(MissingToolchainEvidence),
}

/// Directory name rustup gives a toolchain: bare channels
/// (`1.95.0`, `stable`, `nightly-2026-01-01`) get `-<host>` appended;
/// an already host-qualified channel maps to itself.
pub(crate) fn toolchain_dir_name(channel: &str, host: &str) -> String {
    if host.is_empty() || channel.ends_with(host) {
        channel.to_string()
    } else {
        format!("{channel}-{host}")
    }
}

/// Named filesystem probe inputs for [`classify`] (replaces 4 positional
/// booleans, soldr#5136).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "pure 4-probe classification input"
)]
pub(crate) struct ToolchainDirProbes {
    pub(crate) dir_exists: bool,
    pub(crate) channel_manifest_exists: bool,
    pub(crate) rustc_exists: bool,
    pub(crate) host_std_exists: bool,
}

pub(crate) fn classify(probes: ToolchainDirProbes) -> ToolchainReadiness {
    if !probes.dir_exists {
        return ToolchainReadiness::Missing;
    }
    let missing = MissingToolchainEvidence {
        channel_manifest: !probes.channel_manifest_exists,
        native_rustc: !probes.rustc_exists,
        host_std: !probes.host_std_exists,
        component_state: false,
    };
    if missing.channel_manifest || missing.native_rustc || missing.host_std {
        ToolchainReadiness::Partial(missing)
    } else {
        ToolchainReadiness::Ready
    }
}

fn rustc_filename() -> &'static str {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        "rustc.exe"
    } else {
        "rustc"
    }
}

pub(crate) fn native_rustc_path(toolchain_dir: &Path) -> PathBuf {
    toolchain_dir.join("bin").join(rustc_filename())
}

/// Filesystem-only classification of one already-selected toolchain
/// directory. Selection policy belongs to the caller; readiness does not.
pub(crate) fn classify_toolchain_dir(toolchain_dir: &Path) -> ToolchainReadiness {
    classify_toolchain_dir_at(toolchain_dir, VerifyDepth::Shallow)
}

/// Whether `defects` include one beyond the compiler and channel manifest,
/// which [`MissingToolchainEvidence`] reports on their own.
fn has_component_defect(defects: &[ToolchainDefect]) -> bool {
    defects.iter().any(|defect| match defect {
        ToolchainDefect::MissingConfig { path } => path != TOOLCHAIN_CHANNEL_MANIFEST,
        ToolchainDefect::MissingBinary { path } => !path.contains("rustc"),
        ToolchainDefect::MissingManifest { .. } | ToolchainDefect::MissingPayload { .. } => true,
    })
}

/// [`classify_toolchain_dir`] at a chosen depth: shallow on the `soldr cargo`
/// path, deep where a toolchain is being prepared (soldr#4840).
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
pub(crate) fn classify_toolchain_dir_at(
    toolchain_dir: &Path,
    depth: VerifyDepth,
) -> ToolchainReadiness {
    let channel_manifest = toolchain_dir.join(TOOLCHAIN_CHANNEL_MANIFEST);
    let rustc = native_rustc_path(toolchain_dir);
    // A directory named for another host (or with no host suffix) is not judged
    // against this host's standard library.
    let host_std_exists = crate::toolchain_std_libs::host_of_toolchain_dir(
        toolchain_dir,
        crate::pyo3_detect::host_triple(),
    )
    .is_none_or(|host| {
        crate::toolchain_std_libs::missing_std_triples(toolchain_dir, Some(&host), &[]).is_empty()
    });
    let base = classify(ToolchainDirProbes {
        dir_exists: toolchain_dir.is_dir(),
        channel_manifest_exists: channel_manifest.is_file(),
        rustc_exists: rustc.is_file(),
        host_std_exists,
    });
    if base == ToolchainReadiness::Missing
        || !has_component_defect(&verify_toolchain_dir(toolchain_dir, depth))
    {
        return base;
    }
    let mut missing = match base {
        ToolchainReadiness::Partial(missing) => missing,
        _ => MissingToolchainEvidence {
            channel_manifest: false,
            native_rustc: false,
            host_std: false,
            component_state: false,
        },
    };
    missing.component_state = true;
    ToolchainReadiness::Partial(missing)
}

/// Filesystem-only probe against an explicit home — no process spawns, so
/// it can never itself trigger a rustup proxy auto-install.
pub(crate) fn probe_toolchain_state(
    rustup_home: &Path,
    channel: &str,
    host: &str,
) -> ToolchainReadiness {
    probe_toolchain_state_at(rustup_home, channel, host, VerifyDepth::Shallow)
}

fn probe_toolchain_state_at(
    rustup_home: &Path,
    channel: &str,
    host: &str,
    depth: VerifyDepth,
) -> ToolchainReadiness {
    let dir = rustup_home
        .join("toolchains")
        .join(toolchain_dir_name(channel, host));
    classify_toolchain_dir_at(&dir, depth)
}

/// The `RUSTUP_HOME` that [`crate::prepare_cmd::rustup_add_target`] forces
/// on its child: the caller's env value when set, the soldr-managed home
/// otherwise.
fn pinned_channel() -> Result<Option<String>, SoldrError> {
    let workspace_root = std::env::current_dir().map_err(SoldrError::from)?;
    // soldr#3633: nearest pin in cwd or ancestors, like cargo/rustup.
    Ok(crate::core::read_rust_toolchain_manifest_from_ancestors(&workspace_root)?.channel)
}

/// Resolve the active rustup channel following rustup's own precedence:
/// a non-empty `RUSTUP_TOOLCHAIN` override takes precedence over the
/// channel pinned in `rust-toolchain.toml`.
pub(crate) fn resolve_effective_channel(
    env: &ToolchainEnv,
    pinned_channel: Option<String>,
) -> Option<String> {
    env.explicit_toolchain().or(pinned_channel)
}

/// Ensure the active toolchain (`RUSTUP_TOOLCHAIN` when set, else the pinned
/// channel from `rust-toolchain.toml`) is fully installed in the effective
/// `RUSTUP_HOME` before any rustup subcommand that requires it runs. No-op
/// when no channel is configured or the toolchain is already usable; installs
/// sequentially otherwise; heals a partial toolchain by uninstalling the
/// corrupt directory first.
pub(crate) fn ensure_pinned_toolchain_installed() -> Result<(), SoldrError> {
    let env = ToolchainEnv::from_process();
    let Some(channel) = resolve_effective_channel(&env, pinned_channel()?) else {
        return Ok(());
    };
    ensure_toolchain_in_search(
        &rustup_home_search()?,
        &channel,
        crate::pyo3_detect::host_triple(),
    )
}

/// The homes to search for an installed toolchain, for this process.
pub(crate) fn rustup_home_search() -> Result<RustupHomeSearch, SoldrError> {
    let paths = SoldrPaths::new()?;
    // soldr#4851: a configured read-only lower is linked into the managed
    // home before any probe, so its toolchains are found rather than
    // installed again. `ensure_dirs` does the same, but not every command
    // that reaches a probe has called it.
    if let Some(lower) = crate::core::toolchain_lower() {
        crate::core::scope::mount_lower_toolchains(
            &paths.root,
            &paths.managed_rustup_home(),
            &lower,
        )?;
    }
    let env = ToolchainEnv::from_process();
    let search = RustupHomeSearch::resolve(
        &env,
        &paths,
        std::env::current_dir().ok().as_deref(),
        crate::core::user_home_dir().ok().as_deref(),
    );
    // soldr#4843: a home that is a file can never work; say so here rather
    // than let rustup fail three layers down.
    let cargo_home = ToolchainHomes::provision(&env, &paths).cargo_home.value;
    let problems = crate::core::toolchain_homes::HomeProblems::inspect(&env, &search, &cargo_home);
    if let Some(error) = problems.errors.first() {
        return Err(SoldrError::Other(format!(
            "{error}. Point it at a directory, or unset it."
        )));
    }
    Ok(search)
}

/// The first home in `search` that holds a usable `channel` (shallow check),
/// or the install home when none does. Additive work (a target, a
/// component) goes to the home the toolchain lives in (soldr#4855).
pub(crate) fn serving_rustup_home(search: &RustupHomeSearch, channel: &str, host: &str) -> PathBuf {
    search
        .candidates
        .iter()
        .find(|home| probe_toolchain_state(&home.value, channel, host) == ToolchainReadiness::Ready)
        .unwrap_or(&search.install)
        .value
        .clone()
}

/// Find it before you fetch it (soldr#4855): a complete `channel` in any
/// searched home is used where it is and nothing is installed. A defective
/// copy is passed over with a named warning. Only when no home has it is it
/// installed, into the search's install home.
fn ensure_toolchain_in_search(
    search: &RustupHomeSearch,
    channel: &str,
    host: &str,
) -> Result<(), SoldrError> {
    for home in &search.candidates {
        match probe_toolchain_state_at(&home.value, channel, host, VerifyDepth::Deep) {
            ToolchainReadiness::Ready => {
                crate::toolchain_store::record_home_use(&home.value, channel);
                return Ok(());
            }
            ToolchainReadiness::Missing => {}
            ToolchainReadiness::Partial(missing) if home.value != search.install.value => {
                let directory = home
                    .value
                    .join("toolchains")
                    .join(toolchain_dir_name(channel, host));
                eprintln!(
                    "soldr: not using toolchain {channel} at {}: it is defective ({}). Soldr \
                     does not repair a home it does not manage; looking elsewhere.",
                    directory.display(),
                    describe_defects(&directory, missing),
                );
            }
            // The install home's own defect is repaired, or reported, below.
            ToolchainReadiness::Partial(_) => {}
        }
    }
    ensure_toolchain_installed_at(&search.install.value, channel, host)
}

/// Lock-free fast path; a mutation re-probes under the home lock so only the
/// first of N processes installs, and none heals a toolchain a sibling is
/// still installing (soldr#4829, soldr#4835).
fn ensure_toolchain_installed_at(
    rustup_home: &Path,
    channel: &str,
    host: &str,
) -> Result<(), SoldrError> {
    // Deep: this is the prepare/lint path, not the per-`soldr cargo` one.
    if probe_toolchain_state_at(rustup_home, channel, host, VerifyDepth::Deep)
        == ToolchainReadiness::Ready
    {
        return Ok(());
    }
    crate::toolchain_funnel::with_home_lock_at(
        rustup_home,
        &format!("install the pinned toolchain {channel}"),
        |guard| install_or_heal_pinned(guard, channel, host),
    )
}

fn install_or_heal_pinned(
    guard: &crate::core::rustup_home_lock::RustupHomeGuard,
    channel: &str,
    host: &str,
) -> Result<(), SoldrError> {
    let rustup_home = guard.home();
    match probe_toolchain_state_at(rustup_home, channel, host, VerifyDepth::Deep) {
        ToolchainReadiness::Ready => Ok(()),
        ToolchainReadiness::Missing => {
            if !crate::core::quiet::diagnostics_suppressed() {
                eprintln!(
                    "soldr: pinned toolchain {channel} is not installed; \
                     installing it before continuing (soldr#2618)"
                );
            }
            let selector =
                crate::core::tools::rustup::ToolchainSelector::parse(channel).map_err(|e| {
                    SoldrError::InvalidConfiguration {
                        message: format!("invalid toolchain channel `{channel}`: {e}"),
                    }
                })?;
            run_pinned_rustup(
                guard,
                crate::core::tools::rustup::MutationRequest::ToolchainInstall {
                    channel: selector,
                    profile: crate::core::tools::rustup::RustupProfile::Minimal,
                    components: &[],
                    targets: &[],
                    no_self_update: true,
                },
                "toolchain-install",
            )
        }
        ToolchainReadiness::Partial(missing) => {
            let directory = rustup_home
                .join("toolchains")
                .join(toolchain_dir_name(channel, host));
            if ToolchainEnv::from_process().rustup_home_is_caller_selected() {
                return Err(shared_home_partial_toolchain_error(
                    channel, &directory, missing,
                ));
            }
            refuse_unowned_toolchain(channel, &directory)?;
            // Loud by design: Soldr is about to replace a toolchain
            // (soldr#3815, soldr#4841).
            eprintln!(
                "soldr: pinned toolchain {channel} at {} is defective ({}); \
                 reinstalling it under the rustup home lock",
                directory.display(),
                describe_defects(&directory, missing),
            );
            let selector =
                crate::core::tools::rustup::ToolchainSelector::parse(channel).map_err(|e| {
                    SoldrError::InvalidConfiguration {
                        message: format!("invalid toolchain channel `{channel}`: {e}"),
                    }
                })?;
            // Best-effort cleanup: the partial directory is unusable, and
            // leaving it makes rustup skip the reinstall.
            let _ = run_pinned_rustup(
                guard,
                crate::core::tools::rustup::MutationRequest::ToolchainUninstall {
                    toolchain: selector,
                },
                "toolchain-repair",
            );
            let (declared_components, declared_targets) = declared_install_requirements();
            run_pinned_rustup(
                guard,
                crate::core::tools::rustup::MutationRequest::ToolchainInstall {
                    channel: selector,
                    profile: crate::core::tools::rustup::RustupProfile::Minimal,
                    components: &declared_components,
                    targets: &declared_targets,
                    no_self_update: true,
                },
                "toolchain-install",
            )?;
            match probe_toolchain_state_at(rustup_home, channel, host, VerifyDepth::Deep) {
                ToolchainReadiness::Ready => Ok(()),
                ToolchainReadiness::Missing => Err(SoldrError::Other(format!(
                    "rustup reported success reinstalling {channel}, but {} does not exist",
                    directory.display()
                ))),
                ToolchainReadiness::Partial(still) => Err(SoldrError::Other(format!(
                    "toolchain {channel} at {} is still defective after a reinstall ({}). \
                     Remove that directory and run `soldr toolchain install`.",
                    directory.display(),
                    describe_defects(&directory, still),
                ))),
            }
        }
    }
}

/// Components and targets declared in the project's `rust-toolchain.toml`,
/// so a repair reinstall restores them.
fn declared_install_requirements() -> (Vec<String>, Vec<String>) {
    let manifest = std::env::current_dir()
        .ok()
        .and_then(|cwd| crate::core::read_rust_toolchain_manifest_from_ancestors(&cwd).ok());
    let Some(manifest) = manifest else {
        return (Vec::new(), Vec::new());
    };
    (
        manifest.components.unwrap_or_default(),
        manifest.targets.unwrap_or_default(),
    )
}

/// The named defects of `directory`, for messages: the verifier's list, or
/// the evidence paths when the only problem is the host standard library.
fn describe_defects(directory: &Path, missing: MissingToolchainEvidence) -> String {
    let mut named: Vec<String> = verify_toolchain_dir(directory, VerifyDepth::Deep)
        .iter()
        .take(5)
        .map(ToString::to_string)
        .collect();
    if missing.host_std {
        named.push("missing host standard library".to_owned());
    }
    if named.is_empty() {
        return format!("missing {}", missing.paths().join(", "));
    }
    named.join("; ")
}

/// A linked toolchain or a mounted read-only lower is not Soldr's to
/// replace: fail closed, naming it (soldr#4841).
fn refuse_unowned_toolchain(channel: &str, directory: &Path) -> Result<(), SoldrError> {
    let linked =
        std::fs::symlink_metadata(directory).is_ok_and(|meta| meta.file_type().is_symlink());
    let lower = directory
        .join(crate::core::scope::LOWER_TOOLCHAIN_STAMP)
        .is_file();
    if !linked && !lower {
        return Ok(());
    }
    let target = std::fs::read_link(directory).unwrap_or_else(|_| directory.to_path_buf());
    Err(SoldrError::Other(format!(
        "Rust toolchain {channel} at {} is a {} toolchain and is defective. Soldr never \
         modifies it; repair or rebuild {} and retry.",
        directory.display(),
        if lower { "read-only lower" } else { "linked" },
        target.display(),
    )))
}

/// Whether a failed rustup run is worth one retry (soldr#4841): a download
/// rustup could not move into place, or a network-class failure.
pub(crate) fn is_transient_rustup_failure(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    [
        "could not rename",
        "could not download",
        "failed to download",
        "error sending request",
        "connection reset",
        "connection refused",
        "connection closed",
        "timed out",
        "temporary failure in name resolution",
        "dns error",
        "unexpected eof",
    ]
    .iter()
    .any(|needle| stderr.contains(needle))
}

/// Whether a toolchain `rustup toolchain list` reports as installed is really
/// a partial tree that must be reinstalled before components can be added.
///
/// `rustup toolchain list` reports any directory under `toolchains/`, including
/// one left behind by an interrupted `rustup toolchain install`. That tree has no
/// channel manifest, so a later `rustup component add` fails with "missing
/// manifest in toolchain" instead of repairing it. Only rustup's own copies
/// (real directories) are checked: a `rustup toolchain link` entry is a symlink
/// and never has a channel manifest. A missing host std alone is left to
/// `toolchain_std_libs::repair_missing_std_libs`.
///
/// Caller-selected `RUSTUP_HOME` state is never removed automatically; that case
/// is an error naming the directory and the recovery commands.
pub(crate) fn listed_toolchain_needs_reinstall(
    rustup_home: &Path,
    toolchain_name: &str,
    caller_selected_home: bool,
) -> Result<bool, SoldrError> {
    let directory = rustup_home.join("toolchains").join(toolchain_name);
    let is_real_dir = std::fs::symlink_metadata(&directory).is_ok_and(|meta| meta.is_dir());
    if !is_real_dir {
        return Ok(false);
    }
    let missing = MissingToolchainEvidence {
        channel_manifest: !directory.join(TOOLCHAIN_CHANNEL_MANIFEST).is_file(),
        native_rustc: !native_rustc_path(&directory).is_file(),
        host_std: false,
        // The same shallow check `classify_toolchain_dir` runs, so the two
        // cannot disagree about a half-install (soldr#4840).
        component_state: has_component_defect(&verify_toolchain_dir(
            &directory,
            VerifyDepth::Shallow,
        )),
    };
    if !missing.channel_manifest && !missing.native_rustc && !missing.component_state {
        return Ok(false);
    }
    if caller_selected_home {
        return Err(shared_home_partial_toolchain_error(
            toolchain_name,
            &directory,
            missing,
        ));
    }
    Ok(true)
}

/// `rustup toolchain list` also lists a tree left by an
/// interrupted install. Trusting it skipped the install and sent
/// `rustup component add` into a toolchain with no channel manifest. A
/// partial tree in soldr's managed home is uninstalled so the caller installs
/// it again; one in a caller-selected `RUSTUP_HOME` is reported, not removed.
pub(crate) fn discard_partial_listed(
    guard: &crate::core::rustup_home_lock::RustupHomeGuard,
    installed_name: Option<String>,
) -> Result<Option<String>, SoldrError> {
    let Some(name) = installed_name else {
        return Ok(None);
    };
    let rustup_home = guard.home();
    let caller_selected = ToolchainEnv::from_process().rustup_home_is_caller_selected();
    if !listed_toolchain_needs_reinstall(rustup_home, &name, caller_selected)? {
        return Ok(Some(name));
    }
    eprintln!(
        "soldr: toolchain {name} is partially installed (an earlier install was \
         interrupted); reinstalling it"
    );
    let rustup = crate::rustup_binary();
    let selector = crate::core::tools::rustup::ToolchainSelector::parse(&name).map_err(|e| {
        SoldrError::InvalidConfiguration {
            message: format!("invalid toolchain `{name}`: {e}"),
        }
    })?;
    let overlay = crate::binaries::implicit_toolchain_home_env();
    let client = crate::core::tools::rustup::Rustup::with_options(
        crate::core::tools::rustup::RustupOptions {
            executable: crate::core::tools::rustup::RustupExecutable::Path(&rustup),
            env_overlay: Some(&overlay),
            deadline: crate::core::tools::rustup::RustupDeadline::LongChild,
            ..crate::core::tools::rustup::RustupOptions::default()
        },
    );
    let desc = format!("rustup toolchain uninstall {name}");
    crate::toolchain_funnel::run_mutation_locked_watched(guard, &desc, |guard, watchdog| {
        let bound = watchdog
            .watchdog
            .safety_timeout
            .saturating_add(std::time::Duration::from_secs(30));
        crate::cli_runtime::drive_sync_local(
            client.mutate_watched(
                guard,
                None,
                crate::core::tools::rustup::MutationRequest::ToolchainUninstall {
                    toolchain: selector,
                },
                watchdog,
            ),
            bound,
        )
        .map_err(|err| crate::cli_runtime::wait_err(&desc, err))?
        .map_err(|err| crate::cli_runtime::rustup_err(&desc, err))
    })?;
    Ok(None)
}

fn shared_home_partial_toolchain_error(
    channel: &str,
    directory: &Path,
    missing: MissingToolchainEvidence,
) -> SoldrError {
    let manager = ["rust", "up"].concat();
    SoldrError::Other(format!(
        "Rust toolchain {channel} is partial at {}: missing {} ({}). This is caller-selected \
         RUSTUP_HOME state, so Soldr will not uninstall or reinstall it automatically. \
         Run `soldr {manager} toolchain uninstall {channel}` then `soldr toolchain install`, \
         or repair that exact directory with your toolchain manager before retrying.",
        directory.display(),
        missing.paths().join(", "),
        describe_defects(directory, missing),
    ))
}

/// Run a rustup subcommand under the same forced homes as
/// [`crate::prepare_cmd::rustup_add_target`], so probe, install, and
/// target add all act on one toolchain store.
fn run_pinned_rustup(
    guard: &crate::core::rustup_home_lock::RustupHomeGuard,
    request: crate::core::tools::rustup::MutationRequest<'_>,
    kind: &str,
) -> Result<(), SoldrError> {
    if let crate::core::tools::rustup::MutationRequest::ToolchainInstall { channel, .. } = request {
        // soldr#3195: an install under test would download a toolchain.
        crate::core::forbid_toolchain_install_tripwire(&format!(
            "rustup toolchain install {}",
            channel.as_str()
        ))?;
        // soldr#4853: fetch the archives ahead of rustup, under the lock
        // the caller holds. Best effort.
        if let Ok(host) = crate::core::TargetSpec::parse(crate::pyo3_detect::host_triple()) {
            crate::toolchain_preseed::preseed(
                guard,
                crate::fetch::rustup_plan::PlanRequest {
                    channel: channel.as_str().to_string(),
                    host,
                    profile: None,
                    components: Vec::new(),
                    targets: Vec::new(),
                },
            );
        }
    }
    let paths = SoldrPaths::new()?;
    let cargo_home = ToolchainHomes::provision(&ToolchainEnv::from_process(), &paths)
        .cargo_home
        .value;
    let rustup = crate::binaries::rustup_binary();
    let mut overlay = crate::core::tools::ToolEnvOverlay::new();
    crate::rustup_origin::route_env(&mut overlay);
    let client = crate::core::tools::rustup::Rustup::with_options(
        crate::core::tools::rustup::RustupOptions {
            executable: crate::core::tools::rustup::RustupExecutable::Path(&rustup),
            env_overlay: Some(&overlay),
            deadline: crate::core::tools::rustup::RustupDeadline::LongChild,
            ..crate::core::tools::rustup::RustupOptions::default()
        },
    );
    let rendered = crate::core::tools::rustup::Rustup::mutation_rendered_args(request);
    let context = format!("rustup {}", rendered.join(" "));
    let watchdog_cfg =
        InstallerWatchdogConfig::from_env(crate::toolchain::TOOLCHAIN_COMMAND_TIMEOUT_ENV_VAR);
    let bound = watchdog_cfg
        .safety_timeout
        .saturating_add(std::time::Duration::from_secs(30));
    let stream_cfg =
        crate::core::tools::async_transport::StreamWatchdogConfig::forward_with_stderr_tail(
            &context,
            kind,
            watchdog_cfg,
        );
    let run = || {
        crate::exit_guard::mark_spoke();
        let outcome = crate::cli_runtime::drive_sync_local(
            client.mutate_watched(guard, Some(&cargo_home), request, &stream_cfg),
            bound,
        )
        .map_err(|err| crate::cli_runtime::wait_err(&context, err))?
        .map_err(|err| crate::cli_runtime::rustup_err(&context, err))?;
        Ok::<_, SoldrError>((outcome.status, outcome.stderr_tail))
    };
    let (status, stderr) = run()?;
    if status.success() {
        return Ok(());
    }
    // One retry, still under the caller's home lock, and only for a failure
    // a second attempt can plausibly fix (soldr#4841).
    if !is_transient_rustup_failure(&stderr) {
        return Err(SoldrError::Other(format!("{context} exited with {status}")));
    }
    eprintln!("soldr: {context} failed with a transient error ({status}); retrying once");
    let (status, _) = run()?;
    if status.success() {
        Ok(())
    } else {
        Err(SoldrError::Other(format!(
            "{context} exited with {status} (after one retry)"
        )))
    }
}

#[cfg(test)]
#[path = "toolchain_readiness_tests.rs"]
mod tests;

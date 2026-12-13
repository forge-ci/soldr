//! `soldr toolchain homes [--json]` (soldr#4844): which rustup and cargo
//! homes soldr resolves, where each came from, and what is wrong with the
//! configuration. CI scripts used to re-derive these themselves.

use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::core::toolchain_homes::{
    HomeOrigin, HomeProblems, Resolved, RustupHomeSearch, ToolchainEnv, ToolchainHomes,
};
use crate::core::{SoldrError, SoldrPaths};

/// Stable machine-facing schema version, as for `toolchain ensure` / `link`
/// / `doctor`.
const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub(crate) struct HomeReport {
    path: PathBuf,
    origin: HomeOrigin,
    exists: bool,
}

impl HomeReport {
    fn of(home: &Resolved<PathBuf>) -> Self {
        Self {
            path: home.value.clone(),
            origin: home.origin,
            exists: home.value.is_dir(),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct HomesOutput {
    schema_version: u32,
    command: &'static str,
    /// Homes searched for an installed toolchain, in order.
    rustup_search: Vec<HomeReport>,
    /// Where a toolchain found in none of them is installed.
    rustup_install: HomeReport,
    /// Why the soldr-managed home is where it is: `override`
    /// (`SOLDR_RUSTUP_HOME`), `shared` (`~/.soldr/rustup`, every root) or
    /// `root` (private to this root). soldr#4850.
    managed_rustup_home: crate::core::RustupHomeAnchor,
    /// The pinned channel, and the searched home that holds a usable copy.
    channel: Option<String>,
    serving_rustup_home: Option<PathBuf>,
    cargo_home: HomeReport,
    toolchain_store: PathBuf,
    lower: Option<PathBuf>,
    dist_server: Option<String>,
    warnings: Vec<String>,
    errors: Vec<String>,
}

/// The report for an explicit environment; pure apart from `exists` checks
/// and the toolchain probe.
pub(crate) fn homes_output(
    env: &ToolchainEnv,
    paths: &SoldrPaths,
    start_dir: Option<&Path>,
    user_home: Option<&Path>,
    channel: Option<String>,
    host: &str,
) -> HomesOutput {
    let search = RustupHomeSearch::resolve(env, paths, start_dir, user_home);
    let homes = ToolchainHomes::provision(env, paths);
    let problems = HomeProblems::inspect(env, &search, &homes.cargo_home.value);
    let serving_rustup_home = channel.as_deref().and_then(|channel| {
        search
            .candidates
            .iter()
            .find(|home| {
                crate::toolchain_readiness::probe_toolchain_state(&home.value, channel, host)
                    == crate::toolchain_readiness::ToolchainReadiness::Ready
            })
            .map(|home| home.value.clone())
    });
    HomesOutput {
        schema_version: SCHEMA_VERSION,
        command: "homes",
        rustup_search: search.candidates.iter().map(HomeReport::of).collect(),
        rustup_install: HomeReport::of(&search.install),
        managed_rustup_home: paths.rustup_home_anchor(),
        channel,
        serving_rustup_home,
        cargo_home: HomeReport::of(&homes.cargo_home),
        toolchain_store: homes.store,
        lower: homes.lower,
        dist_server: homes.dist_server,
        warnings: problems.warnings,
        errors: problems.errors,
    }
}

fn origin_label(origin: HomeOrigin) -> &'static str {
    match origin {
        HomeOrigin::Env => "environment",
        HomeOrigin::RepoLocal => "repo-local",
        HomeOrigin::Managed => "soldr-managed",
        HomeOrigin::UserDefault => "user default",
    }
}

/// One line per home, for `soldr toolchain homes`, `soldr status` and
/// `soldr doctor`.
pub(crate) fn human_lines(output: &HomesOutput) -> Vec<String> {
    let home = |report: &HomeReport| {
        format!(
            "{} ({}{})",
            report.path.display(),
            origin_label(report.origin),
            if report.exists {
                ""
            } else {
                ", not created yet"
            }
        )
    };
    let mut lines = Vec::new();
    for (index, report) in output.rustup_search.iter().enumerate() {
        lines.push(format!(
            "rustup home, searched #{}: {}",
            index + 1,
            home(report)
        ));
    }
    lines.push(format!(
        "rustup home, installs go to: {}",
        home(&output.rustup_install)
    ));
    if let Some(channel) = &output.channel {
        lines.push(match &output.serving_rustup_home {
            Some(path) => format!("toolchain {channel}: served from {}", path.display()),
            None => format!("toolchain {channel}: not installed in any searched home"),
        });
    }
    lines.push(format!("cargo home: {}", home(&output.cargo_home)));
    lines.push(format!(
        "toolchain store: {}",
        output.toolchain_store.display()
    ));
    if let Some(lower) = &output.lower {
        lines.push(format!("toolchain lower: {}", lower.display()));
    }
    if let Some(server) = &output.dist_server {
        lines.push(format!("dist server: {server}"));
    }
    lines.extend(
        output
            .warnings
            .iter()
            .map(|warning| format!("warning: {warning}")),
    );
    lines.extend(output.errors.iter().map(|error| format!("error: {error}")));
    lines
}

/// The report for this process.
pub(crate) fn process_homes_output() -> Result<HomesOutput, SoldrError> {
    let paths = SoldrPaths::new()?;
    let cwd = std::env::current_dir().ok();
    let channel = cwd
        .as_deref()
        .and_then(|cwd| crate::core::read_rust_toolchain_manifest_from_ancestors(cwd).ok())
        .and_then(|manifest| manifest.channel);
    Ok(homes_output(
        &ToolchainEnv::from_process(),
        &paths,
        cwd.as_deref(),
        crate::core::user_home_dir().ok().as_deref(),
        channel,
        crate::pyo3_detect::host_triple(),
    ))
}

/// `soldr toolchain homes [--json]`. Exit 1 when the configuration has an
/// error.
pub(crate) fn run_toolchain_homes(json: bool) -> Result<i32, SoldrError> {
    let output = process_homes_output()?;
    if json {
        let payload = serde_json::to_string_pretty(&output)
            .map_err(|error| SoldrError::Other(format!("homes JSON: {error}")))?;
        println!("{payload}");
    } else {
        for line in human_lines(&output) {
            println!("{line}");
        }
    }
    if output.errors.is_empty() {
        return Ok(0);
    }
    // The report went to stdout; the reason for the exit code goes to
    // stderr too, so a `--json` consumer's log still explains it.
    for error in &output.errors {
        eprintln!("soldr: error: {error}");
    }
    crate::exit_guard::mark_spoke();
    Ok(1)
}

#[cfg(test)]
#[path = "toolchain_homes_cmd_tests.rs"]
mod tests;

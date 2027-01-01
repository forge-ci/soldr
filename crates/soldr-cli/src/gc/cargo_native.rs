//! `soldr gc cargo`, `soldr gc locations`, `soldr gc sweep`.
//!
//! Wraps nightly cargo's `-Zgc clean gc` (see `invoke_cargo_native_gc`)
//! and orchestrates a full sweep that pairs cargo's own GC with
//! soldr's workspace-target purge over registered targets. Also owns
//! the read-only `gc locations` enumeration used by the doctor / UI.

use crate::cache::print_json;
use crate::core::{SoldrError, SoldrPaths};
use crate::{GcCargoArgs, GcSweepArgs, JSON_SCHEMA_VERSION};
use serde::Serialize;

use super::purge::{resolve_gc_dev_roots, run_gc_purge_candidates};
use super::walks::fast_directory_size_and_files;
use super::GcOutputMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum GcLocationKind {
    CargoRegistrySrc,
    CargoRegistryCache,
    CargoRegistryIndex,
    CargoGitDb,
    CargoGitCheckouts,
    CargoGlobalCache,
    RustupToolchains,
    RustupUpdateHashes,
    SoldrCache,
    ZccacheEmbeddedStore,
    SoldrStateDb,
    SoldrRustup,
    SoldrBin,
    SoldrSdk,
    SoldrToolchainStore,
    SoldrDylint,
    SoldrProxy,
    SoldrCargoTarget,
    SoldrCargo,
    SoldrPep517,
    SoldrShimImages,
    SoldrVersions,
}

impl GcLocationKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::CargoRegistrySrc => "cargo_registry_src",
            Self::CargoRegistryCache => "cargo_registry_cache",
            Self::CargoRegistryIndex => "cargo_registry_index",
            Self::CargoGitDb => "cargo_git_db",
            Self::CargoGitCheckouts => "cargo_git_checkouts",
            Self::CargoGlobalCache => "cargo_global_cache",
            Self::RustupToolchains => "rustup_toolchains",
            Self::RustupUpdateHashes => "rustup_update_hashes",
            Self::SoldrCache => "soldr_cache",
            Self::ZccacheEmbeddedStore => "zccache_embedded_store",
            Self::SoldrStateDb => "soldr_state_db",
            Self::SoldrRustup => "soldr_rustup",
            Self::SoldrBin => "soldr_bin",
            Self::SoldrSdk => "soldr_sdk",
            Self::SoldrToolchainStore => "soldr_toolchain_store",
            Self::SoldrDylint => "soldr_dylint",
            Self::SoldrProxy => "soldr_proxy",
            Self::SoldrCargoTarget => "soldr_cargo_target",
            Self::SoldrCargo => "soldr_cargo",
            Self::SoldrPep517 => "soldr_pep517",
            Self::SoldrShimImages => "soldr_shim_images",
            Self::SoldrVersions => "soldr_versions",
        }
    }
}

impl std::fmt::Display for GcLocationKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Serialize)]
pub(super) struct GcCargoOutput {
    schema_version: u32,
    command: &'static str,
    mode: GcOutputMode,
    toolchain: String,
    pub(super) exit_code: i32,
    dry_run: bool,
    args: Vec<String>,
    stdout_bytes: u64,
    stderr_bytes: u64,
    pub(super) skipped: bool,
    pub(super) skipped_reason: Option<String>,
}

#[derive(Serialize)]
struct GcLocationOutput {
    kind: GcLocationKind,
    path: String,
    exists: bool,
    size_bytes: u64,
    size_human: String,
    file_count: u64,
    owner: &'static str,
    purge_safety: &'static str,
}

#[derive(Serialize)]
struct GcLocationsOutput {
    schema_version: u32,
    command: &'static str,
    mode: GcOutputMode,
    locations: Vec<GcLocationOutput>,
    total_size_bytes: u64,
    total_size_human: String,
}

#[derive(Serialize)]
struct GcSweepOutput {
    schema_version: u32,
    command: &'static str,
    mode: GcOutputMode,
    dry_run: bool,
    cargo_gc: Option<GcCargoOutput>,
    cargo_gc_aggressive: Option<GcCargoOutput>,
    soldr_targets: Option<SoldrTargetsSummary>,
    locations: Vec<GcLocationOutput>,
    elapsed_ms: u128,
}

#[derive(Serialize, Default)]
struct SoldrTargetsSummary {
    selected_count: usize,
    succeeded_count: usize,
    failed_count: usize,
    reclaimed_bytes: u64,
    reclaimed_human: String,
}

/// Upper bound for any `cargo -Zgc clean gc` child process (soldr#4209).
/// Opportunistic GC must never queue indefinitely behind busy Cargo builds.
pub(super) const CARGO_GC_CHILD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Why `cargo -Zgc clean gc` was deferred before spawning a child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CargoGcSkipReason {
    /// Another soldr process is already running Cargo GC for this `CARGO_HOME`.
    InFlight,
    /// A live `cargo` process holds `.package-cache-mutate` or `.package-cache`.
    CargoHomeBusy,
}

impl CargoGcSkipReason {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::InFlight => "cargo_gc_in_flight",
            Self::CargoHomeBusy => "cargo_home_busy",
        }
    }
}

/// Process-lifetime single-flight guard for one canonical `CARGO_HOME`.
pub(super) struct CargoHomeGcGate {
    _single_flight: kernal_api::platform::fs::OwnedFileLock,
}

/// Non-blocking admission check for `cargo -Zgc clean gc` (soldr#4209).
///
/// 1. Acquires a single-flight exclusive lock per canonical `CARGO_HOME` so
///    concurrent sweepers across roots never queue multiple Cargo GC children.
/// 2. Probes Cargo's own `.package-cache-mutate` and `.package-cache` lock
///    files with a non-blocking exclusive `try_lock` and releases each probe
///    immediately. Because Linux `flock` has no writer preference, spawning
///    `cargo -Zgc clean gc` while builds hold the shared lock starves it for
///    hours; skipping when busy avoids the queue completely.
pub(super) fn probe_cargo_home_admission(
    cargo_home: &std::path::Path,
) -> Result<CargoHomeGcGate, CargoGcSkipReason> {
    let canonical = std::fs::canonicalize(cargo_home).unwrap_or_else(|_| cargo_home.to_path_buf());
    let _ = std::fs::create_dir_all(&canonical);
    let single_flight_path = canonical.join(".soldr-auto-gc.lock");
    let single_flight = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&single_flight_path)
        .ok()
        .and_then(|file| kernal_api::platform::fs::try_lock_exclusive_owned(file).ok())
        .ok_or(CargoGcSkipReason::InFlight)?;

    for lock_name in [".package-cache-mutate", ".package-cache"] {
        let lock_path = canonical.join(lock_name);
        if !lock_path.exists() {
            continue;
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        else {
            continue;
        };
        match kernal_api::platform::fs::try_lock_exclusive_owned(file) {
            Ok(probe_lock) => {
                // Drop immediately so `fs_unlock` releases Cargo's lock before
                // the child `cargo -Zgc clean gc` acquires it.
                drop(probe_lock);
            }
            Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => {
                return Err(CargoGcSkipReason::CargoHomeBusy);
            }
            Err(_) => {}
        }
    }

    Ok(CargoHomeGcGate {
        _single_flight: single_flight,
    })
}

/// `soldr gc cargo` — shell out to nightly cargo's `-Zgc clean gc`.
pub(crate) fn run_gc_cargo_command(args: GcCargoArgs) -> Result<(), SoldrError> {
    let outcome = invoke_cargo_native_gc(&args, false, CARGO_GC_CHILD_TIMEOUT)?;
    if args.json {
        print_json(&outcome)?;
    }
    if outcome.skipped {
        // Explicit gc cargo treats a missing nightly as a hard error,
        // unlike gc sweep which downgrades the missing toolchain to a
        // skip. We surfaced the skip JSON above for callers that care,
        // but the exit code must reflect the failure.
        return Err(SoldrError::Other(
            outcome
                .skipped_reason
                .unwrap_or_else(|| "cargo nightly GC unavailable".into()),
        ));
    }
    if outcome.exit_code != 0 {
        soldr_platform::durability::flush_before_process_exit();
        std::process::exit(outcome.exit_code);
    }
    Ok(())
}

/// Common implementation backing `gc cargo` and the cargo-step of
/// `gc sweep`. When `skip_when_missing` is true (sweep), a missing
/// nightly toolchain returns a `skipped = true` outcome with
/// `exit_code = 0` so the orchestrator can continue.
pub(super) fn invoke_cargo_native_gc(
    args: &GcCargoArgs,
    skip_when_missing: bool,
    timeout: std::time::Duration,
) -> Result<GcCargoOutput, SoldrError> {
    let toolchain = resolve_gc_cargo_toolchain(args.toolchain.as_deref());

    let gc_request = build_cargo_gc_request(args);
    let cargo_argv = gc_request.rendered_args();

    // soldr#4209: single-flight per canonical CARGO_HOME plus non-blocking
    // probe of Cargo's package-cache locks before spawning `cargo -Zgc`.
    let _cargo_home_gate = if let Some(cargo_home) = crate::core::resolve_cargo_home() {
        match probe_cargo_home_admission(&cargo_home) {
            Ok(gate) => Some(gate),
            Err(reason) => {
                if skip_when_missing {
                    return Ok(GcCargoOutput {
                        schema_version: JSON_SCHEMA_VERSION,
                        command: "gc",
                        mode: GcOutputMode::Cargo,
                        toolchain,
                        exit_code: 0,
                        dry_run: args.dry_run,
                        args: cargo_argv,
                        stdout_bytes: 0,
                        stderr_bytes: 0,
                        skipped: true,
                        skipped_reason: Some(reason.as_str().to_string()),
                    });
                }
                return Err(SoldrError::Other(format!(
                    "cargo GC skipped ({}): another cargo process is currently using {}",
                    reason.as_str(),
                    cargo_home.display()
                )));
            }
        }
    } else {
        None
    };

    // We invoke via `rustup run <toolchain> cargo ...` so the
    // workspace's rust-toolchain.toml override does not silently win.
    if !rustup_run_available_for(&toolchain) {
        if skip_when_missing {
            return Ok(GcCargoOutput {
                schema_version: JSON_SCHEMA_VERSION,
                command: "gc",
                mode: GcOutputMode::Cargo,
                toolchain: toolchain.clone(),
                exit_code: 0,
                dry_run: args.dry_run,
                args: cargo_argv,
                stdout_bytes: 0,
                stderr_bytes: 0,
                skipped: true,
                skipped_reason: Some(format!(
                    "rustup toolchain {toolchain} not installed; skipping cargo GC"
                )),
            });
        }
        return Err(SoldrError::Other(format!(
            "rustup toolchain {toolchain} not installed; install it with `rustup toolchain install {toolchain}` or pass --toolchain <name>"
        )));
    }

    let selector =
        crate::core::tools::rustup::ToolchainSelector::parse(&toolchain).map_err(|e| {
            SoldrError::InvalidConfiguration {
                message: format!("invalid rustup toolchain `{toolchain}`: {e}"),
            }
        })?;
    let client = crate::core::tools::rustup::Rustup::with_options(
        crate::core::tools::rustup::RustupOptions {
            deadline: crate::core::tools::rustup::RustupDeadline::Custom(timeout),
            ..crate::core::tools::rustup::RustupOptions::default()
        },
    );

    eprintln!(
        "soldr gc cargo: rustup run {toolchain} cargo {}",
        cargo_argv.join(" ")
    );

    let output = crate::cli_runtime::drive_sync_tool(
        client.run_cargo_gc(selector, &gc_request),
        timeout.saturating_add(std::time::Duration::from_secs(5)),
    )
    .map_err(|e| {
        SoldrError::Other(format!(
            "failed to invoke rustup run {toolchain} cargo: {e}"
        ))
    })?
    .map_err(|e| SoldrError::CommandFailed {
        message: format!("failed to invoke rustup run {toolchain} cargo: {e}"),
    })?;

    // Stream cargo's output through to the user's terminal.
    use std::io::Write as _;
    let _ = std::io::stdout().write_all(&output.stdout);
    let _ = std::io::stderr().write_all(&output.stderr);

    Ok(GcCargoOutput {
        schema_version: JSON_SCHEMA_VERSION,
        command: "gc",
        mode: GcOutputMode::Cargo,
        toolchain,
        exit_code: output.status.code().unwrap_or(1),
        dry_run: args.dry_run,
        args: cargo_argv,
        stdout_bytes: output.stdout.len() as u64,
        stderr_bytes: output.stderr.len() as u64,
        skipped: false,
        skipped_reason: None,
    })
}

fn build_cargo_gc_request(args: &GcCargoArgs) -> crate::core::tools::cargo::CargoGcCleanRequest {
    crate::core::tools::cargo::CargoGcCleanRequest {
        max_src_age: args.max_src_age.clone(),
        max_crate_age: args.max_crate_age.clone(),
        max_index_age: args.max_index_age.clone(),
        max_git_co_age: args.max_git_co_age.clone(),
        max_git_db_age: args.max_git_db_age.clone(),
        max_download_age: args.max_download_age.clone(),
        max_src_size: args.max_src_size.clone(),
        max_crate_size: args.max_crate_size.clone(),
        max_git_size: args.max_git_size.clone(),
        max_download_size: args.max_download_size.clone(),
        dry_run: args.dry_run,
    }
}

fn resolve_gc_cargo_toolchain(flag: Option<&str>) -> String {
    flag.map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            crate::core::EnvKey::SoldrGcCargoToolchain
                .var()
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "nightly".to_string())
}

/// Best-effort probe: `rustup toolchain list` must list the supplied
/// channel. We avoid actually shelling into the toolchain here because
/// `rustup run <missing> cargo --version` will install on demand,
/// which we don't want for a probe.
fn rustup_run_available_for(toolchain: &str) -> bool {
    let rustup = crate::core::tools::rustup::Rustup::ambient();
    matches!(
        crate::cli_runtime::drive_sync_tool(
            rustup.has_toolchain(toolchain),
            crate::platform::wait::PROBE.saturating_add(std::time::Duration::from_secs(5)),
        ),
        Ok(Ok(true))
    )
}

/// `soldr gc locations` — read-only enumeration of every cache dir
/// soldr cares about, with sizes (no last-used derivation yet).
pub(crate) fn run_gc_locations_command(json: bool) -> Result<(), SoldrError> {
    let paths = SoldrPaths::new()?;
    let entries = enumerate_cache_locations(&paths);
    let total_size_bytes: u64 = entries.iter().map(|e| e.size_bytes).sum();

    if json {
        let output = GcLocationsOutput {
            schema_version: JSON_SCHEMA_VERSION,
            command: "gc",
            mode: GcOutputMode::Locations,
            total_size_bytes,
            total_size_human: crate::cache_lib::target_registry::human_size(total_size_bytes),
            locations: entries,
        };
        print_json(&output)?;
    } else {
        println!("soldr gc locations:");
        println!(
            "  total tracked size: {}",
            crate::cache_lib::target_registry::human_size(total_size_bytes)
        );
        for entry in &entries {
            println!(
                "  [{:>8}] {}  size={}  files={}  owner={}  purge_safety={}",
                entry.kind,
                entry.path,
                entry.size_human,
                entry.file_count,
                entry.owner,
                entry.purge_safety,
            );
        }
    }
    Ok(())
}

/// Enumerate every directory soldr cares about: cargo home subdirs,
/// rustup home subdirs, soldr's own cache root, and the state.sqlite3
/// file. Missing paths are reported with `exists = false` and zero
/// size so the JSON shape stays predictable.
fn enumerate_cache_locations(paths: &SoldrPaths) -> Vec<GcLocationOutput> {
    let mut entries: Vec<GcLocationOutput> = Vec::new();

    if let Some(cargo_home) = crate::core::resolve_cargo_home() {
        for (kind, suffix, owner, purge_safety) in &[
            (
                GcLocationKind::CargoRegistrySrc,
                "registry/src",
                "cargo",
                "regenerable",
            ),
            (
                GcLocationKind::CargoRegistryCache,
                "registry/cache",
                "cargo",
                "regenerable",
            ),
            (
                GcLocationKind::CargoRegistryIndex,
                "registry/index",
                "cargo",
                "regenerable",
            ),
            (GcLocationKind::CargoGitDb, "git/db", "cargo", "regenerable"),
            (
                GcLocationKind::CargoGitCheckouts,
                "git/checkouts",
                "cargo",
                "regenerable",
            ),
        ] {
            let path = cargo_home.join(suffix);
            entries.push(gc_location_for(*kind, &path, owner, purge_safety));
        }
        // .global-cache is a single file in cargo's stable tree.
        let global_cache = cargo_home.join(".global-cache");
        entries.push(gc_location_for(
            GcLocationKind::CargoGlobalCache,
            &global_cache,
            "cargo",
            "regenerable",
        ));
    }

    if let Some(rustup_home) = crate::core::resolve_rustup_home() {
        entries.push(gc_location_for(
            GcLocationKind::RustupToolchains,
            &rustup_home.join("toolchains"),
            "rustup",
            "user_action",
        ));
        entries.push(gc_location_for(
            GcLocationKind::RustupUpdateHashes,
            &rustup_home.join("update-hashes"),
            "rustup",
            "regenerable",
        ));
    }

    push_soldr_cache_locations(paths, &mut entries);

    entries
}

fn push_soldr_cache_locations(paths: &SoldrPaths, entries: &mut Vec<GcLocationOutput>) {
    use crate::core::SoldrStorageKind;
    let fixed: [(GcLocationKind, std::path::PathBuf, &'static str); 12] = [
        (
            GcLocationKind::SoldrCache,
            paths.cache.clone(),
            "regenerable",
        ),
        (
            GcLocationKind::ZccacheEmbeddedStore,
            paths.storage_dir(SoldrStorageKind::ZccacheDaemonState),
            "regenerable",
        ),
        (
            GcLocationKind::SoldrStateDb,
            paths.root.join("state.sqlite3"),
            "user_action",
        ),
        (
            GcLocationKind::SoldrRustup,
            paths.storage_dir(SoldrStorageKind::RustupHome),
            "regenerable",
        ),
        (
            GcLocationKind::SoldrBin,
            paths.storage_dir(SoldrStorageKind::Bin),
            "regenerable",
        ),
        (
            GcLocationKind::SoldrSdk,
            paths.storage_dir(SoldrStorageKind::SharedToolsSdk),
            "regenerable",
        ),
        (
            GcLocationKind::SoldrToolchainStore,
            paths.storage_dir(SoldrStorageKind::Toolchains),
            "regenerable",
        ),
        (
            GcLocationKind::SoldrDylint,
            paths.storage_dir(SoldrStorageKind::Dylint),
            "regenerable",
        ),
        (
            GcLocationKind::SoldrProxy,
            paths.root.join("proxy"),
            "regenerable",
        ),
        (
            GcLocationKind::SoldrCargoTarget,
            paths.storage_dir(SoldrStorageKind::CargoTarget),
            "regenerable",
        ),
        (
            GcLocationKind::SoldrCargo,
            paths.managed_cargo_home(),
            "regenerable",
        ),
        (
            GcLocationKind::SoldrPep517,
            paths.root.join("pep517"),
            "regenerable",
        ),
    ];
    for (kind, path, purge_safety) in fixed {
        entries.push(gc_location_for(kind, &path, "soldr", purge_safety));
    }
    for images in crate::cache_lib::shim_images_gc::images_dirs(&paths.root) {
        let kind = GcLocationKind::SoldrShimImages;
        entries.push(gc_location_for(
            kind,
            images.as_path(),
            "soldr",
            "regenerable",
        ));
    }
    entries.push(gc_versions_location(&paths.root));
}

fn gc_versions_location(root: &std::path::Path) -> GcLocationOutput {
    let mut exists = false;
    let mut size_bytes = 0u64;
    let mut file_count = 0u64;
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let is_version_dir = name
                .strip_prefix('v')
                .is_some_and(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit));
            if !is_version_dir {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            exists = true;
            let (bytes, files) = fast_directory_size_and_files(&path);
            size_bytes = size_bytes.saturating_add(bytes);
            file_count = file_count.saturating_add(files);
        }
    }
    GcLocationOutput {
        kind: GcLocationKind::SoldrVersions,
        path: format!("{}/v*", root.display()),
        exists,
        size_bytes,
        size_human: crate::cache_lib::target_registry::human_size(size_bytes),
        file_count,
        owner: "soldr",
        purge_safety: "regenerable",
    }
}

fn gc_location_for(
    kind: GcLocationKind,
    path: &std::path::Path,
    owner: &'static str,
    purge_safety: &'static str,
) -> GcLocationOutput {
    let exists = path.exists();
    let (size_bytes, file_count) = if exists {
        fast_directory_size_and_files(path)
    } else {
        (0, 0)
    };
    GcLocationOutput {
        kind,
        path: path.display().to_string(),
        exists,
        size_bytes,
        size_human: crate::cache_lib::target_registry::human_size(size_bytes),
        file_count,
        owner,
        purge_safety,
    }
}

/// `soldr gc sweep` — orchestrate locations + cargo gc + soldr target
/// purge in one go.
pub(crate) fn run_gc_sweep_command(args: GcSweepArgs) -> Result<(), SoldrError> {
    let start = std::time::Instant::now();
    let paths = SoldrPaths::new()?;
    let cargo_gc_enabled = !args.no_cargo_gc;

    // 1. Locations table (always — read-only).
    let locations = enumerate_cache_locations(&paths);

    // 2. Cargo's clean gc with conservative ages (unless disabled).
    let cargo_gc_outcome = if cargo_gc_enabled {
        // Use conservative defaults — let cargo's own ~1mo / ~3mo
        // policy decide. We don't pass any --max-*-age flags so the
        // user can configure cargo independently.
        let cargo_args = GcCargoArgs {
            dry_run: args.dry_run,
            toolchain: None,
            max_src_age: None,
            max_crate_age: None,
            max_index_age: None,
            max_git_co_age: None,
            max_git_db_age: None,
            max_download_age: None,
            max_src_size: None,
            max_crate_size: None,
            max_git_size: None,
            max_download_size: None,
            json: args.json,
        };
        Some(invoke_cargo_native_gc(
            &cargo_args,
            true,
            CARGO_GC_CHILD_TIMEOUT,
        )?)
    } else {
        None
    };

    // 3. soldr's target purge over registered workspaces.
    let soldr_targets = if args.dry_run {
        if !args.json {
            eprintln!("soldr gc sweep: dry-run; skipping soldr target purge");
        }
        None
    } else {
        Some(run_soldr_target_purge_for_sweep(
            &paths, args.all, args.json,
        )?)
    };

    // 4. Aggressive second cargo pass.
    let cargo_gc_aggressive = if args.aggressive && cargo_gc_enabled {
        let cfg = paths
            .load_config()
            .map_err(|error| SoldrError::Other(error.to_string()))?;
        let floor = cfg.auto_gc.min_age_secs;
        let aggressive_args = aggressive_cargo_args(args.json, args.dry_run, floor);
        Some(invoke_cargo_native_gc(
            &aggressive_args,
            true,
            CARGO_GC_CHILD_TIMEOUT,
        )?)
    } else {
        None
    };

    if !args.json {
        eprintln!("soldr gc sweep: done in {} ms", start.elapsed().as_millis());
    }

    if args.json {
        let output = GcSweepOutput {
            schema_version: JSON_SCHEMA_VERSION,
            command: "gc",
            mode: GcOutputMode::Sweep,
            dry_run: args.dry_run,
            cargo_gc: cargo_gc_outcome,
            cargo_gc_aggressive,
            soldr_targets,
            locations,
            elapsed_ms: start.elapsed().as_millis(),
        };
        print_json(&output)?;
    }
    Ok(())
}

fn aggressive_cargo_args(json: bool, dry_run: bool, min_age_secs: u64) -> GcCargoArgs {
    // Helper: clamp `aggressive_days * 86_400` to the configured min
    // age, then serialize it using Cargo's accepted duration grammar.
    let clamp = |days: u64| -> String {
        let secs = crate::cache_lib::auto_gc::clamp_age_to_floor(
            days.saturating_mul(86_400),
            min_age_secs,
        );
        crate::cache_lib::auto_gc::cargo_gc_duration_arg(secs)
    };
    GcCargoArgs {
        dry_run,
        toolchain: None,
        max_src_age: Some(clamp(7)),
        max_crate_age: Some(clamp(14)),
        max_index_age: None,
        max_git_co_age: Some(clamp(7)),
        max_git_db_age: None,
        max_download_age: None,
        max_src_size: None,
        max_crate_size: None,
        max_git_size: None,
        max_download_size: None,
        json,
    }
}

fn run_soldr_target_purge_for_sweep(
    _paths: &SoldrPaths,
    purge_all: bool,
    json: bool,
) -> Result<SoldrTargetsSummary, SoldrError> {
    use crate::cache_lib::gc::{parse_duration, parse_size, GcOptions};
    let paths = SoldrPaths::new()?;
    let dev_roots = resolve_gc_dev_roots(&paths)?;
    let cfg = paths
        .load_config()
        .map_err(|error| SoldrError::Other(error.to_string()))?;
    let older_than_seconds = crate::cache_lib::auto_gc::clamp_age_to_floor(
        parse_duration("10d").map_err(SoldrError::Other)?,
        cfg.auto_gc.min_age_secs,
    );
    let larger_than_bytes = parse_size("256M").map_err(SoldrError::Other)?;

    let options = GcOptions {
        older_than_seconds,
        larger_than_bytes,
        dev_roots,
        dry_run: false,
    };
    // Snapshot-then-release, same as the `soldr gc` front door (#1681).
    let report = super::daemon_gc_scan(&paths, &options)?;
    if report.candidates.is_empty() {
        return Ok(SoldrTargetsSummary::default());
    }
    let purge_summary = run_gc_purge_candidates(&paths, &report.candidates, purge_all, json)?;
    Ok(SoldrTargetsSummary {
        selected_count: purge_summary.selected_count,
        succeeded_count: purge_summary.succeeded_count,
        failed_count: purge_summary.failed_count,
        reclaimed_bytes: purge_summary.reclaimed_bytes,
        reclaimed_human: crate::cache_lib::target_registry::human_size(
            purge_summary.reclaimed_bytes,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_report_shim_images_and_their_size() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join(".soldr"));
        let images = paths.versioned_shims_dir().join("images");
        let image = images.join("0".repeat(64));
        std::fs::create_dir_all(&image).unwrap();
        std::fs::write(image.join("zccache-soldr"), vec![0u8; 5000]).unwrap();

        let mut entries = Vec::new();
        push_soldr_cache_locations(&paths, &mut entries);

        let found = entries
            .iter()
            .find(|entry| entry.kind.as_str() == "soldr_shim_images")
            .expect("shim images are listed");
        assert_eq!(found.path, images.display().to_string());
        assert_eq!((found.size_bytes, found.file_count), (5000, 1));
    }

    #[test]
    fn aggressive_cargo_gc_uses_cargo_accepted_duration_syntax() {
        let args = aggressive_cargo_args(false, true, 0);
        assert_eq!(args.max_src_age.as_deref(), Some("604800 seconds"));
        assert_eq!(args.max_crate_age.as_deref(), Some("1209600 seconds"));
        assert_eq!(args.max_git_co_age.as_deref(), Some("604800 seconds"));

        let rendered = build_cargo_gc_request(&args).rendered_args();
        assert_eq!(
            rendered,
            vec![
                "-Zgc",
                "clean",
                "gc",
                "--max-src-age=604800 seconds",
                "--max-crate-age=1209600 seconds",
                "--max-git-co-age=604800 seconds",
                "--dry-run",
            ]
        );
    }

    #[test]
    fn invoke_cargo_native_gc_preserves_max_src_and_crate_age_in_rendered_args() {
        let mut args = aggressive_cargo_args(false, true, 0);
        args.toolchain = Some("soldr-nonexistent-gc-test-toolchain".to_string());
        let outcome =
            invoke_cargo_native_gc(&args, true, std::time::Duration::from_secs(5)).unwrap();
        assert!(outcome.skipped);
        assert!(
            outcome
                .args
                .iter()
                .any(|arg| arg == "--max-src-age=604800 seconds"),
            "missing --max-src-age in {:?}",
            outcome.args
        );
        assert!(
            outcome
                .args
                .iter()
                .any(|arg| arg == "--max-crate-age=1209600 seconds"),
            "missing --max-crate-age in {:?}",
            outcome.args
        );
        assert!(
            outcome
                .args
                .iter()
                .any(|arg| arg == "--max-git-co-age=604800 seconds"),
            "missing --max-git-co-age in {:?}",
            outcome.args
        );
    }

    /// soldr#4209: a running `cargo build` holds a shared lock on
    /// `.package-cache-mutate`. Admission must immediately report
    /// `CargoHomeBusy` instead of spawning a starving `cargo -Zgc clean gc`.
    #[test]
    fn cargo_home_admission_skips_when_package_cache_mutate_is_held_shared() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("temp cargo home");
        let mutate_lock = dir.path().join(".package-cache-mutate");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&mutate_lock)
            .expect("open mutate lock");
        let shared = kernal_api::platform::fs::lock_shared_owned_for(
            file,
            std::time::Duration::from_secs(1),
        )
        .expect("acquire shared lock");

        assert_eq!(
            probe_cargo_home_admission(dir.path()).err(),
            Some(CargoGcSkipReason::CargoHomeBusy),
            "shared reader on .package-cache-mutate must defer Cargo GC"
        );

        drop(shared);

        let gate = probe_cargo_home_admission(dir.path())
            .expect("admission succeeds once Cargo releases .package-cache-mutate");
        // Verify the probe released `.package-cache-mutate` immediately so
        // Cargo itself can acquire it while the single-flight gate is held.
        let reopen = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&mutate_lock)
            .expect("reopen mutate lock");
        let probe_unlocked = kernal_api::platform::fs::try_lock_exclusive_owned(reopen)
            .expect("probe must not retain .package-cache-mutate");
        drop(probe_unlocked);
        drop(gate);
    }

    /// soldr#4209: single-flight lock per canonical CARGO_HOME prevents
    /// concurrent sweepers from queueing multiple Cargo GC processes.
    #[test]
    fn cargo_home_admission_enforces_single_flight() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("temp cargo home");
        let first = probe_cargo_home_admission(dir.path()).expect("first gate");
        assert_eq!(
            probe_cargo_home_admission(dir.path()).err(),
            Some(CargoGcSkipReason::InFlight)
        );
        drop(first);
        probe_cargo_home_admission(dir.path()).expect("second gate after release");
    }
}

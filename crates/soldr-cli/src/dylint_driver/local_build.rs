//! Tier 2 of the Dylint driver resolution ladder: a cached local build of
//! `dylint_driver` (soldr#2349).
//!
//! Split out of `dylint_driver.rs` by `.github/scripts/loc_ceiling.py`'s
//! hard 1,000-physical-line ceiling — this module is the moved tier-2
//! implementation, not a rewrite; behaviour is unchanged from before the
//! cut. See `dylint_driver.rs`'s module doc for the three-policy overview
//! (binary-or-exit amended by this cached local build, `DYLINT_DRIVER_PATH`
//! caller ownership, and strict-trust refusal) and
//! [`super::ensure_prebuilt_driver`] for how this tier is reached. Unit
//! coverage lives in `dylint_driver_tests.rs`, included as a submodule of
//! the parent `dylint_driver` so its `use super::*;` still resolves these
//! items via the parent's `use local_build::*;` re-export.

use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
};

use crate::core::{SoldrError, SoldrPaths, TargetTriple};
use crate::dylint_toolchain::DylintToolchainPlan;
use crate::fetch::DylintDriverVersion;
use crate::toolchain_dir_name::path_toolchain_binary;

use super::{driver_root, probe_owned_driver, qualified_driver_channel};

// ---------------------------------------------------------------------
// Tier 2: cached local driver build (soldr#2349).
//
// Resolution order implemented by `ensure_prebuilt_driver`:
//   1. catalogue prebuilt asset (unchanged, sha256-verified fetch + `-V`
//      identity probe);
//   2. this section — a cached local build, attempted at most once per
//      (nightly identity, cargo-dylint version, host triple);
//   3. the pre-existing `SOLDR_ALLOW_DYLINT_DRIVER_BUILD` opt-in, unchanged.
// ---------------------------------------------------------------------

/// The exact input set that produced an installed local-build driver.
///
/// Schema-versioned like `dylint_cook.rs`'s `DylintCookMarker`, for the same
/// reason: a future change to the key set (or the install layout) must be
/// able to tell an old marker from a new one instead of misreading it.
/// `schema_version` participates in equality (via `derive(PartialEq)`) so a
/// stale-schema marker on disk never satisfies a fresh key by accident.
///
/// The key set is deliberately everything `require_prebuilt_driver`'s `-V`
/// probe cannot itself observe cheaply: `channel` + `compiler_release` +
/// `compiler_commit` identify the exact nightly (mirroring
/// `DylintToolchainPlan`'s own `PartialEq`), `cargo_dylint_version` guards a
/// cargo-dylint version bump landing while `driver_root`'s per-channel
/// directory name stays the same, and `host_triple` guards a marker
/// surviving a copy (or a shared, non-host-scoped `DYLINT_DRIVER_PATH`)
/// onto a different machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct DylintDriverBuildMarker {
    pub(super) schema_version: u32,
    pub(super) channel: String,
    pub(super) compiler_release: String,
    pub(super) compiler_commit: String,
    pub(super) cargo_dylint_version: String,
    pub(super) host_triple: crate::core::TargetSpec,
}

pub(super) const DRIVER_BUILD_MARKER_SCHEMA_VERSION: u32 = 1;
pub(super) const DRIVER_BUILD_MARKER_NAME: &str = ".soldr-dylint-driver-build-v1.json";
pub(super) const DRIVER_BUILD_LOCK_NAME: &str = ".soldr-dylint-driver-build.lock";
const DRIVER_BUILD_TIMEOUT_ENV_VAR: &str = "SOLDR_DYLINT_DRIVER_BUILD_TIMEOUT_SECS";

/// Opt-out for the local-build fallback (soldr#2349). Owned, default **on**:
/// this env var absent, or set to anything but an explicit off spelling,
/// permits the fallback. An explicit off spelling (`0`/`false`/`no`/`off`,
/// [`crate::core::is_off_value`]) disables it — for a locked-down host that
/// must stay prebuilt-only (no network access to crates.io, or a policy
/// against on-host compilation of `rustc_private` code), which then falls
/// straight through to tier 3's existing refusal/opt-in.
///
/// This is a *default-on* switch, so it is read via `is_off_value` rather
/// than [`crate::core::flag`]: `flag`'s allowlist defaults an unrecognised
/// value to *off*, which would invert this switch's intended default (the
/// same distinction `env_flag`'s module docs draw between an owned
/// default-off switch and an owned default-on one).
pub(super) const DYLINT_DRIVER_FALLBACK_ENV_VAR: &str = "SOLDR_DYLINT_DRIVER_FALLBACK";

pub(super) fn local_driver_build_fallback_enabled() -> bool {
    match crate::core::EnvKey::SoldrDylintDriverFallback.var() {
        Ok(value) => !crate::core::is_off_value(&value),
        Err(_) => true,
    }
}

/// Whether `SOLDR_TRUST_MODE=strict` permits the local-build fallback, and
/// why it does not.
///
/// **Decision: strict refuses it.** `crates/soldr-fetch/src/fetch/trust.rs`
/// defines strict as "every installed artifact matches a pinned sha256" — a
/// promise about the *output bytes*, not the inputs that produced them. A
/// catalogue driver satisfies that today: its sha256 is computed over the
/// exact bytes soldr-toolchain published, and a pin (or the catalogue's own
/// manifest verification) can hold that hash accountable indefinitely.
///
/// A locally built driver cannot make the same promise, even though its
/// *top-level* input is pinned exactly as tightly as the catalogue's:
/// `dylint_driver = "={version}"` in [`driver_build_cargo_toml`] is the same
/// exact-match spec upstream cargo-dylint's own `driver_builder` uses. What
/// is unpinned is everything downstream of that one line — the transitive
/// dependency graph resolves at build time with no lockfile soldr records or
/// verifies, and the resulting binary's bytes vary with the host toolchain
/// build, timestamps, and embedded rpath. There is no stable hash to pin, so
/// calling it "verified" would silently redefine what strict means for this
/// one code path — from "matches a recorded hash" to "resolved from a pinned
/// top-level version". A caller who set `SOLDR_TRUST_MODE=strict`
/// specifically to require hash-verified artifacts should get exactly that
/// guarantee everywhere it applies, or a loud, named refusal on the one path
/// that cannot provide it — not a quietly weaker guarantee wearing the same
/// label.
///
/// Strict users are not stuck: `DYLINT_DRIVER_PATH` (this file's other
/// standing policy — "belongs to the caller when the caller sets it") still
/// accepts a driver placed there by whatever verified-supply-chain process
/// the strict policy trusts, and the catalogue tier is completely unaffected
/// by this decision.
pub(super) fn refuse_local_build_under_strict_trust() -> Result<(), SoldrError> {
    if crate::fetch::TrustMode::from_env() == crate::fetch::TrustMode::Strict {
        return Err(SoldrError::Other(format!(
            "local Dylint driver build fallback refused under {trust_var}=strict: a local \
             build's output cannot be sha256-pinned the way a catalogue asset can (see the doc \
             comment on `refuse_local_build_under_strict_trust` in dylint_driver.rs for the \
             full rationale). Point DYLINT_DRIVER_PATH at a driver from a verified supply \
             chain, or drop {trust_var}=strict for this run.",
            trust_var = crate::fetch::TRUST_MODE_ENV_VAR,
        )));
    }
    Ok(())
}

/// Components the temporary driver-build package needs for the pinned
/// nightly. Mirrors upstream cargo-dylint's own recipe (trailofbits/dylint
/// v6.0.3, `dylint/src/driver_builder.rs`): that crate's own temporary
/// package carries a `rust-toolchain` file declaring these same two
/// components and lets rustup's proxy auto-install them lazily. Soldr
/// instead invokes the resolved toolchain's `cargo` binary directly
/// (bypassing the rustup proxy, see [`driver_build_command`]),
/// so that auto-install never fires; ensuring the components explicitly
/// first is the direct replacement for it.
pub(super) const DRIVER_BUILD_COMPONENTS: &[&str] = &["rustc-dev", "llvm-tools-preview"];

/// Package (and `[[bin]]`) name for the temporary crate soldr builds
/// `dylint_driver` inside, chosen so the compiled output has a predictable
/// path regardless of hyphen/underscore mangling.
pub(super) const DRIVER_BUILD_PACKAGE_NAME: &str = "soldr-dylint-driver-build";

/// The temporary package's `Cargo.toml`. Structurally mirrors upstream
/// cargo-dylint's own `driver_builder::cargo_toml` template — same
/// dependency shape, same exact-version pin on `dylint_driver` — because the
/// binary this produces is upstream's own published driver crate, not a
/// soldr reimplementation of it.
pub(super) fn driver_build_cargo_toml(cargo_dylint_version: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2018\"\npublish = false\n\n\
         [[bin]]\nname = \"{name}\"\npath = \"src/main.rs\"\n\n\
         [dependencies]\nanyhow = \"1.0\"\nenv_logger = \"0.11\"\ndylint_driver = \"={version}\"\n",
        name = DRIVER_BUILD_PACKAGE_NAME,
        version = cargo_dylint_version,
    )
}

/// Verbatim (structurally) match of upstream cargo-dylint's own driver
/// `main.rs` (trailofbits/dylint v6.0.3, `dylint/src/driver_builder.rs`):
/// the published `dylint_driver` crate's entry point is
/// `dylint_driver::dylint_driver(&args)`, so the binary this builds is
/// upstream's own driver, not a soldr reimplementation of it.
pub(super) const DRIVER_BUILD_MAIN_RS: &str = r#"#![feature(rustc_private)]

use anyhow::Result;
use std::env;

pub fn main() -> Result<()> {
    env_logger::init();
    let args: Vec<_> = env::args_os().collect();
    dylint_driver::dylint_driver(&args)
}
"#;

/// Where the tier-2 local `dylint_driver` build materializes its crate and
/// `target/` directory (`soldr#5466`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DriverBuildWorkspaceKind {
    /// Canonical shared work root (`/opt/forge-work/...`) when present and
    /// writable, so dynamic runner slots share identical paths for `zccache`.
    CanonicalForgeWork,
    /// Deterministic directory under `SoldrPaths::root`, avoiding randomized
    /// `/tmp/.tmpXXXXXX` paths that bust `zccache` on every run.
    SoldrManaged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DriverBuildWorkspace {
    pub(super) kind: DriverBuildWorkspaceKind,
    pub(super) root: PathBuf,
}

const CANONICAL_FORGE_WORK_ROOT: &str = "/opt/forge-work";
const SHARED_DRIVER_CACHE_METADATA_NAME: &str = "metadata.json";
const SHARED_DRIVER_CACHE_PAYLOAD_NAME: &str = "dylint-driver-payload";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct SharedDriverCacheMetadata {
    pub(super) marker: DylintDriverBuildMarker,
    pub(super) sha256: String,
}

/// Outcome of probing the content-addressed shared local driver cache
/// (`soldr#5466`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SharedDriverCacheOutcome {
    /// Cached driver binary matched both marker inputs and SHA-256 digest.
    Hit { binary: PathBuf, sha256: String },
    /// No matching cached entry exists for this input key.
    Miss,
    /// Cached payload bytes did not match the recorded SHA-256 digest.
    Corrupt { expected: String, actual: String },
}

fn validate_path_segment(label: &str, value: &str) -> Result<(), SoldrError> {
    if value.is_empty() || value.contains(['/', '\\']) || value.contains("..") {
        return Err(SoldrError::Other(format!(
            "invalid {label} path segment: {value:?}"
        )));
    }
    Ok(())
}

/// Resolve the deterministic build workspace for tier-2 local `dylint_driver`
/// builds (`soldr#5466`). Prefers `canonical_work_root` (e.g. `/opt/forge-work`)
/// when it is an existing writable directory; otherwise uses a deterministic
/// path under `paths.root/dylint/driver-build/`.
pub(super) fn resolve_driver_build_workspace(
    paths: &SoldrPaths,
    canonical_work_root: Option<&Path>,
    qualified_channel: &str,
    cargo_dylint_version: &str,
) -> Result<DriverBuildWorkspace, SoldrError> {
    validate_path_segment("Dylint channel", qualified_channel)?;
    validate_path_segment("Dylint driver version", cargo_dylint_version)?;
    let segment = format!("v{cargo_dylint_version}-{qualified_channel}");
    if let Some(root) = canonical_work_root.filter(|root| directory_is_writable(root)) {
        return Ok(DriverBuildWorkspace {
            kind: DriverBuildWorkspaceKind::CanonicalForgeWork,
            root: root.join("soldr-dylint-driver-build").join(segment),
        });
    }
    Ok(DriverBuildWorkspace {
        kind: DriverBuildWorkspaceKind::SoldrManaged,
        root: paths.root.join("dylint").join("driver-build").join(segment),
    })
}

fn canonical_forge_work_root() -> Option<PathBuf> {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return None;
    }
    let candidate = PathBuf::from(CANONICAL_FORGE_WORK_ROOT);
    directory_is_writable(&candidate).then_some(candidate)
}

static DRIVER_TEMP_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const SHARED_DRIVER_CACHE_LOCK_NAME: &str = ".publish.lock";

fn next_temp_suffix() -> String {
    let nonce = DRIVER_TEMP_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{nonce}", std::process::id())
}

struct SharedCacheLockGuard(std::fs::File);

impl Drop for SharedCacheLockGuard {
    fn drop(&mut self) {
        let _ = kernal_api::fs_unlock(&self.0);
    }
}

fn acquire_shared_driver_cache_lock(
    cache_dir: &Path,
    exclusive: bool,
) -> std::io::Result<SharedCacheLockGuard> {
    std::fs::create_dir_all(cache_dir)?;
    let lock_path = cache_dir.join(SHARED_DRIVER_CACHE_LOCK_NAME);
    for _ in 0..32 {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        let opened_id = file
            .metadata()
            .ok()
            .and_then(|meta| soldr_platform::fs::identity::hardlink_identity(&meta));
        if exclusive {
            crate::platform::wait::lock_exclusive_announced(
                &file,
                crate::platform::wait::LONG_LOCK,
                &format!("shared Dylint driver cache {}", cache_dir.display()),
            )?;
        } else {
            crate::platform::wait::lock_shared_for(&file, crate::platform::wait::LONG_LOCK)?;
        }
        let matches = match (
            opened_id,
            std::fs::metadata(&lock_path)
                .ok()
                .and_then(|meta| soldr_platform::fs::identity::hardlink_identity(&meta)),
        ) {
            (Some(a), Some(b)) => a.dev == b.dev && a.index == b.index,
            (Some(_), None) => false,
            (None, _) => true,
        };
        if matches {
            return Ok(SharedCacheLockGuard(file));
        }
        let _ = kernal_api::fs_unlock(&file);
    }
    Err(std::io::Error::other(format!(
        "shared driver cache lock {} changed inode repeatedly",
        lock_path.display()
    )))
}

fn directory_is_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".soldr-write-probe-{}", next_temp_suffix()));
    match OpenOptions::new().create_new(true).write(true).open(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Deterministic SHA-256 cache key for a local driver build's full input identity.
pub(super) fn driver_cache_key(marker: &DylintDriverBuildMarker) -> String {
    let mut hasher = kernal_api::hash::Sha256Hasher::new();
    hasher.update(b"soldr-dylint-driver-cache-v1\0");
    hasher.update(marker.schema_version.to_le_bytes());
    for field in [
        marker.channel.as_str(),
        marker.compiler_release.as_str(),
        marker.compiler_commit.as_str(),
        marker.cargo_dylint_version.as_str(),
        marker.host_triple.as_str(),
    ] {
        hasher.update(field.as_bytes());
        hasher.update([0]);
    }
    hasher.finalize().to_hex()
}

pub(super) fn shared_driver_cache_dir(
    paths: &SoldrPaths,
    node_cache_root: Option<&Path>,
    cache_key: &str,
) -> PathBuf {
    let base = node_cache_root.unwrap_or(paths.cache.as_path());
    base.join("dylint-drivers").join(cache_key)
}

/// Probe `cache_dir` for a previously built driver matching `expected_marker`
/// and verify its SHA-256 digest fail-closed under a shared cache lock
/// (`ADV5-08`).
pub(super) fn probe_shared_driver_cache(
    cache_dir: &Path,
    expected_marker: &DylintDriverBuildMarker,
) -> SharedDriverCacheOutcome {
    if !cache_dir.is_dir() {
        return SharedDriverCacheOutcome::Miss;
    }
    let _shared_lock = acquire_shared_driver_cache_lock(cache_dir, false).ok();
    let metadata_path = cache_dir.join(SHARED_DRIVER_CACHE_METADATA_NAME);
    let payload_path = cache_dir.join(SHARED_DRIVER_CACHE_PAYLOAD_NAME);
    let Ok(meta_bytes) = std::fs::read(&metadata_path) else {
        return SharedDriverCacheOutcome::Miss;
    };
    let Ok(metadata) = serde_json::from_slice::<SharedDriverCacheMetadata>(&meta_bytes) else {
        return SharedDriverCacheOutcome::Miss;
    };
    if metadata.marker != *expected_marker {
        return SharedDriverCacheOutcome::Miss;
    }
    let Ok(payload_bytes) = std::fs::read(&payload_path) else {
        return SharedDriverCacheOutcome::Miss;
    };
    let actual = crate::fetch::sha256_of(&payload_bytes);
    if actual != metadata.sha256 {
        return SharedDriverCacheOutcome::Corrupt {
            expected: metadata.sha256,
            actual,
        };
    }
    SharedDriverCacheOutcome::Hit {
        binary: payload_path,
        sha256: actual,
    }
}

/// Atomically publish a verified local driver binary and its SHA-256 metadata
/// into `cache_dir` under an exclusive advisory lock with unique per-thread
/// temp files (`ADV5-08`) so concurrent daemons never tear `payload` vs
/// `metadata.json`.
pub(super) fn publish_shared_driver_cache(
    cache_dir: &Path,
    marker: &DylintDriverBuildMarker,
    built_binary: &Path,
) -> Result<String, SoldrError> {
    let _exclusive_lock = acquire_shared_driver_cache_lock(cache_dir, true)?;
    let bytes = std::fs::read(built_binary)?;
    let sha256 = crate::fetch::sha256_of(&bytes);
    let payload_path = cache_dir.join(SHARED_DRIVER_CACHE_PAYLOAD_NAME);
    install_driver_file_atomically(cache_dir, &payload_path, |tmp| std::fs::write(tmp, &bytes))?;
    let metadata = SharedDriverCacheMetadata {
        marker: marker.clone(),
        sha256: sha256.clone(),
    };
    let meta_bytes =
        serde_json::to_vec(&metadata).map_err(|error| SoldrError::InvalidConfiguration {
            message: format!("shared driver cache metadata encoding failed: {error}"),
        })?;
    let metadata_path = cache_dir.join(SHARED_DRIVER_CACHE_METADATA_NAME);
    let tmp_meta = cache_dir.join(format!(
        ".{SHARED_DRIVER_CACHE_METADATA_NAME}.tmp-{}",
        next_temp_suffix()
    ));
    std::fs::write(&tmp_meta, meta_bytes)?;
    if let Err(error) = replace_installed_file(&tmp_meta, &metadata_path, |from, to| {
        std::fs::rename(from, to)
    }) {
        let _ = std::fs::remove_file(&tmp_meta);
        return Err(SoldrError::Io(error));
    }
    Ok(sha256)
}

fn write_if_changed(path: &Path, content: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    std::fs::write(path, content)
}

/// Compile the pinned `dylint_driver` crate from source in a deterministic
/// workspace (soldr#5466), mirroring upstream cargo-dylint's own build recipe
/// (see [`DRIVER_BUILD_COMPONENTS`] and [`DRIVER_BUILD_MAIN_RS`]), then install
/// the result into `driver_dir` and return the installed path.
fn build_and_install_driver_from_source(
    plan: &DylintToolchainPlan,
    paths: &SoldrPaths,
    driver_dir: &Path,
    qualified_channel: &str,
    cargo_dylint_version: &str,
) -> Result<PathBuf, SoldrError> {
    let home = std::path::absolute(crate::dylint_rustup_home::dylint_rustup_home()?)?;
    crate::toolchain_funnel::with_home_lock_at(
        &home,
        &format!("add Dylint driver build components for {}", plan.channel),
        |guard| {
            for component in DRIVER_BUILD_COMPONENTS {
                let code = crate::toolchain_lower::rustup_component_add_for_dylint(
                    guard,
                    &plan.channel,
                    component,
                )?;
                if code != 0 {
                    return Err(SoldrError::Other(format!(
                        "local Dylint driver build: `rustup component add --toolchain {} {component}` \
                         exited with {code}",
                        plan.channel,
                    )));
                }
            }
            Ok(())
        },
    )?;

    let workspace = resolve_driver_build_workspace(
        paths,
        canonical_forge_work_root().as_deref(),
        qualified_channel,
        cargo_dylint_version,
    )?;
    let package = workspace.root.as_path();
    let src = package.join("src");
    std::fs::create_dir_all(&src)?;
    write_if_changed(
        &package.join("Cargo.toml"),
        &driver_build_cargo_toml(cargo_dylint_version),
    )?;
    write_if_changed(&src.join("main.rs"), DRIVER_BUILD_MAIN_RS)?;

    let spec = driver_build_spec(&home, plan, qualified_channel)?;
    let context = format!("dylint driver build for {}", plan.channel);
    let watchdog_cfg = crate::core::InstallerWatchdogConfig::from_env(DRIVER_BUILD_TIMEOUT_ENV_VAR);
    let bound = watchdog_cfg
        .safety_timeout
        .saturating_add(std::time::Duration::from_secs(30));
    let stream_cfg = crate::core::tools::async_transport::StreamWatchdogConfig::forward(
        &context,
        "dylint-driver-build",
        watchdog_cfg,
    );
    let wrapper_action = match &spec.lint_wrapper {
        Some(wrapper) => crate::core::WrapperEnvAction::SetOwned {
            wrapper: wrapper.as_os_str(),
            origin: crate::core::WrapperOrigin::SoldrManaged,
        },
        None => crate::core::WrapperEnvAction::RemoveOwned,
    };
    let client =
        crate::core::tools::cargo::Cargo::with_options(crate::core::tools::cargo::CargoOptions {
            executable: crate::core::tools::cargo::CargoExecutable::Path(&spec.cargo),
            env_kind: crate::core::tools::cargo::CargoEnvKind::ChildCargo {
                wrapper: wrapper_action,
                scrub_cache_lifecycle: true,
            },
            working_dir: Some(package),
            env_overlay: Some(&spec.env_overlay),
            ..crate::core::tools::cargo::CargoOptions::default()
        });
    crate::exit_guard::mark_spoke();
    let status = crate::cli_runtime::drive_sync_tool(
        client.build_watched(
            crate::core::tools::cargo::BuildRequest::default(),
            &stream_cfg,
        ),
        bound,
    )
    .map_err(|err| crate::cli_runtime::wait_err(&context, err))?
    .map_err(|err| crate::cli_runtime::cargo_err(&context, err))?
    .status;
    if !status.success() {
        return Err(SoldrError::Other(format!(
            "local Dylint driver build failed for {} ({status})",
            plan.channel
        )));
    }

    let built = package.join("target").join("debug").join(format!(
        "{DRIVER_BUILD_PACKAGE_NAME}{}",
        std::env::consts::EXE_SUFFIX
    ));
    if !built.is_file() {
        return Err(SoldrError::Other(format!(
            "local Dylint driver build exited 0 but no binary at {}",
            built.display()
        )));
    }
    install_local_driver(&built, driver_dir, qualified_channel)
}

pub(super) struct DriverBuildSpec {
    pub(super) cargo: PathBuf,
    pub(super) lint_wrapper: Option<PathBuf>,
    pub(super) env_overlay: crate::core::tools::ToolEnvOverlay,
}

fn driver_build_spec(
    home: &Path,
    plan: &DylintToolchainPlan,
    qualified_channel: &str,
) -> Result<DriverBuildSpec, SoldrError> {
    // The ordinary resolver honors SOLDR_REAL_* even for explicit channels.
    // Select both binaries and the rpath from the provisioned nightly instead;
    // clearing the child's overrides alone would be too late (#5068).
    if qualified_channel.contains(['/', '\\']) {
        return Err(SoldrError::Other(format!(
            "invalid Dylint channel: {qualified_channel}"
        )));
    }
    let toolchains = home.join("toolchains");
    let mut toolchain_root = toolchains.join(qualified_channel);
    // A stamped lower may have been linked under the bare channel name.
    let bare = toolchains.join(&plan.channel);
    if !toolchain_root.is_dir()
        && bare
            .join(crate::core::scope::LOWER_TOOLCHAIN_STAMP)
            .is_file()
    {
        toolchain_root = bare;
    }
    let cargo = path_toolchain_binary(&toolchain_root, "cargo")?;
    let rustc = path_toolchain_binary(&toolchain_root, "rustc")?;

    // Clear ambient wrappers. In a managed lint invocation this sanctioned
    // source build uses Soldr's own wrapper and permits driver compilation
    // only in this Cargo child's environment (soldr#2432/#2484/#4218).
    let lint_wrapper = if crate::core::flag(crate::core::lint_priority::ENV) {
        Some(crate::binaries::rustc_wrapper_shim_binary(
            &SoldrPaths::new()?,
        )?)
    } else {
        None
    };
    let mut env_overlay = crate::binaries::resolved_toolchain_home_env(&cargo, None);
    crate::binaries::apply_managed_cargo_home_to_env(&mut env_overlay);
    if lint_wrapper.is_some() {
        env_overlay.set_key(crate::core::EnvKey::SoldrAllowDylintDriverBuild, "1");
    }
    env_overlay
        .set_key(crate::core::EnvKey::RustupHome, home)
        .remove_key(crate::core::EnvKey::SoldrRealCargo)
        .remove_key(crate::core::EnvKey::SoldrRealRustc);
    pin_driver_build_toolchain(&mut env_overlay, qualified_channel, &rustc);
    // Unix only: bake the *local* toolchain's lib directory into the
    // driver's rpath, mirroring upstream's own `-C link-args=-Wl,-rpath,...`
    // RUSTFLAGS. Unlike the catalogue-fetched driver — built on a CI machine
    // whose rustup layout the install host does not share (soldr#2634) —
    // this binary is built and run on the same host, so the rpath is
    // correct by construction. `install_local_driver` additionally wraps it
    // in the same loader-env script the catalogue path uses, so a
    // `RUSTUP_HOME` relocated between build and run is still covered.
    // Skipped on Windows: DLL resolution there is PATH-based rather than
    // rpath-based, and MSVC's linker does not accept GNU `-Wl,` syntax.
    let rpath = toolchain_root.join("lib");
    let rpath = (crate::platform::host::facts::os()
        != crate::platform::host::facts::HostOs::Windows)
        .then_some(rpath.as_path());
    crate::dylint_toolchain::apply_driver_build_rustflags_env(&mut env_overlay, rpath);
    Ok(DriverBuildSpec {
        cargo,
        lint_wrapper,
        env_overlay,
    })
}

#[cfg(test)]
#[path = "local_build_tests.rs"]
mod tests;

/// Pin the driver build to the host-qualified nightly (soldr#4002,
/// gh-runner#488). The resolved `cargo` is the nightly's own binary, but it
/// runs `rustc` through rustup's proxy, and an ambient `RUSTUP_TOOLCHAIN`
/// (setup-soldr exports the project's stable pin) would hand `dylint_driver`'s
/// `#![feature]` crates to stable and fail with E0554. Moreover,
/// `dylint_driver`'s `build.rs` inspects `RUSTUP_TOOLCHAIN` and requires the
/// host-qualified `<nightly>-<host_triple>` form (a bare `nightly-YYYY-MM-DD`
/// fails its build script). Naming the host-qualified nightly and its `rustc`
/// explicitly ensures both the proxy and `dylint_driver`'s `build.rs` see the
/// exact nightly toolchain.
pub(super) fn pin_driver_build_toolchain<C: crate::core::CommandEnvExt>(
    command: &mut C,
    qualified_channel: &str,
    rustc: &Path,
) {
    command
        .env_key(crate::core::EnvKey::RustupToolchain, qualified_channel)
        .env_key(crate::core::EnvKey::Rustc, rustc);
}

/// Install a freshly built driver into `driver_dir`, using the exact same
/// extensionless-name convention and Unix loader-env wrapper the catalogue
/// path installs under (`toolchain_packaged::install_extensionless_driver`,
/// soldr#2634) — replicated here rather than called because that function is
/// private to the soldr-fetch crate. Keeping the on-disk shape identical
/// means whatever already knows how to exec a catalogue-fetched driver execs
/// a locally built one exactly the same way.
fn install_local_driver(
    built_binary: &Path,
    driver_dir: &Path,
    qualified_channel: &str,
) -> Result<PathBuf, SoldrError> {
    std::fs::create_dir_all(driver_dir)?;
    let destination = driver_dir.join("dylint-driver");
    let payload_destination =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            destination.clone()
        } else {
            driver_dir.join("dylint-driver-real")
        };
    install_driver_file_atomically(driver_dir, &payload_destination, |tmp| {
        std::fs::copy(built_binary, tmp).map(|_| ())
    })?;
    if payload_destination != destination {
        let script = local_driver_loader_wrapper_script(qualified_channel);
        install_driver_file_atomically(driver_dir, &destination, |tmp| {
            std::fs::write(tmp, &script)
        })?;
    }
    Ok(destination)
}

/// Write one staged driver file through a part-file + rename so a concurrent
/// reader never observes a torn executable — or a missing one (soldr#3538):
/// the rename goes over the destination (atomic replace on POSIX), and the
/// destination is deleted only inside the Windows-style fallback. Mirrors
/// `toolchain_packaged::install_driver_file_atomically`.
fn install_driver_file_atomically(
    driver_dir: &Path,
    destination: &Path,
    materialize: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<(), SoldrError> {
    let file_name = destination
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("dylint-driver");
    let temporary = driver_dir.join(format!(".{file_name}.part-{}", next_temp_suffix()));
    if let Err(error) = materialize(&temporary) {
        let _ = std::fs::remove_file(&temporary);
        return Err(SoldrError::Io(error));
    }
    if let Err(error) = crate::platform::fs::permissions::make_executable(&temporary) {
        let _ = std::fs::remove_file(&temporary);
        return Err(SoldrError::Io(error));
    }
    replace_installed_file(&temporary, destination, |from, to| {
        std::fs::rename(from, to)
    })
    .map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        SoldrError::Io(error)
    })
}

/// Move `temporary` onto `destination` without ever leaving the destination
/// absent on the happy path: plain `rename` first (atomic replace on POSIX),
/// remove-then-rename only when the rename failed while a destination still
/// exists (Windows refuses to replace). Same seam-and-contract as
/// `toolchain_packaged::replace_installed_file` (soldr#3538); `rename` is
/// injected so tests can assert the ordering.
pub(super) fn replace_installed_file(
    temporary: &Path,
    destination: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Err(error) = rename(temporary, destination) {
        if destination.exists() {
            std::fs::remove_file(destination)?;
            rename(temporary, destination)?;
        } else {
            return Err(error);
        }
    }
    Ok(())
}

/// The Unix `dylint-driver` slot for a locally built driver: export the
/// toolchain's shared-library directory for the loader, then exec the real
/// binary. Byte-for-byte the same script `toolchain_packaged::
/// driver_loader_wrapper_script` writes for the catalogue path (soldr#2634)
/// — duplicated rather than shared because that function is private to the
/// soldr-fetch crate.
pub(super) fn local_driver_loader_wrapper_script(qualified_channel: &str) -> String {
    format!(
        r#"#!/bin/sh
# soldr: loader-env wrapper for a locally built Dylint driver (soldr#2349,
# mirroring soldr#2634's catalogue wrapper).
dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
lib="${{RUSTUP_HOME:-$HOME/.rustup}}/toolchains/{qualified_channel}/lib"
if [ -d "$lib" ]; then
  if [ "$(uname)" = "Darwin" ]; then
    DYLD_FALLBACK_LIBRARY_PATH="$lib${{DYLD_FALLBACK_LIBRARY_PATH:+:$DYLD_FALLBACK_LIBRARY_PATH}}"
    export DYLD_FALLBACK_LIBRARY_PATH
  else
    # Nix keeps runtime closure libraries (such as libz) in a separate
    # variable; retain it after rustc's libs, ahead of the caller's entries.
    if [ -n "${{NIX_LD_LIBRARY_PATH:-}}" ]; then
      LD_LIBRARY_PATH="$lib:$NIX_LD_LIBRARY_PATH${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}"
    else
      LD_LIBRARY_PATH="$lib${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}"
    fi
    export LD_LIBRARY_PATH
  fi
fi
exec "$dir/dylint-driver-real" "$@"
"#
    )
}

/// Refuse, in milliseconds instead of after minutes of compiling, a source
/// build that cannot succeed: Dylint 6.2.x and older check out rust-clippy at
/// `master` in `dylint_driver`'s build script, and rust-clippy's default
/// branch is now `main`, so the build dies with "`revparse_ext` failed for
/// `master`" for every nightly since 2025-05-14 (gh-runner remote gate on
/// dell-jw22zc3, 2026-12-19). Upgrading soldr is the only fix.
pub(super) fn refuse_unbuildable_driver_source(
    plan: &DylintToolchainPlan,
    version: DylintDriverVersion,
) -> Result<(), SoldrError> {
    if version.source_buildable_for(&plan.channel) {
        return Ok(());
    }
    Err(SoldrError::Other(format!(
        "refused: dylint_driver v{version} cannot be built from source for {channel}. Its build \
         script checks out rust-clippy at `master`, which no longer exists (rust-clippy's \
         default branch is `main`; Dylint v{first} and later use it). Upgrade soldr to one \
         that pins cargo-dylint v{first} or later, or point DYLINT_DRIVER_PATH at a directory \
         holding a v{version} driver for {channel}.",
        channel = plan.channel,
        first = DylintDriverVersion::FIRST_SOURCE_BUILDABLE,
    )))
}

/// The marker this exact `(plan, cargo_dylint_version, host)` combination
/// must match for a cached build to be reused.
pub(super) fn local_driver_build_marker(
    plan: &DylintToolchainPlan,
    cargo_dylint_version: &str,
    host_triple: &str,
) -> DylintDriverBuildMarker {
    DylintDriverBuildMarker {
        schema_version: DRIVER_BUILD_MARKER_SCHEMA_VERSION,
        channel: plan.channel.clone(),
        compiler_release: plan.compiler_release.clone(),
        compiler_commit: plan.compiler_commit.clone(),
        cargo_dylint_version: cargo_dylint_version.to_string(),
        host_triple: crate::core::TargetSpec::from_stored(host_triple),
    }
}

pub(super) fn read_driver_build_marker(path: &Path) -> Option<DylintDriverBuildMarker> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(super) fn write_driver_build_marker(
    path: &Path,
    marker: &DylintDriverBuildMarker,
) -> Result<(), SoldrError> {
    let bytes = serde_json::to_vec(marker).map_err(|error| {
        SoldrError::Other(format!("driver build marker encoding failed: {error}"))
    })?;
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temporary, bytes)?;
    replace_installed_file(&temporary, path, |from, to| std::fs::rename(from, to))?;
    Ok(())
}

/// Advisory lock guarding a build of the driver at `driver_dir`, mirroring
/// `dylint_cook.rs`'s `lock_target` (held for
/// the caller's guard lifetime). Two soldr processes racing to build the
/// same (nightly, cargo-dylint version, host) driver serialize here instead
/// of both compiling at once.
pub(super) fn lock_driver_build(driver_dir: &Path) -> Result<File, SoldrError> {
    let path = driver_dir.join(DRIVER_BUILD_LOCK_NAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)?;
    crate::platform::wait::lock_exclusive_announced(
        &file,
        crate::platform::wait::LONG_LOCK,
        "the local dylint-driver build",
    )
    .map_err(|error| SoldrError::Other(format!("failed to lock {}: {error}", path.display())))?;
    Ok(file)
}

/// Skip condition for the local-build fallback: the on-disk marker must
/// match this exact `(plan, cargo_dylint_version, host)` key, *and* the
/// binary it names must still exist and answer the same `-V` identity probe
/// [`super::require_prebuilt_driver`] uses for the catalogue path. A matching
/// marker next to a missing or now-broken binary is not a skip condition —
/// it triggers a rebuild.
pub(super) fn driver_build_satisfied(
    driver_dir: &Path,
    marker: &DylintDriverBuildMarker,
    plan: &DylintToolchainPlan,
    paths: &SoldrPaths,
) -> bool {
    read_driver_build_marker(&driver_dir.join(DRIVER_BUILD_MARKER_NAME)).as_ref() == Some(marker)
        && probe_owned_driver(plan, paths).is_ok()
}

/// Attempt tier 2 (soldr#2349): a cached local build of the driver.
///
/// Returns `Ok(())` only when a probe-verified driver is installed at the
/// path [`super::require_prebuilt_driver`] expects — whether by a marker-satisfied
/// skip, or by this call actually building and installing it. Every reason
/// the fallback did not happen (declined by env var, refused under strict
/// trust, or a genuine build failure) comes back as `Err` with the reason in
/// the message; the caller logs it and falls through to tier 3.
pub(super) fn ensure_local_driver_build(
    plan: &DylintToolchainPlan,
    paths: &SoldrPaths,
    version: DylintDriverVersion,
) -> Result<(), SoldrError> {
    if !local_driver_build_fallback_enabled() {
        return Err(SoldrError::Other(format!(
            "declined: {DYLINT_DRIVER_FALLBACK_ENV_VAR} is off"
        )));
    }
    refuse_local_build_under_strict_trust()?;
    refuse_unbuildable_driver_source(plan, version)?;

    let cargo_dylint_version = version.to_string();
    let cargo_dylint_version = cargo_dylint_version.as_str();
    let qualified_channel = qualified_driver_channel(plan)?;
    let driver_dir = driver_root(paths, version).toolchain_dir(&qualified_channel);
    let host_triple = TargetTriple::host()?.triple();
    let marker = local_driver_build_marker(plan, cargo_dylint_version, &host_triple);

    if driver_build_satisfied(&driver_dir, &marker, plan, paths) {
        return Ok(());
    }

    std::fs::create_dir_all(&driver_dir)?;
    let _lock = lock_driver_build(&driver_dir)?;

    // A racing process may have finished the build (and written the marker)
    // while this one waited for the lock — re-check before building again.
    if driver_build_satisfied(&driver_dir, &marker, plan, paths) {
        return Ok(());
    }

    let cache_key = driver_cache_key(&marker);
    let node_cache_root = crate::cache_lib::forge_node_zccache_dir();
    let shared_cache_dir = shared_driver_cache_dir(paths, node_cache_root.as_deref(), &cache_key);
    match probe_shared_driver_cache(&shared_cache_dir, &marker) {
        SharedDriverCacheOutcome::Hit { binary, sha256 } => {
            if install_local_driver(&binary, &driver_dir, &qualified_channel).is_ok()
                && probe_owned_driver(plan, paths).is_ok()
            {
                write_driver_build_marker(&driver_dir.join(DRIVER_BUILD_MARKER_NAME), &marker)?;
                eprintln!(
                    "soldr: reused cached local dylint-driver v{cargo_dylint_version} \
                     {qualified_channel} sha256={sha256}"
                );
                return Ok(());
            }
        }
        SharedDriverCacheOutcome::Corrupt { expected, actual } => {
            eprintln!(
                "soldr: warning: shared dylint-driver cache corrupt at {} \
                 (expected sha256={expected}, actual={actual}); rebuilding locally",
                shared_cache_dir.display()
            );
        }
        SharedDriverCacheOutcome::Miss => {}
    }

    eprintln!(
        "soldr: no catalogued Dylint driver for {qualified_channel}; building dylint_driver \
         v{cargo_dylint_version} locally for {} (installs rustc-dev; happens at most once per \
         nightly + cargo-dylint version + host)",
        plan.channel
    );

    build_and_install_driver_from_source(
        plan,
        paths,
        &driver_dir,
        &qualified_channel,
        cargo_dylint_version,
    )?;

    // Verify with the exact same identity probe the catalogue path uses — a
    // build that exits 0 but produces a driver cargo-dylint would refuse
    // must not be recorded as satisfied.
    probe_owned_driver(plan, paths).map_err(|(_, error)| error)?;

    write_driver_build_marker(&driver_dir.join(DRIVER_BUILD_MARKER_NAME), &marker)?;

    let payload =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            driver_dir.join("dylint-driver")
        } else {
            driver_dir.join("dylint-driver-real")
        };
    if let Err(error) = publish_shared_driver_cache(&shared_cache_dir, &marker, &payload) {
        eprintln!(
            "soldr: warning: failed to publish local dylint-driver to shared cache {}: {error}",
            shared_cache_dir.display()
        );
    }
    match std::fs::read(&payload) {
        Ok(bytes) => eprintln!(
            "soldr: trust: unverified dylint-driver v{cargo_dylint_version} local-build \
             {qualified_channel} sha256={sha256} (built locally from pinned sources; the \
             catalogue publishes no asset for this nightly+host; run with {trust_var}=strict \
             to refuse this fallback)",
            sha256 = crate::fetch::sha256_of(&bytes),
            trust_var = crate::fetch::TRUST_MODE_ENV_VAR,
        ),
        Err(error) => eprintln!(
            "soldr: trust: unverified dylint-driver v{cargo_dylint_version} local-build \
             {qualified_channel} (built locally from pinned sources; sha256 of the installed \
             binary could not be computed: {error})"
        ),
    }

    Ok(())
}

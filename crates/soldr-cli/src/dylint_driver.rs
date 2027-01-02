//! Dylint driver discovery, provisioning, verification, and runtime library
//! environment (`PATH` / `LD_LIBRARY_PATH` / `DYLD_LIBRARY_PATH`) for a
//! settled [`DylintToolchainPlan`].
//!
//! ## Policies
//!
//! * **Tiered resolution (`soldr#2432`, `soldr#2349`):** Tier 1 fetches the
//!   catalogue prebuilt (`require_prebuilt_driver` preflights the same version
//!   signal cargo-dylint checks). When no prebuilt exists for `(nightly, host)`,
//!   Tier 2 (`ensure_prebuilt_driver`) builds the driver once into `driver_root`
//!   behind a schema-versioned [`DylintDriverBuildMarker`] keyed on compiler +
//!   cargo-dylint + host; `SOLDR_DYLINT_DRIVER_FALLBACK=off` restores strict
//!   prebuilt-only behaviour. Tier 3 (`wrapper::ALLOW_DYLINT_DRIVER_BUILD_ENV_VAR`)
//!   is the inline cargo-dylint escape hatch shared with `wrapper.rs`.
//! * **`DYLINT_DRIVER_PATH` and `DYLINT_HOME` belong to the caller:** consulted
//!   first and never written to. A driver there that does not match makes soldr
//!   use its own version-scoped directory (soldr#6026, `caller.rs`).
//! * **Strict trust refuses local builds:** local driver outputs have
//!   `unverified` trust (no pinned sha256) and are refused under
//!   `SOLDR_TRUST_MODE=strict` ([`refuse_local_build_under_strict_trust`]).

use crate::core::CommandEnvExt as _;
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::core::{SoldrError, SoldrPaths, TargetTriple, ToolchainConformanceMode};
use crate::dylint_toolchain::{is_fully_qualified_nightly, DylintToolchainPlan};
use crate::fetch::{DylintDriverRoot, DylintDriverVersion};
use crate::resolve_toolchain_binary_for_channel;

/// Why the bounded `-V` probe did not hand back a usable driver.
///
/// The distinction exists because the two verdicts want opposite responses
/// (soldr#2436 vs. soldr#2349). `NoUsableDriver` means the driver soldr
/// needs is not on this host in a form it can use — exactly the condition
/// a fetch or a build cures. `ProbeTimedOut` means a driver binary *is* there and was
/// executing, and soldr had to kill it to stay inside the deadline; the
/// host, not the artifact, is what failed to answer, and producing another
/// artifact cannot make it answer. Each escalation attempted on that
/// verdict is pure added latency on top of a failure soldr#2436 requires to
/// be bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriverProbeVerdict {
    /// No driver binary at the expected path, one that could not be
    /// spawned at all, or one that answered `-V` with a nonzero exit,
    /// unreadable output, or the wrong version.
    NoUsableDriver,
    /// The probe could not assemble the driver's runtime environment (for
    /// example, the nightly toolchain's `rustc` is not installed yet or
    /// library search paths could not be built). The driver binary itself was
    /// not found corrupt or ABI-mismatched, so it must NOT be evicted or
    /// escalated to a local source build (soldr#5435, soldr#5667).
    ToolchainEnvironmentUnavailable,
    /// A driver binary exists and ran, but did not complete the `-V` probe
    /// inside its deadline (or the wait itself failed), so soldr killed and
    /// reaped it.
    ProbeTimedOut,
}

/// Whether a failed probe should escalate to the tier-2 local driver build
/// (soldr#2349). See [`DriverProbeVerdict`] for why timed-out and
/// toolchain-environment-unavailable probes must not.
pub(crate) fn local_build_fallback_applies(verdict: DriverProbeVerdict) -> bool {
    match verdict {
        DriverProbeVerdict::NoUsableDriver => true,
        DriverProbeVerdict::ToolchainEnvironmentUnavailable | DriverProbeVerdict::ProbeTimedOut => {
            false
        }
    }
}

/// Whether a failed post-fetch `-V` probe should evict the cached
/// `dylint-driver` from `paths.bin` and retry the catalogue fetch once
/// (gh-runner#488).
///
/// Only `NoUsableDriver` warrants eviction (for example an ABI-mismatched or
/// corrupt cached binary whose `-V` exits non-zero or reports the wrong
/// version). `ToolchainEnvironmentUnavailable` means the nightly toolchain
/// (e.g. `rustc`) was unavailable when constructing the probe environment —
/// evicting a healthy shared driver breaks sibling workers (soldr#5435).
/// `ProbeTimedOut` means the host failed to answer within the deadline —
/// evicting and re-fetching would only add latency to a failure that
/// soldr#2436 requires to remain bounded.
pub(crate) fn should_evict_cached_driver(verdict: DriverProbeVerdict) -> bool {
    match verdict {
        DriverProbeVerdict::NoUsableDriver => true,
        DriverProbeVerdict::ToolchainEnvironmentUnavailable | DriverProbeVerdict::ProbeTimedOut => {
            false
        }
    }
}

/// Evict a stale cached `dylint-driver` when the post-fetch probe returned a
/// verdict that warrants a single catalogue retry.
///
/// Returns `true` only when `verdict` permits eviction and a cached driver
/// directory was actually removed from `paths.bin`, signalling the caller to
/// retry `ensure_dylint_driver` + `probe_prebuilt_driver` once. Never evicts
/// on `ProbeTimedOut` (soldr#2436).
pub(crate) fn evict_cached_driver_if_unusable(
    paths: &SoldrPaths,
    version: DylintDriverVersion,
    channel: &str,
    verdict: DriverProbeVerdict,
    probe_error: &SoldrError,
) -> bool {
    if !should_evict_cached_driver(verdict) {
        return false;
    }
    match crate::fetch::evict_cached_dylint_driver(paths, version, channel) {
        Ok(true) => {
            eprintln!(
                "soldr: evicted stale/ABI-mismatched cached Dylint driver for {channel} \
                 (probe failed: {probe_error}); retrying catalogue fetch once",
            );
            true
        }
        Ok(false) => false,
        Err(evict_error) => {
            eprintln!("soldr: failed to evict cached Dylint driver for {channel}: {evict_error}");
            false
        }
    }
}

/// Overrides the Dylint driver `-V` probe deadline, in whole seconds (> 0).
pub(crate) const DYLINT_PROBE_TIMEOUT_ENV_VAR: &str = "SOLDR_DYLINT_PROBE_TIMEOUT_SECS";

/// The first probe's deadline. It was 2 s, which a cold HDD-backed
/// self-hosted runner missed while reading the driver's rustc libraries.
const DEFAULT_PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// One timeout is retried at twice the deadline before the driver counts as hung.
const PROBE_ATTEMPTS: u32 = 2;

/// The first probe attempt's deadline: [`DYLINT_PROBE_TIMEOUT_ENV_VAR`] when it
/// holds a positive integer, else [`DEFAULT_PROBE_DEADLINE`].
pub(crate) fn probe_deadline() -> Duration {
    crate::core::EnvKey::SoldrDylintProbeTimeoutSecs
        .var()
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(DEFAULT_PROBE_DEADLINE, Duration::from_secs)
}

/// Refuse to launch cargo-dylint unless its exact toolchain driver already
/// exists and answers the bounded version probe. Upstream cargo-dylint builds
/// this driver automatically when it is absent or stale; preflighting the same
/// version signal is what makes Soldr's binary-or-exit policy cover the driver,
/// not just the two CLI executables.
pub(crate) fn require_prebuilt_driver(
    plan: &DylintToolchainPlan,
    paths: &SoldrPaths,
) -> Result<PathBuf, SoldrError> {
    probe_prebuilt_driver(plan, paths).map_err(|(_, error)| error)
}

/// [`require_prebuilt_driver`] plus the [`DriverProbeVerdict`] its callers
/// need to decide whether escalating to a fetch or a build can help.
///
/// Returns the driver a command will really run: the caller's when that one
/// matches, otherwise soldr's own.
pub(crate) fn probe_prebuilt_driver(
    plan: &DylintToolchainPlan,
    paths: &SoldrPaths,
) -> Result<PathBuf, (DriverProbeVerdict, SoldrError)> {
    let expected = expected_driver_version(plan, paths)?;
    if let Some(caller) = CallerDrivers::from_env(paths, expected) {
        match probe_driver_in(plan, paths, caller.root(), expected) {
            Err((DriverProbeVerdict::NoUsableDriver, _)) => {}
            settled => return settled,
        }
    }
    probe_driver_in(plan, paths, &driver_root(paths, expected), expected)
}

/// Probe only the driver in soldr's own directory, which is what the fetch and
/// build tiers below write to.
fn probe_owned_driver(
    plan: &DylintToolchainPlan,
    paths: &SoldrPaths,
) -> Result<PathBuf, (DriverProbeVerdict, SoldrError)> {
    let expected = expected_driver_version(plan, paths)?;
    probe_driver_in(plan, paths, &driver_root(paths, expected), expected)
}

fn expected_driver_version(
    plan: &DylintToolchainPlan,
    paths: &SoldrPaths,
) -> Result<DylintDriverVersion, (DriverProbeVerdict, SoldrError)> {
    crate::toolchain_floating::driver_version_for_channel(&plan.channel, paths)
        .map_err(|error| (DriverProbeVerdict::ToolchainEnvironmentUnavailable, error))
}

/// Probe the driver for `plan` under `root`. Writes nothing there unless soldr
/// owns it.
fn probe_driver_in(
    plan: &DylintToolchainPlan,
    paths: &SoldrPaths,
    root: &DylintDriverRoot,
    expected: DylintDriverVersion,
) -> Result<PathBuf, (DriverProbeVerdict, SoldrError)> {
    let unusable = |error: SoldrError| (DriverProbeVerdict::NoUsableDriver, error);
    let env_unavailable =
        |error: SoldrError| (DriverProbeVerdict::ToolchainEnvironmentUnavailable, error);
    let driver_dir = root.toolchain_dir(&qualified_driver_channel(plan).map_err(env_unavailable)?);
    let driver = ["dylint-driver", "dylint-driver.exe", "dylint-driver.cmd"]
        .into_iter()
        .map(|name| driver_dir.join(name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            unusable(unavailable_driver_error(
                plan,
                &driver_dir,
                "no driver binary at that path",
            ))
        })?;

    let runtime_env = driver_runtime_env(plan).map_err(env_unavailable)?;
    let probe_cache = caller::probe_cache_file(paths, root, &driver_dir);
    if cached_driver_probe_matches(probe_cache.as_path(), &driver, plan, expected) {
        return Ok(driver);
    }
    let banner = run_version_probe(&driver, &runtime_env, plan, &driver_dir)?;
    let actual = DylintDriverVersion::from_driver_banner(&banner.raw);
    if actual != Some(expected) {
        let actual = actual.map_or_else(|| format!("{:?}", banner.raw.trim()), |v| v.to_string());
        return Err(unusable(unavailable_driver_error(
            plan,
            &driver_dir,
            &format!("driver version is {actual}, expected {expected}"),
        )));
    }
    write_cached_driver_probe(probe_cache.as_path(), &driver, plan, expected);
    Ok(driver)
}

const DRIVER_PROBE_CACHE_NAME: &str = ".probe-v1.json";

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct DriverFileStamp {
    file_name: String,
    len: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    sha256: String,
}

/// Launcher + real binary pair for a provisioned Dylint driver (`ADV5-08`).
///
/// On Unix, `dylint-driver` is a tiny shell loader wrapper that `exec`s
/// sibling `dylint-driver-real`. Both files are hashed into `.probe-v1.json`
/// so corruption or replacement of `dylint-driver-real` always invalidates the
/// cached `-V` probe.
struct DriverBinaryPair {
    launcher: PathBuf,
    payload: Option<PathBuf>,
}

impl DriverBinaryPair {
    fn resolve(launcher: &Path) -> Self {
        let sibling_real = launcher.with_file_name("dylint-driver-real");
        let is_shell_wrapper = launcher.file_name() == Some(std::ffi::OsStr::new("dylint-driver"))
            && std::fs::File::open(launcher)
                .and_then(|mut f| {
                    let mut prefix = [0u8; 2];
                    f.read_exact(&mut prefix).map(|()| prefix == *b"#!")
                })
                .unwrap_or(false);
        let payload = if sibling_real.is_file() || is_shell_wrapper {
            Some(sibling_real)
        } else {
            None
        };
        Self {
            launcher: launcher.to_path_buf(),
            payload,
        }
    }
}

fn file_stamp(path: &Path) -> Option<DriverFileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let bytes = std::fs::read(path).ok()?;
    let sha256 = kernal_api::hash::Sha256Hasher::digest(&bytes).to_hex();
    Some(DriverFileStamp {
        file_name: path.file_name()?.to_string_lossy().into_owned(),
        len: meta.len(),
        mtime_secs: modified.as_secs(),
        mtime_nanos: modified.subsec_nanos(),
        sha256,
    })
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct DriverProbeCache {
    launcher: DriverFileStamp,
    payload: Option<DriverFileStamp>,
    compiler_commit: String,
    version: String,
}

fn driver_probe_stamp(
    driver: &Path,
    plan: &DylintToolchainPlan,
    version: DylintDriverVersion,
) -> Option<DriverProbeCache> {
    let pair = DriverBinaryPair::resolve(driver);
    let launcher = file_stamp(&pair.launcher)?;
    let payload = match pair.payload {
        Some(path) => Some(file_stamp(&path)?),
        None => None,
    };
    Some(DriverProbeCache {
        launcher,
        payload,
        compiler_commit: plan.compiler_commit.clone(),
        version: version.to_string(),
    })
}

fn cached_driver_probe_matches(
    cache_file: &Path,
    driver: &Path,
    plan: &DylintToolchainPlan,
    expected_version: DylintDriverVersion,
) -> bool {
    let Some(expected) = driver_probe_stamp(driver, plan, expected_version) else {
        return false;
    };
    let Ok(bytes) = std::fs::read(cache_file) else {
        return false;
    };
    serde_json::from_slice::<DriverProbeCache>(&bytes).is_ok_and(|cached| cached == expected)
}

fn write_cached_driver_probe(
    cache_file: &Path,
    driver: &Path,
    plan: &DylintToolchainPlan,
    version: DylintDriverVersion,
) {
    let Some(stamp) = driver_probe_stamp(driver, plan, version) else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec(&stamp) else {
        return;
    };
    let Some(cache_dir) = cache_file.parent() else {
        return;
    };
    if std::fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    // ADV5-08: write `.probe-v1.json` atomically via unique temp file + rename
    // so concurrent readers never observe truncated JSON.
    if let Ok(mut staged) = kernal_api::fs::TemporaryFile::new_in(cache_dir) {
        if std::io::Write::write_all(&mut staged, &bytes).is_ok() {
            let _ = staged.persist(cache_file);
        }
    }
}

/// Spawn the driver's `-V` probe and wait for it under [`probe_deadline`].
///
/// A cold page cache can make the first `-V` slow: the driver links
/// librustc_driver (~150 MB), and an HDD-backed self-hosted runner reads
/// it at ~100 MB/s. So the deadline is configurable, and one timeout is
/// retried at twice the deadline before the probe is declared hung; the
/// retry runs against the cache the first attempt warmed.
fn run_version_probe(
    driver: &Path,
    runtime_env: &crate::core::tools::dylint::DylintDriverRuntimeEnv,
    plan: &DylintToolchainPlan,
    driver_dir: &Path,
) -> Result<crate::core::tools::dylint::DylintDriverBanner, (DriverProbeVerdict, SoldrError)> {
    let unusable = |error: SoldrError| (DriverProbeVerdict::NoUsableDriver, error);
    let deadline = probe_deadline();
    let mut attempt_deadline = deadline;
    let mut attempt = 1;
    loop {
        let client = crate::core::tools::dylint::DylintDriver::with_options(
            crate::core::tools::dylint::DylintDriverOptions {
                executable: driver,
                deadline: attempt_deadline,
                runtime_env: Some(runtime_env),
            },
        );
        let outcome = crate::cli_runtime::drive_sync_tool(
            client.probe_version(),
            attempt_deadline.saturating_add(Duration::from_secs(5)),
        );
        match outcome {
            Ok(Ok(banner)) => return Ok(banner),
            Ok(Err(crate::core::tools::dylint::DylintError::Exit { status, .. })) => {
                return Err(unusable(unavailable_driver_error(
                    plan,
                    driver_dir,
                    &format!("version probe exited with {status}"),
                )));
            }
            Ok(Err(crate::core::tools::dylint::DylintError::InvalidOutput(reason))) => {
                return Err(unusable(unavailable_driver_error(
                    plan,
                    driver_dir,
                    &format!("version probe output failed: {reason}"),
                )));
            }
            Ok(Err(crate::core::tools::dylint::DylintError::Run(SoldrError::CommandWait {
                source,
                ..
            }))) if source.kind() == std::io::ErrorKind::TimedOut => {
                if attempt < PROBE_ATTEMPTS {
                    eprintln!(
                        "soldr: Dylint driver version probe exceeded {}s (cold page cache?); \
                         retrying with {}s",
                        attempt_deadline.as_secs(),
                        (attempt_deadline * 2).as_secs()
                    );
                    attempt += 1;
                    attempt_deadline *= 2;
                    continue;
                }
                return Err((
                    DriverProbeVerdict::ProbeTimedOut,
                    unavailable_driver_error(
                        plan,
                        driver_dir,
                        &format!(
                            "version probe exceeded the {}-second deadline and the {}-second \
                             retry (set {DYLINT_PROBE_TIMEOUT_ENV_VAR} to raise it on slow hosts)",
                            deadline.as_secs(),
                            attempt_deadline.as_secs()
                        ),
                    ),
                ));
            }
            Ok(Err(crate::core::tools::dylint::DylintError::Run(SoldrError::CommandWait {
                context,
                source,
            }))) if context.contains("spawn") => {
                return Err(unusable(unavailable_driver_error(
                    plan,
                    driver_dir,
                    &format!("version probe could not start: {source}"),
                )));
            }
            Ok(Err(crate::core::tools::dylint::DylintError::Run(error))) => {
                return Err((
                    DriverProbeVerdict::ProbeTimedOut,
                    unavailable_driver_error(
                        plan,
                        driver_dir,
                        &format!("version probe failed: {error}"),
                    ),
                ));
            }
            Err(error) => {
                return Err((
                    DriverProbeVerdict::ProbeTimedOut,
                    unavailable_driver_error(
                        plan,
                        driver_dir,
                        &format!("version probe failed: {error}"),
                    ),
                ));
            }
        }
    }
}

/// Soldr's own driver directory for `version`
/// (`<root>/dylint/drivers/v<version>`), the only one it ever writes to. A
/// soldr pinning another cargo-dylint never finds, rejects or overwrites this
/// one's drivers (gh-runner remote gate, 2026-12-19). A directory the caller
/// named is a separate type, [`caller::CallerDrivers`] (soldr#6026).
pub(crate) fn driver_root(paths: &SoldrPaths, version: DylintDriverVersion) -> DylintDriverRoot {
    DylintDriverRoot::soldr_owned(&paths.root, version)
}

/// cargo-dylint's driver directory name: `<nightly>-<host triple>`.
fn qualified_driver_channel(plan: &DylintToolchainPlan) -> Result<String, SoldrError> {
    if is_fully_qualified_nightly(&plan.channel) {
        return Ok(plan.channel.clone());
    }
    Ok(format!(
        "{}-{}",
        plan.channel,
        TargetTriple::host()?.triple()
    ))
}

fn driver_runtime_env(
    plan: &DylintToolchainPlan,
) -> Result<crate::core::tools::dylint::DylintDriverRuntimeEnv, SoldrError> {
    match crate::platform::host::facts::os() {
        crate::platform::host::facts::HostOs::Windows => {
            let (bin_dir, _) = dylint_toolchain_dirs(plan)?;
            crate::core::tools::dylint::DylintDriverRuntimeEnv::prepend_paths(
                crate::core::EnvKey::Path,
                &[bin_dir.as_path()],
            )
        }
        crate::platform::host::facts::HostOs::Linux => {
            let (_, toolchain_root) = dylint_toolchain_dirs(plan)?;
            let mut library_dirs = vec![toolchain_root.join("lib")];
            if let Some(nix_library_path) = crate::core::EnvKey::NixLdLibraryPath.get_os() {
                library_dirs.extend(
                    std::env::split_paths(&nix_library_path)
                        .filter(|path| !path.as_os_str().is_empty()),
                );
            }
            let refs: Vec<&Path> = library_dirs.iter().map(PathBuf::as_path).collect();
            crate::core::tools::dylint::DylintDriverRuntimeEnv::prepend_paths(
                crate::core::EnvKey::LdLibraryPath,
                &refs,
            )
        }
        crate::platform::host::facts::HostOs::MacOs => {
            let (_, toolchain_root) = dylint_toolchain_dirs(plan)?;
            let lib_dir = toolchain_root.join("lib");
            crate::core::tools::dylint::DylintDriverRuntimeEnv::prepend_paths(
                crate::core::EnvKey::DyldLibraryPath,
                &[lib_dir.as_path()],
            )
        }
    }
}

fn dylint_toolchain_dirs(plan: &DylintToolchainPlan) -> Result<(PathBuf, PathBuf), SoldrError> {
    let rustc = resolve_toolchain_binary_for_channel("rustc", Some(&plan.channel))?;
    let bin_dir = rustc
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| SoldrError::Other("Dylint rustc has no parent directory".into()))?;
    let toolchain_root = bin_dir
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| SoldrError::Other("Dylint rustc has no toolchain root".into()))?;
    Ok((bin_dir, toolchain_root))
}

/// Validate that `(plan.channel, version)` has a blessed pre-compiled Dylint
/// driver bundle for the host triple under `POL-TOOLCHAIN-STRICT-Q1-2027`
/// (expires `2027-03-31`, soldr#5469).
///
/// Returns `Ok(true)` if an `allow-unblessed` warning banner was emitted,
/// `Ok(false)` when blessed, or `Err(SoldrError::UnblessedToolchain)` under
/// default `StrictBlessed`.
pub(crate) fn check_blessed_driver_conformance(
    plan: &DylintToolchainPlan,
    version: DylintDriverVersion,
    workspace_root: &Path,
    paths: &SoldrPaths,
) -> Result<bool, SoldrError> {
    let version_str = version.to_string();
    crate::toolchain_floating::enforce_blessed_dylint_channel_and_version(
        workspace_root,
        &plan.channel,
        Some(&version_str),
        paths,
    )
}

/// Resolve a missing driver from soldr-toolchain before cargo-dylint can
/// trigger its implicit source-build fallback.
///
/// Under `POL-TOOLCHAIN-STRICT-Q1-2027` (expires `2027-03-31`, soldr#5469),
/// `StrictBlessed` is the default: an unblessed Dylint bundle or a missing
/// pre-compiled driver fails immediately with [`SoldrError::UnblessedToolchain`]
/// instead of silently falling back to a cold source compile. Repositories
/// opting out via `conformance = "allow-unblessed"` in `Cargo.toml` / `soldr.toml`
/// emit a loud bold-yellow warning banner and may use Tier 2 / Tier 3 fallbacks.
pub(crate) async fn ensure_prebuilt_driver(
    plan: &DylintToolchainPlan,
    paths: &SoldrPaths,
) -> Result<(), SoldrError> {
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    ensure_prebuilt_driver_in(plan, &workspace_root, paths).await
}

pub(crate) async fn ensure_prebuilt_driver_in(
    plan: &DylintToolchainPlan,
    workspace_root: &Path,
    paths: &SoldrPaths,
) -> Result<(), SoldrError> {
    let version = crate::toolchain_floating::driver_version_for_channel(&plan.channel, paths)?;
    let warned = check_blessed_driver_conformance(plan, version, workspace_root, paths)?;

    let root = driver_root(paths, version);
    if let Some(caller) = CallerDrivers::from_env(paths, version) {
        match probe_driver_in(plan, paths, caller.root(), version) {
            Ok(_) => return Ok(()),
            Err((DriverProbeVerdict::NoUsableDriver, _)) => {
                eprintln!("{}", caller.not_used_notice(plan, version, &root));
            }
            Err((_, error)) => return Err(error),
        }
    }

    // soldr#2436 vs. soldr#2349: classify the entry probe, because the two failure
    // verdicts want opposite responses. A driver that is missing (or
    // answers with the wrong identity) is what the fetch + build tiers
    // below exist to cure. A driver that blew the bounded `-V` deadline is
    // not: the binary is present and was executing, soldr killed it, and
    // neither re-downloading the same asset nor compiling a fresh one makes
    // an unresponsive host answer. Each escalation only extends a failure
    // soldr#2436 requires to be bounded — the local build tier alone costs
    // a `rustup component add` of `rustc-dev` plus a full `rustc_private`
    // compile. So a timed-out probe is terminal, and the caller sees the
    // hung-probe diagnostic instead of waiting minutes for the same verdict.
    crate::fetch::refresh_dylint_driver_wrappers(&root, &plan.channel)?;
    let (verdict, probe_error) = match probe_owned_driver(plan, paths) {
        Ok(_) => return Ok(()),
        Err(failure) => failure,
    };
    if !local_build_fallback_applies(verdict) {
        return Err(probe_error);
    }
    let (installed_from_catalogue, catalogue_outcome) =
        match crate::fetch::ensure_dylint_driver(paths, version, &plan.channel, &root).await {
            Ok(Some(_)) => (true, probe_owned_driver(plan, paths).map(|_| ())),
            Ok(None) => (false, probe_owned_driver(plan, paths).map(|_| ())),
            // A catalogue/transport failure is just as much "no driver" as a
            // catalogue miss, and both fall through to the local-build fallback
            // below the same way they used to fall straight through to the
            // opt-in.
            Err(error) => (false, Err((DriverProbeVerdict::NoUsableDriver, error))),
        };
    let (verdict, catalogue_error) = match catalogue_outcome {
        Ok(()) => return Ok(()),
        Err((verdict, error)) => {
            if installed_from_catalogue
                && evict_cached_driver_if_unusable(paths, version, &plan.channel, verdict, &error)
            {
                let retry_outcome =
                    match crate::fetch::ensure_dylint_driver(paths, version, &plan.channel, &root)
                        .await
                    {
                        Ok(_) => probe_owned_driver(plan, paths).map(|_| ()),
                        Err(retry_error) => Err((DriverProbeVerdict::NoUsableDriver, retry_error)),
                    };
                match retry_outcome {
                    Ok(()) => return Ok(()),
                    Err(failure) => failure,
                }
            } else {
                (verdict, error)
            }
        }
    };
    // Same terminal verdict, now for a driver the catalogue just installed:
    // a freshly staged binary that hangs its own probe is still a hung
    // host, not a build input the local tier can improve on.
    if !local_build_fallback_applies(verdict) {
        return Err(catalogue_error);
    }

    // POL-TOOLCHAIN-STRICT-Q1-2027 (expires 2027-03-31, soldr#5469):
    // never silently fall back to cold source-building a Dylint driver under
    // default StrictBlessed mode; require explicit `*.toml` opt-out.
    let conformance = crate::toolchain_floating::workspace_conformance_mode(workspace_root)?;
    let missing_diag = crate::toolchain_floating::missing_prebuilt_dylint_diagnostic(
        &plan.channel,
        &version.to_string(),
        paths,
    );
    match conformance {
        ToolchainConformanceMode::StrictBlessed => return Err(missing_diag.into_error()),
        ToolchainConformanceMode::AllowUnblessed => {
            if !warned {
                crate::toolchain_floating::emit_unblessed_warning(&missing_diag);
            }
        }
    }

    unpublished_driver_pin_check(plan, &version.to_string())?;

    // Tier 2 (soldr#2349): the catalogue has no asset for this nightly +
    // host — routine on macOS/Windows, where the catalogue does not
    // backfill every dated nightly for every triple. Build the driver once,
    // cache it behind a marker keyed on the exact inputs, and reuse it on
    // every later resolution instead of dead-ending, or (tier 3) paying an
    // uncached inline build on every single invocation.
    match ensure_local_driver_build(plan, paths, version) {
        Ok(()) => return Ok(()),
        Err(error) => {
            eprintln!(
                "soldr: local Dylint driver build fallback did not produce a driver: {error}"
            );
        }
    }

    // Tier 3: the pre-existing opt-in (soldr#2432/#2484), unchanged.
    // cargo-dylint builds the driver itself, inline, the moment it runs,
    // uncached. Reached only when tier 2 declined (fallback disabled,
    // refused under strict trust) or genuinely failed (no network, missing
    // rustc-dev, a build error).
    if crate::wrapper::allow_dylint_driver_build() {
        eprintln!(
            "{}",
            driver_source_build_warning(plan, &version.to_string(), &catalogue_error)
        );
        Ok(())
    } else {
        Err(catalogue_error)
    }
}

pub(crate) fn dylint_driver_version(stdout: &str) -> Option<&str> {
    stdout
        .split_whitespace()
        .last()
        .filter(|value| !value.is_empty())
}

fn host_triple_or_unknown() -> String {
    TargetTriple::host()
        .map(|target| target.triple())
        .unwrap_or_else(|_| "unknown-host".to_string())
}

/// The catalogue asset that would satisfy this plan:
/// `dylint-driver <version>-<dated nightly>` for the host triple.
fn missing_driver_asset(plan: &DylintToolchainPlan, version: &str) -> String {
    format!(
        "dylint-driver {version}-{} for {}",
        crate::dylint_libraries::canonical_channel(&plan.channel),
        host_triple_or_unknown()
    )
}

/// soldr#2945: this diagnostic used to open with "Dylint v6.0.3 is not built
/// for this machine" and close by advising the reader to "select a Dylint
/// version that provides <host> prebuilts". Both were usually false. Dylint
/// 6.0.3 publishes driver assets for all eight supported triples; what is
/// actually missing is a driver for the *nightly* that was selected, and the
/// fix depends entirely on which tier selected it. So the message leads with
/// the channel and its provenance, names the exact asset it looked for and the
/// path it looked at, and blames neither the host nor the Dylint version.
pub(crate) fn unavailable_driver_error(
    plan: &DylintToolchainPlan,
    driver_dir: &Path,
    reason: &str,
) -> SoldrError {
    let version = crate::fetch::known_tools::lookup_by_crate("cargo-dylint")
        .and_then(|spec| spec.pinned_version)
        .unwrap_or("unknown");
    SoldrError::Other(format!(
        "no usable Dylint driver for {channel} (channel selected from {provenance}). \
         Cause: {reason}. Missing asset: {asset}; expected on disk under {directory}. \
         Soldr will not build the driver from source unless asked (binary-or-exit, \
         soldr#2432/#2484). Corrective action: select a nightly the catalogue publishes a \
         Dylint v{version} driver for — when the channel came from the lint libraries that \
         means re-pinning every `rust-toolchain.toml` under \
         workspace.metadata.dylint.libraries — or point DYLINT_DRIVER_PATH at a directory \
         that already holds a v{version} driver for {channel}, or set \
         {opt_in}=1 to permit a one-time driver source build.",
        channel = plan.channel,
        provenance = plan.provenance.describe(),
        asset = missing_driver_asset(plan, version),
        directory = driver_dir.display(),
        opt_in = crate::wrapper::ALLOW_DYLINT_DRIVER_BUILD_ENV_VAR,
    ))
}

/// A channel other than [`crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY`]
/// has no pre-deployed driver, so the fallback tiers below would build one
/// from source. Under clud that is an error the agent fixes by re-pinning;
/// everywhere else it is a warning and the fallback proceeds.
fn unpublished_driver_pin_check(
    plan: &DylintToolchainPlan,
    version: &str,
) -> Result<(), SoldrError> {
    let published = crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY;
    let channel = crate::dylint_libraries::canonical_channel(&plan.channel);
    if channel == published
        || SoldrPaths::new().is_ok_and(|paths| {
            crate::toolchain_floating::is_known_published_driver_nightly(channel, &paths)
        })
    {
        return Ok(());
    }
    let message = unpublished_driver_pin_message(plan, version, published);
    if crate::core::running_under_clud() {
        // soldr#3991: this is fatal under clud; say so, or the exit 1 reads as
        // a warning followed by a silent failure.
        return Err(SoldrError::Other(unpublished_driver_pin_error(&message)));
    }
    eprintln!("soldr: WARNING: {message}");
    Ok(())
}

/// The clud-fatal form of [`unpublished_driver_pin_message`] (soldr#3991).
pub(crate) fn unpublished_driver_pin_error(message: &str) -> String {
    format!(
        "ERROR: refusing to build the Dylint driver from source under clud, so this lint run \
         fails (exit 1). {message}"
    )
}

pub(crate) fn unpublished_driver_pin_message(
    plan: &DylintToolchainPlan,
    version: &str,
    published: &str,
) -> String {
    format!(
        "Dylint v{version} has no pre-deployed driver for {channel} (channel selected from \
         {provenance}); pre-deployed drivers exist only for {published}. Re-pin every lint \
         library's `rust-toolchain.toml` to `channel = \"{published}\"` and its \
         `dylint_linting` / `dylint_testing` dependencies to `={version}`. Without that, \
         Soldr builds the driver from source, which takes minutes.",
        channel = plan.channel,
        provenance = plan.provenance.describe(),
    )
}

/// The loud counterpart to [`unavailable_driver_error`] for the opt-in path.
/// A driver source build is not a small thing — it installs `rustc-dev` for
/// the nightly and takes minutes — so proceeding silently would be worse than
/// the refusal it replaces.
pub(crate) fn driver_source_build_warning(
    plan: &DylintToolchainPlan,
    version: &str,
    reason: &SoldrError,
) -> String {
    format!(
        "soldr: WARNING: no prebuilt Dylint driver for {channel} (channel selected from \
         {provenance}); proceeding because {opt_in} is set. Missing asset: {asset} ({reason}). \
         cargo-dylint will now build the driver from source: that installs the rustc-dev \
         component for {channel} and takes minutes, and Soldr does not cache the result. \
         Unset {opt_in} to restore the binary-or-exit default (soldr#2432/#2484).",
        channel = plan.channel,
        provenance = plan.provenance.describe(),
        opt_in = crate::wrapper::ALLOW_DYLINT_DRIVER_BUILD_ENV_VAR,
        asset = missing_driver_asset(plan, version),
    )
}

/// Point cargo-dylint at the driver [`ensure_prebuilt_driver`] settled on,
/// through a soldr-owned `DYLINT_HOME`.
///
/// `DYLINT_HOME` is cargo-dylint 6.8.0's contract: it reads
/// `$DYLINT_HOME/drivers/<nightly>-<host>/dylint-driver`. Soldr links
/// `<soldr_root>/dylint/homes/<slot>/drivers` to the driver and removes
/// `DYLINT_DRIVER_PATH`, so cargo-dylint never prints its deprecated-variable
/// warning (`soldr#5437`).
///
/// A caller's `DYLINT_DRIVER_PATH` or `DYLINT_HOME` is used only when its
/// driver passes the version probe. cargo-dylint builds over a driver it
/// rejects, so it must not see a directory that could make it do that
/// (soldr#6026).
pub(crate) fn apply_dylint_driver_path_for_plan(
    command: &mut std::process::Command,
    plan: &DylintToolchainPlan,
) {
    let Ok(paths) = crate::core::SoldrPaths::new() else {
        return;
    };
    let Ok(version) = crate::toolchain_floating::driver_version_for_channel(&plan.channel, &paths)
    else {
        return;
    };
    if let Some(caller) = CallerDrivers::from_env(&paths, version) {
        if probe_driver_in(plan, &paths, caller.root(), version).is_ok() {
            if !caller.link_into(command, plan, &paths) {
                // No links on this host. Name the directory directly: it holds
                // the verified driver, so cargo-dylint has nothing to build.
                command.env_key(crate::core::EnvKey::DylintDriverPath, caller.root().path());
            }
            return;
        }
        // Until soldr's own home is in place below, never fall back to the
        // caller's directory.
        command.env_key(
            crate::core::EnvKey::DylintDriverPath,
            driver_root(&paths, version).path(),
        );
    } else {
        command.env_remove_key(crate::core::EnvKey::DylintDriverPath);
    }
    apply_dylint_home_for_paths(command, &paths, version);
}

fn apply_dylint_home_bridge_for_driver_dir(
    command: &mut std::process::Command,
    paths: &SoldrPaths,
    home_slot: &str,
    driver_dir: &Path,
) -> bool {
    let dylint_home = paths.root.join("dylint").join("homes").join(home_slot);
    if std::fs::create_dir_all(&dylint_home).is_ok() {
        let drivers_link = dylint_home.join("drivers");
        if let Some(target) = driver_dir.to_str() {
            if crate::platform::fs::links::create_idempotent(target, &drivers_link, true).is_ok() {
                command.env_key(crate::core::EnvKey::DylintHome, &dylint_home);
                command.env_remove_key(crate::core::EnvKey::DylintDriverPath);
                return true;
            }
        }
    }
    false
}

pub(crate) fn apply_dylint_home_for_paths(
    command: &mut std::process::Command,
    paths: &SoldrPaths,
    version: DylintDriverVersion,
) {
    let root = DylintDriverRoot::soldr_owned(&paths.root, version);
    let driver_dir = root.path();
    if std::fs::create_dir_all(driver_dir).is_err() {
        // Best-effort: if the directory cannot be created, fall back
        // to the tool's own default rather than pointing at a
        // nonexistent path.
        return;
    }
    if apply_dylint_home_bridge_for_driver_dir(
        command,
        paths,
        &version.directory_name(),
        driver_dir,
    ) {
        return;
    }
    command.env_key(crate::core::EnvKey::DylintDriverPath, driver_dir);
}

mod caller;
use caller::CallerDrivers;
mod local_build;
use local_build::*;

#[cfg(test)]
#[path = "dylint_driver_tests.rs"]
mod tests;

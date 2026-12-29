//! One authoritative lifecycle for soldr's canonical cross targets.
//!
//! Every compiling surface calls [`prepare_target`].  This keeps compiler,
//! linker, SDK/sysroot, Rust standard-library, environment merging, and
//! machine-readable capabilities keyed only by the requested target triple.

use std::collections::BTreeSet;

use serde::Serialize;

use crate::blessed_build::BlessedPrep;
use crate::core::env_plan::{format_toml_string_array, CargoRustflagsDelivery};
use crate::core::{
    is_target_rustflags_key, Env, EnvFamily, EnvKey, EnvName, Os, RustFlags, SoldrError,
    SoldrPaths, TargetEnvPlan, TargetSpec, TargetTriple,
};
use crate::prepare_cmd::classify_target;

pub(crate) mod clippy_batch;
mod gnu_bundle;
mod musl_bundle;
use crate::platform::sync::Mutex;
#[cfg(test)]
use gnu_bundle::gnu_bundle_host_message;
use gnu_bundle::{decide_gnu_bundle, GnuBundleDecision};
use musl_bundle::{decide_musl_bundle, MuslBundleDecision};

pub(crate) const TARGET_PLAN_SCHEMA_VERSION: u64 = 1;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct TargetPlan {
    pub(crate) schema_version: u64,
    pub(crate) canonical: bool,
    pub(crate) canonical_target: String,
    pub(crate) canonical_alias: Option<String>,
    pub(crate) toolchain: ToolchainPlan,
    pub(crate) platform: PlatformPlan,
    pub(crate) environment: EnvironmentPlan,
    pub(crate) cache_identity: String,
    pub(crate) supported_operations: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct ToolchainPlan {
    pub(crate) family: &'static str,
    pub(crate) c_compiler: &'static str,
    pub(crate) cxx_compiler: &'static str,
    pub(crate) linker: &'static str,
    pub(crate) archiver: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct PlatformPlan {
    pub(crate) kind: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) identity: String,
    pub(crate) root_env: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct EnvironmentPlan {
    pub(crate) keys: Vec<String>,
    pub(crate) path_prepend: bool,
}

/// soldr#2618 — settle every rustup mutation for `target` (pinned
/// toolchain install, `rustup target add`) sequentially, before any cargo
/// child can spawn. On a fresh root nothing else installs the pinned
/// toolchain explicitly: it used to be installed implicitly by whichever
/// child first hit a rustup proxy — usually the soldr#1543 dependency
/// prefetch running concurrently with prep — and `rustup target add`
/// racing that install failed with `Missing manifest in toolchain`, after
/// which `kill_on_drop` reaped the prefetch mid-extraction and left a
/// permanently wedged partial toolchain.
///
/// Idempotent and memoized per process, so the blessed build can call it
/// eagerly (before spawning the prefetch) and `prepare_target` can keep
/// its own call without spawning rustup twice. Mirrors the soldr#2613
/// host-triple short-circuit: a host-triple target performs no rustup
/// work at all (the host std ships with the toolchain, and on a musl host
/// rustup cannot provide one — soldr#2614).
/// Whether `target` (possibly carrying a `.major.minor` glibc floor suffix or
/// case variation) names the same base platform as `host`.
pub(crate) fn target_matches_host(target: &str, host: &str) -> bool {
    let parse = |raw: &str| {
        let trimmed = raw.trim();
        TargetTriple::parse_ignoring_glibc_floor(trimmed)
            .or_else(|_| TargetTriple::parse_ignoring_glibc_floor(&trimmed.to_ascii_lowercase()))
            .ok()
    };
    match (parse(target), parse(host)) {
        (Some(t), Some(h)) => t == h,
        _ => target.trim().eq_ignore_ascii_case(host.trim()),
    }
}

pub(crate) fn provision_target_toolchain(target: &str) -> Result<(), SoldrError> {
    use std::sync::OnceLock;
    static PROVISIONED: OnceLock<Mutex<BTreeSet<TargetTriple>>> = OnceLock::new();

    let base = crate::target_alias::split_glibc_floor(target).map_or(target, |(base, _)| base);
    let Ok(attrs) = classify_target(base) else {
        return Ok(());
    };
    let canonical = attrs.target;
    let host = crate::pyo3_detect::host_triple();
    if TargetTriple::from_triple(host).ok() == Some(canonical) {
        return Ok(());
    }
    let provisioned = PROVISIONED.get_or_init(|| Mutex::new(BTreeSet::new()));
    if provisioned.lock().contains(&canonical) {
        return Ok(());
    }
    crate::toolchain_readiness::ensure_pinned_toolchain_installed()?;
    crate::prepare_cmd::rustup_add_target(canonical.as_str())?;
    provisioned.lock().insert(canonical);
    Ok(())
}

pub(crate) async fn prepare_target(
    paths: &SoldrPaths,
    target: &str,
    feature_args: &[String],
) -> Result<BlessedPrep, SoldrError> {
    prepare_target_with_scope(paths, target, feature_args, false).await
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
async fn prepare_target_with_scope(
    paths: &SoldrPaths,
    target: &str,
    feature_args: &[String],
    batch: bool,
) -> Result<BlessedPrep, SoldrError> {
    // soldr#2139: `x86_64-unknown-linux-gnu.2.17` is a soldr-level spelling.
    // rustc, rustup and the catalogue sysroot tables know only the base triple,
    // so everything below works on `base`; the sysroot's pinned 2.17 ABI is the
    // mechanism that enforces accepted GNU floor requests.
    let glibc_floor = crate::target_alias::split_glibc_floor(target);
    if let Some((base, floor)) = glibc_floor {
        if !crate::target_alias::glibc_floor_is_supported(base, floor) {
            // soldr#3390: defensive backstop -- no surface reaches this gate
            // first (build's own `prepare_for_invocation` gate above already
            // runs the same check), so `TargetSurface::Build` is the only
            // surface that could possibly still be attached here.
            return Err(SoldrError::Other(
                crate::target_alias::reject_glibc_versioned(target)
                    .expect_err("unsupported glibc floor must be rejected")
                    .render(crate::target_alias::TargetSurface::Build),
            ));
        }
    }
    let base = glibc_floor.map_or(target, |(base, _)| base);

    let attrs = classify_target(base)?;
    let target_triple = attrs.target;
    let host = crate::pyo3_detect::host_triple();
    let host_triple = TargetTriple::from_triple(host).ok();
    provision_target_toolchain(target)?;
    let mut prep =
        crate::blessed_build::prepare(paths, target_triple.as_str(), feature_args).await?;

    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Linux
        && target_triple.is_windows_msvc()
        && prep.xwin_cache_dir.is_none()
    {
        // soldr#2519: the blessed cache is the only MSVC path now, so
        // failing to materialize it is terminal rather than a nudge toward
        // cargo-xwin's unpinned live download.
        return Err(SoldrError::Other(format!(
            "blessed MSVC SDK preparation did not produce an xwin cache for {target}"
        )));
    }

    let is_host_target =
        host_triple.map_or_else(|| target_matches_host(target, host), |h| target_triple == h);
    if target_triple.is_darwin() && !is_host_target && prep.sdkroot.is_none() {
        // soldr#2519: no cargo-zigbuild fallback remains to point at.
        return Err(SoldrError::Other(format!(
            "blessed Apple SDK preparation did not produce an SDK for {target}"
        )));
    }

    // soldr#2437: the catalogue GNU/musl Linux toolchains ship Linux ELF
    // compilers. A Windows host can download them but not execute them --
    // the old behavior fetched hundreds of megabytes and then died deep in
    // the first *-sys build with `%1 is not a valid Win32 application
    // (os error 193)`. Fail fast with the supported paths instead.
    // Test seam per the Agent Development Environment rule: fixtures that
    // seed a fake Linux toolchain (cli_build_fetch_overlap) disable the
    // guard to exercise the surrounding machinery on Windows lanes.
    let host_cross_guard_disabled = crate::core::EnvKey::SoldrWindowsLinuxCrossGuard
        .var()
        .is_ok_and(|value| value.trim().eq_ignore_ascii_case("off"));
    if !host_cross_guard_disabled
        && crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows
        && target_triple.is_linux()
    {
        return Err(SoldrError::UnsupportedPlatform(
            windows_linux_guard_message(target, target_triple),
        ));
    }

    let target_wants_catalogue_gnu = target_triple.is_linux_gnu();
    let gnu_uses_catalogue_toolchain = if target_wants_catalogue_gnu {
        match decide_gnu_bundle(
            crate::fetch::catalogue_linux_host::current_host_fitness(
                crate::fetch::catalogue_linux_host::GNU_BUNDLE_HOST,
            ),
            host,
            target,
            target_triple.as_str(),
            glibc_floor.map(|(_, floor)| floor),
            host_cross_guard_disabled,
        ) {
            GnuBundleDecision::UseCatalogue => true,
            GnuBundleDecision::UseHostCompiler => false,
            GnuBundleDecision::Reject(message) => {
                return Err(SoldrError::UnsupportedPlatform(message))
            }
        }
    } else {
        false
    };
    let target_wants_catalogue_musl = target_triple.is_linux_musl();
    let musl_uses_catalogue_toolchain = if target_wants_catalogue_musl {
        match decide_musl_bundle(
            crate::fetch::catalogue_linux_host::current_host_fitness(
                crate::fetch::catalogue_linux_host::MUSL_BUNDLE_HOST,
            ),
            host,
            target,
            host_cross_guard_disabled,
        ) {
            MuslBundleDecision::UseCatalogue => true,
            MuslBundleDecision::Reject(message) => {
                return Err(SoldrError::UnsupportedPlatform(message))
            }
        }
    } else {
        false
    };
    if gnu_uses_catalogue_toolchain {
        // Env keys come from the base triple: a dot is not legal in an
        // environment variable name, so `CC_x86_64_unknown_linux_gnu.2.17`
        // would be silently unusable.
        // The catalogue-backed GNU bundle supplies a pinned glibc sysroot as
        // well as the compiler. Keep every consumer (cc-rs, rustc's linker,
        // CMake, and pkg-config) on that root rather than allowing the runner
        // to leak host headers or libraries into a blessed artifact.
        let bundle = crate::fetch::gnu_linux_toolchain::GnuLinuxToolchainTarget::for_triple(base)
            .ok_or_else(|| {
            SoldrError::UnsupportedPlatform(format!(
                "no catalogue-backed GNU/Linux toolchain is available for `{target}`"
            ))
        })?;
        let toolchain = crate::fetch::gnu_linux_toolchain::ensure(paths, base).await?;
        debug_assert_eq!(toolchain.target, bundle);
        if !batch {
            prep.path_dirs.push(toolchain.bin_dir.clone());
        }
        let mut env = crate::fetch::gnu_linux_toolchain::env_for_target(&toolchain, base);
        // soldr#2309: pin the C++ stdlib end to end. The catalogue GNU driver
        // ships libstdc++ only, so any phase that decides on `-lc++` (CMake
        // detecting a clang-family compiler, zig's bundled clang on the
        // legacy path) fails the final link with `ld: cannot find -lc++`.
        // Setdefault semantics: a caller-set value through any spelling in
        // cc-rs's lookup chain wins, matching the CARGO_BUILD_TARGET /
        // CMAKE injection precedent.
        env.extend(crate::fetch::gnu_linux_toolchain::cxx_stdlib_pin_env(
            base,
            crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Linux,
            |key| key.get_os().is_some(),
        ));
        // soldr#3771: the conda glibc 2.17 sysroot has no libuuid. Layer the
        // catalogue bundle onto it; a miss is logged, never fatal.
        match crate::fetch::libuuid_sysroot::ensure_libuuid_sysroot(paths, base).await {
            Ok(root) => crate::fetch::libuuid_sysroot::overlay_env(&mut env, base, &root),
            Err(err) => eprintln!("soldr: managed libuuid unavailable for {base}: {err}"),
        }
        if batch {
            clippy_batch::scope_linux_bundle_env(&mut env, target_triple);
        }
        prep.merge_raw_env(&env);
        let sysroot = toolchain.sysroot.to_string_lossy().into_owned();
        let mut sysroot_flags = RustFlags::new();
        sysroot_flags.push_link_arg(format!("--sysroot={sysroot}"));
        prep.merge_target_rustflags(base, &sysroot_flags);
        add_link_self_contained_flag(&mut prep, target_triple);
    } else if musl_uses_catalogue_toolchain {
        let bundle = crate::fetch::musl_linux_toolchain::MuslLinuxToolchainTarget::for_triple(base)
            .ok_or_else(|| {
                SoldrError::UnsupportedPlatform(format!(
                    "no catalogue-backed musl/Linux toolchain is available for `{target}`"
                ))
            })?;
        let toolchain = crate::fetch::musl_linux_toolchain::ensure(paths, base).await?;
        debug_assert_eq!(toolchain.target, bundle);
        if !batch {
            prep.path_dirs.push(toolchain.bin_dir.clone());
        }
        let mut env = crate::fetch::musl_linux_toolchain::env_for_target(&toolchain, base);
        if batch {
            clippy_batch::scope_linux_bundle_env(&mut env, target_triple);
        }
        prep.merge_raw_env(&env);
        let sysroot = toolchain.sysroot.to_string_lossy().into_owned();
        let mut sysroot_flags = RustFlags::new();
        sysroot_flags.push_link_arg(format!("--sysroot={sysroot}"));
        prep.merge_target_rustflags(base, &sysroot_flags);
    }
    Ok(prep)
}

/// The soldr#2437 guard's diagnostic, split by target ABI (soldr#2722).
///
/// One message for both ABIs was wrong once soldr#2319 landed: `soldr build`
/// delegates `*-unknown-linux-gnu` to Docker Linux before this guard is
/// reached, so for GNU the supported path is one verb away and the old text
/// never mentioned it -- it pointed at `ci/perf_local.py`, a repo-internal CI
/// harness rather than a user-facing command. musl has no delegation
/// (`should_delegate_to_docker` claims only the `-gnu` suffix), so it is a
/// genuine stop, but a user who lands there still needs to know that GNU is
/// handled automatically, which is the difference between "soldr cannot do
/// this" and "pick the other ABI".
fn windows_linux_guard_message(target: &str, triple: TargetTriple) -> String {
    let root_cause = format!(
        concat!(
            "Windows-hosted cross-builds for `{target}` are not supported: the ",
            "catalogue toolchain for Linux targets ships Linux ELF compilers ",
            "that cannot execute on Windows (soldr#2437)."
        ),
        target = target
    );
    if triple.is_linux_gnu() {
        format!(
            concat!(
                "{root_cause} Use `soldr build --target {target}`, which ",
                "delegates GNU/Linux targets to Docker Linux automatically ",
                "(soldr#2319) and needs a running Linux Docker engine. You are ",
                "seeing this because `soldr prepare` does not delegate, or ",
                "because delegation is disabled."
            ),
            root_cause = root_cause,
            target = target
        )
    } else {
        let gnu_target = TargetTriple {
            arch: triple.arch,
            os: Os::Linux,
            env: Env::Gnu,
        };
        format!(
            concat!(
                "{root_cause} Unlike GNU/Linux targets, musl is not delegated ",
                "to Docker Linux, so there is no Windows-hosted path: build on ",
                "a Linux host. If the ABI is not load-bearing, ",
                "`soldr build --target {gnu_target}` works from Windows today ",
                "(soldr#2319)."
            ),
            root_cause = root_cause,
            gnu_target = gnu_target
        )
    }
}

fn add_link_self_contained_flag(prep: &mut BlessedPrep, target: TargetTriple) {
    // `-C link-self-contained` is not accepted on every target, and
    // passing it where it is unsupported is a hard rustc error rather
    // than a warning:
    //
    //   error: option `-C link-self-contained` is not supported on this target
    //
    // It exists here to stop rustc bundling its own startup objects when
    // zig is the linker, which is an x86_64 concern; targets that reject
    // the flag do not do that bundling in the first place, so omitting it
    // is not a behaviour change for them.
    //
    // This only surfaces on a *host-native* aarch64 build, because the
    // cross lanes drive aarch64 from an x86_64 host. The release workflow
    // is the one place that builds aarch64 natively, so it broke there
    // and nowhere else.
    if supports_link_self_contained(&TargetSpec::Known(target)) {
        let mut flags = RustFlags::new();
        flags.push_codegen("link-self-contained=no");
        prep.merge_target_rustflags(target.as_str(), &flags);
    }
}

/// Whether `rustc` accepts `-C link-self-contained` for `target`.
///
/// Only x86_64 GNU accepts the compatibility flag. Musl now uses its managed
/// CRT directly, so injecting it would revive the old duplicate `_start`
/// failure mode from the Zig wrapper path.
///
/// Getting this wrong fails in *both* directions, so neither half is
/// cosmetic:
///
/// - Passing it where unsupported is a hard rustc error
///   (`option -C link-self-contained is not supported on this target`).
///
/// Unknown targets default to omitting the flag because passing it where it
/// is unsupported is a hard error.
fn supports_link_self_contained(target: &TargetSpec) -> bool {
    target.as_known() == Some(&TargetTriple::X86_64_UNKNOWN_LINUX_GNU)
}

// soldr#2519 removed `should_prepare_managed_linux`. It gated the Zig-backed
// musl path on the legacy diagnostic override, so with that override gone it
// was unreachable. GNU and musl are both catalogue-backed above.

/// Which preparation path a requested target takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrepRoute {
    /// A target family soldr recognizes, run through [`prepare_target`]. That
    /// includes an accepted `<gnu-triple>.<major>.<minor>` glibc floor:
    /// `prepare_target` is where the floor is split, checked, and enforced by
    /// the catalogue GNU toolchain's pinned sysroot.
    Lifecycle,
    /// Cargo's custom target-spec passthrough (`--target my-spec.json`).
    Passthrough,
}

/// Route `target` to lifecycle preparation or the custom-spec passthrough.
///
/// soldr#3082: classify the **base** triple, never the raw input. This used to
/// call `classify_target` on the literal `--target` value, and
/// `x86_64-unknown-linux-gnu.2.17` is not a classifiable triple -- so a floor
/// that `reject_glibc_versioned` had just *accepted* fell into the passthrough
/// branch and never reached `prepare_target`. The catalogue GNU toolchain was
/// never selected, the build linked against the host's glibc, and it exited 0:
/// the plain triple produced a binary needing GLIBC_2.16, the `.2.17` spelling
/// one needing GLIBC_2.34. A floor request is the one case where a silent
/// success is worse than a failure, because the artifact claims an ABI it does
/// not have.
///
/// `split_glibc_floor` only matches a `-linux-gnu` base with a numeric
/// suffix, so custom target-spec paths are never mistaken for a floor.
pub(crate) fn prep_route(target: &str) -> PrepRoute {
    let base = crate::target_alias::split_glibc_floor(target).map_or(target, |(base, _)| base);
    if classify_target(base).is_ok() {
        PrepRoute::Lifecycle
    } else {
        PrepRoute::Passthrough
    }
}

/// Preserve Cargo's custom target-spec passthrough while using the unified
/// lifecycle for every target family soldr recognizes.
pub(crate) async fn prepare_for_invocation(
    paths: &SoldrPaths,
    target: &str,
    feature_args: &[String],
) -> Result<BlessedPrep, SoldrError> {
    // soldr#2139: `soldr build` reaches here having only run
    // `normalize_target_aliases_in_args`, which leaves an unrecognised target
    // untouched -- so a glibc-versioned triple used to walk straight into the
    // sysroot table and emit "no <lib> sysroot recipe for target …" per
    // library before continuing anyway. `soldr prepare` already rejected it,
    // via the resolver. Reject it on every prep entry so the blessed surface
    // says the same thing, named as `build` (soldr#3390): this entry is the
    // one `soldr build` itself calls.
    crate::target_alias::reject_glibc_versioned(target)
        .map_err(|error| error.into_soldr_error(crate::target_alias::TargetSurface::Build))?;
    match prep_route(target) {
        // Pass the target through unsplit: `prepare_target` owns the floor.
        PrepRoute::Lifecycle => prepare_target(paths, target, feature_args).await,
        PrepRoute::Passthrough => crate::blessed_build::prepare(paths, target, feature_args).await,
    }
}

pub(crate) async fn prepare_cargo_invocation(
    mut args: Vec<String>,
) -> Result<Vec<String>, SoldrError> {
    crate::target_alias::normalize_target_aliases_in_args(&mut args);
    if !cargo_operation_requires_prep(&args) {
        return Ok(args);
    }
    let dylint = crate::cargo_front_door::first_cargo_subcommand(&args) == Some("dylint")
        || crate::dylint_toolchain::active_scope_channel().is_some();
    let workspace_dir = workspace_dir_for_cargo_args(&args);
    let mut targets: Vec<_> = crate::cli_dispatch::cargo_target_options(&args)
        .map(|(_, target)| target.to_owned())
        .collect();
        if dylint && targets.is_empty() {
        if let Some(separator) = args.iter().position(|arg| arg == "--") {
            crate::target_alias::normalize_target_aliases_in_args(&mut args[separator + 1..]);
        }
        targets = crate::dylint_target::requested_targets_for_cargo(&args)?;
    }
    // ADV-7-12: when no CLI `--target` is present, also consult
    // `CARGO_BUILD_TARGET` and `.cargo/config.toml` `[build].target` so
    // Cargo builds under `target/<triple>/` receive the same target prep.
    if targets.is_empty() {
        let env_target = EnvKey::CargoBuildTarget.var().ok();
        if let Some(resolved) =
            resolve_cargo_build_target(None, env_target.as_deref(), workspace_dir.as_deref())
        {
            targets.push(resolved.target);
        }
    }
    if targets.len() > 1
        && clippy_batch::batches_multiple_targets(crate::cargo_front_door::first_cargo_subcommand(
            &args,
        ))
    {
        let paths = SoldrPaths::new()?;
        let feature_args = cargo_feature_flags(&args);
        let mut preps = Vec::with_capacity(targets.len());
        for target in &targets {
            if !clippy_batch::supports_clippy_batch_target(target) {
                return Err(SoldrError::Other(format!(
                    "cannot prepare {target} in a shared multi-target lint environment"
                )));
            }
            preps.push(prepare_target_with_scope(&paths, target, &feature_args, true).await?);
        }
        return clippy_batch::apply_clippy_batch_prep_in(args, &preps, workspace_dir.as_deref());
    }
    let Some(target) = targets.into_iter().next() else {
        // A native host invocation (no `--target`) -- every `soldr lint
        // --host-only` clippy/check/dylint step and every plain `soldr cargo
        // build` -- skipped prep entirely, so openssl-sys never saw the
        // managed OpenSSL and fell back to `openssl-src` or a system
        // pkg-config probe (soldr#4348).
        let paths = SoldrPaths::new()?;
        prepare_native_host_invocation(&paths, &cargo_feature_flags(&args)).await?;
        return Ok(args);
    };
    if !crate::core::is_canonical(&target) {
        return Ok(args);
    }
    let paths = SoldrPaths::new()?;
    let feature_args = cargo_feature_flags(&args);
    let prep = prepare_target(&paths, &target, &feature_args).await?;
    let mut cargo_args = prep.cargo_args.clone();
    if dylint {
        // soldr#4056 / soldr#5766 / ADV-7-08: keep target rustflags
        // target-scoped across both Hop 1 (`cargo dylint`) and Hop 2 (nested
        // `cargo check`) while clearing shadowing ambient globals.
        cargo_args.extend(apply_to_process_target_scoped_with_cargo_args(
            &prep,
            workspace_dir.as_deref(),
        )?);
    } else {
        cargo_args.extend(apply_to_process_with_cargo_args(
            &prep,
            workspace_dir.as_deref(),
        )?);
    }
    Ok(crate::cli_dispatch::insert_cargo_config_args(
        args,
        &cargo_args,
    ))
}

/// Host-side syslib prep for a cargo invocation with no `--target`
/// (soldr#4348): export the managed OpenSSL for the host triple when
/// `openssl-sys` is the sole `links = "openssl"` provider in the graph the
/// caller's features select. The keys are `<HOST>_OPENSSL_*`, which is
/// exactly what openssl-sys reads when `TARGET` is the host triple.
pub(crate) async fn prepare_native_host_invocation(
    paths: &SoldrPaths,
    feature_args: &[String],
) -> Result<(), SoldrError> {
    let mut prep = BlessedPrep::default();
    crate::blessed_build::inject_native_host_overrides(paths, &mut prep, feature_args).await;
    apply_to_process_target_scoped(&prep)
}

/// The `--features` / `-F` / `--all-features` / `--no-default-features` flags
/// (and the feature value) the caller passed, so the links probe can resolve
/// the same graph the build will actually compile (soldr#3270).
pub(crate) fn cargo_feature_flags(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        match arg.as_str() {
            "--all-features" | "--no-default-features" => out.push(arg.clone()),
            "--features" | "-F" => {
                out.push("--features".to_string());
                if let Some(value) = iter.next() {
                    out.push(value.clone());
                }
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--features=") {
                    out.push(format!("--features={value}"));
                } else if let Some(rest) = arg.strip_prefix("-F") {
                    if !rest.is_empty() {
                        let value = rest.strip_prefix('=').unwrap_or(rest);
                        out.push(format!("--features={value}"));
                    }
                }
            }
        }
    }
    out
}

fn cargo_operation_requires_prep(args: &[String]) -> bool {
    matches!(
        crate::cargo_front_door::first_cargo_subcommand(args),
        Some(
            "build" | "check" | "clippy" | "test" | "bench" | "run" | "doc" | "nextest" | "dylint"
        )
    )
}

/// Resolve target-scoped environment values while preserving project flags.
///
/// `apply_to_process` additionally promotes Rust flags into Cargo's encoded
/// highest-precedence form and clears the lower-precedence global variable.
///
/// This function folds any *ambient* `CARGO_ENCODED_RUSTFLAGS` into the target
/// key, which is what lets the target key carry a complete value. Note that it
/// does not follow that the target key is what ends up winning: both callers
/// also export the encoded form afterwards —
/// `apply_to_process` into the process, and
/// `prepare_cmd::apply_blessed_prep_env` into `$GITHUB_ENV` — and
/// `CARGO_ENCODED_RUSTFLAGS` outranks `CARGO_TARGET_<triple>_RUSTFLAGS` in
/// Cargo's precedence order.
///
/// The practical consequence for consumers: a `CARGO_TARGET_*_RUSTFLAGS` set
/// *before* preparation is folded in and survives, but one set *afterwards* is
/// inert, because the exported encoded value already outranks it. Downstream
/// build scripts that want to add a flag after `soldr prepare` must append to
/// `CARGO_ENCODED_RUSTFLAGS` (see zackees/clud#732).
#[cfg(test)]
pub(crate) fn resolved_env(prep: &BlessedPrep) -> Vec<(String, String)> {
    resolved_env_in(prep, None)
}

pub(crate) fn resolved_env_for_workspace(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> Vec<(String, String)> {
    resolved_env_in(prep, workspace_dir)
}

fn resolved_plan_in(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> (TargetEnvPlan, Vec<(String, String)>) {
    let (mut plan, unknown) = TargetEnvPlan::from_raw_entries_lossy(&prep.env);
    if let Some(dir) = workspace_dir {
        let has_ambient_global = EnvKey::Rustflags
            .var()
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
            || EnvKey::CargoEncodedRustflags
                .var()
                .ok()
                .is_some_and(|v| !v.is_empty());
        if !has_ambient_global {
            let mut config_merges: Vec<(String, RustFlags)> = Vec::new();
            for (key, _) in plan.iter() {
                if !is_target_rustflags_key(key) {
                    continue;
                }
                let has_ambient_target = key.var().ok().is_some_and(|v| !v.trim().is_empty());
                if has_ambient_target {
                    continue;
                }
                if let Some(triple) = target_triple_from_rustflags_key(key.name()) {
                    if let Some(cfg_flags) = cargo_config_rustflags_for_target(dir, &triple) {
                        config_merges.push((triple, cfg_flags));
                    }
                }
            }
            for (triple, flags) in config_merges {
                plan.merge_rustflags(EnvFamily::CargoTargetRustflags.target(&triple), &flags);
            }
        }
    }
    let resolved = plan.resolve_with_ambient(|name| name.var().ok());
    (resolved, unknown)
}

fn resolved_env_in(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> Vec<(String, String)> {
    let (resolved, unknown) = resolved_plan_in(prep, workspace_dir);
    let mut pairs = resolved.to_pairs();
    pairs.extend(unknown);
    pairs
}

/// Source that selected a Cargo build target (`ADV-7-12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CargoBuildTargetSource {
    CliArg,
    CargoBuildTargetEnv,
    CargoConfigToml,
}

/// Unified resolved Cargo build target computed once from CLI `--target`,
/// `CARGO_BUILD_TARGET`, and `.cargo/config.toml` `[build].target` (`ADV-7-12`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedCargoBuildTarget {
    pub(crate) target: String,
    pub(crate) source: CargoBuildTargetSource,
}

/// Read `[build].target` from the nearest `.cargo/config.toml` / `.cargo/config`
/// ancestor bounded above `user_home_dir`.
pub(crate) fn cargo_config_build_target(start_dir: &std::path::Path) -> Option<String> {
    let user_home = crate::core::user_home_dir()
        .ok()
        .map(|home| std::fs::canonicalize(&home).unwrap_or(home));
    let current = std::fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
    for dir in current.ancestors() {
        if user_home
            .as_deref()
            .is_some_and(|home| home.starts_with(dir))
        {
            break;
        }
        for relative in [".cargo/config.toml", ".cargo/config"] {
            let Ok(contents) = std::fs::read_to_string(dir.join(relative)) else {
                continue;
            };
            let Ok(value) = toml::from_str::<toml::Value>(&contents) else {
                continue;
            };
            let Some(target) = value.get("build").and_then(|b| b.get("target")) else {
                continue;
            };
            match target {
                toml::Value::String(s) if !s.trim().is_empty() => {
                    return Some(s.trim().to_string());
                }
                toml::Value::Array(arr) if arr.len() == 1 => {
                    if let Some(s) = arr[0].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        return Some(s.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Resolve the effective Cargo build target across CLI `--target`,
/// `CARGO_BUILD_TARGET`, and `.cargo/config.toml` `[build].target` (`ADV-7-12`).
pub(crate) fn resolve_cargo_build_target(
    cli_target: Option<&str>,
    env_target: Option<&str>,
    start_dir: Option<&std::path::Path>,
) -> Option<ResolvedCargoBuildTarget> {
    if let Some(target) = cli_target.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(ResolvedCargoBuildTarget {
            target: target.to_string(),
            source: CargoBuildTargetSource::CliArg,
        });
    }
    if let Some(target) = env_target.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(ResolvedCargoBuildTarget {
            target: target.to_string(),
            source: CargoBuildTargetSource::CargoBuildTargetEnv,
        });
    }
    start_dir
        .and_then(cargo_config_build_target)
        .map(|target| ResolvedCargoBuildTarget {
            target,
            source: CargoBuildTargetSource::CargoConfigToml,
        })
}

fn workspace_dir_for_cargo_args(args: &[String]) -> Option<std::path::PathBuf> {
    let parsed = soldr_core::cargo_args::ParsedCargoInvocation::parse(args);
    if let Some(manifest) = parsed.manifest_path.as_deref() {
        let path = std::path::Path::new(manifest);
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(parent) = parent {
            return Some(if parent.is_absolute() {
                parent.to_path_buf()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| std::path::PathBuf::from("."))
                    .join(parent)
            });
        }
    }
    std::env::current_dir().ok()
}

pub(crate) fn target_triple_from_rustflags_key(key: &str) -> Option<String> {
    let segment = key
        .strip_prefix("CARGO_TARGET_")?
        .strip_suffix("_RUSTFLAGS")?;
    if let Some(&canonical) = crate::core::CANONICAL_TARGETS
        .iter()
        .find(|triple| triple.replace('-', "_").to_ascii_uppercase() == segment)
    {
        return Some(canonical.to_string());
    }
    let lowered = segment.to_ascii_lowercase().replace('_', "-");
    // ADV-7-09: preserve underscore-bearing Rust architectures and ABIs
    // (`x86_64`, `x86_64h`, `aarch64_be`, `arm64_32`, `thumbv8m.{base,main}`).
    let mut restored = if let Some(rest) = lowered.strip_prefix("x86-64h-") {
        format!("x86_64h-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("x86-64-") {
        format!("x86_64-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("aarch64-be-") {
        format!("aarch64_be-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("arm64-32-") {
        format!("arm64_32-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("thumbv8m-base-") {
        format!("thumbv8m.base-{rest}")
    } else if let Some(rest) = lowered.strip_prefix("thumbv8m-main-") {
        format!("thumbv8m.main-{rest}")
    } else {
        lowered
    };
    if let Some(prefix) = restored.strip_suffix("-gnu-ilp32") {
        restored = format!("{prefix}-gnu_ilp32");
    }
    Some(restored)
}

fn parse_toml_rustflags_value(value: &toml::Value) -> Option<RustFlags> {
    match value {
        toml::Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| RustFlags::from_whitespace(trimmed))
        }
        toml::Value::Array(values) => {
            // ADV-7-07: keep array elements structured via `from_argv` so
            // space-bearing flags (`["--remap-path-prefix", "/my wt=/src"]`)
            // are NEVER flattened through whitespace splitting.
            let tokens: Vec<String> = values
                .iter()
                .filter_map(toml::Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            (!tokens.is_empty()).then(|| RustFlags::from_argv(tokens))
        }
        _ => None,
    }
}

fn cargo_config_rustflags_for_target(
    start_dir: &std::path::Path,
    target_triple: &str,
) -> Option<RustFlags> {
    let user_home = crate::core::user_home_dir()
        .ok()
        .map(|home| std::fs::canonicalize(&home).unwrap_or(home));
    let current = std::fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
    for dir in current.ancestors() {
        if user_home
            .as_deref()
            .is_some_and(|home| home.starts_with(dir))
        {
            break;
        }
        for relative in [".cargo/config.toml", ".cargo/config"] {
            let Ok(contents) = std::fs::read_to_string(dir.join(relative)) else {
                continue;
            };
            let Ok(value) = toml::from_str::<toml::Value>(&contents) else {
                continue;
            };
            if let Some(flags) = value
                .get("target")
                .and_then(|targets| targets.get(target_triple))
                .and_then(|entry| entry.get("rustflags"))
                .and_then(parse_toml_rustflags_value)
            {
                return Some(flags);
            }
            if let Some(flags) = value
                .get("build")
                .and_then(|build| build.get("rustflags"))
                .and_then(parse_toml_rustflags_value)
            {
                return Some(flags);
            }
        }
    }
    None
}

/// Resolve every key before changing process state so an invalid plan
/// cannot leave the caller with a partially installed toolchain.
pub(crate) fn apply_plan_env(entries: &[(String, String)]) -> Result<(), SoldrError> {
    let plan = TargetEnvPlan::from_raw_entries(entries)?;
    plan.apply_to_process();
    Ok(())
}

/// Policy for ambient global `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS` when
/// applying target-scoped rustflags (`ADV-7-07`, `ADV-7-08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AmbientGlobalRustflagsAction {
    /// No `CARGO_TARGET_<T>_RUSTFLAGS` entries: leave ambient globals alone.
    LeaveGlobalsUntouched,
    /// Clear global `RUSTFLAGS` + `CARGO_ENCODED_RUSTFLAGS` so Cargo honors
    /// `CARGO_TARGET_<T>_RUSTFLAGS` (and any `--config target.<t>.rustflags`).
    ClearGlobalsForTargetScoped,
    /// Single-target process-env-only surface with space-bearing tokens:
    /// promote lossless `\x1f` `CARGO_ENCODED_RUSTFLAGS` and clear `RUSTFLAGS`
    /// plus the lossy `CARGO_TARGET_<T>_RUSTFLAGS` key.
    PromoteSpaceBearingEncoded,
}

fn validate_unknown_entries(unknown: &[(String, String)]) -> Result<(), SoldrError> {
    if !unknown.is_empty() {
        let _ = TargetEnvPlan::from_raw_entries(unknown)?;
    }
    Ok(())
}

fn apply_resolved_plan(
    resolved: &TargetEnvPlan,
    unknown: &[(String, String)],
    allow_cargo_config_args: bool,
) -> Result<Vec<String>, SoldrError> {
    validate_unknown_entries(unknown)?;
    let deliveries = resolved.target_rustflags_deliveries();
    let has_space_bearing = deliveries
        .iter()
        .any(|d| matches!(d, CargoRustflagsDelivery::SpaceBearing { .. }));

    let action = if deliveries.is_empty() {
        AmbientGlobalRustflagsAction::LeaveGlobalsUntouched
    } else if has_space_bearing && !allow_cargo_config_args && deliveries.len() == 1 {
        AmbientGlobalRustflagsAction::PromoteSpaceBearingEncoded
    } else {
        AmbientGlobalRustflagsAction::ClearGlobalsForTargetScoped
    };

    let mut extra_cargo_args = Vec::new();
    match action {
        AmbientGlobalRustflagsAction::LeaveGlobalsUntouched => {
            resolved.apply_to_process();
        }
        AmbientGlobalRustflagsAction::PromoteSpaceBearingEncoded => {
            // Apply all non-target-rustflags entries first, then emit lossless
            // CARGO_ENCODED_RUSTFLAGS (`\x1f`) and clear RUSTFLAGS + lossy target key.
            for (key, value) in resolved.iter() {
                if !is_target_rustflags_key(key) {
                    key.set_var(value.render_for(key));
                }
            }
            if let Some(CargoRustflagsDelivery::SpaceBearing {
                key, encoded_0x1f, ..
            }) = deliveries.first()
            {
                EnvName::Target(key.clone()).remove_var();
                EnvKey::Rustflags.remove_var();
                EnvKey::CargoEncodedRustflags.set_var(encoded_0x1f);
            }
        }
        AmbientGlobalRustflagsAction::ClearGlobalsForTargetScoped => {
            // Apply every non-space-bearing entry directly; for space-bearing
            // target rustflags, carry via target-scoped `--config target.<t>.rustflags=[...]`
            // and unset the lossy `CARGO_TARGET_<T>_RUSTFLAGS` env var.
            for (key, value) in resolved.iter() {
                let space_bearing_entry = deliveries.iter().find_map(|d| match d {
                    CargoRustflagsDelivery::SpaceBearing {
                        key: delivery_key,
                        argv,
                        ..
                    } if EnvName::Target(delivery_key.clone()) == *key => Some(argv),
                    _ => None,
                });
                if let Some(argv) = space_bearing_entry {
                    if let Some(triple) = target_triple_from_rustflags_key(key.name()) {
                        key.remove_var();
                        extra_cargo_args.push("--config".to_string());
                        extra_cargo_args.push(format!(
                            "target.{triple}.rustflags={}",
                            format_toml_string_array(argv)
                        ));
                    } else {
                        key.set_var(value.render_for(key));
                    }
                } else {
                    key.set_var(value.render_for(key));
                }
            }
            // soldr#5766 (META-02 / LINT-08) & ADV-7-08: ambient `RUSTFLAGS`
            // and `CARGO_ENCODED_RUSTFLAGS` were already folded into every
            // target rustflags entry above. Clear both globals so Cargo never
            // shadows `CARGO_TARGET_<T>_RUSTFLAGS`.
            EnvKey::CargoEncodedRustflags.remove_var();
            EnvKey::Rustflags.remove_var();
        }
    }
    Ok(extra_cargo_args)
}

pub(crate) fn apply_to_process(prep: &BlessedPrep) -> Result<(), SoldrError> {
    let cwd = std::env::current_dir().ok();
    apply_to_process_in(prep, cwd.as_deref())
}

pub(crate) fn apply_to_process_in(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> Result<(), SoldrError> {
    let (resolved, unknown) = resolved_plan_in(prep, workspace_dir);
    let _ = apply_resolved_plan(&resolved, &unknown, false)?;
    crate::prepend_path_dirs_to_env(&prep.path_prefix());
    Ok(())
}

pub(crate) fn apply_to_process_with_cargo_args(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> Result<Vec<String>, SoldrError> {
    let (resolved, unknown) = resolved_plan_in(prep, workspace_dir);
    let extra_args = apply_resolved_plan(&resolved, &unknown, true)?;
    crate::prepend_path_dirs_to_env(&prep.path_prefix());
    Ok(extra_args)
}

/// Apply target-scoped environment variables (`CARGO_TARGET_<triple>_RUSTFLAGS`)
/// and clear shadowing ambient `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS` once
/// folded into target keys (`soldr#4056`, `ADV-7-08`).
pub(crate) fn apply_to_process_target_scoped(prep: &BlessedPrep) -> Result<(), SoldrError> {
    let cwd = std::env::current_dir().ok();
    apply_to_process_target_scoped_in(prep, cwd.as_deref())
}

pub(crate) fn apply_to_process_target_scoped_in(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> Result<(), SoldrError> {
    let (resolved, unknown) = resolved_plan_in(prep, workspace_dir);
    let _ = apply_resolved_plan(&resolved, &unknown, false)?;
    crate::prepend_path_dirs_to_env(&prep.path_prefix());
    Ok(())
}

pub(crate) fn apply_to_process_target_scoped_with_cargo_args(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> Result<Vec<String>, SoldrError> {
    let (resolved, unknown) = resolved_plan_in(prep, workspace_dir);
    let extra_args = apply_resolved_plan(&resolved, &unknown, true)?;
    crate::prepend_path_dirs_to_env(&prep.path_prefix());
    Ok(extra_args)
}

pub(crate) fn insert_args_before_separator(args: &mut Vec<String>, extra: Vec<String>) {
    let insertion = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    args.splice(insertion..insertion, extra);
}

pub(crate) fn resolve_prepare_targets(
    target: &str,
    exporting_environment: bool,
) -> Result<Vec<String>, SoldrError> {
    let targets = match crate::prepare_cmd::parse_target_arg(target)? {
        crate::prepare_cmd::ParsedTargetArg::All => {
            crate::cargo_metadata_soldr::resolve_all_targets()?
        }
        crate::prepare_cmd::ParsedTargetArg::Explicit(inputs) => inputs
            .into_iter()
            .map(|input| {
                crate::target_alias::resolve_soldr_target(&input)
                    .map(|resolved| resolved.rust_triple.triple())
                    .map_err(|error| {
                        error.into_soldr_error(crate::target_alias::TargetSurface::Prepare)
                    })
            })
            .collect::<Result<Vec<_>, _>>()?,
    };
    if targets.len() > 1 && exporting_environment {
        return Err(SoldrError::Other(
            "soldr prepare cannot export multiple target lifecycles to one GitHub environment \
             file; prepare each target in its own job, or invoke soldr build/clippy/test with \
             the selected target"
                .to_string(),
        ));
    }
    Ok(targets)
}

#[cfg(test)]
pub(crate) fn encoded_rustflags_for_prep(prep: &BlessedPrep) -> Option<String> {
    encoded_rustflags_for_prep_in(prep, None)
}

pub(crate) fn encoded_rustflags_for_prep_in(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> Option<String> {
    let (resolved, _) = resolved_plan_in(prep, workspace_dir);
    let (_, flags) = resolved.target_rustflags_entry()?;
    Some(flags.to_encoded_0x1f())
}

pub(crate) fn plan(target: &str) -> Result<TargetPlan, SoldrError> {
    plan_for_host(target, crate::pyo3_detect::host_triple())
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn plan_for_host(target: &str, _host: &str) -> Result<TargetPlan, SoldrError> {
    let attrs = classify_target(target)?;
    let triple = attrs.target;
    let canonical = crate::core::CANONICAL_TARGET_TRIPLES.contains(&triple);
    let canonical_alias =
        crate::target_alias::CANONICAL_ALIASES
            .iter()
            .find_map(|(alias, candidate)| {
                (*candidate == triple.as_str()).then(|| (*alias).to_string())
            });

    let (toolchain, platform, keys): (ToolchainPlan, PlatformPlan, Vec<String>) =
        match (triple.os, triple.env) {
            (Os::Windows, Env::Msvc) => (
                ToolchainPlan {
                    family: "windows-msvc",
                    c_compiler: "clang-cl",
                    cxx_compiler: "clang-cl",
                    linker: "lld-link",
                    archiver: "llvm-lib",
                },
                PlatformPlan {
                    kind: "windows-sdk",
                    provider: "soldr-toolchain",
                    identity: format!("windows-msvc/{target}"),
                    root_env: Some(EnvKey::XwinCacheDir.name()),
                },
                vec![
                    EnvFamily::Ar.target_underscored(target).name().to_owned(),
                    EnvFamily::Cc.target_underscored(target).name().to_owned(),
                    EnvFamily::Cxxflags
                        .target_underscored(target)
                        .name()
                        .to_owned(),
                    EnvFamily::Cxx.target_underscored(target).name().to_owned(),
                    EnvFamily::CargoTargetLinker
                        .target(target)
                        .name()
                        .to_owned(),
                    EnvFamily::CargoTargetRustflags
                        .target(target)
                        .name()
                        .to_owned(),
                    EnvFamily::Cflags
                        .target_underscored(target)
                        .name()
                        .to_owned(),
                    EnvKey::XwinCacheDir.name().to_owned(),
                ],
            ),
            (Os::MacOs, Env::None) => (
                ToolchainPlan {
                    family: "apple-darwin",
                    c_compiler: "clang",
                    cxx_compiler: "clang++",
                    linker: "clang",
                    archiver: "llvm-ar",
                },
                PlatformPlan {
                    kind: "apple-sdk",
                    provider: "soldr-toolchain",
                    identity: format!("apple-darwin/{target}"),
                    root_env: Some(EnvKey::Sdkroot.name()),
                },
                vec![
                    EnvFamily::Ar.target_underscored(target).name().to_owned(),
                    EnvFamily::Cc.target_underscored(target).name().to_owned(),
                    EnvFamily::Cxxflags
                        .target_underscored(target)
                        .name()
                        .to_owned(),
                    EnvFamily::Cxx.target_underscored(target).name().to_owned(),
                    EnvFamily::CargoTargetLinker
                        .target(target)
                        .name()
                        .to_owned(),
                    EnvFamily::CargoTargetRustflags
                        .target(target)
                        .name()
                        .to_owned(),
                    EnvFamily::Cflags
                        .target_underscored(target)
                        .name()
                        .to_owned(),
                    EnvKey::Sdkroot.name().to_owned(),
                ],
            ),
            (Os::Linux, Env::Gnu) => (
                ToolchainPlan {
                    family: "linux-gnu",
                    c_compiler: "managed gcc",
                    cxx_compiler: "managed g++",
                    linker: "managed gcc",
                    archiver: "managed ar",
                },
                PlatformPlan {
                    kind: "gnu-linux-sysroot",
                    provider: "soldr-toolchain",
                    identity: format!(
                        "gnu-linux-toolchain/{}/{target}",
                        crate::fetch::gnu_linux_toolchain::GNU_LINUX_TOOLCHAIN_VERSION
                    ),
                    root_env: Some(EnvKey::SoldrGnuLinuxToolchainRoot.name()),
                },
                {
                    let mut keys = crate::fetch::gnu_linux_toolchain::env_keys_for_target(target);
                    keys.push(
                        EnvFamily::CargoTargetRustflags
                            .target(target)
                            .name()
                            .to_owned(),
                    );
                    keys
                },
            ),
            (Os::Linux, Env::Musl) => (
                ToolchainPlan {
                    family: "linux-musl",
                    c_compiler: "managed gcc",
                    cxx_compiler: "managed g++",
                    linker: "managed gcc",
                    archiver: "managed ar",
                },
                PlatformPlan {
                    kind: "musl-linux-sysroot",
                    provider: "soldr-toolchain",
                    identity: format!(
                        "musl-linux-toolchain/{}/{target}",
                        crate::fetch::musl_linux_toolchain::MUSL_LINUX_TOOLCHAIN_VERSION
                    ),
                    root_env: Some(EnvKey::SoldrMuslLinuxToolchainRoot.name()),
                },
                {
                    let mut keys = crate::fetch::musl_linux_toolchain::env_keys_for_target(target);
                    keys.push(
                        EnvFamily::CargoTargetRustflags
                            .target(target)
                            .name()
                            .to_owned(),
                    );
                    keys
                },
            ),
            (Os::Windows, Env::Gnu) => (
                ToolchainPlan {
                    family: "windows-gnu",
                    c_compiler: "gcc",
                    cxx_compiler: "g++",
                    linker: "gcc",
                    archiver: "ar",
                },
                PlatformPlan {
                    kind: "mingw-sysroot",
                    provider: "soldr-toolchain",
                    identity: format!("windows-gnu/{target}"),
                    root_env: Some("MINGW_W64_GCC_ROOT"),
                },
                Vec::new(),
            ),
            _ => {
                return Err(SoldrError::UnsupportedPlatform(format!(
                    "no blessed target plan for `{target}`"
                )))
            }
        };

    let keys = keys
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(TargetPlan {
        schema_version: TARGET_PLAN_SCHEMA_VERSION,
        canonical,
        canonical_target: target.to_string(),
        canonical_alias,
        cache_identity: platform.identity.clone(),
        toolchain,
        platform,
        environment: EnvironmentPlan {
            path_prepend: true,
            keys,
        },
        supported_operations: if canonical && triple == TargetTriple::X86_64_PC_WINDOWS_GNU {
            // The canonical GNU target has compiler, linker, sysroot, and
            // native replay coverage. It deliberately has no GNU-compatible
            // Python sysroot, so PEP 517 surfaces must not be advertised.
            vec![
                "prepare",
                "build",
                "clippy",
                "test-no-run",
                "nextest-archive",
            ]
        } else if canonical {
            vec![
                "prepare",
                "build",
                "clippy",
                "test-no-run",
                "nextest-archive",
                "pep517-wheel",
                "pep517-sdist",
            ]
        } else {
            Vec::new()
        },
    })
}

#[cfg(test)]
fn merge_flag_values(required: &str, existing: Option<&str>, global: Option<&str>) -> String {
    let mut merged = RustFlags::from_whitespace(required);
    if let Some(existing) = existing {
        merged.merge(&RustFlags::from_whitespace(existing));
    }
    if let Some(global) = global {
        merged.merge(&RustFlags::from_whitespace(global));
    }
    merged.to_whitespace_lossy()
}

#[cfg(test)]
fn merge_encoded_rustflags(
    encoded: &str,
    required: &str,
    target: Option<&str>,
    global: Option<&str>,
) -> String {
    let mut merged = RustFlags::from_encoded_0x1f(encoded);
    merged.merge(&RustFlags::from_whitespace(required));
    if let Some(target) = target {
        merged.merge(&RustFlags::from_whitespace(target));
    }
    if let Some(global) = global {
        merged.merge(&RustFlags::from_whitespace(global));
    }
    merged.to_encoded_0x1f()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod link_self_contained_tests;

#[cfg(test)]
mod adv_7_tests {
    use super::*;

    #[test]
    fn adv_7_08_apply_to_process_target_scoped_clears_shadowing_ambient_globals() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let target_key = EnvFamily::CargoTargetRustflags.target("x86_64-unknown-linux-gnu");
        let _g_target = crate::EnvVarGuard::remove(&target_key);
        let _g_rustflags = crate::EnvVarGuard::set(EnvKey::Rustflags, "-D warnings");
        let _g_encoded =
            crate::EnvVarGuard::set(EnvKey::CargoEncodedRustflags, "--cfg\u{1f}tokio_unstable");

        let mut prep = BlessedPrep::default();
        prep.env.push((
            target_key.name().to_string(),
            "-C link-arg=--sysroot=/catalogue/sysroot".to_string(),
        ));

        apply_to_process_target_scoped_in(&prep, None).expect("apply target-scoped prep");
        assert!(
            EnvKey::Rustflags.get_os().is_none(),
            "ADV-7-08: ambient RUSTFLAGS must be cleared so Cargo honors CARGO_TARGET_*_RUSTFLAGS"
        );
        assert!(
            EnvKey::CargoEncodedRustflags.get_os().is_none(),
            "ADV-7-08: ambient CARGO_ENCODED_RUSTFLAGS must be cleared so Cargo honors CARGO_TARGET_*_RUSTFLAGS"
        );
        let target_val = target_key.var().expect("target rustflags set");
        assert!(target_val.contains("--sysroot=/catalogue/sysroot"), "{target_val}");
        assert!(target_val.contains("--cfg tokio_unstable"), "{target_val}");
        assert!(target_val.contains("-D warnings"), "{target_val}");
    }

    #[test]
    fn adv_7_07_space_bearing_rustflags_use_encoded_or_config_array_without_corruption() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let target_key = EnvFamily::CargoTargetRustflags.target("x86_64-unknown-linux-gnu");
        let _g_target = crate::EnvVarGuard::remove(&target_key);
        let _g_rustflags = crate::EnvVarGuard::remove(EnvKey::Rustflags);
        let _g_encoded = crate::EnvVarGuard::set(
            EnvKey::CargoEncodedRustflags,
            "--cfg\u{1f}foo=\"a b\"",
        );

        let mut prep = BlessedPrep::default();
        prep.env.push((
            target_key.name().to_string(),
            "-C link-arg=--sysroot=/tmp/my soldr/sysroot".to_string(),
        ));

        // Process-env-only path preserves spaces via CARGO_ENCODED_RUSTFLAGS.
        apply_to_process_in(&prep, None).expect("apply_to_process_in");
        let encoded = EnvKey::CargoEncodedRustflags
            .var()
            .expect("ADV-7-07: space-bearing flags must be carried in CARGO_ENCODED_RUSTFLAGS");
        let tokens: Vec<_> = encoded.split('\u{1f}').collect();
        assert!(
            tokens
                .windows(2)
                .any(|p| p == ["-C", "link-arg=--sysroot=/tmp/my soldr/sysroot"]),
            "space-bearing sysroot corrupted: {tokens:?}"
        );
        assert!(
            tokens.windows(2).any(|p| p == ["--cfg", "foo=\"a b\""]),
            "space-bearing --cfg corrupted: {tokens:?}"
        );
        assert!(
            target_key.get_os().is_none(),
            "lossy CARGO_TARGET_*_RUSTFLAGS must not be left set alongside space-bearing encoded flags"
        );

        // Cargo-args path emits target-scoped `--config target.<t>.rustflags=[...]` and clears globals.
        EnvKey::CargoEncodedRustflags.set_var("--cfg\u{1f}foo=\"a b\"");
        let cargo_args =
            apply_to_process_with_cargo_args(&prep, None).expect("apply with cargo args");
        assert!(EnvKey::CargoEncodedRustflags.get_os().is_none());
        assert!(EnvKey::Rustflags.get_os().is_none());
        assert!(
            cargo_args.iter().any(|arg| {
                arg.starts_with("target.x86_64-unknown-linux-gnu.rustflags=[")
                    && arg.contains("link-arg=--sysroot=/tmp/my soldr/sysroot")
                    && arg.contains("foo=\\\"a b\\\"")
            }),
            "expected lossless target.<t>.rustflags TOML array, got: {cargo_args:?}"
        );
    }

    #[test]
    fn adv_7_09_target_triple_from_rustflags_key_preserves_underscore_arches() {
        assert_eq!(
            target_triple_from_rustflags_key("CARGO_TARGET_AARCH64_BE_UNKNOWN_LINUX_GNU_RUSTFLAGS")
                .as_deref(),
            Some("aarch64_be-unknown-linux-gnu")
        );
        assert_eq!(
            target_triple_from_rustflags_key("CARGO_TARGET_X86_64H_APPLE_DARWIN_RUSTFLAGS")
                .as_deref(),
            Some("x86_64h-apple-darwin")
        );
        assert_eq!(
            target_triple_from_rustflags_key("CARGO_TARGET_ARM64_32_APPLE_WATCHOS_RUSTFLAGS")
                .as_deref(),
            Some("arm64_32-apple-watchos")
        );
        assert_eq!(
            target_triple_from_rustflags_key("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS")
                .as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
    }

    #[test]
    fn adv_7_12_resolve_cargo_build_target_reads_cargo_config_toml() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        std::fs::create_dir_all(tmp.path().join(".cargo")).expect("mkdir .cargo");
        std::fs::write(
            tmp.path().join(".cargo/config.toml"),
            "[build]\ntarget = \"x86_64-unknown-linux-gnu\"\n",
        )
        .expect("write config");
        let resolved = resolve_cargo_build_target(None, None, Some(tmp.path()))
            .expect("must read [build].target from .cargo/config.toml");
        assert_eq!(resolved.target, "x86_64-unknown-linux-gnu");
        assert_eq!(resolved.source, CargoBuildTargetSource::CargoConfigToml);
    }
}

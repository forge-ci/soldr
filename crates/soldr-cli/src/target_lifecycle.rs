//! One authoritative lifecycle for soldr's canonical cross targets.
//!
//! Every compiling surface calls [`prepare_target`].  This keeps compiler,
//! linker, SDK/sysroot, Rust standard-library, environment merging, and
//! machine-readable capabilities keyed only by the requested target triple.

use std::collections::BTreeSet;

use crate::blessed_build::BlessedPrep;
use crate::core::{
    is_target_rustflags_key, Env, EnvFamily, EnvKey, Os, RustFlags, SoldrError, SoldrPaths,
    TargetEnvPlan, TargetSpec, TargetTriple,
};
use crate::prepare_cmd::classify_target;

pub(crate) mod clippy_batch;
mod gnu_bundle;
mod musl_bundle;
mod plan;
mod rustflags_apply;
use crate::platform::sync::Mutex;
#[cfg(test)]
use gnu_bundle::gnu_bundle_host_message;
use gnu_bundle::{decide_gnu_bundle, GnuBundleDecision};
use musl_bundle::{decide_musl_bundle, MuslBundleDecision};
pub(crate) use plan::plan;
#[cfg(test)]
use plan::plan_for_host;
pub(crate) use rustflags_apply::target_triple_from_rustflags_key;
use rustflags_apply::{apply_resolved_plan, cargo_config_rustflags_for_target};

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
        // soldr#3771 + ALSA/XCB overlays: layer glibc-2.17 companion syslibs
        // onto the conda sysroot (non-fatal on miss).
        gnu_bundle::apply_gnu_sysroot_overlays(paths, target_triple, &mut env, &mut prep).await;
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
    if crate::dylint_library_cache::is_nested_library_build(&args) {
        // Dylint lint libraries are host-native `rustc_private` cdylibs linked
        // via `dylint-link` -> system `cc`; never inject catalogue target
        // sysroot / `-C link-self-contained=no` flags into them.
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
                toml::Value::String(_)
                | toml::Value::Integer(_)
                | toml::Value::Float(_)
                | toml::Value::Boolean(_)
                | toml::Value::Datetime(_)
                | toml::Value::Array(_)
                | toml::Value::Table(_) => {}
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

/// Resolve every key before changing process state so an invalid plan
/// cannot leave the caller with a partially installed toolchain.
pub(crate) fn apply_plan_env(entries: &[(String, String)]) -> Result<(), SoldrError> {
    let plan = TargetEnvPlan::from_raw_entries(entries)?;
    plan.apply_to_process();
    Ok(())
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
mod adv_7_tests;

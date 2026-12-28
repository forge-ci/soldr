//! One authoritative lifecycle for soldr's canonical cross targets.
//!
//! Every compiling surface calls [`prepare_target`].  This keeps compiler,
//! linker, SDK/sysroot, Rust standard-library, environment merging, and
//! machine-readable capabilities keyed only by the requested target triple.

use std::collections::BTreeSet;

use serde::Serialize;

use crate::blessed_build::BlessedPrep;
use crate::core::{EnvKey, EnvName, SoldrError, SoldrPaths};
use crate::prepare_cmd::{classify_target, TargetAbi, TargetOs};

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
pub(crate) fn provision_target_toolchain(target: &str) -> Result<(), SoldrError> {
    use std::sync::OnceLock;
    static PROVISIONED: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();

    let base = crate::target_alias::split_glibc_floor(target).map_or(target, |(base, _)| base);
    if classify_target(base).is_err() || base == crate::pyo3_detect::host_triple() {
        return Ok(());
    }
    let provisioned = PROVISIONED.get_or_init(|| Mutex::new(BTreeSet::new()));
    if provisioned.lock().contains(base) {
        return Ok(());
    }
    crate::toolchain_readiness::ensure_pinned_toolchain_installed()?;
    crate::prepare_cmd::rustup_add_target(base)?;
    provisioned.lock().insert(base.to_string());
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
    let host = crate::pyo3_detect::host_triple();
    provision_target_toolchain(target)?;
    let mut prep = crate::blessed_build::prepare(paths, base, feature_args).await?;

    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Linux
        && attrs.os == TargetOs::Windows
        && attrs.abi == Some(TargetAbi::Msvc)
        && prep.xwin_cache_dir.is_none()
    {
        // soldr#2519: the blessed cache is the only MSVC path now, so
        // failing to materialize it is terminal rather than a nudge toward
        // cargo-xwin's unpinned live download.
        return Err(SoldrError::Other(format!(
            "blessed MSVC SDK preparation did not produce an xwin cache for {target}"
        )));
    }

    if attrs.os == TargetOs::Darwin && target != host && prep.sdkroot.is_none() {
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
        && attrs.os == TargetOs::Linux
    {
        return Err(SoldrError::UnsupportedPlatform(
            windows_linux_guard_message(target, attrs.abi),
        ));
    }

    let target_wants_catalogue_gnu =
        attrs.os == TargetOs::Linux && attrs.abi == Some(TargetAbi::Gnu);
    let gnu_uses_catalogue_toolchain = if target_wants_catalogue_gnu {
        match decide_gnu_bundle(
            crate::fetch::catalogue_linux_host::current_host_fitness(
                crate::fetch::catalogue_linux_host::GNU_BUNDLE_HOST,
            ),
            host,
            target,
            base,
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
    let target_wants_catalogue_musl =
        attrs.os == TargetOs::Linux && attrs.abi == Some(TargetAbi::Musl);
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
        let suffix = base.replace('-', "_");
        let upper = suffix.to_ascii_uppercase();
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
        let sysroot = toolchain.sysroot.to_string_lossy().into_owned();
        env.push((
            format!("CARGO_TARGET_{upper}_RUSTFLAGS"),
            format!("-C link-arg=--sysroot={sysroot}"),
        ));
        // soldr#3771: the conda glibc 2.17 sysroot has no libuuid. Layer the
        // catalogue bundle onto it; a miss is logged, never fatal.
        match crate::fetch::libuuid_sysroot::ensure_libuuid_sysroot(paths, base).await {
            Ok(root) => crate::fetch::libuuid_sysroot::overlay_env(&mut env, base, &root),
            Err(err) => eprintln!("soldr: managed libuuid unavailable for {base}: {err}"),
        }
        if batch {
            clippy_batch::scope_linux_bundle_env(&mut env, base);
        }
        prep.env.extend(env);
        prep.env = coalesce_prep_env(&prep.env);
        add_link_self_contained_flag(&mut prep, base, &upper);
    } else if musl_uses_catalogue_toolchain {
        let suffix = base.replace('-', "_");
        let upper = suffix.to_ascii_uppercase();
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
        let sysroot = toolchain.sysroot.to_string_lossy().into_owned();
        env.push((
            format!("CARGO_TARGET_{upper}_RUSTFLAGS"),
            format!("-C link-arg=--sysroot={sysroot}"),
        ));
        if batch {
            clippy_batch::scope_linux_bundle_env(&mut env, base);
        }
        prep.env.extend(env);
        prep.env = coalesce_prep_env(&prep.env);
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
fn windows_linux_guard_message(target: &str, abi: Option<TargetAbi>) -> String {
    let root_cause = format!(
        concat!(
            "Windows-hosted cross-builds for `{target}` are not supported: the ",
            "catalogue toolchain for Linux targets ships Linux ELF compilers ",
            "that cannot execute on Windows (soldr#2437)."
        ),
        target = target
    );
    match abi {
        Some(TargetAbi::Gnu) => format!(
            concat!(
                "{root_cause} Use `soldr build --target {target}`, which ",
                "delegates GNU/Linux targets to Docker Linux automatically ",
                "(soldr#2319) and needs a running Linux Docker engine. You are ",
                "seeing this because `soldr prepare` does not delegate, or ",
                "because delegation is disabled."
            ),
            root_cause = root_cause,
            target = target
        ),
        _ => format!(
            concat!(
                "{root_cause} Unlike GNU/Linux targets, musl is not delegated ",
                "to Docker Linux, so there is no Windows-hosted path: build on ",
                "a Linux host. If the ABI is not load-bearing, ",
                "`soldr build --target {gnu_target}` works from Windows today ",
                "(soldr#2319)."
            ),
            root_cause = root_cause,
            gnu_target = target.replace("-musl", "-gnu")
        ),
    }
}

fn add_link_self_contained_flag(prep: &mut BlessedPrep, base: &str, upper: &str) {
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
    if supports_link_self_contained(base) {
        let key = format!("CARGO_TARGET_{upper}_RUSTFLAGS");
        if let Some((_, flags)) = prep.env.iter_mut().find(|(name, _)| name == &key) {
            flags.push_str(" -C link-self-contained=no");
        } else {
            prep.env
                .push((key, "-C link-self-contained=no".to_string()));
        }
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
fn supports_link_self_contained(base_triple: &str) -> bool {
    crate::core::TargetTriple::from_triple(base_triple).ok()
        == Some(crate::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU)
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
    if dylint {
        // soldr#4056 / soldr#5766: keep target rustflags target-scoped across
        // both Hop 1 (`cargo dylint`) and Hop 2 (nested `cargo check`).
        apply_to_process_target_scoped_in(&prep, workspace_dir.as_deref())?;
    } else {
        apply_to_process_in(&prep, workspace_dir.as_deref())?;
    }
    Ok(crate::cli_dispatch::insert_cargo_config_args(
        args,
        &prep.cargo_args,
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

/// The `--features` / `--all-features` / `--no-default-features` flags (and
/// the `--features` value) the caller passed, so the links probe can resolve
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
            "--features" => {
                out.push(arg.clone());
                if let Some(value) = iter.next() {
                    out.push(value.clone());
                }
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--features=") {
                    out.push(format!("--features={value}"));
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
pub(crate) fn resolved_env(prep: &BlessedPrep) -> Vec<(String, String)> {
    resolved_env_in(prep, None)
}

fn resolved_env_in(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> Vec<(String, String)> {
    coalesce_prep_env(&prep.env)
        .into_iter()
        .map(|(key, required)| {
            let value = if let Some(global_key) = flag_global_key(&key) {
                let existing = EnvName::parse(&key)
                    .and_then(|key| key.var().ok())
                    .filter(|value| !value.trim().is_empty());
                let mut global = global_key
                    .var()
                    .ok()
                    .filter(|value| !value.trim().is_empty());
                if global_key == EnvKey::Rustflags {
                    if let Some(encoded) = crate::core::EnvKey::CargoEncodedRustflags
                        .var()
                        .ok()
                        .filter(|value| !value.is_empty())
                    {
                        let decoded = encoded.replace('\u{1f}', " ");
                        global = Some(merge_flag_values(
                            global.as_deref().unwrap_or(""),
                            None,
                            Some(&decoded),
                        ));
                    }
                }
                let config_flags =
                    if existing.is_none() && global.is_none() && is_target_rustflags_key(&key) {
                        workspace_dir.and_then(|dir| {
                            let triple = target_triple_from_rustflags_key(&key)?;
                            cargo_config_rustflags_for_target(dir, &triple)
                        })
                    } else {
                        None
                    };
                merge_flag_values(
                    &required,
                    existing.as_deref().or(config_flags.as_deref()),
                    global.as_deref(),
                )
            } else {
                required
            };
            (key, value)
        })
        .collect()
}

/// Coalesce duplicate entries in `BlessedPrep.env` while preserving order
/// (soldr#5766, META-03): flag-family keys (`CARGO_TARGET_*_RUSTFLAGS`,
/// `CFLAGS_*`, `CXXFLAGS_*`) merge their values instead of overwriting or
/// dropping entries via `.find()`.
fn coalesce_prep_env(entries: &[(String, String)]) -> Vec<(String, String)> {
    let mut coalesced: Vec<(String, String)> = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        if let Some((_, existing)) = coalesced.iter_mut().find(|(name, _)| name == key) {
            if flag_global_key(key).is_some() {
                let trimmed = value.trim();
                if !trimmed.is_empty() && !existing.contains(trimmed) {
                    if !existing.is_empty() {
                        existing.push(' ');
                    }
                    existing.push_str(trimmed);
                }
            } else {
                existing.clone_from(value);
            }
        } else {
            coalesced.push((key.clone(), value.clone()));
        }
    }
    coalesced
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

fn target_triple_from_rustflags_key(key: &str) -> Option<String> {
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
    Some(if let Some(rest) = lowered.strip_prefix("x86-64-") {
        format!("x86_64-{rest}")
    } else {
        lowered
    })
}

fn cargo_config_rustflags_for_target(
    start_dir: &std::path::Path,
    target_triple: &str,
) -> Option<String> {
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
        let found = crate::blessed_build::cargo_config_rustflags(dir, target_triple);
        if let Some(flags) = found.into_iter().next() {
            return Some(flags);
        }
    }
    None
}

/// Resolve every key before changing process state so an invalid plan
/// cannot leave the caller with a partially installed toolchain.
pub(crate) fn apply_plan_env(entries: &[(String, String)]) -> Result<(), SoldrError> {
    let typed = entries
        .iter()
        .map(|(name, value)| EnvName::from_plan(name).map(|key| (key, value)))
        .collect::<Result<Vec<_>, _>>()?;
    for (key, value) in typed {
        key.set_var(value);
    }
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
    let has_target_rustflags = prep.env.iter().any(|(key, _)| is_target_rustflags_key(key));
    apply_plan_env(&resolved_env_in(prep, workspace_dir))?;
    if has_target_rustflags {
        // soldr#5766 (META-02 / LINT-08): keep target rustflags strictly in
        // `CARGO_TARGET_<T>_RUSTFLAGS` instead of promoting them into global
        // `CARGO_ENCODED_RUSTFLAGS`. Ambient `RUSTFLAGS` and
        // `CARGO_ENCODED_RUSTFLAGS` were already folded into the target key
        // above, so clear them so they cannot shadow `CARGO_TARGET_<T>_RUSTFLAGS`.
        crate::core::EnvKey::CargoEncodedRustflags.remove_var();
        crate::core::EnvKey::Rustflags.remove_var();
    }
    crate::prepend_path_dirs_to_env(&prep.path_prefix());
    Ok(())
}

/// Like [`apply_to_process`], but leaves `CARGO_ENCODED_RUSTFLAGS` /
/// `RUSTFLAGS` untouched so target rustflags stay in
/// `CARGO_TARGET_<triple>_RUSTFLAGS` and never reach a host-only cargo build
/// (soldr#4056).
pub(crate) fn apply_to_process_target_scoped(prep: &BlessedPrep) -> Result<(), SoldrError> {
    let cwd = std::env::current_dir().ok();
    apply_to_process_target_scoped_in(prep, cwd.as_deref())
}

pub(crate) fn apply_to_process_target_scoped_in(
    prep: &BlessedPrep,
    workspace_dir: Option<&std::path::Path>,
) -> Result<(), SoldrError> {
    apply_plan_env(&resolved_env_in(prep, workspace_dir))?;
    crate::prepend_path_dirs_to_env(&prep.path_prefix());
    Ok(())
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

pub(crate) fn encoded_rustflags_for_prep(prep: &BlessedPrep) -> Option<String> {
    let mut target_key: Option<&str> = None;
    let mut required_entries: Vec<&str> = Vec::new();
    for (key, value) in &prep.env {
        if !is_target_rustflags_key(key) {
            continue;
        }
        match target_key {
            None => {
                target_key = Some(key.as_str());
                required_entries.push(value.as_str());
            }
            Some(first) if first == key => {
                required_entries.push(value.as_str());
            }
            Some(_) => {}
        }
    }
    let key = target_key?;
    let target = EnvName::parse(key).and_then(|key| key.var().ok());
    let global = crate::core::EnvKey::Rustflags.var().ok();
    Some(merge_encoded_rustflags_entries(
        &crate::core::EnvKey::CargoEncodedRustflags
            .var()
            .unwrap_or_default(),
        &required_entries,
        target.as_deref(),
        global.as_deref(),
    ))
}

pub(crate) fn plan(target: &str) -> Result<TargetPlan, SoldrError> {
    plan_for_host(target, crate::pyo3_detect::host_triple())
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn plan_for_host(target: &str, _host: &str) -> Result<TargetPlan, SoldrError> {
    let attrs = classify_target(target)?;
    let canonical = crate::core::CANONICAL_TARGETS.contains(&target);
    let canonical_alias = crate::target_alias::CANONICAL_ALIASES
        .iter()
        .find_map(|(alias, triple)| (*triple == target).then(|| (*alias).to_string()));

    let (toolchain, platform, keys): (ToolchainPlan, PlatformPlan, Vec<String>) =
        match (attrs.os, attrs.abi, attrs.arch) {
            (TargetOs::Windows, Some(TargetAbi::Msvc), _) => {
                let suffix = target.replace('-', "_");
                let upper = suffix.to_ascii_uppercase();
                (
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
                        root_env: Some("XWIN_CACHE_DIR"),
                    },
                    vec![
                        format!("AR_{suffix}"),
                        format!("CC_{suffix}"),
                        format!("CXXFLAGS_{suffix}"),
                        format!("CXX_{suffix}"),
                        format!("CARGO_TARGET_{upper}_LINKER"),
                        format!("CARGO_TARGET_{upper}_RUSTFLAGS"),
                        format!("CFLAGS_{suffix}"),
                        "XWIN_CACHE_DIR".to_string(),
                    ],
                )
            }
            (TargetOs::Darwin, None, _) => {
                let suffix = target.replace('-', "_");
                let upper = suffix.to_ascii_uppercase();
                (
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
                        root_env: Some("SDKROOT"),
                    },
                    vec![
                        format!("AR_{suffix}"),
                        format!("CC_{suffix}"),
                        format!("CXXFLAGS_{suffix}"),
                        format!("CXX_{suffix}"),
                        format!("CARGO_TARGET_{upper}_LINKER"),
                        format!("CARGO_TARGET_{upper}_RUSTFLAGS"),
                        format!("CFLAGS_{suffix}"),
                        "SDKROOT".to_string(),
                    ],
                )
            }
            (TargetOs::Linux, Some(TargetAbi::Gnu), _) => {
                let upper = target.replace('-', "_").to_ascii_uppercase();
                (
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
                        root_env: Some("SOLDR_GNU_LINUX_TOOLCHAIN_ROOT"),
                    },
                    {
                        let mut keys =
                            crate::fetch::gnu_linux_toolchain::env_keys_for_target(target);
                        keys.push(format!("CARGO_TARGET_{upper}_RUSTFLAGS"));
                        keys
                    },
                )
            }
            (TargetOs::Linux, Some(TargetAbi::Musl), _) => (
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
                    root_env: Some("SOLDR_MUSL_LINUX_TOOLCHAIN_ROOT"),
                },
                {
                    let upper = target.replace('-', "_").to_ascii_uppercase();
                    let mut keys = crate::fetch::musl_linux_toolchain::env_keys_for_target(target);
                    keys.push(format!("CARGO_TARGET_{upper}_RUSTFLAGS"));
                    keys
                },
            ),
            (TargetOs::Windows, Some(TargetAbi::Gnu), _) => (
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
        supported_operations: if canonical
            && crate::core::TargetTriple::from_triple(target).ok()
                == Some(crate::core::TargetTriple::X86_64_PC_WINDOWS_GNU)
        {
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

fn flag_global_key(key: &str) -> Option<EnvKey> {
    if is_target_rustflags_key(key) {
        Some(EnvKey::Rustflags)
    } else if key.starts_with("CFLAGS_") {
        Some(EnvKey::Cflags)
    } else if key.starts_with("CXXFLAGS_") {
        Some(EnvKey::Cxxflags)
    } else {
        None
    }
}

fn merge_flag_values(required: &str, existing: Option<&str>, global: Option<&str>) -> String {
    let required = required.trim();
    let mut merged = existing.unwrap_or("").trim().to_string();
    if merged.is_empty() {
        merged.push_str(required);
    } else if !merged.contains(required) {
        merged = format!("{required} {merged}");
    }
    let global = global.unwrap_or("").trim();
    if !global.is_empty() && !merged.contains(global) {
        merged.push(' ');
        merged.push_str(global);
    }
    merged
}

fn is_target_rustflags_key(key: &str) -> bool {
    key.starts_with("CARGO_TARGET_") && key.ends_with("_RUSTFLAGS")
}

#[cfg(test)]
fn merge_encoded_rustflags(
    encoded: &str,
    required: &str,
    target: Option<&str>,
    global: Option<&str>,
) -> String {
    merge_encoded_rustflags_entries(encoded, &[required], target, global)
}

fn merge_encoded_rustflags_entries(
    encoded: &str,
    required_entries: &[&str],
    target: Option<&str>,
    global: Option<&str>,
) -> String {
    let mut tokens: Vec<String> = encoded
        .split('\u{1f}')
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    for required in required_entries {
        append_flag_tokens(&mut tokens, required, true);
    }
    if let Some(target) = target {
        append_flag_tokens(&mut tokens, target, false);
    }
    if let Some(global) = global {
        append_flag_tokens(&mut tokens, global, false);
    }
    tokens.join("\u{1f}")
}

fn append_flag_tokens(tokens: &mut Vec<String>, flags: &str, structured_codegen: bool) {
    if structured_codegen {
        if let Some(rest) = flags.trim().strip_prefix("-C ") {
            for value in rest.split(" -C ").filter(|value| !value.is_empty()) {
                if !contains_codegen_pair(tokens, value) {
                    tokens.push("-C".to_string());
                    tokens.push(value.to_string());
                }
            }
            return;
        }
    }
    let values: Vec<_> = flags.split_ascii_whitespace().collect();
    let mut index = 0;
    while index < values.len() {
        if values[index] == "-C" && index + 1 < values.len() {
            if !contains_codegen_pair(tokens, values[index + 1]) {
                tokens.push("-C".to_string());
                tokens.push(values[index + 1].to_string());
            }
            index += 2;
        } else {
            if !tokens.iter().any(|token| token == values[index]) {
                tokens.push(values[index].to_string());
            }
            index += 1;
        }
    }
}

fn contains_codegen_pair(tokens: &[String], value: &str) -> bool {
    tokens
        .windows(2)
        .any(|pair| pair[0] == "-C" && pair[1] == value)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod link_self_contained_tests;

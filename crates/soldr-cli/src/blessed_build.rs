//! Blessed cross-compile sysroot preparation for `soldr build --target <T>`.
//!
//! Materializes pinned, sha256-verified per-target sysroots from the
//! soldr-toolchain catalogue, injects the Cargo/cc-rs/linker environment,
//! and prepends the multicall clang shim to `PATH` unconditionally (no
//! legacy opt-out; see `docs/TRUST_BOUNDARIES.md`).
//!
//! ## Target coverage
//!
//! * `*-pc-windows-msvc` — catalogue xwin-cache + multicall clang shim
//!   ([`crate::fetch::xwin_cache`]).
//! * `x86_64-pc-windows-gnu` on Windows x64 hosts — managed MinGW-w64 GCC
//!   and target-scoped Cargo/cc-rs env.
//! * `*-apple-darwin` — Apple SDK + clang/lld env injection
//!   ([`crate::fetch::apple_sdk::ensure_apple_sdk`]).
//!
//! Linux GNU/musl preparation is layered on by `target_lifecycle`.

use crate::core::{
    EnvFamily, EnvKey, EnvName, RustFlags, SoldrError, SoldrPaths, TargetEnvPlan, TargetSpec,
    TargetTriple,
};
use std::path::{Path, PathBuf};

pub(crate) mod darwin_arch;
mod links_provider;
mod lzma_override;
mod mimalloc_override;
mod openssl_override;

#[cfg(test)]
pub(crate) use links_provider::prime_metadata_for_test as prime_links_metadata_for_test;
#[cfg(test)]
pub(crate) use links_provider::prime_metadata_with_features_for_test as prime_links_metadata_with_features_for_test;
pub(crate) use openssl_override::{inject_native_host_overrides, openssl_env_prefix};

/// soldr#1543 test seam: sleep this many milliseconds at the top of
/// [`prepare`] to simulate slow catalogue/SDK materialization, so the
/// dependency-prefetch overlap can be measured deterministically
/// without depending on live catalogue latency. Ignored when unset,
/// unparsable, or zero.
pub const TEST_PREP_DELAY_ENV_VAR: &str = "SOLDR_TEST_BUILD_PREP_DELAY_MS";

/// What the blessed-build prep accomplished, returned to the caller
/// so `Commands::Build` can log + set the resulting env vars on the
/// child cargo invocation.
#[derive(Debug, Clone, Default)]
pub struct BlessedPrep {
    /// Path to `XWIN_CACHE_DIR` value (for `*-pc-windows-msvc`).
    pub xwin_cache_dir: Option<PathBuf>,
    /// Path to `SDKROOT` value (for `*-apple-darwin`).
    pub sdkroot: Option<PathBuf>,
    /// Directory to prepend to `PATH` so the multicall clang shim wins
    /// when cc-rs (or ring) does a bare `which("clang")` lookup.
    pub shim_path_dir: Option<PathBuf>,
    /// Additional directories to prepend to `PATH` on the child cargo
    /// invocation (after `shim_path_dir`). Used for the managed
    /// cmake/ninja `bin/` dirs so CMake's Ninja generator resolves the
    /// managed ninja instead of whatever the system PATH serves.
    pub path_dirs: Vec<PathBuf>,
    /// Per-target env-var tuples to set on the child cargo
    /// invocation: `[(NAME, VALUE), ...]`. Includes `CC_<t>`,
    /// `CXX_<t>`, `AR_<t>`, `CARGO_TARGET_<T>_LINKER` for MSVC
    /// targets.
    pub env: Vec<(String, String)>,
    /// Extra cargo CLI args to inject into the `soldr build` cargo
    /// invocation. Used for target-scoped Cargo config that has no
    /// environment-variable equivalent, such as build-script overrides
    /// for crates with `links = "..."`
    pub cargo_args: Vec<String>,
}

impl BlessedPrep {
    /// PATH entries in precedence order. The clang shim must stay ahead of
    /// managed LLVM so bare `clang --target=*-pc-windows-msvc` invocations
    /// route through clang-cl before resolving the real compiler toolchain.
    pub(crate) fn path_prefix(&self) -> Vec<PathBuf> {
        self.shim_path_dir
            .iter()
            .cloned()
            .chain(self.path_dirs.iter().cloned())
            .collect()
    }

    /// Associatively merge a typed [`TargetEnvPlan`] into `self.env` so
    /// flag-bearing keys (`CARGO_TARGET_*_RUSTFLAGS`, `CFLAGS_*`,
    /// `CXXFLAGS_*`) combine structurally instead of duplicating or shadowing.
    pub(crate) fn merge_env_plan(&mut self, incoming: &TargetEnvPlan) {
        let (mut combined, unknown) = TargetEnvPlan::from_raw_entries_lossy(&self.env);
        combined.merge_plan(incoming);
        self.env = combined.to_pairs();
        self.env.extend(unknown);
    }

    /// Associatively merge raw `(key, value)` pairs into `self.env`.
    pub(crate) fn merge_raw_env(&mut self, entries: &[(String, String)]) {
        let (mut combined, mut unknown) = TargetEnvPlan::from_raw_entries_lossy(&self.env);
        let (incoming, incoming_unknown) = TargetEnvPlan::from_raw_entries_lossy(entries);
        combined.merge_plan(&incoming);
        unknown.extend(incoming_unknown);
        self.env = combined.to_pairs();
        self.env.extend(unknown);
    }

    /// Associatively merge structured [`RustFlags`] into
    /// `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`.
    pub(crate) fn merge_target_rustflags(&mut self, target: &str, flags: &RustFlags) {
        if flags.is_empty() {
            return;
        }
        let mut plan = TargetEnvPlan::new();
        plan.merge_target_rustflags(target, flags);
        self.merge_env_plan(&plan);
    }

    /// Set or associatively merge one typed environment entry.
    pub(crate) fn set_env_entry(&mut self, key: impl Into<EnvName>, value: impl Into<String>) {
        let mut plan = TargetEnvPlan::new();
        plan.set(key, value);
        self.merge_env_plan(&plan);
    }
}

/// Prepare the blessed sysroot for `target`. Returns `Ok(prep)` on
/// success; `Ok(BlessedPrep::default())` if `target` doesn't need
/// any prep; `Err(_)` on fetch/extract failures.
///
/// Caller is responsible for applying `prep.env` and prepending
/// `prep.shim_path_dir` to `PATH` on the child cargo invocation.
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub async fn prepare(
    paths: &SoldrPaths,
    target_triple: &str,
    feature_args: &[String],
) -> Result<BlessedPrep, SoldrError> {
    // soldr#1543 test seam — see TEST_PREP_DELAY_ENV_VAR.
    if let Some(delay_ms) = crate::core::EnvKey::SoldrTestBuildPrepDelayMs
        .var()
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
    {
        kernal_api::rt::tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }

    let target_triple_canonical = target_triple.to_ascii_lowercase();
    let target_spec = TargetSpec::parse(&target_triple_canonical)
        .unwrap_or_else(|_| TargetSpec::from_stored(&target_triple_canonical));
    let known_target = target_spec.as_known().copied();
    let mut prep = BlessedPrep::default();

    // ----------------------------- Windows MSVC ------------------------------
    if let Some(msvc_target) = known_target.filter(|t| should_prepare_xwin_for_target_triple(*t)) {
        // Keep the shim for ring's literal `clang` calls. cc-rs gets the
        // SDK-configured, targeted clang-cl driver after provisioning.
        let shim_dir = install_clang_shim(paths)?;
        prep.shim_path_dir = Some(shim_dir);

        // Materialize the catalogue xwin-cache alongside managed LLVM. On
        // success, configure_msvc_sdk sets `XWIN_CACHE_DIR` and injects the
        // `/imsvc` include flags and `/LIBPATH:` linker args natively
        // (soldr#1036). On catalogue failure, `configure_msvc_sdk` logs a
        // warning and continues without `XWIN_CACHE_DIR` (requiring caller-
        // supplied MSVC SDK env while keeping the clang shim active).
        let (llvm_result, xwin_result) = kernal_api::rt::tokio::join!(
            crate::fetch::ensure_llvm_toolchain(paths),
            crate::fetch::xwin_cache::ensure_xwin_cache(paths, msvc_target.as_str())
        );

        let resource = crate::fetch::msvc_resources::ensure(
            paths,
            llvm_result
                .as_ref()
                .map_err(|e| SoldrError::Other(e.to_string()))?,
            msvc_target.as_str(),
        )
        .await?;
        let _ = apply_llvm_toolchain_result(&mut prep, msvc_target, llvm_result);

        configure_msvc_sdk(&mut prep, msvc_target, xwin_result, &resource)?;
        let tools = crate::cc_clang_cross::prepare_triple(paths, msvc_target).await?;
        let driver = tools.cc.with_file_name(format!(
            "{msvc_target}-clang-cl{}",
            crate::platform::executable::name::script_suffix()
        ));
        add_msvc_tool_env(&mut prep, msvc_target, &driver);
    }

    // --------------------------- Windows GNU GCC ----------------------------
    if known_target == Some(TargetTriple::X86_64_PC_WINDOWS_GNU) {
        let (mingw_bin, mingw_env) = crate::fetch::mingw_w64_gcc::prepare_win_gnu_env(
            paths,
            TargetTriple::X86_64_PC_WINDOWS_GNU.as_str(),
        )
        .await?;
        prep.path_dirs.insert(0, mingw_bin);
        prep.merge_raw_env(&mingw_env);
    }

    // ------------------------------ Apple Darwin -----------------------------
    if let Some(darwin_target) = known_target.filter(|t| t.is_darwin()) {
        // soldr is a bootstrapping tool: it must provision the cross
        // toolchain itself, never lean on a host `apt install clang lld
        // llvm`. The darwin arm sets AR=llvm-ar / RANLIB=llvm-ranlib /
        // CC=clang / linker=clang -fuse-ld=lld — put the managed LLVM
        // binutils (from zackees/clang-tool-chain-bins) on PATH so those
        // resolve on a bare Linux runner (soldr#1309).
        let managed_llvm_available = ensure_llvm_on_path(paths, &mut prep, darwin_target).await;

        // Rust's packed Darwin debuginfo invokes `dsymutil` after linking.
        // Respect an explicit usable override before fetching the selective
        // managed LLVM-tools bundle. Besides honoring the documented escape
        // hatch, this keeps fixture-driven preparation fully offline.
        if dsymutil_override_dir().is_none() {
            if let Ok(bundle) = crate::fetch::llvm_tools_bundle::ensure_llvm_tools_bundle(
                paths,
                crate::fetch::cmake_tools::current_host_triple(),
            )
            .await
            {
                prep.path_dirs.push(bundle.join("bin"));
            }
        }
        // llvm-tools-preview does not ship llvm-dsymutil for every Rust
        // host (notably the zero-dependency musl bootstrap image). A Darwin
        // build can still link correctly without packed debug info, so keep
        // the cross toolchain usable and select that safe fallback below.
        let dsymutil_available = match ensure_dsymutil_on_path(&mut prep) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("soldr build: {error}; disabling packed Darwin debuginfo for this build");
                false
            }
        };

        // Apple SDK fetch is the same code path `soldr prepare` uses,
        // so this is reuse rather than new logic.
        match crate::fetch::apple_sdk::ensure_apple_sdk(paths, Some(darwin_target.as_str())).await {
            Ok(sdk) => {
                let sdk_str = sdk.to_string_lossy().into_owned();
                prep.sdkroot = Some(sdk.clone());

                // Surface the COMPLETE Apple SDK to every C/C++ build
                // script in the dep tree by overriding cc-rs's per-
                // target compiler picks. Without this, anything that
                // probes platform headers hits zig's minimal bundled
                // darwin sysroot instead of the real SDK and fails the
                // cross-compile. With it, every C/C++ dep — ring,
                // zstd-sys, libsqlite3-sys, libz-ng-sys, bzip2-sys,
                // lzma-sys, libmimalloc-sys — sees the same headers a
                // native macOS build would. Pattern mirrors the
                // Windows MSVC arm above (lines 84-110).
                //
                // Linker: use clang as the driver with `-fuse-ld=lld`.
                // lld knows Mach-O; clang knows how to pass the right
                // -L / -F flags to satisfy darwin framework references
                // (Security, CoreFoundation, etc.) from the SDK's
                // System/Library/Frameworks/.
                // Both per-arch — see `darwin_arch` for why the
                // deployment target was not (soldr#2146).
                let clang_arch_target = darwin_arch::clang_target(darwin_target);
                let min_os = darwin_arch::deployment_target(darwin_target);
                let clang_base =
                    format!("clang --target={clang_arch_target} -isysroot {sdk_str} -mmacosx-version-min={min_os}");
                let clangxx_base = format!(
                    "clang++ --target={clang_arch_target} -isysroot {sdk_str} -mmacosx-version-min={min_os} -stdlib=libc++"
                );
                // lld selection is critical for the C/C++ flags too:
                // cmake-based -sys crates (libz-ng-sys, etc.) test the
                // compiler with a tiny .c + link round-trip. Without it
                // they invoke clang → /usr/bin/ld which is the host's
                // Linux ld and can't produce Mach-O, so the cmake
                // configure step panics with "linker command failed".
                // Adding it to CFLAGS/CXXFLAGS routes the test link
                // through lld which knows Mach-O. The `--target=` flag
                // is also needed in CFLAGS so the compiler test
                // actually targets darwin (not the linux host).
                // If managed LLVM cannot be fetched on Linux, still ask
                // host clang for LLD. GitHub's cross lane installs lld,
                // and this is strictly better than falling back to GNU
                // ld, which cannot link Mach-O at all.
                let use_lld_linker = darwin_should_use_lld(managed_llvm_available);
                // soldr#3776: link-only, via a clang config file, so `-c`
                // compiles stay clean under -Werror.
                let lld_flag = if use_lld_linker {
                    let cfg = crate::darwin_lld_config::ensure_lld_config(paths)?;
                    crate::darwin_lld_config::link_only_lld_flag(&cfg)
                } else {
                    String::new()
                };
                let cflags = format!(
                    "--target={clang_arch_target} -isysroot {sdk_str} \
                     -mmacosx-version-min={min_os}{lld_flag}"
                );
                let cxxflags = format!(
                    "--target={clang_arch_target} -isysroot {sdk_str} \
                     -mmacosx-version-min={min_os} -stdlib=libc++{lld_flag}"
                );
                let mut rustflags = RustFlags::new();
                rustflags
                    .push_link_arg(format!("--target={clang_arch_target}"))
                    .push_link_arg("-isysroot")
                    .push_link_arg(&sdk_str)
                    .push_link_arg(format!("-mmacosx-version-min={min_os}"));
                if use_lld_linker {
                    rustflags.push_link_arg("-fuse-ld=lld");
                }
                if !dsymutil_available {
                    rustflags.push_codegen("split-debuginfo=off");
                }
                let (ar_tool, ranlib_tool) = if use_lld_linker {
                    ("llvm-ar", "llvm-ranlib")
                } else {
                    ("ar", "ranlib")
                };
                let darwin_str = darwin_target.as_str();
                let mut darwin_env = TargetEnvPlan::new();
                darwin_env
                    .set_key(EnvKey::Sdkroot, sdk_str)
                    .set_target_underscored(EnvFamily::Cc, darwin_str, clang_base)
                    .set_target_underscored(EnvFamily::Cxx, darwin_str, clangxx_base)
                    .set_target_underscored(EnvFamily::Ar, darwin_str, ar_tool)
                    .set_target_underscored(EnvFamily::Ranlib, darwin_str, ranlib_tool)
                    .set_target_underscored(EnvFamily::Cflags, darwin_str, cflags)
                    .set_target_underscored(EnvFamily::Cxxflags, darwin_str, cxxflags)
                    .set_target(EnvFamily::CargoTargetLinker, darwin_str, "clang")
                    .merge_target_rustflags(darwin_str, &rustflags);
                prep.merge_env_plan(&darwin_env);
            }
            Err(e) => {
                eprintln!("soldr build: apple SDK unavailable for {darwin_target}: {e}");
                // Don't hard-fail; a caller-supplied SDKROOT may still satisfy the build.
            }
        }
    }

    // -------------------------- *-sys library overrides ----------------------
    // soldr#1064 Phase B. For each registered *-sys library, try to
    // materialize the catalogue sysroot for the active target. On
    // success, push the crate-specific override env vars so the *-sys
    // build.rs skips its vendored compile. On error (not yet ingested,
    // unsupported triple, network failure), log + fall through — the
    // crate's vendored compile path still works.
    if !legacy_vendored_sys_opt_out() {
        inject_sys_library_overrides_for_spec(paths, &target_spec, &mut prep, feature_args).await?;
    }

    // ----------------------- managed cmake + ninja ---------------------------
    // Host-side tooling, independent of the compile target: cmake-based
    // *-sys build scripts (libz-ng-sys, zstd-sys, ...) must run a
    // known-good cmake with a sane generator, not whatever the system
    // PATH resolves. See inject_cmake_tooling for the full contract.
    inject_cmake_tooling(paths, &mut prep).await;

    Ok(prep)
}

fn configure_msvc_sdk(
    prep: &mut BlessedPrep,
    target: TargetTriple,
    xwin_result: Result<crate::core::BundleLocation, SoldrError>,
    resource: &std::path::Path,
) -> Result<(), SoldrError> {
    let target_triple = target.as_str();
    match xwin_result {
        Ok(xwin_location) => {
            let cache_dir = xwin_location.as_path();
            prep.xwin_cache_dir = Some(cache_dir.to_path_buf());
            let mut msvc_env = TargetEnvPlan::new();
            msvc_env.set_key(
                EnvKey::XwinCacheDir,
                cache_dir.to_string_lossy().into_owned(),
            );

            // cc-rs forwards these flags to the target's clang-cl (soldr#1036).
            let cflags = xwin_msvc_resource_cflags(&xwin_location, resource);
            if !cflags.is_empty() {
                msvc_env
                    .set_target_underscored(EnvFamily::Cflags, target_triple, cflags.clone())
                    .set_target_underscored(EnvFamily::Cxxflags, target_triple, cflags);
            }
            // bindgen parses with libclang, which reads none of the above.
            let clang_args = xwin_bindgen_clang_args(&xwin_location);
            if !clang_args.is_empty() && !caller_sets_bindgen_args(target) {
                msvc_env.set_target_underscored(
                    EnvFamily::BindgenExtraClangArgs,
                    target_triple,
                    clang_args,
                );
            }

            // Read the caller's CRT policy at dispatch (soldr#2794).
            let linkage = requested_crt_linkage(target);
            let link_args = xwin_msvc_link_args_for(&xwin_location, target, linkage)?;
            let mut rustflags = RustFlags::from_whitespace(&link_args);
            if target == TargetTriple::X86_64_PC_WINDOWS_MSVC {
                rustflags.push_link_arg(
                    resource
                        .join("lib/windows/clang_rt.builtins-x86_64.lib")
                        .display()
                        .to_string(),
                );
            }
            if !rustflags.is_empty() {
                msvc_env.merge_target_rustflags(target_triple, &rustflags);
            }
            prep.merge_env_plan(&msvc_env);
        }
        Err(e) => {
            eprintln!("soldr build: catalogue xwin-cache unavailable for {target}: {e}");
            eprintln!(
                "soldr build: continuing without catalogue XWIN_CACHE_DIR — \
                     caller-supplied MSVC SDK env required (clang shim remains active)"
            );
        }
    }
    Ok(())
}

fn add_msvc_tool_env(prep: &mut BlessedPrep, target: TargetTriple, driver: &Path) {
    // Keeps an explicit CC/CXX, replaces another soldr root's cc-driver.
    let compiler_env = crate::cc_clang_cross::msvc_compiler_env_from_process(target, driver);
    prep.merge_raw_env(&compiler_env);
    let mut tool_env = TargetEnvPlan::new();
    tool_env
        .set_target_underscored(EnvFamily::Ar, target.as_str(), "llvm-lib")
        .set_target(EnvFamily::CargoTargetLinker, target.as_str(), "lld-link");
    prep.merge_env_plan(&tool_env);
}

fn darwin_should_use_lld(managed_llvm_available: bool) -> bool {
    managed_llvm_available
        || crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Linux
}

fn dsymutil_override_dir() -> Option<PathBuf> {
    crate::core::EnvKey::SoldrDsymutil
        .get_os()
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

/// The dsymutil search names for the host (`.exe`-suffixed on Windows).
fn dsymutil_names() -> &'static [&'static str] {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        &["dsymutil.exe", "llvm-dsymutil.exe"]
    } else {
        &["dsymutil", "llvm-dsymutil"]
    }
}

fn ensure_dsymutil_on_path(prep: &mut BlessedPrep) -> Result<(), SoldrError> {
    let names: &[&str] = dsymutil_names();
    if let Some(parent) = dsymutil_override_dir() {
        prep.path_dirs.push(parent);
        return Ok(());
    }

    for dir in &prep.path_dirs {
        for name in names {
            let path = dir.join(name);
            if path.is_file() {
                return Ok(());
            }
        }
    }

    if let Some(path) = crate::core::EnvKey::Path.get_os().and_then(|value| {
        std::env::split_paths(&value).find_map(|dir| {
            names
                .iter()
                .map(|name| dir.join(name))
                .find(|path| path.is_file())
        })
    }) {
        if let Some(parent) = path.parent() {
            prep.path_dirs.push(parent.to_path_buf());
            return Ok(());
        }
    }

    if let Some(path) = find_dsymutil_in_rustup() {
        if let Some(parent) = path.parent() {
            prep.path_dirs.push(parent.to_path_buf());
            return Ok(());
        }
    }

    let channel = crate::core::read_rust_toolchain_manifest(
        &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    )
    .ok()
    .and_then(|manifest| manifest.channel);
    crate::core::forbid_toolchain_install_tripwire("rustup component add llvm-tools-preview")?;
    let rustup = crate::binaries::rustup_binary();
    let selector = channel
        .as_deref()
        .map(crate::core::tools::rustup::ToolchainSelector::parse)
        .transpose()
        .map_err(|error| SoldrError::InvalidConfiguration {
            message: format!("invalid toolchain channel: {error}"),
        })?;
    let component = crate::core::tools::rustup::RustupComponent::parse("llvm-tools-preview")
        .map_err(|error| SoldrError::InvalidConfiguration {
            message: format!("invalid rustup component: {error}"),
        })?;
    let home = crate::toolchain::effective_rustup_home();
    // soldr#4836: under the lock of the home this child mutates.
    let status = provision_llvm_tools_preview(&rustup, home, selector, component)?;
    if status.success() {
        if let Some(path) = find_dsymutil_in_rustup() {
            if let Some(parent) = path.parent() {
                prep.path_dirs.push(parent.to_path_buf());
                return Ok(());
            }
        }
    }

    Err(SoldrError::Other(
        "Darwin packed debuginfo requires dsymutil, but it is unavailable. \
         Install the rustup llvm-tools-preview component or set SOLDR_DSYMUTIL \
         to a compatible dsymutil executable."
            .into(),
    ))
}

fn provision_llvm_tools_preview(
    rustup: &Path,
    home: Option<PathBuf>,
    selector: Option<crate::core::tools::rustup::ToolchainSelector<'_>>,
    component: crate::core::tools::rustup::RustupComponent<'_>,
) -> Result<std::process::ExitStatus, SoldrError> {
    let desc = "rustup component add llvm-tools-preview";
    crate::toolchain_funnel::with_command_home_lock(home, desc, |guard| {
        let mut overlay = crate::core::tools::ToolEnvOverlay::new();
        crate::core::apply_implicit_toolchain_homes(&mut overlay, None);
        crate::rustup_origin::route_env(&mut overlay);
        let stream_cfg =
            crate::core::tools::async_transport::StreamWatchdogConfig::forward_discard_stdout(
                desc,
                "toolchain-prepare",
                crate::core::InstallerWatchdogConfig::from_env(
                    crate::toolchain::TOOLCHAIN_COMMAND_TIMEOUT_ENV_VAR,
                ),
            );
        let req = crate::core::tools::rustup::MutationRequest::ComponentAdd {
            toolchain: selector,
            component,
        };
        crate::cli_runtime::drive_rustup_watched(rustup, &overlay, guard, None, req, &stream_cfg)
            .map(|outcome| outcome.status)
            .map_err(|error| {
                SoldrError::Other(format!(
                    "unable to provision dsymutil: failed to invoke rustup: {error}"
                ))
            })
    })
}

fn find_dsymutil_in_rustup() -> Option<PathBuf> {
    let names: &[&str] = dsymutil_names();
    let rustc = crate::binaries::resolve_toolchain_binary("rustc").ok()?;
    let toolchain_root = rustc.parent()?.parent()?;
    let host_bin = toolchain_root.join("lib").join("rustlib");
    let entries = std::fs::read_dir(host_bin).ok()?;
    for entry in entries.flatten() {
        for name in names {
            let candidate = entry.path().join("bin").join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Env var that opts out of the managed cmake/ninja injection and
/// leaves cmake resolution to the system PATH. Set to a truthy value
/// (`1`/`true`/`yes`/`on`, parsed via `crate::core::flag_value`) to
/// trigger. Unlike the removed `SOLDR_USE_LEGACY_{XWIN,ZIGBUILD}`
/// toggles, this one stays inside the trust boundary: it selects a
/// system cmake rather than an unpinned third-party SDK download.
pub const USE_SYSTEM_CMAKE_ENV_VAR: &str = "SOLDR_USE_SYSTEM_CMAKE";

fn system_cmake_opt_out() -> bool {
    crate::core::EnvKey::SoldrUseSystemCmake
        .var()
        .map(|v| crate::core::flag_value(&v))
        .unwrap_or(false)
}

/// Inject the managed CMake + Ninja tooling env onto the prep.
///
/// What gets set (all only on success — every failure logs and falls
/// through to system cmake, stub-until-ingested style):
///
/// * `CMAKE=<bundle>/bin/cmake` — the cmake-rs crate (used by every
///   cmake-based *-sys build script) resolves the cmake binary from
///   this env var before falling back to PATH.
/// * `CMAKE_GENERATOR=Ninja` — cmake-rs forwards this as `-G`;
///   only set when the managed ninja materialized. Ninja is immune
///   to the "MSYS Makefiles + mangled MSVC flags" failure mode that
///   a stray GNU make on PATH produces, and it needs no VS generator
///   registry probing.
/// * `prep.path_dirs` gets both bundles' `bin/` dirs — CMake's Ninja
///   generator discovers `ninja` via PATH (there is no env-var
///   equivalent of the `CMAKE_MAKE_PROGRAM` cache variable).
///
/// Skips (with no log noise) when the caller already set `CMAKE` or
/// `CMAKE_GENERATOR` — explicit user env always wins — and when
/// [`USE_SYSTEM_CMAKE_ENV_VAR`] opts out.
pub async fn inject_cmake_tooling(paths: &SoldrPaths, prep: &mut BlessedPrep) {
    if system_cmake_opt_out() {
        return;
    }
    // Respect explicit user config: a pre-set CMAKE or CMAKE_GENERATOR
    // means someone already made this decision.
    for user_var in [
        crate::core::EnvKey::Cmake,
        crate::core::EnvKey::CmakeGenerator,
    ] {
        if user_var.get_os().is_some_and(|v| !v.is_empty()) {
            return;
        }
    }

    let host = crate::fetch::cmake_tools::current_host_triple();

    let cmake_root = match crate::fetch::cmake_tools::ensure_cmake_bundle(paths, host).await {
        Ok(root) => root,
        Err(e) => {
            log_cmake_unavailable("cmake", host, &e);
            return;
        }
    };
    let cmake_bin = crate::fetch::cmake_tools::cmake_exe(&cmake_root);
    if !cmake_bin.is_file() {
        eprintln!(
            "soldr: managed cmake bundle at {} has no {} — \
             falling back to system cmake",
            cmake_root.display(),
            cmake_bin.display()
        );
        return;
    }

    prep.set_env_entry(EnvKey::Cmake, cmake_bin.to_string_lossy().into_owned());
    prep.path_dirs.push(cmake_root.join("bin"));

    // Ninja is the generator upgrade, but the managed cmake alone is
    // already a win — don't tie the two together. Without ninja we
    // leave the generator choice to cmake-rs (Visual Studio on MSVC
    // hosts, Unix Makefiles elsewhere).
    //
    // Acquisition ladder (mirrors the maturin provisioning ladder):
    // catalogue bundle first, then the PyPI `ninja` wheel provisioned
    // into a manual uv-managed isolated env. The fallback covers
    // hosts whose ninja bundle is missing or not yet ingested (e.g.
    // musl hosts — the uv bundle exists there, ninja's doesn't).
    let ninja_bin = match crate::fetch::cmake_tools::ensure_ninja_bundle(paths, host).await {
        Ok(ninja_root) => {
            let bin = crate::fetch::cmake_tools::ninja_exe(&ninja_root);
            if bin.is_file() {
                Some(bin)
            } else {
                eprintln!(
                    "soldr: managed ninja bundle at {} has no {} — \
                     trying the uv-provisioned ninja fallback",
                    ninja_root.display(),
                    bin.display()
                );
                ninja_via_uv_fallback(paths).await
            }
        }
        Err(e) => {
            log_cmake_unavailable("ninja", host, &e);
            ninja_via_uv_fallback(paths).await
        }
    };
    if let Some(ninja_bin) = ninja_bin {
        prep.set_env_entry(EnvKey::CmakeGenerator, "Ninja");
        if let Some(dir) = ninja_bin.parent() {
            prep.path_dirs.push(dir.to_path_buf());
        }
        // #1257 fallout guard: a target/ tree cached from BEFORE the
        // managed-Ninja switch (restored CI caches, existing dev
        // checkouts) holds cmake build dirs configured with a
        // different generator ("Unix Makefiles" / "Visual Studio").
        // cmake-rs re-runs configure in the same `-B` dir (it emits
        // rerun-if-env-changed for CMAKE_GENERATOR, so the build
        // script re-fires the moment we inject Ninja) and CMake
        // hard-errors "Does not match the generator used previously".
        // Sweep those dirs away up front — they would error anyway,
        // and a deleted build dir just means a fresh configure.
        // Observed live on the aarch64/x86_64-apple-darwin CI lanes
        // (run 28574946937).
        sweep_mismatched_cmake_build_dirs(&cargo_target_root(), "Ninja");
    }
}

/// Resolve the cargo target root the upcoming child build will use, through the
/// shared resolver (soldr#3203); `./target` only when it finds nothing.
fn cargo_target_root() -> PathBuf {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| {
            crate::core::cargo_target_dir::resolve_cargo_target_dir(
                &crate::core::cargo_target_dir::CargoTargetDirInputs::from_process(&cwd, &[]),
            )
        })
        .unwrap_or_else(|| PathBuf::from("target"))
}

/// Delete every cmake-rs build dir under `target_root` whose cached
/// generator differs from `generator`. Layouts scanned (both the host
/// and the per-triple trees, any profile name):
///
/// ```text
/// target/<profile>/build/<crate-hash>/out/build/CMakeCache.txt
/// target/<triple>/<profile>/build/<crate-hash>/out/build/CMakeCache.txt
/// ```
///
/// Only the `out/build` dir is removed — cargo's fingerprint for the
/// build script is invalidated by the CMAKE_GENERATOR env change
/// anyway, so the script re-runs and configures the fresh dir.
fn sweep_mismatched_cmake_build_dirs(target_root: &std::path::Path, generator: &str) {
    let needle = format!("CMAKE_GENERATOR:INTERNAL={generator}");
    let mut roots: Vec<PathBuf> = Vec::new();
    let Ok(level1) = std::fs::read_dir(target_root) else {
        return;
    };
    for entry in level1.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        // `p` is either a profile dir (has build/) or a triple dir
        // (whose children are profile dirs).
        roots.push(p.clone());
        if let Ok(level2) = std::fs::read_dir(&p) {
            roots.extend(
                level2
                    .flatten()
                    .map(|e| e.path())
                    .filter(|c| c.is_dir() && c.join("build").is_dir()),
            );
        }
    }

    for profile_dir in roots {
        let build_dir = profile_dir.join("build");
        let Ok(crates) = std::fs::read_dir(&build_dir) else {
            continue;
        };
        for crate_dir in crates.flatten() {
            let out_build = crate_dir.path().join("out").join("build");
            let cache = out_build.join("CMakeCache.txt");
            let Ok(contents) = std::fs::read_to_string(&cache) else {
                continue;
            };
            let mismatch = contents
                .lines()
                .any(|l| l.starts_with("CMAKE_GENERATOR:INTERNAL=") && l.trim() != needle);
            if mismatch {
                eprintln!(
                    "soldr: sweeping stale cmake build dir (generator != {generator}): {}",
                    out_build.display()
                );
                let _ = std::fs::remove_dir_all(&out_build);
            }
        }
    }
}

/// PyPI-ninja-via-uv fallback rung. Returns the ninja exe on success;
/// logs + returns `None` on failure (the caller keeps cmake's default
/// generator — never fatal).
async fn ninja_via_uv_fallback(paths: &SoldrPaths) -> Option<PathBuf> {
    match crate::fetch::uv_env::provision_ninja_via_uv(paths).await {
        Ok(ninja) => Some(ninja),
        Err(e) => {
            eprintln!("soldr: uv-provisioned ninja fallback unavailable: {e}");
            eprintln!("soldr: keeping cmake's default generator");
            None
        }
    }
}

fn log_cmake_unavailable(tool: &str, host: &str, err: &SoldrError) {
    eprintln!("soldr: managed {tool} unavailable for host {host}: {err}");
    eprintln!("soldr: continuing with system {tool} from PATH");
}

/// Env var that opts out of the entire `*-sys` catalogue-substitution
/// path and falls through to each crate's vendored compile. Set to a
/// truthy value (`1`/`true`/`yes`/`on`, parsed via
/// `crate::core::flag_value`) to trigger. Unlike the removed
/// `SOLDR_USE_LEGACY_{XWIN,ZIGBUILD}` toggles, this one stays inside the
/// trust boundary: it falls back to each crate's own vendored source
/// rather than to an unpinned third-party SDK download.
pub const USE_LEGACY_VENDORED_SYS_ENV_VAR: &str = "SOLDR_USE_LEGACY_VENDORED_SYS";

fn legacy_vendored_sys_opt_out() -> bool {
    crate::core::EnvKey::SoldrUseLegacyVendoredSys
        .var()
        .map(|v| crate::core::flag_value(&v))
        .unwrap_or(false)
}

/// Per-*-sys-crate catalogue substitution. Failures are logged but never fatal.
#[cfg(test)]
pub(crate) async fn inject_sys_library_overrides(
    paths: &SoldrPaths,
    target_triple: &str,
    prep: &mut BlessedPrep,
    feature_args: &[String],
) -> Result<(), SoldrError> {
    let target = TargetSpec::from_stored(target_triple);
    inject_sys_library_overrides_for_spec(paths, &target, prep, feature_args).await
}

async fn inject_sys_library_overrides_for_spec(
    paths: &SoldrPaths,
    target: &TargetSpec,
    prep: &mut BlessedPrep,
    feature_args: &[String],
) -> Result<(), SoldrError> {
    let target_triple = target.as_str();
    // All syslib env vars stay target-scoped (`PKG_CONFIG_PATH_<triple>`);
    // unscoped `PKG_CONFIG_PATH` or global `*_USE_PKG_CONFIG` flags would leak
    // cross-target sysroots into host build scripts.

    // zstd-sys → PKG_CONFIG_PATH_<triple>
    match crate::fetch::zstd_sysroot::ensure_zstd_sysroot(paths, target_triple).await {
        Ok(sysroot) => prepend_pkg_config_path_for_target(prep, target, &sysroot),
        Err(e) => log_sys_unavailable("zstd", target, &e),
    }

    // libsqlite3-sys → PKG_CONFIG_PATH_<triple>
    match crate::fetch::sqlite_sysroot::ensure_sqlite_sysroot(paths, target_triple).await {
        Ok(sysroot) => prepend_pkg_config_path_for_target(prep, target, &sysroot),
        Err(e) => log_sys_unavailable("sqlite", target, &e),
    }

    // libmimalloc-sys → Cargo build-script override (not pkg-config;
    // it has no target-scoped env hook). Gated on who actually
    // provides `links = "mimalloc"` — see the module docs.
    mimalloc_override::inject(paths, target, prep, feature_args).await;

    // libz-ng-sys → PKG_CONFIG_PATH_<triple>
    match crate::fetch::zlib_ng_sysroot::ensure_zlib_ng_sysroot(paths, target_triple).await {
        Ok(sysroot) => prepend_pkg_config_path_for_target(prep, target, &sysroot),
        Err(e) => log_sys_unavailable("zlib-ng", target, &e),
    }

    // lzma-sys → PKG_CONFIG_PATH_<triple>
    lzma_override::inject(paths, target, prep, feature_args).await;

    // bzip2-sys → PKG_CONFIG_PATH_<triple>
    match crate::fetch::bzip2_sysroot::ensure_bzip2_sysroot(paths, target_triple).await {
        Ok(sysroot) => prepend_pkg_config_path_for_target(prep, target, &sysroot),
        Err(e) => log_sys_unavailable("bzip2", target, &e),
    }

    // openssl-sys → target-scoped `<T>_OPENSSL_{DIR,NO_VENDOR,STATIC}`
    // (+ PKG_CONFIG_PATH_<triple> off MSVC). Gated on `openssl-sys`
    // providing `links = "openssl"`; see the module docs (soldr#3246).
    openssl_override::inject(paths, target, prep, feature_args).await
}

/// Prepend `<sysroot>/lib/pkgconfig` to the **target-scoped**
/// `PKG_CONFIG_PATH_<triple>` env var (pkg-config-rs convention).
/// Unscoped `PKG_CONFIG_PATH` is deliberately NOT used — see the
/// rationale in `inject_sys_library_overrides`.
pub(crate) fn prepend_pkg_config_path_for_target(
    prep: &mut BlessedPrep,
    target: &TargetSpec,
    sysroot: &std::path::Path,
) {
    let key = EnvFamily::PkgConfigPath.target(target.as_str());
    let pkgconfig_dir = sysroot.join("lib").join("pkgconfig");
    let new_entry = pkgconfig_dir.to_string_lossy().into_owned();
    let sep = crate::platform::host::facts::path_list_separator();
    let (mut plan, unknown) = TargetEnvPlan::from_raw_entries_lossy(&prep.env);
    plan.prepend_path_list(key, &new_entry, sep);
    prep.env = plan.to_pairs();
    prep.env.extend(unknown);
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn log_sys_unavailable(lib_name: &str, target: &TargetSpec, err: &SoldrError) {
    eprintln!(
        "soldr build: catalogue {lib_name} sysroot unavailable for \
         {target}: {err}"
    );
    eprintln!(
        "soldr build: continuing — {lib_name}-sys will compile from its \
         vendored C source as usual"
    );
}

fn should_prepare_xwin_for_target_triple(target: TargetTriple) -> bool {
    target.is_windows_msvc()
        && crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Linux
}

#[cfg(test)]
fn should_prepare_xwin_for_target(target_triple: &str) -> bool {
    let lower = target_triple.to_ascii_lowercase();
    TargetTriple::from_triple(&lower).is_ok_and(should_prepare_xwin_for_target_triple)
}

/// Install `soldr` under the multicall clang names at
/// `<paths.bin>/clang-shim/clang(.exe)` and matching siblings
/// (`clang++`). Idempotent via hardlink/copy materialization.
///
/// Returns the directory the shim was installed into, ready for
/// PATH prepending.
/// Fetch the managed LLVM toolchain (clang / clang++ / clang-cl / lld /
/// ld.lld / lld-link / llvm-ar / llvm-lib / llvm-ranlib, from
/// `zackees/clang-tool-chain-bins`) and prepend its `bin/` to the child
/// cargo's PATH via `prep.path_dirs`.
///
/// This is what lets `soldr build --target {*-apple-darwin,
/// *-pc-windows-msvc}` run on a bare Linux runner with **no host
/// `apt install clang lld llvm`** — soldr is a bootstrapping tool, so it
/// uses the right toolchain rather than requiring the host to
/// pre-install it (soldr#1309).
///
/// Non-fatal on miss: logs and falls through so a host-provided LLVM
/// still works if the catalogue asset is unavailable for the host arch.
async fn ensure_llvm_on_path(
    paths: &SoldrPaths,
    prep: &mut BlessedPrep,
    target: TargetTriple,
) -> bool {
    let result = crate::fetch::ensure_llvm_toolchain(paths).await;
    apply_llvm_toolchain_result(prep, target, result)
}

fn apply_llvm_toolchain_result(
    prep: &mut BlessedPrep,
    target: TargetTriple,
    result: Result<PathBuf, SoldrError>,
) -> bool {
    match result {
        Ok(bin_dir) => {
            // Prepend so the managed clang/llvm-ar/lld win over any host
            // copies; the clang shim (msvc) is prepended even earlier by
            // the caller and only shadows `clang`/`clang++`, so clang-cl
            // / lld-link / llvm-lib still resolve here.
            prep.path_dirs.insert(0, bin_dir);
            true
        }
        Err(e) => {
            eprintln!("soldr build: managed LLVM toolchain unavailable for {target}: {e}");
            eprintln!("soldr build: continuing — relying on any host clang/llvm/lld on PATH");
            false
        }
    }
}

fn install_clang_shim(paths: &SoldrPaths) -> Result<PathBuf, SoldrError> {
    let shim_src = crate::shim_materialize::soldr_binary_source()?;
    install_clang_shim_with_ops(&crate::shim_materialize::StdLinkOps, paths, &shim_src)
}

include!("blessed_build_xwin.rs");
include!("blessed_build_crt.rs");
#[cfg(test)]
#[path = "blessed_build_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "blessed_build_crt_tests.rs"]
mod crt_tests;

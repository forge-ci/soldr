//! `soldr toolchain prepare` / `ensure` driver, and its reld linker fetch.
//!
//! Split out of `toolchain.rs` to stay under the per-file line ceiling
//! (soldr#3276): this module owns the "install + components + targets +
//! plugins + build tools" pipeline shared by `prepare` and `ensure`, and the
//! build-tool provisioning it reports in the `--json` payload.

use std::path::{Path, PathBuf};

use crate::cargo_front_door::provision::{BuildToolsSummary, CrossToolsSummary};
use crate::core::{SoldrError, SoldrPaths};

use crate::toolchain::{
    rustup_component_add, rustup_target_add, rustup_toolchain_install_with_profile,
};

/// Summary of what `prepare` actually did, used by
/// [`crate::toolchain_ensure`] to populate the JSON payload.
#[derive(Debug, Default)]
pub(crate) struct PrepareSummary {
    pub components_added: Vec<String>,
    pub targets_added: Vec<String>,
    pub plugins_installed: Vec<String>,
    pub linker: Option<LinkerSummary>,
    /// soldr#3802: what build-tool provisioning did (or why it did nothing).
    pub build_tools: Option<BuildToolsSummary>,
}

/// Reported in the `soldr toolchain prepare` / `soldr toolchain ensure`
/// `--json` payload when the project selects the `reld` linker (soldr#3276
/// T4). `None` on [`PrepareSummary`] means no linker fetch was needed --
/// either the project did not select `reld`, or nothing declares a
/// `rust-toolchain.toml` channel at all.
#[derive(serde::Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LinkerSummary {
    pub choice: String,
    pub path: String,
    pub version: String,
}

/// Shared inner driver for `prepare` / `ensure`. Returns the rustup /
/// cargo exit code (0 on success) plus a [`PrepareSummary`] of every
/// declared component/target/plugin that succeeded (intentionally reporting
/// declared items rather than diffing "already installed" vs "newly
/// installed" by parsing version-sensitive rustup output).
pub(crate) fn run_prepare_inner(
    channel: &str,
    manifest: &crate::core::RustToolchainManifest,
) -> Result<(i32, PrepareSummary), SoldrError> {
    let mut summary = PrepareSummary::default();

    if let Some(code) = crate::toolchain_lower_cache::prepare(channel, manifest)? {
        if code != 0 {
            return Ok((code, summary));
        }
        summary.components_added = manifest.components.clone().unwrap_or_default();
        summary.targets_added = manifest.targets.clone().unwrap_or_default();
    } else {
        let code = install_requirements(channel, manifest, &mut summary)?;
        if code != 0 {
            return Ok((code, summary));
        }
    }

    note_and_link_prepared_toolchain(channel);

    if let Some(soldr_section) = manifest.soldr.as_ref() {
        if !soldr_section.plugins.is_empty() {
            for (name, spec) in &soldr_section.plugins {
                let code = crate::toolchain_plugins::install_plugin(name, spec)?;
                if code != 0 {
                    return Ok((code, summary));
                }
                summary
                    .plugins_installed
                    .push(format_plugin_label(name, spec));
            }
        }
    }

    let build_tools = provision_build_tools()?;
    report_build_tools(&build_tools);
    summary.linker = build_tools
        .linker
        .as_ref()
        .and_then(|linker| linker.reld.as_ref().map(|path| (linker, path)))
        .map(|(linker, path)| LinkerSummary {
            choice: linker.choice.clone(),
            path: path.clone(),
            version: crate::fetch::MANAGED_RELD_VERSION.to_string(),
        });
    summary.build_tools = Some(build_tools);

    Ok((0, summary))
}

fn install_requirements(
    channel: &str,
    manifest: &crate::core::RustToolchainManifest,
    summary: &mut PrepareSummary,
) -> Result<i32, SoldrError> {
    // Lock-free fast path when a read-only lower already serves this channel:
    // check components and targets against the lower without trying to create a
    // lock file inside a potentially read-only RUSTUP_HOME.
    if crate::toolchain_lower::lower_toolchain_dir(channel).is_some()
        && !crate::toolchain_lower::effective_home_has_distinct_toolchain(channel)
    {
        for component in manifest.components.iter().flatten() {
            crate::toolchain_lower::check_lower_component(channel, component)?;
            summary.components_added.push(component.clone());
        }
        for target in manifest.targets.iter().flatten() {
            crate::toolchain_lower::check_lower_target(channel, target)?;
            summary.targets_added.push(target.clone());
        }
        return Ok(0);
    }
    // Hold one home lock across preseed + install + components + targets so
    // concurrent `soldr toolchain prepare` processes never race in downloads/
    // (soldr#4836 / soldr#4892).
    crate::toolchain_funnel::with_home_lock(&format!("prepare toolchain {channel}"), |guard| {
        crate::toolchain_preseed::preseed_declared(guard, channel, manifest);
        let install_code =
            rustup_toolchain_install_with_profile(guard, channel, manifest.profile.as_deref())?;
        if install_code != 0 {
            return Ok(install_code);
        }
        for component in manifest.components.iter().flatten() {
            let code = rustup_component_add(guard, channel, component)?;
            if code != 0 {
                return Ok(code);
            }
            summary.components_added.push(component.clone());
        }
        for target in manifest.targets.iter().flatten() {
            let code = rustup_target_add(guard, channel, target)?;
            if code != 0 {
                return Ok(code);
            }
            summary.targets_added.push(target.clone());
        }
        Ok(0)
    })
}

/// Provision the build tools a native `soldr cargo build` would fetch
/// (soldr#3802): the linker driver's managed LLVM and shim, a selected `reld`,
/// and the managed cmake/ninja. Runs the front door's own functions (see
/// [`crate::cargo_front_door::provision`]), so prepare and build cannot
/// disagree. Idempotent: an already-provisioned root does no network work.
///
/// `run_prepare_inner` is sync but is also called from the async
/// `toolchain ensure` path, so the work runs on a dedicated OS thread with
/// its own current-thread runtime (a nested `block_on` would panic).
pub(crate) fn provision_build_tools() -> Result<BuildToolsSummary, SoldrError> {
    let paths = SoldrPaths::new()?;
    block_on_thread(async move {
        crate::cargo_front_door::provision::provision_native_build_tools(&paths).await
    })
}

/// `soldr toolchain prepare [--target <T>]` (soldr#3806): the usual prepare,
/// then the cc toolchain for `target` when one was requested.
pub(crate) fn run_toolchain_prepare_for_target(target: Option<&str>) -> Result<i32, SoldrError> {
    let code = crate::toolchain::run_toolchain_prepare()?;
    if code != 0 {
        return Ok(code);
    }
    if let Some(target) = target {
        eprintln!("{}", provision_cross_target(target)?.render());
    }
    Ok(0)
}

/// Provision what `soldr cc --target <target>` needs (soldr#3806): the managed
/// LLVM plus the Apple SDK / xwin SDK / sysroot, through the same
/// `cc_cmd::prepare_for_target` the compiler driver runs.
pub(crate) fn provision_cross_target(target: &str) -> Result<CrossToolsSummary, SoldrError> {
    let paths = SoldrPaths::new()?;
    let target = target.to_string();
    block_on_thread(async move {
        crate::cargo_front_door::provision::provision_cross_tools(&paths, &target).await
    })
}

pub(crate) fn block_on_thread<T, F>(future: F) -> Result<T, SoldrError>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, SoldrError>> + Send + 'static,
{
    let handle = std::thread::spawn(move || -> Result<T, SoldrError> {
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                SoldrError::Other(format!("could not create build-tool runtime: {error}"))
            })?;
        crate::platform::wait::block_on_for(&runtime, future, crate::platform::wait::OPERATION_JOIN)
            .unwrap_or_else(|error| {
                Err(SoldrError::Other(format!(
                    "build-tool provisioning: {error}"
                )))
            })
    });
    crate::platform::wait::join_for(handle, crate::platform::wait::OPERATION_JOIN).map_err(
        |_| SoldrError::Other("build-tool provisioning thread panicked or overran".to_string()),
    )?
}

/// True when build tools may be provisioned without a `rust-toolchain.toml`
/// channel: the same opt-ins `soldr cargo` accepts (`RUSTUP_TOOLCHAIN`,
/// `--allow-unpinned` / `SOLDR_ALLOW_UNPINNED`).
pub(crate) fn unpinned_provisioning_allowed() -> bool {
    std::env::current_dir()
        .ok()
        .is_some_and(|cwd| crate::toolchain::require_toolchain_pin(&cwd).is_ok())
}

/// Print the report for a finished provisioning step to stderr.
pub(crate) fn report_build_tools(summary: &BuildToolsSummary) {
    eprintln!("{}", summary.render());
}

/// Format a plugin entry as `name` or `name@version` for the JSON
/// payload. Detailed specs with no version collapse to `name`; bare
/// `*` specs also collapse to `name`.
fn format_plugin_label(name: &str, spec: &crate::core::PluginSpec) -> String {
    let version = match spec {
        crate::core::PluginSpec::Version(v) => Some(v.as_str()),
        crate::core::PluginSpec::Detailed { version, .. } => version.as_deref(),
    };
    let trimmed = version
        .map(str::trim)
        .filter(|v| !v.is_empty() && *v != "*");
    match trimmed {
        Some(v) => format!("{name}@{v}"),
        None => name.to_string(),
    }
}

/// Whether `ensure_cargo_toolchain` should link the resolved toolchain
/// directory into the central store (soldr#4517): whenever the base channel
/// was freshly installed, components or targets were requested in the
/// manifest, or missing standard-library files were repaired.
pub(crate) fn should_link_toolchain(
    fresh_install: bool,
    manifest: &crate::core::RustToolchainManifest,
    repaired_std_libs: bool,
) -> bool {
    fresh_install
        || repaired_std_libs
        || manifest
            .components
            .as_deref()
            .is_some_and(|components| !components.is_empty())
        || manifest
            .targets
            .as_deref()
            .is_some_and(|targets| !targets.is_empty())
}

/// Best-effort record toolchain use and link the prepared toolchain directory
/// into the central store (soldr#4517). Never fails `prepare` or `ensure`.
fn note_and_link_prepared_toolchain(channel: &str) {
    let Ok(paths) = SoldrPaths::new() else {
        return;
    };
    let rustup_home = crate::toolchain::effective_rustup_home();
    link_prepared_toolchain(
        &paths,
        rustup_home.as_deref(),
        channel,
        crate::pyo3_detect::host_triple(),
    );
}

/// Record toolchain use under `paths` and, when `rustup_home` contains the
/// installed directory for `channel`, hardlink its files into the store.
pub(crate) fn link_prepared_toolchain(
    paths: &SoldrPaths,
    rustup_home: Option<&Path>,
    channel: &str,
    host: &str,
) -> Option<crate::toolchain_store::LinkStats> {
    let store = crate::toolchain_store::note_use(paths, channel);
    let rustup_home = rustup_home?;
    crate::toolchain_store::record_home_use(rustup_home, channel);
    let toolchain_dir = discover_prepared_toolchain_dir(rustup_home, channel, host)?;
    Some(crate::toolchain_store::link_toolchain_dir(
        &store,
        &toolchain_dir,
    ))
}

/// Discover the real (non-symlink) installed directory for `channel` under
/// `<rustup_home>/toolchains`: `<channel>-<host>` first, then bare `<channel>`,
/// then an unambiguous `<channel>-*` entry.
fn discover_prepared_toolchain_dir(
    rustup_home: &Path,
    channel: &str,
    host: &str,
) -> Option<PathBuf> {
    let channel = channel.trim();
    if channel.is_empty() || channel.contains(['/', '\\']) {
        return None;
    }
    let toolchains = rustup_home.join("toolchains");
    for candidate in [format!("{channel}-{host}"), channel.to_string()] {
        let dir = toolchains.join(candidate);
        if is_real_dir(&dir) {
            return Some(dir);
        }
    }
    let prefix = format!("{channel}-");
    let mut matches = std::fs::read_dir(&toolchains)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| is_real_dir(&entry.path()))
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix))
        })
        .map(|entry| entry.path());
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent");
        std::fs::write(path, bytes).expect("write file");
    }

    fn count_store_objects(store: &Path) -> usize {
        let Ok(shards) = std::fs::read_dir(store.join("objects")) else {
            return 0;
        };
        shards
            .flatten()
            .filter_map(|shard| std::fs::read_dir(shard.path()).ok())
            .flat_map(|entries| entries.flatten())
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .count()
    }

    #[test]
    fn link_prepared_toolchain_records_use_and_links_host_suffixed_dir() {
        // soldr#5208: assert linking, not the host's workspace mount type.
        soldr_cache::toolchain_store::test_support::assume_writable_sources();
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(root.path().join("soldr"));
        let rustup_home = root.path().join("rustup");
        let host = "x86_64-unknown-linux-gnu";
        let toolchain_dir = rustup_home
            .join("toolchains")
            .join(format!("1.95.0-{host}"));
        write_file(&toolchain_dir.join("bin/rustc"), b"rustc-bytes");
        write_file(&toolchain_dir.join("lib/libstd.rlib"), b"std-bytes");

        let stats = link_prepared_toolchain(&paths, Some(&rustup_home), "1.95.0", host)
            .expect("should discover and link toolchain dir");
        assert_eq!(stats.files, 2);
        assert_eq!(stats.new_objects, 2);
        assert_eq!(stats.deduplicated_files, 0);
        assert_eq!(stats.skipped_files, 0);

        let store = crate::toolchain_store::store_root(&paths);
        assert!(
            store.join("used").join("1.95.0").is_file(),
            "use stamp must be recorded under <store>/used/"
        );
        assert_eq!(
            count_store_objects(&store),
            2,
            "both toolchain files must be stored under <store>/objects/"
        );
        for rel in ["bin/rustc", "lib/libstd.rlib"] {
            let file = std::fs::File::open(toolchain_dir.join(rel)).expect("open linked file");
            assert_eq!(
                crate::platform::fs::links::hard_link_count(&file).expect("link count"),
                2,
                "{rel} must be hardlinked into the store"
            );
        }
    }

    #[test]
    fn link_prepared_toolchain_handles_bare_channel_and_deduplicates_across_homes() {
        // soldr#5208: assert linking, not the host's workspace mount type.
        soldr_cache::toolchain_store::test_support::assume_writable_sources();
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(root.path().join("soldr"));
        let host = "x86_64-unknown-linux-gnu";
        let bare_home = root.path().join("bare-rustup");
        let suffixed_home = root.path().join("suffixed-rustup");

        let bare_dir = bare_home.join("toolchains/nightly-2026-08-15");
        let suffixed_dir = suffixed_home
            .join("toolchains")
            .join(format!("nightly-2026-08-15-{host}"));
        write_file(&bare_dir.join("bin/rustc"), b"shared-rustc-payload");
        write_file(&suffixed_dir.join("bin/rustc"), b"shared-rustc-payload");

        let first = link_prepared_toolchain(&paths, Some(&bare_home), "nightly-2026-08-15", host)
            .expect("bare dir linked");
        assert_eq!(first.new_objects, 1);

        let second =
            link_prepared_toolchain(&paths, Some(&suffixed_home), "nightly-2026-08-15", host)
                .expect("suffixed dir linked");
        assert_eq!(second.deduplicated_files, 1);
        assert_eq!(second.new_objects, 0);
        assert!(crate::platform::fs::identity::same_file(
            &bare_dir.join("bin/rustc"),
            &suffixed_dir.join("bin/rustc")
        ));
    }

    #[test]
    fn link_prepared_toolchain_records_use_when_home_or_dir_is_missing() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(root.path().join("soldr"));
        let store = crate::toolchain_store::store_root(&paths);
        let host = "x86_64-unknown-linux-gnu";

        assert!(link_prepared_toolchain(&paths, None, "1.95.0", host).is_none());
        assert!(store.join("used").join("1.95.0").is_file());

        let empty_home = root.path().join("empty-rustup");
        assert!(link_prepared_toolchain(&paths, Some(&empty_home), "1.96.0", host).is_none());
        assert!(store.join("used").join("1.96.0").is_file());
    }

    #[test]
    fn discover_prepared_toolchain_dir_handles_fallback_and_skips_ambiguous_or_links() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let rustup_home = root.path().join("rustup");
        let toolchains = rustup_home.join("toolchains");

        // Non-host single `<channel>-*` fallback.
        let other = toolchains.join("1.95.0-x86_64-pc-windows-gnu");
        std::fs::create_dir_all(&other).expect("create fallback dir");
        assert_eq!(
            discover_prepared_toolchain_dir(&rustup_home, "1.95.0", "x86_64-pc-windows-msvc"),
            Some(other)
        );

        // Ambiguous `<channel>-*` entries do not guess.
        std::fs::create_dir_all(toolchains.join("nightly-2026-01-01-x86_64-unknown-linux-gnu"))
            .expect("create nightly 1");
        std::fs::create_dir_all(toolchains.join("nightly-2026-02-01-x86_64-unknown-linux-gnu"))
            .expect("create nightly 2");
        assert_eq!(
            discover_prepared_toolchain_dir(&rustup_home, "nightly", "x86_64-unknown-linux-gnu"),
            None
        );

        // Empty or path-like channels are rejected.
        assert_eq!(
            discover_prepared_toolchain_dir(&rustup_home, "", "x86_64-unknown-linux-gnu"),
            None
        );
        assert_eq!(
            discover_prepared_toolchain_dir(&rustup_home, "../escape", "x86_64-unknown-linux-gnu"),
            None
        );

        // Symlinked toolchain (`rustup toolchain link`) is left alone.
        let real_target = root.path().join("linked-target");
        std::fs::create_dir_all(&real_target).expect("create target");
        let linked = toolchains.join("custom-linked");
        if crate::platform::fs::links::create(&real_target.to_string_lossy(), &linked, true).is_ok()
        {
            assert_eq!(
                discover_prepared_toolchain_dir(
                    &rustup_home,
                    "custom-linked",
                    "x86_64-unknown-linux-gnu"
                ),
                None
            );
        }
    }
}

//! Target standard-library files as toolchain readiness evidence (soldr#3376).
//!
//! rustup's `lib/rustlib/components` manifest is a *claim* that
//! `rust-std-<target>` is installed. When the files under
//! `lib/rustlib/<target>/lib` are gone (a poisoned cache, an extraction killed
//! midway, a manual deletion) the claim stays, rustup reports "up to date", and
//! the build fails with `E0463: can't find crate for core/std`. These checks
//! read the files themselves -- `stat` calls only, no process -- so they are
//! cheap enough for the memo-hit path, and they drive both the memo identity and
//! the repair.

use crate::core::toolchain_homes::{ToolchainEnv, ToolchainHomes};
use crate::core::SoldrError;
use std::path::{Path, PathBuf};

/// `lib/rustlib/<triple>/lib/<stem>-<hash>.rlib`, if any.
fn rlib(toolchain_dir: &Path, triple: &str, stem: &str) -> Option<PathBuf> {
    let lib_dir = toolchain_dir
        .join("lib")
        .join("rustlib")
        .join(triple)
        .join("lib");
    let prefix = format!("{stem}-");
    std::fs::read_dir(lib_dir)
        .ok()?
        .filter_map(Result::ok)
        .find(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(&prefix) && name.ends_with(".rlib")
        })
        .map(|entry| entry.path())
}

/// Every triple that must have `libcore`; the host also needs `libstd`.
fn required(host: Option<&str>, targets: &[String]) -> Vec<(String, bool)> {
    let mut triples: Vec<(String, bool)> = Vec::new();
    if let Some(host) = host {
        triples.push((host.to_string(), true));
    }
    for target in targets {
        if !triples.iter().any(|(triple, _)| triple == target) {
            triples.push((target.clone(), false));
        }
    }
    triples
}

/// The triples whose required library files are absent from `toolchain_dir`.
pub(crate) fn missing_std_triples(
    toolchain_dir: &Path,
    host: Option<&str>,
    targets: &[String],
) -> Vec<String> {
    required(host, targets)
        .into_iter()
        .filter(|(triple, needs_std)| {
            rlib(toolchain_dir, triple, "libcore").is_none()
                || (*needs_std && rlib(toolchain_dir, triple, "libstd").is_none())
        })
        .map(|(triple, _)| triple)
        .collect()
}

/// `(triple, libcore length)` for every required triple, or `None` when any
/// required library is missing -- so a deleted library is a memo miss rather
/// than a false hit.
pub(crate) fn std_lib_fingerprint(
    toolchain_dir: &Path,
    host: Option<&str>,
    targets: &[String],
) -> Option<Vec<(String, u64)>> {
    if !missing_std_triples(toolchain_dir, host, targets).is_empty() {
        return None;
    }
    required(host, targets)
        .into_iter()
        .map(|(triple, _)| {
            let core = rlib(toolchain_dir, &triple, "libcore")?;
            let len = std::fs::metadata(core).ok()?.len();
            Some((triple, len))
        })
        .collect()
}

/// The host triple when `toolchain_dir` is named for it (`<channel>-<host>`).
/// A toolchain installed for another host is not judged against this one.
pub(crate) fn host_of_toolchain_dir(toolchain_dir: &Path, host: &str) -> Option<String> {
    let name = toolchain_dir.file_name()?.to_str()?;
    name.ends_with(host).then(|| host.to_string())
}

/// Restore missing standard-library files.
///
/// A Soldr-managed home is repaired by `repair` (remove then re-add the
/// `rust-std` component); a caller-selected `RUSTUP_HOME` is never mutated and
/// fails closed with the directory and the recovery commands (soldr#2977).
pub(crate) fn repair_missing_std_libs(
    channel: &str,
    toolchain_dir: &Path,
    host: Option<&str>,
    targets: &[String],
    caller_selected_home: bool,
    repair: &mut dyn FnMut(&str) -> Result<(), SoldrError>,
) -> Result<(), SoldrError> {
    let missing = missing_std_triples(toolchain_dir, host, targets);
    if missing.is_empty() {
        return Ok(());
    }
    if caller_selected_home {
        return Err(SoldrError::Other(missing_std_guidance(
            channel,
            toolchain_dir,
            &missing,
        )));
    }
    for triple in &missing {
        if !crate::core::quiet::diagnostics_suppressed() {
            eprintln!(
                "soldr: toolchain {channel} lists rust-std-{triple} but its library files are \
                 missing; reinstalling that component (soldr#3376)"
            );
        }
        repair(triple)?;
    }
    let still_missing = missing_std_triples(toolchain_dir, host, targets);
    if still_missing.is_empty() {
        Ok(())
    } else {
        Err(SoldrError::Other(format!(
            "toolchain {channel} is still missing standard-library files for {} after \
             reinstalling rust-std under {}",
            still_missing.join(", "),
            toolchain_dir.display()
        )))
    }
}

/// True when `toolchain_dir` is a symlink or a read-only lower-backed tree
/// that Soldr must never uninstall/reinstall destructively.
fn is_linked_or_lower_dir(toolchain_dir: &Path) -> bool {
    std::fs::symlink_metadata(toolchain_dir).is_ok_and(|meta| meta.file_type().is_symlink())
        || toolchain_dir
            .join(crate::core::scope::LOWER_TOOLCHAIN_STAMP)
            .is_file()
}

/// Like [`repair_missing_std_libs`], but when per-target `rust-std` repair
/// leaves a managed, writable toolchain still missing standard-library files
/// (e.g. a missing `manifest-rust-std-<triple>` that causes `component remove`
/// to roll back and `target add` to report "up to date"), escalates once to
/// `reinstall` and re-verifies (soldr#4841 / soldr#4892).
pub(crate) fn repair_missing_std_libs_or_reinstall(
    channel: &str,
    toolchain_dir: &Path,
    host: Option<&str>,
    targets: &[String],
    caller_selected_home: bool,
    repair: &mut dyn FnMut(&str) -> Result<(), SoldrError>,
    reinstall: &mut dyn FnMut() -> Result<(), SoldrError>,
) -> Result<(), SoldrError> {
    let err = match repair_missing_std_libs(
        channel,
        toolchain_dir,
        host,
        targets,
        caller_selected_home,
        repair,
    ) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };
    if caller_selected_home || is_linked_or_lower_dir(toolchain_dir) {
        return Err(err);
    }
    if !crate::core::quiet::diagnostics_suppressed() {
        eprintln!(
            "soldr: per-target rust-std repair did not restore {channel} ({err}); \
             escalating to full managed toolchain reinstall (soldr#4841)"
        );
    }
    reinstall()?;
    let still_missing = missing_std_triples(toolchain_dir, host, targets);
    if still_missing.is_empty() {
        Ok(())
    } else {
        Err(SoldrError::Other(format!(
            "toolchain {channel} is still missing standard-library files for {} after \
             escalating to full toolchain reinstall under {}",
            still_missing.join(", "),
            toolchain_dir.display()
        )))
    }
}

fn missing_std_guidance(channel: &str, toolchain_dir: &Path, missing: &[String]) -> String {
    let manager = ["rust", "up"].concat();
    let commands = missing
        .iter()
        .map(|triple| {
            format!(
                "`soldr {manager} component remove rust-std-{triple} --toolchain {channel}` \
                 then `soldr {manager} target add {triple} --toolchain {channel}`"
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "Rust toolchain {channel} at {} lists rust-std for {} but the library files are \
         missing (builds would fail with E0463). This is caller-selected RUSTUP_HOME state, \
         so Soldr will not modify it automatically. Run {commands}.",
        toolchain_dir.display(),
        missing.join(", ")
    )
}

/// The installed toolchain directory for `channel` under `rustup_home`:
/// `<channel>-<host>` first, then a bare `<channel>` (custom/linked names).
pub(crate) fn installed_toolchain_dir(
    rustup_home: &Path,
    channel: &str,
    host: &str,
) -> Option<PathBuf> {
    let toolchains = rustup_home.join("toolchains");
    [format!("{channel}-{host}"), channel.to_string()]
        .into_iter()
        .map(|name| toolchains.join(name))
        .find(|dir| dir.is_dir())
}

/// soldr#3793: after an ad hoc `rustup target add <triple>` (a `--target`
/// that no manifest declared), rustup may answer "up to date" over a
/// `rust-std` whose files are gone. Check the files, and repair or fail
/// closed exactly as the declared-target path does.
pub(crate) fn verify_added_target_std(
    rustup_home: &Path,
    channel: &str,
    triple: &str,
    caller_selected_home: bool,
    repair: &mut dyn FnMut(&str) -> Result<(), SoldrError>,
) -> Result<(), SoldrError> {
    let host = crate::pyo3_detect::host_triple();
    let Some(toolchain_dir) = installed_toolchain_dir(rustup_home, channel, host) else {
        // No directory to judge; cargo reports the real state.
        return Ok(());
    };
    repair_missing_std_libs(
        channel,
        &toolchain_dir,
        None,
        &[triple.to_string()],
        caller_selected_home,
        repair,
    )
}

/// Reinstall `rust-std-<triple>` for `channel` in the home locked by `guard`.
pub(crate) fn reinstall_rust_std(
    guard: &crate::core::rustup_home_lock::RustupHomeGuard,
    channel: &str,
    triple: &str,
) -> Result<(), SoldrError> {
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup target add {triple} --toolchain {channel}"
    ))?;
    let rustup = crate::rustup_binary();
    let selector = crate::core::tools::rustup::ToolchainSelector::parse(channel).map_err(|e| {
        SoldrError::InvalidConfiguration {
            message: format!("invalid toolchain channel `{channel}`: {e}"),
        }
    })?;
    let std_component = format!("rust-std-{triple}");
    let component =
        crate::core::tools::rustup::RustupComponent::parse(&std_component).map_err(|e| {
            SoldrError::InvalidConfiguration {
                message: format!("invalid rust-std component `{std_component}`: {e}"),
            }
        })?;
    let overlay = crate::binaries::implicit_toolchain_home_env();
    let remove_client = crate::core::tools::rustup::Rustup::with_options(
        crate::core::tools::rustup::RustupOptions {
            executable: crate::core::tools::rustup::RustupExecutable::Path(&rustup),
            env_overlay: Some(&overlay),
            deadline: crate::core::tools::rustup::RustupDeadline::LongChild,
            ..crate::core::tools::rustup::RustupOptions::default()
        },
    );
    let desc = format!("rustup component remove rust-std-{triple} --toolchain {channel}");
    // A failed removal is not fatal: the component may already be gone.
    let _ =
        crate::toolchain_funnel::run_mutation_locked_watched(guard, &desc, |guard, watchdog| {
            let bound = watchdog
                .watchdog
                .safety_timeout
                .saturating_add(std::time::Duration::from_secs(30));
            crate::cli_runtime::drive_sync_local(
                remove_client.mutate_watched(
                    guard,
                    None,
                    crate::core::tools::rustup::MutationRequest::ComponentRemove {
                        toolchain: selector,
                        component,
                    },
                    watchdog,
                ),
                bound,
            )
            .map_err(|err| crate::cli_runtime::wait_err(&desc, err))?
            .map_err(|err| crate::cli_runtime::rustup_err(&desc, err))
        })?;
    let code = crate::toolchain::rustup_target_add(guard, channel, triple)?;
    if code == 0 {
        Ok(())
    } else {
        Err(SoldrError::Other(format!(
            "target add {triple} exited with code {code}"
        )))
    }
}

/// Lock-free readiness check for `triple`'s `libcore` under `rustup_home` for
/// `channel` (soldr#4414, soldr#4519).
pub(crate) fn target_std_present(rustup_home: &Path, channel: &str, triple: &str) -> bool {
    let host = crate::pyo3_detect::host_triple();
    let Some(toolchain_dir) = installed_toolchain_dir(rustup_home, channel, host) else {
        return false;
    };
    missing_std_triples(&toolchain_dir, None, &[triple.to_string()]).is_empty()
}

/// Filter `triples` to the non-host, deduplicated subset whose `libcore` is
/// absent from `rustup_home` for `channel` (when `channel` is known).
fn missing_targets_for_add(
    rustup_home: &Path,
    channel: Option<&str>,
    triples: &[String],
) -> Vec<String> {
    let host = crate::pyo3_detect::host_triple();
    let mut unique = Vec::with_capacity(triples.len());
    for triple in triples {
        if triple == host || unique.iter().any(|existing| existing == triple) {
            continue;
        }
        if let Some(ch) = channel {
            if target_std_present(rustup_home, ch, triple) {
                continue;
            }
        }
        unique.push(triple.clone());
    }
    unique
}

#[cfg(test)]
fn target_add_args<'a>(missing: &'a [String], effective_channel: Option<&'a str>) -> Vec<&'a str> {
    let mut args = Vec::with_capacity(2 + missing.len() + 2);
    args.push("target");
    args.push("add");
    args.extend(missing.iter().map(String::as_str));
    if let Some(channel) = effective_channel {
        args.push("--toolchain");
        args.push(channel);
    }
    args
}

/// Ensure every non-host target in `triples` has its `rust-std` installed in
/// the active toolchain. Already-installed targets return via the lock-free
/// `libcore` filesystem check without spawning `rustup` (soldr#4414); any
/// missing targets are installed in a single locked `rustup target add` call
/// so rustup downloads and unpacks them concurrently (soldr#4519).
pub(crate) fn ensure_rustup_targets_added(triples: &[String]) -> Result<(), SoldrError> {
    let host = crate::pyo3_detect::host_triple();
    let requested: Vec<String> = {
        let mut unique = Vec::with_capacity(triples.len());
        for triple in triples {
            if triple != host && !unique.iter().any(|existing| existing == triple) {
                unique.push(triple.clone());
            }
        }
        unique
    };
    if requested.is_empty() {
        return Ok(());
    }

    let paths = crate::core::SoldrPaths::new()?;
    let pinned_channel = crate::prepare_cmd::pinned_toolchain_channel()?;
    let env = ToolchainEnv::from_process();
    let homes = ToolchainHomes::provision(&env, &paths);
    let effective_channel =
        crate::toolchain_readiness::resolve_effective_channel(&env, pinned_channel);
    // soldr#4855: add targets to the home that already holds the toolchain,
    // not beside a second copy of it. Soldr repairs std only in a home it
    // manages, so any other serving home is treated as the caller's.
    let search = crate::toolchain_readiness::rustup_home_search()?;
    let rustup_home = match effective_channel.as_deref() {
        Some(channel) => crate::toolchain_readiness::serving_rustup_home(&search, channel, host),
        None => search.install.value.clone(),
    };
    let caller_selected_home =
        env.rustup_home_is_caller_selected() || rustup_home != paths.managed_rustup_home();

    // Lock-free fast path: every requested target already has libcore on disk.
    let missing = missing_targets_for_add(&rustup_home, effective_channel.as_deref(), &requested);
    if missing.is_empty() {
        return Ok(());
    }

    // Serialize rustup mutation per home (rustup does not lock its own home
    // against concurrent target/component mutations): the shared home lock,
    // held through verification and any std repair (soldr#4835).
    crate::toolchain_funnel::with_home_lock_at(&rustup_home, "add rustup targets", |guard| {
        let locked_home = guard.home();
        let result = (|| -> Result<Vec<String>, SoldrError> {
            // Re-check under the lock in case a sibling process just installed them.
            let still_missing =
                missing_targets_for_add(locked_home, effective_channel.as_deref(), &missing);
            if still_missing.is_empty() {
                return Ok(Vec::new());
            }
            // soldr#4851: a read-only lower that lacks a target gets a
            // writable toolchain beside it rather than a failing rustup.
            if let Some(channel) = effective_channel.as_deref() {
                crate::toolchain_lower::provision_writable_on_lower_miss(
                    guard,
                    &homes.cargo_home.value,
                    channel,
                    &format!("target {}", still_missing.join(" ")),
                )?;
            }
            let rustup = crate::binaries::rustup_binary();
            let selector = effective_channel
                .as_deref()
                .map(crate::core::tools::rustup::ToolchainSelector::parse)
                .transpose()
                .map_err(|e| SoldrError::InvalidConfiguration {
                    message: format!("invalid toolchain channel: {e}"),
                })?;
            let mut overlay = crate::core::tools::ToolEnvOverlay::new();
            crate::rustup_origin::route_env(&mut overlay);
            let label = still_missing.join(" ");
            let status = crate::prepare_cmd::run_rustup_target_add(
                guard,
                &rustup,
                Some(&homes.cargo_home.value),
                &overlay,
                crate::core::tools::rustup::MutationRequest::TargetsAdd {
                    toolchain: selector,
                    targets: &still_missing,
                    toolchain_position:
                        crate::core::tools::rustup::ToolchainFlagPosition::AfterTargets,
                },
                &label,
            )?;
            if !status.success() {
                return Err(SoldrError::Other(format!(
                    "rustup target add {label} exited with {status}"
                )));
            }
            Ok(still_missing)
        })();
        let installed = result?;

        // soldr#3793: "up to date" is rustup's claim; verify the files for every
        // newly added triple.
        if let Some(channel) = effective_channel {
            for triple in &installed {
                verify_added_target_std(
                    locked_home,
                    &channel,
                    triple,
                    caller_selected_home,
                    &mut |triple| reinstall_rust_std(guard, &channel, triple),
                )?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toolchain_with(libs: &[(&str, &[&str])]) -> kernal_api::fs::TemporaryDirectory {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        for (triple, files) in libs {
            let lib = dir.path().join("lib/rustlib").join(triple).join("lib");
            std::fs::create_dir_all(&lib).unwrap();
            for file in *files {
                std::fs::write(lib.join(file), b"rlib").unwrap();
            }
        }
        dir
    }

    const HOST: &str = "x86_64-unknown-linux-gnu";
    const WASM: &str = "wasm32-unknown-unknown";

    #[test]
    fn host_needs_core_and_std_and_targets_need_core() {
        let dir = toolchain_with(&[
            (HOST, &["libcore-1.rlib", "libstd-1.rlib"]),
            (WASM, &["libcore-2.rlib"]),
        ]);
        let targets = vec![WASM.to_string()];
        assert!(missing_std_triples(dir.path(), Some(HOST), &targets).is_empty());
        assert!(std_lib_fingerprint(dir.path(), Some(HOST), &targets).is_some());
    }

    #[test]
    fn a_deleted_library_is_missing_and_defeats_the_fingerprint() {
        let dir = toolchain_with(&[(HOST, &["libcore-1.rlib"]), (WASM, &[])]);
        let targets = vec![WASM.to_string()];
        assert_eq!(
            missing_std_triples(dir.path(), Some(HOST), &targets),
            vec![HOST.to_string(), WASM.to_string()]
        );
        assert!(std_lib_fingerprint(dir.path(), Some(HOST), &targets).is_none());
    }

    #[test]
    fn a_toolchain_for_another_host_is_not_judged_against_this_one() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let named = dir.path().join("1.98.1-aarch64-apple-darwin");
        assert_eq!(host_of_toolchain_dir(&named, HOST), None);
        let matching = dir.path().join(format!("1.98.1-{HOST}"));
        assert_eq!(
            host_of_toolchain_dir(&matching, HOST).as_deref(),
            Some(HOST)
        );
    }

    #[test]
    fn a_managed_home_is_repaired_and_a_caller_home_fails_closed() {
        let dir = toolchain_with(&[(HOST, &["libcore-1.rlib", "libstd-1.rlib"]), (WASM, &[])]);
        let targets = vec![WASM.to_string()];
        let lib = dir.path().join("lib/rustlib").join(WASM).join("lib");

        let mut called = Vec::new();
        let caller =
            repair_missing_std_libs("1.98.1", dir.path(), Some(HOST), &targets, true, &mut |t| {
                called.push(t.to_string());
                Ok(())
            })
            .unwrap_err()
            .to_string();
        assert!(
            called.is_empty(),
            "a caller-selected home must not be mutated"
        );
        assert!(
            caller.contains(WASM) && caller.contains("target add"),
            "{caller}"
        );

        repair_missing_std_libs(
            "1.98.1",
            dir.path(),
            Some(HOST),
            &targets,
            false,
            &mut |t| {
                called.push(t.to_string());
                std::fs::write(lib.join("libcore-9.rlib"), b"rlib").unwrap();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(called, vec![WASM.to_string()]);
    }

    #[test]
    fn an_ad_hoc_target_with_missing_files_is_repaired_or_fails_closed() {
        // soldr#3793: no declared targets; `target add` said "up to date".
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let host = crate::pyo3_detect::host_triple();
        let toolchain = home.path().join(format!("toolchains/1.98.1-{host}"));
        let lib = toolchain.join("lib/rustlib").join(WASM).join("lib");
        std::fs::create_dir_all(&lib).unwrap();

        let caller = verify_added_target_std(home.path(), "1.98.1", WASM, true, &mut |_| {
            panic!("a caller-selected home must not be mutated")
        })
        .unwrap_err()
        .to_string();
        assert!(
            caller.contains(WASM) && caller.contains("E0463"),
            "{caller}"
        );

        let mut called = Vec::new();
        verify_added_target_std(home.path(), "1.98.1", WASM, false, &mut |t| {
            called.push(t.to_string());
            std::fs::write(lib.join("libcore-9.rlib"), b"rlib").unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(called, vec![WASM.to_string()]);

        // Files present: no repair.
        verify_added_target_std(home.path(), "1.98.1", WASM, false, &mut |_| {
            panic!("an intact target must not be reinstalled")
        })
        .unwrap();
    }

    #[test]
    fn an_unknown_toolchain_dir_is_not_judged() {
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        verify_added_target_std(home.path(), "1.98.1", WASM, false, &mut |_| {
            panic!("nothing to judge")
        })
        .unwrap();
    }

    #[test]
    fn a_repair_that_restores_nothing_is_an_error() {
        let dir = toolchain_with(&[(WASM, &[])]);
        let targets = vec![WASM.to_string()];
        let error =
            repair_missing_std_libs("1.98.1", dir.path(), None, &targets, false, &mut |_| Ok(()))
                .unwrap_err()
                .to_string();
        assert!(error.contains("still missing"), "{error}");
    }

    #[test]
    fn failed_std_repair_escalates_to_reinstall_for_managed_writable_toolchain() {
        let dir = toolchain_with(&[(WASM, &[])]);
        let targets = vec![WASM.to_string()];
        let mut escalated = false;
        repair_missing_std_libs_or_reinstall(
            "1.98.1",
            dir.path(),
            None,
            &targets,
            false,
            &mut |_| Ok(()),
            &mut || {
                escalated = true;
                std::fs::write(
                    dir.path()
                        .join("lib/rustlib")
                        .join(WASM)
                        .join("lib/libcore-reinstalled.rlib"),
                    b"rlib",
                )
                .unwrap();
                Ok(())
            },
        )
        .unwrap();
        assert!(
            escalated,
            "managed defective std must escalate to reinstall"
        );
    }

    #[test]
    fn caller_selected_or_lower_toolchain_never_escalates_to_reinstall() {
        let dir = toolchain_with(&[(WASM, &[])]);
        let targets = vec![WASM.to_string()];
        let err = repair_missing_std_libs_or_reinstall(
            "1.98.1",
            dir.path(),
            None,
            &targets,
            true,
            &mut |_| panic!("caller-selected home must not run per-target repair"),
            &mut || panic!("caller-selected home must not escalate to reinstall"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("E0463"), "{err}");

        std::fs::write(
            dir.path().join(crate::core::scope::LOWER_TOOLCHAIN_STAMP),
            b"lower",
        )
        .unwrap();
        let err = repair_missing_std_libs_or_reinstall(
            "1.98.1",
            dir.path(),
            None,
            &targets,
            false,
            &mut |_| Ok(()),
            &mut || panic!("lower-backed toolchain must not escalate to destructive reinstall"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("still missing"), "{err}");
    }

    #[test]
    fn target_add_args_uses_effective_channel_with_rustup_toolchain_precedence() {
        let env = ToolchainEnv {
            rustup_toolchain: Some("1.99.0".into()),
            ..ToolchainEnv::default()
        };
        let effective =
            crate::toolchain_readiness::resolve_effective_channel(&env, Some("1.94.1".to_string()));
        assert_eq!(effective.as_deref(), Some("1.99.0"));
        let targets = vec![WASM.to_string()];
        assert_eq!(
            target_add_args(&targets, effective.as_deref()),
            vec!["target", "add", WASM, "--toolchain", "1.99.0"]
        );
        assert_eq!(target_add_args(&targets, None), vec!["target", "add", WASM]);
    }
}

//! Filesystem readiness for the Dylint nightly toolchain.
//!
//! Kept separate from channel selection because this is a durable safety
//! boundary: a directory left by an interrupted manager operation must never
//! be accepted as a usable Dylint toolchain.

use std::path::{Component, Path, PathBuf};

pub(crate) use crate::core::RustupComponentError;
use crate::core::{SoldrError, TargetTriple};
use crate::toolchain_readiness::{classify_toolchain_dir, ToolchainReadiness};

/// Captured outcome of a `rustup component add` invocation so conflict stderr
/// can be classified into [`RustupComponentError`] rather than lost in a bare
/// exit status (soldr#5753).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComponentAddOutput {
    pub(crate) exit_code: i32,
    pub(crate) stderr: String,
}

/// Parse `rustup component add` stderr into a typed [`RustupComponentError`]
/// when a structured failure mode (such as a file conflict) is present
/// (soldr#5753, `FastLED/fbuild` run `52263496730`).
///
/// Recognizes single-line and line-wrapped forms of rustup's diagnostic:
/// `error: failed to install component: '<component>', detected conflict: '<path>'`.
pub(crate) fn parse_rustup_component_error(stderr: &str) -> Option<RustupComponentError> {
    const COMPONENT_MARKER: &str = "failed to install component:";
    const CONFLICT_MARKER: &str = "detected conflict:";

    let after_component = stderr.split_once(COMPONENT_MARKER)?.1;
    let (component, rest) = extract_single_quoted_token(after_component)?;
    let after_conflict = rest.split_once(CONFLICT_MARKER)?.1;
    let (conflict_path, _) = extract_single_quoted_token(after_conflict)?;
    if component.is_empty() || conflict_path.is_empty() {
        return None;
    }
    Some(RustupComponentError::FileConflict {
        component: component.to_string(),
        conflict_path: PathBuf::from(conflict_path),
    })
}

fn extract_single_quoted_token(input: &str) -> Option<(&str, &str)> {
    let (_, after_open) = input.split_once('\'')?;
    let (token, after_close) = after_open.split_once('\'')?;
    Some((token, after_close))
}

/// Resolve a conflict path reported by rustup strictly inside `toolchain_dir`.
///
/// Rejects empty, absolute, prefixed, or parent-traversing (`..`) paths so
/// untrusted stderr can never remove files outside the writable toolchain tree.
fn safe_conflict_path_in_toolchain(toolchain_dir: &Path, conflict_path: &Path) -> Option<PathBuf> {
    let mut has_normal = false;
    for component in conflict_path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    has_normal.then(|| toolchain_dir.join(conflict_path))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DylintToolchainReadiness {
    Missing,
    Ready {
        qualified: String,
        directory: PathBuf,
    },
    Partial {
        qualified: String,
        directory: PathBuf,
        missing: Vec<&'static str>,
    },
}

/// Filesystem-only readiness probe for the Dylint nightly. A directory alone
/// is not evidence of a usable toolchain: both the channel manifest and the
/// compiler binary must be present.
pub(crate) fn dylint_toolchain_readiness_at(
    manager_home: &Path,
    channel: &str,
) -> DylintToolchainReadiness {
    let toolchains_dir = manager_home.join("toolchains");
    let mut candidates = Vec::new();
    let exact = toolchains_dir.join(channel);
    if exact.is_dir() {
        candidates.push(exact);
    }
    if let Ok(triple) = TargetTriple::host() {
        let host = toolchains_dir.join(format!("{channel}-{}", triple.triple()));
        if host.is_dir() && !candidates.contains(&host) {
            candidates.push(host);
        }
    }
    let Ok(entries) = std::fs::read_dir(&toolchains_dir) else {
        return DylintToolchainReadiness::Missing;
    };
    let prefix = format!("{channel}-");
    for entry in entries.filter_map(Result::ok) {
        let directory = entry.path();
        if entry.file_name().to_string_lossy().starts_with(&prefix)
            && directory.is_dir()
            && !candidates.contains(&directory)
        {
            candidates.push(directory);
        }
    }
    let Some(directory) = candidates.into_iter().next() else {
        return DylintToolchainReadiness::Missing;
    };
    let qualified = directory
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(channel)
        .to_string();
    match classify_toolchain_dir(&directory) {
        ToolchainReadiness::Ready => DylintToolchainReadiness::Ready {
            qualified,
            directory,
        },
        ToolchainReadiness::Partial(missing) => DylintToolchainReadiness::Partial {
            qualified,
            directory,
            missing: missing.paths(),
        },
        // The candidate was selected only after `is_dir`; a deletion race is
        // indistinguishable from no installed selected toolchain and must not
        // be reclassified as ready.
        ToolchainReadiness::Missing => DylintToolchainReadiness::Missing,
    }
}

pub(crate) fn ensure_dylint_toolchain_ready_at<F>(
    manager_home: &Path,
    channel: &str,
    install: F,
) -> Result<(), SoldrError>
where
    F: FnOnce() -> Result<i32, SoldrError>,
{
    match dylint_toolchain_readiness_at(manager_home, channel) {
        DylintToolchainReadiness::Ready { .. } => Ok(()),
        DylintToolchainReadiness::Partial {
            qualified,
            directory,
            missing,
        } => Err(partial_dylint_toolchain_error(
            &qualified, &directory, &missing,
        )),
        DylintToolchainReadiness::Missing => {
            let code = install()?;
            if code != 0 {
                return Err(SoldrError::ToolchainInstall {
                    message: format!("manager failed to install {channel} (exit {code})"),
                });
            }
            match dylint_toolchain_readiness_at(manager_home, channel) {
                DylintToolchainReadiness::Ready { .. } => Ok(()),
                DylintToolchainReadiness::Partial {
                    qualified,
                    directory,
                    missing,
                } => Err(partial_dylint_toolchain_error(
                    &qualified, &directory, &missing,
                )),
                DylintToolchainReadiness::Missing => Err(SoldrError::ToolchainInstall {
                    message: format!(
                        "manager reported successful installation of {channel}, but no toolchain directory was created"
                    ),
                }),
            }
        }
    }
}

pub(crate) fn partial_dylint_toolchain_error(
    qualified: &str,
    directory: &Path,
    missing: &[&str],
) -> SoldrError {
    let manager = ["rust", "up"].concat();
    SoldrError::ToolchainInstall {
        message: format!(
            "Dylint toolchain {qualified} is partial at {}: missing {}. Do not add components to this incomplete toolchain. Run `soldr {manager} toolchain uninstall {qualified}` then rerun `soldr dylint`. If the manager cannot remove it, remove the exact directory `{}` and rerun `soldr dylint`.",
            directory.display(),
            missing.join(", "),
            directory.display(),
        ),
    }
}

/// Fast-path check against rustup's on-disk `lib/rustlib/components` manifest
/// AND each component's on-disk payload, skipping `rustup component` calls when
/// every required Dylint component is genuinely installed (soldr#4519, #4687).
pub(crate) fn required_components_ready_on_disk(
    manager_home: &Path,
    channel: &str,
    required: &[&str],
) -> bool {
    required_components_ready_on_disk_for_host(
        manager_home,
        channel,
        crate::pyo3_detect::host_triple(),
        required,
    )
}

pub(crate) fn required_components_ready_on_disk_for_host(
    manager_home: &Path,
    channel: &str,
    host: &str,
    required: &[&str],
) -> bool {
    let DylintToolchainReadiness::Ready { directory, .. } =
        dylint_toolchain_readiness_at(manager_home, channel)
    else {
        return false;
    };
    required.iter().all(|component| {
        crate::core::scope::toolchain_manifest_has_component(&directory, component)
            && crate::core::scope::component_payload_present(&directory, host, component)
    })
}

/// Ensure every component in `required` is installed AND has its on-disk
/// payload present for `host` under `manager_home` (soldr#4687).
///
/// Must be called under the per-`RUSTUP_HOME` Dylint rustup lock.
/// - If a component's payload is missing from a stamped read-only lower
///   toolchain, fails fast with [`SoldrError::ToolchainLowerReadOnly`].
/// - If `lib/rustlib/components` already claims the component is installed on a
///   writable toolchain while its payload is missing (the poisoned/raced state),
///   invokes `remove_component` before `add_component`, then re-verifies the
///   payload before returning `Ok(())`.
pub(crate) fn ensure_dylint_components_ready_at(
    manager_home: &Path,
    channel: &str,
    host: &str,
    required: &[&str],
    remove_component: &mut dyn FnMut(&str) -> Result<i32, SoldrError>,
    add_component: &mut dyn FnMut(&str) -> Result<i32, SoldrError>,
) -> Result<(), SoldrError> {
    let mut wrapped_add = |component: &str| {
        add_component(component).map(|exit_code| ComponentAddOutput {
            exit_code,
            stderr: String::new(),
        })
    };
    ensure_dylint_components_ready_with_recovery_at(
        manager_home,
        channel,
        host,
        required,
        remove_component,
        &mut wrapped_add,
        None,
    )
}

/// Callback invoked under the held Dylint rustup lock to recover from a
/// [`RustupComponentError::FileConflict`] (for example uninstalling and
/// reinstalling the conflicted toolchain).
pub(crate) type ConflictRecoveryFn<'a> =
    dyn FnMut(&RustupComponentError) -> Result<(), SoldrError> + 'a;

/// Like [`ensure_dylint_components_ready_at`], but accepts captured `rustup`
/// stderr and performs deterministic single-retry transactional recovery on
/// [`RustupComponentError::FileConflict`] under the held Dylint rustup lock
/// (soldr#5753, `FastLED/fbuild` run `52263496730`).
pub(crate) fn ensure_dylint_components_ready_with_recovery_at<'a>(
    manager_home: &Path,
    channel: &str,
    host: &str,
    required: &[&str],
    remove_component: &mut dyn FnMut(&str) -> Result<i32, SoldrError>,
    add_component: &mut dyn FnMut(&str) -> Result<ComponentAddOutput, SoldrError>,
    mut recover_conflict: Option<&mut ConflictRecoveryFn<'a>>,
) -> Result<(), SoldrError> {
    let directory = match dylint_toolchain_readiness_at(manager_home, channel) {
        DylintToolchainReadiness::Ready { directory, .. } => directory,
        DylintToolchainReadiness::Partial {
            qualified,
            directory,
            missing,
        } => {
            return Err(partial_dylint_toolchain_error(
                &qualified, &directory, &missing,
            ))
        }
        DylintToolchainReadiness::Missing => {
            return Err(SoldrError::ToolchainInstall {
                message: format!(
                    "Dylint toolchain {channel} is missing under {}",
                    manager_home.display()
                ),
            })
        }
    };
    let is_stamped_lower = directory
        .join(crate::core::scope::LOWER_TOOLCHAIN_STAMP)
        .is_file();

    for component in required {
        let manifest_present =
            crate::core::scope::toolchain_manifest_has_component(&directory, component);
        let payload_present =
            crate::core::scope::component_payload_present(&directory, host, component);
        if manifest_present && payload_present {
            continue;
        }
        if is_stamped_lower {
            let lower = crate::core::toolchain_lower()
                .unwrap_or_else(|| {
                    std::fs::canonicalize(&directory).unwrap_or_else(|_| directory.clone())
                })
                .display()
                .to_string();
            return Err(SoldrError::ToolchainLowerReadOnly(
                crate::core::ReadOnlyLowerError {
                    what: format!("component {component}"),
                    channel: channel.to_string(),
                    lower,
                },
            ));
        }
        if !payload_present && manifest_present {
            if !crate::core::quiet::diagnostics_suppressed() {
                eprintln!(
                    "soldr: Dylint toolchain {channel} lists {component} in lib/rustlib/components \
                     but its payload is missing; removing and reinstalling {component} (soldr#4687)"
                );
            }
            // A failed removal is non-fatal (the component may already be half-gone);
            // still propagate hard errors like the install tripwire.
            let _ = remove_component(component)?;
        }
        let mut outcome = add_component(component)?;
        if outcome.exit_code != 0 {
            if let Some(conflict_err) = parse_rustup_component_error(&outcome.stderr) {
                let recovered = attempt_conflict_recovery(
                    &directory,
                    channel,
                    component,
                    &conflict_err,
                    remove_component,
                    recover_conflict.as_deref_mut(),
                )?;
                if recovered {
                    outcome = add_component(component)?;
                }
                if outcome.exit_code != 0 {
                    let final_err =
                        parse_rustup_component_error(&outcome.stderr).unwrap_or(conflict_err);
                    return Err(SoldrError::RustupComponent(final_err));
                }
            } else {
                return Err(SoldrError::RustupComponent(
                    RustupComponentError::AddFailed {
                        channel: channel.to_string(),
                        component: (*component).to_string(),
                        exit_code: outcome.exit_code,
                        stderr_excerpt: outcome.stderr.trim().to_string(),
                    },
                ));
            }
        }
        if !crate::core::scope::component_payload_present(&directory, host, component) {
            return Err(SoldrError::RustupComponent(
                RustupComponentError::MissingPayloadAfterInstall {
                    channel: channel.to_string(),
                    component: (*component).to_string(),
                    directory: directory.clone(),
                },
            ));
        }
    }
    Ok(())
}

fn attempt_conflict_recovery<'a>(
    toolchain_dir: &Path,
    channel: &str,
    component: &str,
    conflict_err: &RustupComponentError,
    remove_component: &mut dyn FnMut(&str) -> Result<i32, SoldrError>,
    recover_conflict: Option<&mut ConflictRecoveryFn<'a>>,
) -> Result<bool, SoldrError> {
    let RustupComponentError::FileConflict { conflict_path, .. } = conflict_err else {
        return Ok(false);
    };
    if let Some(recover) = recover_conflict {
        if !crate::core::quiet::diagnostics_suppressed() {
            eprintln!(
                "soldr: detected rustup file conflict at '{}' while adding {component} to \
                 {channel}; running transactional recovery under lock (soldr#5753)",
                conflict_path.display()
            );
        }
        recover(conflict_err)?;
        return Ok(true);
    }
    let Some(target) = safe_conflict_path_in_toolchain(toolchain_dir, conflict_path) else {
        return Ok(false);
    };
    let Ok(meta) = std::fs::symlink_metadata(&target) else {
        return Ok(false);
    };
    if meta.is_dir() {
        return Ok(false);
    }
    if !crate::core::quiet::diagnostics_suppressed() {
        eprintln!(
            "soldr: removing stale conflicting file {} and retrying {component} for {channel} \
             (soldr#5753)",
            target.display()
        );
    }
    std::fs::remove_file(&target)?;
    let _ = remove_component(component)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const FASTLED_CONFLICT_STDERR: &str = "info: downloading component 'rustc-dev'\n\
error: failed to install component: 'rustc-dev-x86_64-unknown-linux-gnu', \
detected conflict: 'lib/rustlib/rustc-src/rust/Cargo.lock'\n";

    fn seed_writable_toolchain(
        rustup_home: &Path,
        channel: &str,
        host: &str,
    ) -> (PathBuf, PathBuf) {
        let toolchain_dir = rustup_home
            .join("toolchains")
            .join(format!("{channel}-{host}"));
        std::fs::create_dir_all(toolchain_dir.join("bin")).unwrap();
        std::fs::create_dir_all(toolchain_dir.join("lib/rustlib")).unwrap();
        std::fs::write(
            toolchain_dir
                .join("bin")
                .join(crate::platform::executable::name::native("rustc")),
            b"stub",
        )
        .unwrap();
        std::fs::write(
            toolchain_dir.join("lib/rustlib/multirust-channel-manifest.toml"),
            b"manifest-version = '2'\n",
        )
        .unwrap();
        let host_lib = toolchain_dir.join("lib/rustlib").join(host).join("lib");
        std::fs::create_dir_all(&host_lib).unwrap();
        std::fs::write(host_lib.join("libcore-0123456789abcdef.rlib"), b"core").unwrap();
        std::fs::write(host_lib.join("libstd-0123456789abcdef.rlib"), b"std").unwrap();
        (toolchain_dir, host_lib)
    }

    #[test]
    fn parses_fastled_52263496730_file_conflict_stderr() {
        let parsed = parse_rustup_component_error(FASTLED_CONFLICT_STDERR)
            .expect("must parse rustup detected conflict stderr");
        assert_eq!(
            parsed,
            RustupComponentError::FileConflict {
                component: "rustc-dev-x86_64-unknown-linux-gnu".to_string(),
                conflict_path: PathBuf::from("lib/rustlib/rustc-src/rust/Cargo.lock"),
            }
        );
    }

    #[test]
    fn parses_multiline_wrapped_conflict_and_ignores_unrelated_stderr() {
        let wrapped = "error: failed to install component:\n  \
            'rustfmt-preview-x86_64-unknown-linux-gnu',\n  \
            detected conflict: 'bin/cargo-fmt'\n";
        assert_eq!(
            parse_rustup_component_error(wrapped),
            Some(RustupComponentError::FileConflict {
                component: "rustfmt-preview-x86_64-unknown-linux-gnu".to_string(),
                conflict_path: PathBuf::from("bin/cargo-fmt"),
            })
        );
        assert_eq!(
            parse_rustup_component_error("error: network timeout while downloading component"),
            None
        );
    }

    #[test]
    fn file_conflict_recovers_by_removing_stale_file_inside_writable_toolchain() {
        let rustup_home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-11-13";
        let host = "x86_64-unknown-linux-gnu";
        let (toolchain_dir, host_lib) = seed_writable_toolchain(rustup_home.path(), channel, host);
        let conflict_file = toolchain_dir.join("lib/rustlib/rustc-src/rust/Cargo.lock");
        std::fs::create_dir_all(conflict_file.parent().unwrap()).unwrap();
        std::fs::write(&conflict_file, b"stale leftover").unwrap();

        let events = RefCell::new(Vec::new());
        let attempts = RefCell::new(0usize);
        ensure_dylint_components_ready_with_recovery_at(
            rustup_home.path(),
            channel,
            host,
            &["rustc-dev"],
            &mut |component| {
                events.borrow_mut().push(format!("remove:{component}"));
                Ok(0)
            },
            &mut |component| {
                let mut n = attempts.borrow_mut();
                *n += 1;
                events.borrow_mut().push(format!("add:{component}:{}", *n));
                if *n == 1 {
                    assert!(conflict_file.exists());
                    return Ok(ComponentAddOutput {
                        exit_code: 1,
                        stderr: FASTLED_CONFLICT_STDERR.to_string(),
                    });
                }
                assert!(
                    !conflict_file.exists(),
                    "recovery must remove stale conflicting file before retry"
                );
                std::fs::write(host_lib.join("librustc_data_structures-1.rmeta"), b"r").unwrap();
                std::fs::write(host_lib.join("librustc_driver-1.so"), b"d").unwrap();
                Ok(ComponentAddOutput {
                    exit_code: 0,
                    stderr: String::new(),
                })
            },
            None,
        )
        .expect("conflict recovery should succeed on bounded retry");

        assert_eq!(
            events.into_inner(),
            vec!["add:rustc-dev:1", "remove:rustc-dev", "add:rustc-dev:2"]
        );
    }

    #[test]
    fn file_conflict_invokes_custom_transactional_recovery_and_bounds_retries() {
        let rustup_home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-11-13";
        let host = "x86_64-unknown-linux-gnu";
        let (_toolchain_dir, _host_lib) =
            seed_writable_toolchain(rustup_home.path(), channel, host);

        let recovered_conflicts = RefCell::new(Vec::new());
        let add_calls = RefCell::new(0usize);
        let mut recover = |err: &RustupComponentError| {
            recovered_conflicts.borrow_mut().push(err.clone());
            Ok(())
        };
        let err = ensure_dylint_components_ready_with_recovery_at(
            rustup_home.path(),
            channel,
            host,
            &["rustc-dev"],
            &mut |_| Ok(0),
            &mut |_| {
                *add_calls.borrow_mut() += 1;
                Ok(ComponentAddOutput {
                    exit_code: 1,
                    stderr: FASTLED_CONFLICT_STDERR.to_string(),
                })
            },
            Some(&mut recover),
        )
        .expect_err("persistent conflict must fail closed after bounded single retry");

        assert_eq!(
            *add_calls.borrow(),
            2,
            "must attempt initial + 1 retry only"
        );
        assert_eq!(recovered_conflicts.borrow().len(), 1);
        assert!(
            matches!(
                err,
                SoldrError::RustupComponent(RustupComponentError::FileConflict {
                    ref component,
                    ref conflict_path,
                }) if component == "rustc-dev-x86_64-unknown-linux-gnu"
                    && conflict_path == Path::new("lib/rustlib/rustc-src/rust/Cargo.lock")
            ),
            "expected typed RustupComponentError::FileConflict, got {err:?}"
        );
    }

    #[test]
    fn file_conflict_rejects_parent_traversal_and_absolute_paths() {
        let rustup_home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-11-13";
        let host = "x86_64-unknown-linux-gnu";
        let (toolchain_dir, _) = seed_writable_toolchain(rustup_home.path(), channel, host);
        let outside = rustup_home.path().join("sentinel.txt");
        std::fs::write(&outside, b"must-stay").unwrap();

        assert!(
            safe_conflict_path_in_toolchain(&toolchain_dir, Path::new("../sentinel.txt")).is_none()
        );
        assert!(safe_conflict_path_in_toolchain(&toolchain_dir, &outside).is_none());

        let traversal_stderr = "error: failed to install component: 'rustc-dev', \
            detected conflict: '../../sentinel.txt'";
        let err = ensure_dylint_components_ready_with_recovery_at(
            rustup_home.path(),
            channel,
            host,
            &["rustc-dev"],
            &mut |_| panic!("must not remove on unsafe traversal conflict path"),
            &mut |_| {
                Ok(ComponentAddOutput {
                    exit_code: 1,
                    stderr: traversal_stderr.to_string(),
                })
            },
            None,
        )
        .expect_err("unsafe conflict path must fail closed");
        assert!(
            outside.exists(),
            "file outside toolchain must remain untouched"
        );
        assert!(matches!(
            err,
            SoldrError::RustupComponent(RustupComponentError::FileConflict { .. })
        ));
    }
}

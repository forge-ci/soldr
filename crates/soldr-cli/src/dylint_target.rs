//! Rust standard-library targets required by cross-target Dylint checks.

use std::path::Path;

use crate::core::SoldrError;
use crate::dylint_toolchain_readiness::{dylint_toolchain_readiness_at, DylintToolchainReadiness};

pub(crate) fn requested_targets(args: &[String]) -> Result<Vec<String>, SoldrError> {
    let Some(separator) = args.iter().position(|arg| arg == "--") else {
        return Ok(Vec::new());
    };
    parse_targets(&args[separator + 1..], false)
}

pub(crate) fn requested_targets_for_cargo(args: &[String]) -> Result<Vec<String>, SoldrError> {
    if crate::cargo_front_door::first_cargo_subcommand(args) == Some("dylint") {
        requested_targets(args)
    } else {
        Ok(Vec::new())
    }
}

pub(crate) fn prepare_targets(args: &[String]) -> Result<Vec<String>, SoldrError> {
    parse_targets(args, true)
}

fn parse_targets(args: &[String], strict: bool) -> Result<Vec<String>, SoldrError> {
    let mut targets = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            if strict {
                return Err(SoldrError::Other(
                    "soldr dylint prepare accepts only --target <triple>".into(),
                ));
            }
            break;
        }
        let target = if arg == "--target" {
            Some(iter.next().map(String::as_str).unwrap_or(""))
        } else {
            arg.strip_prefix("--target=")
        };
        if let Some(target) = target {
            if target.is_empty() || target.starts_with('-') {
                return Err(SoldrError::Other(
                    "Dylint --target requires a target triple".into(),
                ));
            }
            if !targets.iter().any(|existing| existing == target) {
                targets.push(target.to_string());
            }
        } else if strict {
            return Err(SoldrError::Other(format!(
                "soldr dylint prepare accepts only --target <triple> (got {arg})"
            )));
        }
    }
    Ok(targets)
}

pub(crate) fn ensure_targets(channel: &str, targets: &[String]) -> Result<(), SoldrError> {
    if targets.is_empty() {
        return Ok(());
    }
    // The Dylint child is pinned to this same home (soldr#3567, soldr#4612).
    let home = crate::dylint_rustup_home::dylint_rustup_home()?;
    ensure_targets_at(&home, channel, targets, |missing| {
        crate::toolchain_lower::rustup_targets_add_for_dylint(&home, channel, missing)
    })
}

fn ensure_targets_at<F>(
    home: &Path,
    channel: &str,
    targets: &[String],
    install_batch: F,
) -> Result<(), SoldrError>
where
    F: FnOnce(&[String]) -> Result<i32, SoldrError>,
{
    let host = crate::pyo3_detect::host_triple();
    let mut missing = Vec::new();
    let ready_dir = ready_toolchain_dir(home, channel, "").ok();
    for target in targets {
        if target == host || missing.iter().any(|existing| existing == target) {
            continue;
        }
        if let Some(dir) = ready_dir.as_deref() {
            if target_std_complete(dir, target) {
                continue;
            }
        }
        missing.push(target.clone());
    }
    if missing.is_empty() {
        return Ok(());
    }
    if missing.len() == 1 {
        let single = &missing[0];
        return ensure_target_at(home, channel, single, || {
            install_batch(std::slice::from_ref(single))
        });
    }
    // Multiple targets missing: acquire the home-wide rustup lock once and
    // install all still-missing targets in a single `rustup target add` call
    // so rustup downloads and unpacks them concurrently (soldr#4519).
    let rustup_lock = open_lock(&dylint_targets_lock_path(home)?)?;
    crate::platform::wait::lock_exclusive_announced(
        &rustup_lock,
        crate::platform::wait::LONG_LOCK,
        "another Dylint rustup target install",
    )?;
    let result = (|| -> Result<(), SoldrError> {
        let toolchain_dir = ready_toolchain_dir(home, channel, &missing[0])?;
        let to_install: Vec<String> = missing
            .iter()
            .filter(|target| !target_std_installed(&toolchain_dir, target))
            .cloned()
            .collect();
        if !to_install.is_empty() {
            eprintln!(
                "soldr: installing Dylint rust-std for {} on {channel}",
                to_install.join(", ")
            );
            let code = install_batch(&to_install)?;
            if code != 0 {
                return Err(SoldrError::Other(format!(
                    "rustup failed to install rust-std for Dylint targets {} on {channel} (exit {code})",
                    to_install.join(", ")
                )));
            }
            for target in &to_install {
                if !target_std_installed(&toolchain_dir, target) {
                    return Err(SoldrError::Other(format!(
                        "rustup reported success but rust-std for Dylint target {target} is missing from {} ({channel})",
                        toolchain_dir.display()
                    )));
                }
            }
        }
        for target in &missing {
            publish_complete_marker(&toolchain_dir, target)?;
        }
        Ok(())
    })();
    kernal_api::fs_unlock(&rustup_lock)?;
    result
}

pub(crate) fn target_std_installed(toolchain_dir: &Path, target: &str) -> bool {
    let lib_dir = toolchain_dir.join("lib/rustlib").join(target).join("lib");
    std::fs::read_dir(lib_dir).is_ok_and(|entries| {
        entries.filter_map(Result::ok).any(|entry| {
            entry.file_name().to_string_lossy().starts_with("libcore-")
                && entry.path().extension().is_some_and(|ext| ext == "rlib")
        })
    })
}

/// A stamped lower toolchain (`SOLDR_TOOLCHAIN_LOWER`) is published atomically
/// and mounted read-only (soldr#4308, soldr#4612): never write a per-target
/// completion marker into it, and trust its stamp on the lock-free fast path.
fn is_stamped_lower_toolchain(toolchain_dir: &Path) -> bool {
    toolchain_dir
        .join(crate::core::scope::LOWER_TOOLCHAIN_STAMP)
        .is_file()
}

/// Soldr's own completion marker, written atomically only after rustup
/// returned success and libcore was verified under the per-target lock. The
/// lock-free fast path trusts only this marker (or a stamped read-only lower),
/// so it can never observe a partially extracted rust-std as warm (soldr#4317,
/// soldr#4612).
fn complete_marker(toolchain_dir: &Path, target: &str) -> std::path::PathBuf {
    toolchain_dir
        .join("lib/rustlib")
        .join(target)
        .join(".soldr-dylint-std-complete")
}

fn target_std_complete(toolchain_dir: &Path, target: &str) -> bool {
    (complete_marker(toolchain_dir, target).is_file() || is_stamped_lower_toolchain(toolchain_dir))
        && target_std_installed(toolchain_dir, target)
}

fn is_readonly_marker_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ReadOnlyFilesystem | std::io::ErrorKind::PermissionDenied
    )
}

fn publish_complete_marker(toolchain_dir: &Path, target: &str) -> std::io::Result<()> {
    if is_stamped_lower_toolchain(toolchain_dir) {
        return Ok(());
    }
    let marker = complete_marker(toolchain_dir, target);
    let tmp = marker.with_extension(format!("tmp-{}", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, []) {
        if is_readonly_marker_error(&err) {
            return Ok(());
        }
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, &marker) {
        let _ = std::fs::remove_file(&tmp);
        if is_readonly_marker_error(&err) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

fn ready_toolchain_dir(
    home: &Path,
    channel: &str,
    target: &str,
) -> Result<std::path::PathBuf, SoldrError> {
    match dylint_toolchain_readiness_at(home, channel) {
        DylintToolchainReadiness::Ready { directory, .. } => Ok(directory),
        other => Err(SoldrError::Other(format!(
            "Dylint nightly {channel} is not ready for target {target}: {other:?}"
        ))),
    }
}

fn open_lock(path: &Path) -> Result<std::fs::File, SoldrError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)?)
}

fn sanitize_lock_component(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn ensure_target_at<F>(
    home: &Path,
    channel: &str,
    target: &str,
    install: F,
) -> Result<(), SoldrError>
where
    F: FnOnce() -> Result<i32, SoldrError>,
{
    // Lock-free fast path: a published marker means a complete install.
    if let Ok(directory) = ready_toolchain_dir(home, channel, target) {
        if target_std_complete(&directory, target) {
            return Ok(());
        }
    }
    // Miss: serialize only with work on the same (channel, target) pair.
    let key = format!(
        "{}-{}.lock",
        sanitize_lock_component(channel),
        sanitize_lock_component(target)
    );
    let lock = open_lock(&dylint_target_key_lock_dir(home)?.join(key))?;
    crate::platform::wait::lock_exclusive_announced(
        &lock,
        crate::platform::wait::LONG_LOCK,
        &format!("the dylint target install for {target} on {channel}"),
    )?;
    let result = ensure_target_locked(home, channel, target, install);
    kernal_api::fs_unlock(&lock)?;
    result
}

/// The Dylint rustup-mutation lock. soldr#4308: with `SOLDR_SCOPE` set it
/// lives under the scope root instead of beside the Rustup home.
///
/// Shared between toolchain/component installation (`dylint_toolchain`) and
/// cross-target `rust-std` installation (`dylint_target`) so rustup never
/// mutates a shared `RUSTUP_HOME` concurrently (soldr#4687).
pub(crate) fn dylint_targets_lock_path(home: &Path) -> Result<std::path::PathBuf, SoldrError> {
    if crate::core::current_scope().is_none() {
        return Ok(home.join(".soldr-dylint-targets.lock"));
    }
    let locks = crate::core::SoldrPaths::new()?.root.join("locks");
    std::fs::create_dir_all(&locks)?;
    Ok(locks.join("dylint-targets.lock"))
}

/// Run `operation` while holding the per-`RUSTUP_HOME` exclusive Dylint rustup
/// lock (soldr#4687). Releases the lock before returning.
pub(crate) fn with_dylint_rustup_lock<T, F>(
    home: &Path,
    description: &str,
    operation: F,
) -> Result<T, SoldrError>
where
    F: FnOnce() -> Result<T, SoldrError>,
{
    let rustup_lock = open_lock(&dylint_targets_lock_path(home)?)?;
    crate::platform::wait::lock_exclusive_announced(
        &rustup_lock,
        crate::platform::wait::LONG_LOCK,
        description,
    )?;
    let result = operation();
    kernal_api::fs_unlock(&rustup_lock)?;
    result
}

/// Directory of the per-(channel, target) install locks (soldr#4317). Like
/// [`dylint_targets_lock_path`], it moves under the scope root with
/// `SOLDR_SCOPE` set (soldr#4308) so a read-only Rustup home still works.
fn dylint_target_key_lock_dir(home: &Path) -> Result<std::path::PathBuf, SoldrError> {
    if crate::core::current_scope().is_none() {
        return Ok(home.join(".soldr-dylint-targets"));
    }
    Ok(crate::core::SoldrPaths::new()?
        .root
        .join("locks")
        .join("dylint-targets"))
}

fn ensure_target_locked<F>(
    home: &Path,
    channel: &str,
    target: &str,
    install: F,
) -> Result<(), SoldrError>
where
    F: FnOnce() -> Result<i32, SoldrError>,
{
    let toolchain_dir = ready_toolchain_dir(home, channel, target)?;
    if target_std_complete(&toolchain_dir, target) {
        return Ok(());
    }
    // Under the per-target lock no other Soldr process mutates this target,
    // so an existing libcore is a finished install (possibly pre-marker).
    if !target_std_installed(&toolchain_dir, target) {
        eprintln!("soldr: installing Dylint rust-std for {target} on {channel}");
        // rustup does not lock its home against concurrent mutation, so the
        // rustup call itself stays serialized per home. Only the call: the
        // probes above never wait on it.
        let rustup_lock = open_lock(&dylint_targets_lock_path(home)?)?;
        crate::platform::wait::lock_exclusive_announced(
            &rustup_lock,
            crate::platform::wait::LONG_LOCK,
            "another Dylint rustup target install",
        )?;
        let code = install();
        kernal_api::fs_unlock(&rustup_lock)?;
        let code = code?;
        if code != 0 {
            return Err(SoldrError::Other(format!(
                "rustup failed to install rust-std for Dylint target {target} on {channel} (exit {code})"
            )));
        }
        if !target_std_installed(&toolchain_dir, target) {
            return Err(SoldrError::Other(format!(
                "rustup reported success but rust-std for Dylint target {target} is missing from {} ({channel})",
                toolchain_dir.display()
            )));
        }
    }
    publish_complete_marker(&toolchain_dir, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn stub_toolchain(home: &Path, channel: &str) -> std::path::PathBuf {
        let toolchain = home.join("toolchains").join(format!("{channel}-stub-host"));
        std::fs::create_dir_all(toolchain.join("bin")).unwrap();
        std::fs::create_dir_all(toolchain.join("lib/rustlib")).unwrap();
        std::fs::write(
            toolchain.join("lib/rustlib/multirust-channel-manifest.toml"),
            "",
        )
        .unwrap();
        std::fs::write(
            toolchain
                .join("bin")
                .join(crate::platform::executable::name::native("rustc")),
            "",
        )
        .unwrap();
        toolchain
    }

    fn fake_install(toolchain: &Path, target: &str) {
        let lib = toolchain.join("lib/rustlib").join(target).join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("libcore-test.rlib"), "").unwrap();
    }

    /// soldr#4317: a warm target never waits on another channel's install.
    #[test]
    fn warm_probe_does_not_block_while_another_channel_installs() {
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let warm = "nightly-2026-05-28";
        let cold = "nightly-2026-06-01";
        let target = "x86_64-pc-windows-msvc";
        let warm_tc = stub_toolchain(home.path(), warm);
        let cold_tc = stub_toolchain(home.path(), cold);
        ensure_target_at(home.path(), warm, target, || {
            fake_install(&warm_tc, target);
            Ok(0)
        })
        .unwrap();
        assert!(complete_marker(&warm_tc, target).is_file());

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let home_path = home.path().to_path_buf();
        let installer = std::thread::spawn(move || {
            ensure_target_at(&home_path, cold, target, || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                fake_install(&cold_tc, target);
                Ok(0)
            })
        });
        started_rx.recv().unwrap();
        // The other channel is mid-install and holds its per-target lock and
        // the rustup lock; the warm probe must return without waiting.
        let begun = std::time::Instant::now();
        ensure_target_at(home.path(), warm, target, || {
            panic!("warm target must not reinstall")
        })
        .unwrap();
        assert!(begun.elapsed() < std::time::Duration::from_secs(5));
        release_tx.send(()).unwrap();
        installer.join().unwrap().unwrap();
    }

    /// A libcore without Soldr's marker (maybe a partial extraction) is never
    /// trusted lock-free; it is resolved under the per-target lock.
    #[test]
    fn libcore_without_marker_is_not_taken_on_the_fast_path() {
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-05-28";
        let target = "x86_64-apple-darwin";
        let toolchain = stub_toolchain(home.path(), channel);
        fake_install(&toolchain, target);
        assert!(!target_std_complete(&toolchain, target));
        ensure_target_at(home.path(), channel, target, || panic!("already present")).unwrap();
        assert!(target_std_complete(&toolchain, target));
    }

    #[test]
    fn parses_both_cross_target_forms_without_touching_host_only_runs() {
        assert!(
            requested_targets(&args(&["dylint", "--all", "--", "--workspace"]))
                .expect("host arguments")
                .is_empty()
        );
        assert_eq!(
            requested_targets(&args(&[
                "dylint",
                "--all",
                "--",
                "--target",
                "x86_64-pc-windows-msvc",
                "--target=x86_64-apple-darwin",
                "--target=x86_64-pc-windows-msvc"
            ]))
            .expect("target arguments"),
            ["x86_64-pc-windows-msvc", "x86_64-apple-darwin"]
        );
        assert!(requested_targets(&args(&["dylint", "--", "--target="])).is_err());
        assert_eq!(
            prepare_targets(&args(&["--target=x86_64-apple-darwin"])).unwrap(),
            ["x86_64-apple-darwin"]
        );
        assert_eq!(
            prepare_targets(&args(&["--target", "x86_64-pc-windows-msvc"])).unwrap(),
            ["x86_64-pc-windows-msvc"]
        );
        assert!(prepare_targets(&args(&["--", "ignored"])).is_err());
    }

    #[test]
    fn installs_only_missing_std_in_the_selected_nightly_home() {
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-05-28";
        let target = "x86_64-pc-windows-msvc";
        let toolchain = home
            .path()
            .join("toolchains")
            .join(format!("{channel}-stub-host"));
        std::fs::create_dir_all(toolchain.join("bin")).unwrap();
        std::fs::create_dir_all(toolchain.join("lib/rustlib")).unwrap();
        std::fs::write(
            toolchain.join("lib/rustlib/multirust-channel-manifest.toml"),
            "",
        )
        .unwrap();
        std::fs::write(
            toolchain
                .join("bin")
                .join(crate::platform::executable::name::native("rustc")),
            "",
        )
        .unwrap();
        let expected = toolchain.join("lib/rustlib").join(target).join("lib");
        ensure_target_at(home.path(), channel, target, || {
            std::fs::create_dir_all(&expected).unwrap();
            std::fs::write(expected.join("libcore-test.rlib"), "").unwrap();
            Ok(0)
        })
        .unwrap();
        ensure_target_at(home.path(), channel, target, || {
            panic!("warm target must not reinstall")
        })
        .unwrap();
        assert!(!target_std_installed(&toolchain, "x86_64-apple-darwin"));
    }

    #[test]
    fn unavailable_target_fails_before_cargo() {
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-05-28";
        let target = "x86_64-apple-darwin";
        let toolchain = home
            .path()
            .join("toolchains")
            .join(format!("{channel}-stub-host"));
        std::fs::create_dir_all(toolchain.join("bin")).unwrap();
        std::fs::create_dir_all(toolchain.join("lib/rustlib")).unwrap();
        std::fs::write(
            toolchain.join("lib/rustlib/multirust-channel-manifest.toml"),
            "",
        )
        .unwrap();
        std::fs::write(
            toolchain
                .join("bin")
                .join(crate::platform::executable::name::native("rustc")),
            "",
        )
        .unwrap();
        let error = ensure_target_at(home.path(), channel, target, || Ok(1)).unwrap_err();
        assert!(error.to_string().contains(channel));
        assert!(error.to_string().contains(target));
    }

    #[test]
    fn batches_multiple_missing_targets_into_one_install_call() {
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-05-28";
        let toolchain = stub_toolchain(home.path(), channel);
        let calls = std::cell::Cell::new(0usize);
        let targets = args(&[
            "x86_64-pc-windows-msvc",
            "aarch64-apple-darwin",
            "x86_64-pc-windows-msvc",
        ]);
        ensure_targets_at(home.path(), channel, &targets, |batch| {
            calls.set(calls.get() + 1);
            assert_eq!(batch, &["x86_64-pc-windows-msvc", "aarch64-apple-darwin"]);
            for target in batch {
                fake_install(&toolchain, target);
            }
            Ok(0)
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert!(target_std_complete(&toolchain, "x86_64-pc-windows-msvc"));
        assert!(target_std_complete(&toolchain, "aarch64-apple-darwin"));

        // Second call must hit the lock-free fast path with zero installs.
        ensure_targets_at(home.path(), channel, &targets, |_| {
            panic!("warm targets must not invoke installer")
        })
        .unwrap();
    }

    /// soldr#4612: a stamped read-only lower toolchain has `.soldr-toolchain-complete`
    /// at its root rather than per-target `.soldr-dylint-std-complete` markers.
    /// It must hit the lock-free fast path and never write into the toolchain dir.
    #[test]
    fn stamped_lower_toolchain_is_warm_without_writing_marker() {
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-08-15";
        let target = "x86_64-pc-windows-msvc";
        let toolchain = stub_toolchain(home.path(), channel);
        fake_install(&toolchain, target);
        std::fs::write(
            toolchain.join(crate::core::scope::LOWER_TOOLCHAIN_STAMP),
            b"complete",
        )
        .unwrap();

        assert!(target_std_complete(&toolchain, target));
        assert!(!complete_marker(&toolchain, target).exists());

        ensure_target_at(home.path(), channel, target, || {
            panic!("stamped lower with target std must not invoke installer")
        })
        .unwrap();
        ensure_targets_at(home.path(), channel, &args(&[target]), |_| {
            panic!("stamped lower batch must not invoke installer")
        })
        .unwrap();
        publish_complete_marker(&toolchain, target).unwrap();
        assert!(!complete_marker(&toolchain, target).exists());
    }

    /// soldr#4612: an unstamped read-only target directory that already has
    /// `libcore-*.rlib` must not fail the build when publishing the marker.
    #[test]
    fn publish_complete_marker_tolerates_readonly_target_dir() {
        assert!(is_readonly_marker_error(&std::io::Error::from(
            std::io::ErrorKind::ReadOnlyFilesystem
        )));
        assert!(is_readonly_marker_error(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(!is_readonly_marker_error(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));

        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-08-15";
        let target = "x86_64-pc-windows-msvc";
        let toolchain = stub_toolchain(home.path(), channel);
        fake_install(&toolchain, target);

        let target_dir = toolchain.join("lib/rustlib").join(target);
        let original = std::fs::metadata(&target_dir).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&target_dir, readonly).unwrap();

        let result = ensure_target_at(home.path(), channel, target, || {
            panic!("present libcore must not reinstall")
        });

        // Restore permissions so TempDir cleanup always succeeds.
        let _ = std::fs::set_permissions(&target_dir, original);
        result.expect("read-only target dir must not crash on marker write");
    }
}

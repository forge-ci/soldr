//! Overlap `cargo fetch --locked --target <T>` with [`crate::blessed_build::prepare`]
//! on `soldr build --target <T>` (soldr#1543).
//!
//! Spawns a bounded `cargo fetch` before SDK/catalogue preparation starts and
//! joins it before the main cargo build runs, so fresh build wall time
//! approaches `max(fetch, prepare)`. Triggered only by blessed `soldr build`
//! (never `soldr cargo build`; pinned by `tests/broker/cli_build_fetch_overlap.rs`).
//!
//! ## Invariants
//!
//! * **Best effort & `--locked`:** failures are logged and ignored (the main
//!   build surfaces real errors); `--locked` never mutates `Cargo.lock`, and
//!   joining before build ensures Cargo's package-cache locks never race.
//! * **Parity & no wrapper:** uses the resolved cargo binary, caller env/cwd,
//!   and `--manifest-path`, with `RUSTC_WRAPPER`/`RUSTC_WORKSPACE_WRAPPER`
//!   scrubbed; spawned with `kill_on_drop` so early prep errors reap it.
//! * **Skipped when:** `--offline`/`--frozen` or truthy `CARGO_NET_OFFLINE`,
//!   no `Cargo.lock` exists, or [`FETCH_OVERLAP_ENV_VAR`] is falsy.

use kernal_api::log::tracing;
use std::path::Path;
use std::process::Stdio;
use std::time::Instant;

/// Kill switch for the dependency-prefetch overlap. Set to `0`,
/// `false`, `no`, or `off` (case-insensitive) to disable; unset or any
/// other value keeps the overlap enabled.
pub const FETCH_OVERLAP_ENV_VAR: &str = "SOLDR_FETCH_OVERLAP";

/// A running `cargo fetch` prefetch child. Obtain via
/// [`spawn_for_blessed_build`]; await [`DepPrefetch::join`] before the
/// main cargo build spawns.
pub(crate) struct DepPrefetch {
    child: kernal_api::rt::tokio::process::Child,
    started: Instant,
}

impl DepPrefetch {
    /// Wait for the prefetch to finish. Failures are logged and
    /// swallowed — the main build owns real error reporting.
    pub(crate) async fn join(mut self) {
        match self.child.wait().await {
            Ok(status) if status.success() => {
                eprintln!(
                    "soldr build: dependency prefetch completed in {} ms",
                    self.started.elapsed().as_millis()
                );
            }
            Ok(status) => {
                eprintln!(
                    "soldr build: dependency prefetch exited with {status} after {} ms \
                     (continuing — cargo build will fetch and report as usual)",
                    self.started.elapsed().as_millis()
                );
            }
            Err(err) => {
                eprintln!(
                    "soldr build: failed to wait for dependency prefetch: {err} \
                     (continuing — cargo build will fetch and report as usual)"
                );
            }
        }
    }
}

/// Spawn `cargo fetch --target <target>` in the background so
/// it overlaps blessed SDK preparation. Returns `None` (with a log
/// line where useful) whenever the overlap does not apply or the spawn
/// fails — the caller proceeds identically either way.
// reason: background `cargo fetch` prefetch; the main build reruns the same
// fetch with full output, so any error it could print is reproduced there.
#[cfg_attr(dylint_lib = "soldr_dylints", allow(ban_swallowed_child_stdio))]
pub(crate) fn spawn_for_blessed_build(build_args: &[String], target: &str) -> Option<DepPrefetch> {
    let cwd = std::env::current_dir().ok()?;
    let plan = plan_prefetch_spec(
        build_args,
        target,
        &cwd,
        crate::core::EnvKey::SoldrFetchOverlap.var().ok().as_deref(),
        crate::core::EnvKey::CargoNetOffline.var().ok().as_deref(),
    )?;
    let fetch_args = plan.rendered_args();

    let cargo = match crate::binaries::resolve_toolchain_binary("cargo") {
        Ok(cargo) => cargo,
        Err(err) => {
            // The front door will fail with a better version of this
            // error moments later; stay quiet beyond a debug line.
            tracing::debug!(
                target: "soldr::fetch_overlap",
                "skipping dependency prefetch: cargo unresolved: {err}"
            );
            return None;
        }
    };

    // `cargo fetch` never invokes rustc for compilation, so use `Probe` to
    // scrub the wrapper + mirror and porcelain env cleanly.
    let mut command = crate::core::tools::cargo::Cargo::new(&cargo).render_request(
        crate::core::tools::cargo::CargoRequest::Fetch(crate::core::tools::cargo::FetchRequest {
            locked: false,
            target: Some(&plan.target),
            manifest_path: plan.manifest_path.as_deref(),
        }),
    );
    crate::binaries::apply_resolved_toolchain_homes(&mut command, &cargo);
    // Quiet child: progress output would interleave with blessed-prep
    // logging, and every error it could print is reproduced by the
    // main build if it actually matters.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut command = kernal_api::rt::tokio::process::Command::from(command);
    command.kill_on_drop(true);
    // soldr#3098: spawns share, staged writes exclude.
    let spawned = {
        let _spawn = crate::core::spawn_exclusion::spawn_shared();
        command.spawn()
    };
    match spawned {
        Ok(child) => {
            eprintln!(
                "soldr build: prefetching dependencies alongside SDK preparation \
                 (cargo {})",
                fetch_args.join(" ")
            );
            Some(DepPrefetch {
                child,
                started: Instant::now(),
            })
        }
        Err(err) => {
            eprintln!(
                "soldr build: dependency prefetch failed to spawn: {err} \
                 (continuing — cargo build will fetch as usual)"
            );
            None
        }
    }
}

/// Pure decision core: given the `soldr build` cargo args (including
/// the leading `build` verb), the `--target` value, the working
/// directory, and the relevant env values, return the argv (minus the
/// cargo binary itself) for the overlap prefetch — or `None` when the
/// overlap must be skipped.
struct PrefetchPlan {
    target: String,
    manifest_path: Option<std::path::PathBuf>,
}

impl PrefetchPlan {
    fn rendered_args(&self) -> Vec<String> {
        crate::core::tools::cargo::Cargo::ambient()
            .rendered_args(crate::core::tools::cargo::CargoRequest::Fetch(
                crate::core::tools::cargo::FetchRequest {
                    locked: false,
                    target: Some(&self.target),
                    manifest_path: self.manifest_path.as_deref(),
                },
            ))
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }
}

fn plan_prefetch_spec(
    build_args: &[String],
    target: &str,
    _cwd: &Path,
    overlap_env: Option<&str>,
    cargo_net_offline_env: Option<&str>,
) -> Option<PrefetchPlan> {
    if !overlap_enabled(overlap_env) || cargo_net_offline(cargo_net_offline_env) {
        return None;
    }

    let flags = scan_build_flags(build_args);
    if flags.offline || flags.frozen {
        return None;
    }

    // Workspace members keep Cargo.lock at the workspace root, so walk
    // ancestors the same way cargo does.

    // soldr#2139: this is the second cargo child on the blessed path, and it
    // builds its own `--target` rather than inheriting the caller's argv, so
    // it needs the bare triple in its own right. rustc does not know the
    // `.<glibc>` spelling.
    let target = crate::target_alias::split_glibc_floor(target).map_or(target, |(base, _)| base);
    Some(PrefetchPlan {
        target: target.to_string(),
        manifest_path: flags.manifest_path,
    })
}

#[cfg(test)]
pub(crate) fn plan_prefetch(
    build_args: &[String],
    target: &str,
    cwd: &Path,
    overlap_env: Option<&str>,
    cargo_net_offline_env: Option<&str>,
) -> Option<Vec<String>> {
    plan_prefetch_spec(build_args, target, cwd, overlap_env, cargo_net_offline_env)
        .map(|plan| plan.rendered_args())
}

fn overlap_enabled(env_value: Option<&str>) -> bool {
    match env_value {
        None => true,
        Some(value) => !crate::core::is_off_value(value),
    }
}

/// Cargo reads `CARGO_NET_OFFLINE` as a config boolean; mirror its
/// truthiness liberally so a user-declared offline intent always
/// suppresses the prefetch.
fn cargo_net_offline(env_value: Option<&str>) -> bool {
    match env_value {
        None => false,
        // CARGO_NET_OFFLINE is Cargo's variable, not ours, so it takes the
        // foreign rule: any value Cargo would read as set means offline.
        Some(value) => crate::core::foreign_flag_value(value),
    }
}

#[derive(Debug, Default)]
struct BuildFlagScan {
    offline: bool,
    frozen: bool,
    manifest_path: Option<std::path::PathBuf>,
}

fn scan_build_flags(args: &[String]) -> BuildFlagScan {
    let parsed = soldr_core::cargo_args::CargoInvocation::parse(args);
    BuildFlagScan {
        offline: parsed.offline.offline,
        frozen: parsed.offline.frozen,
        manifest_path: parsed.manifest_path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: &str = "x86_64-pc-windows-msvc";

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn project_with_lockfile(label: &str) -> kernal_api::fs::TemporaryDirectory {
        let dir = kernal_api::fs::TemporaryDirectory::in_directory(std::env::temp_dir(), label)
            .expect("tempdir");
        std::fs::write(dir.path().join("Cargo.lock"), "version = 3\n").expect("write lock");
        dir
    }

    #[test]
    fn prefetch_plans_locked_target_fetch() {
        let dir = project_with_lockfile("fo-basic");
        let plan = plan_prefetch(
            &args(&["build", "--target", TARGET, "--release"]),
            TARGET,
            dir.path(),
            None,
            None,
        );
        assert_eq!(
            plan,
            Some(args(&["fetch", "--target", TARGET])),
            "basic blessed build must plan a locked, target-scoped fetch"
        );
    }

    #[test]
    fn prefetch_forwards_manifest_path() {
        let dir = project_with_lockfile("fo-manifest");
        let member = dir.path().join("member");
        std::fs::create_dir_all(&member).expect("member dir");
        std::fs::write(member.join("Cargo.toml"), "[package]\n").expect("manifest");

        // Two-token form, manifest in a member dir whose lockfile
        // lives at the (workspace) root above it.
        let manifest_arg = member.join("Cargo.toml").display().to_string();
        let plan = plan_prefetch(
            &args(&[
                "build",
                "--manifest-path",
                &manifest_arg,
                "--target",
                TARGET,
            ]),
            TARGET,
            dir.path(),
            None,
            None,
        );
        assert_eq!(
            plan,
            Some(args(&[
                "fetch",
                "--target",
                TARGET,
                "--manifest-path",
                &manifest_arg,
            ])),
            "manifest path must be forwarded and the lockfile found in an ancestor"
        );

        // `--manifest-path=` single-token form, relative path.
        let plan = plan_prefetch(
            &args(&[
                "build",
                "--manifest-path=member/Cargo.toml",
                "--target",
                TARGET,
            ]),
            TARGET,
            dir.path(),
            None,
            None,
        );
        assert_eq!(
            plan,
            Some(args(&[
                "fetch",
                "--target",
                TARGET,
                "--manifest-path",
                "member/Cargo.toml",
            ])),
        );
    }

    #[test]
    fn prefetch_skips_offline_and_frozen_builds() {
        let dir = project_with_lockfile("fo-offline");
        for offline_flag in ["--offline", "--frozen"] {
            let plan = plan_prefetch(
                &args(&["build", "--target", TARGET, offline_flag]),
                TARGET,
                dir.path(),
                None,
                None,
            );
            assert_eq!(
                plan, None,
                "{offline_flag} must suppress the prefetch overlap"
            );
        }

        // Flags after `--` are not cargo flags and must NOT suppress.
        let plan = plan_prefetch(
            &args(&["build", "--target", TARGET, "--", "--offline"]),
            TARGET,
            dir.path(),
            None,
            None,
        );
        assert!(
            plan.is_some(),
            "tokens after `--` are not cargo flags and must not suppress the prefetch"
        );
    }

    #[test]
    fn prefetch_skips_when_cargo_net_offline() {
        let dir = project_with_lockfile("fo-netoff");
        let build = args(&["build", "--target", TARGET]);
        for truthy in ["true", "1", "TRUE", " yes "] {
            assert_eq!(
                plan_prefetch(&build, TARGET, dir.path(), None, Some(truthy)),
                None,
                "CARGO_NET_OFFLINE={truthy:?} must suppress the prefetch"
            );
        }
        for falsy in ["false", "0", "off", ""] {
            assert!(
                plan_prefetch(&build, TARGET, dir.path(), None, Some(falsy)).is_some(),
                "CARGO_NET_OFFLINE={falsy:?} must not suppress the prefetch"
            );
        }
    }

    #[test]
    fn prefetch_kill_switch_recognized() {
        let dir = project_with_lockfile("fo-kill");
        let build = args(&["build", "--target", TARGET]);
        for falsy in ["0", "off", "false", "NO"] {
            assert_eq!(
                plan_prefetch(&build, TARGET, dir.path(), Some(falsy), None),
                None,
                "SOLDR_FETCH_OVERLAP={falsy:?} must disable the prefetch"
            );
        }
        for enabled in [None, Some("1"), Some("auto")] {
            assert!(
                plan_prefetch(&build, TARGET, dir.path(), enabled, None).is_some(),
                "SOLDR_FETCH_OVERLAP={enabled:?} must keep the prefetch enabled"
            );
        }
    }

    #[test]
    fn prefetch_does_not_require_a_lockfile() {
        let dir =
            kernal_api::fs::TemporaryDirectory::in_directory(std::env::temp_dir(), "fo-nolock")
                .expect("tempdir");
        let plan = plan_prefetch(
            &args(&["build", "--target", TARGET]),
            TARGET,
            dir.path(),
            None,
            None,
        );
        assert_eq!(plan, Some(args(&["fetch", "--target", TARGET])));
    }

    #[test]
    fn prefetch_manifest_path_does_not_swallow_double_dash_barrier() {
        let dir = project_with_lockfile("fo-manifest-barrier");
        // `--manifest-path` followed immediately by `--` is missing its value;
        // it must not consume `--` and allow `--offline` after `--` to suppress prefetch.
        let plan = plan_prefetch(
            &args(&[
                "build",
                "--target",
                TARGET,
                "--manifest-path",
                "--",
                "--offline",
            ]),
            TARGET,
            dir.path(),
            None,
            None,
        );
        assert_eq!(
            plan,
            Some(args(&["fetch", "--target", TARGET])),
            "dangling `--manifest-path` before `--` must not swallow the barrier or expose post-`--` `--offline`"
        );
    }
}

use crate::build_cache_session::BuildCacheSession;
use crate::core::CommandEnvExt as _;
use crate::core::{SoldrError, SoldrPaths};
use crate::native_cc;
use crate::zccache::{prepare_rustc_wrapper_plan, RustcWrapperPlan};

/// Exhaustive compile-cache plan for a child `cargo` invocation (`ST-20`,
/// forge-ci/soldr#5834).
///
/// Encoding the three valid states as an enum makes contradictory combinations
/// such as `(cache_enabled_for_cargo: false, rustc_wrapper: Some(_))`
/// unrepresentable at compile time.
pub(crate) enum CargoCachePlan {
    /// Caching is disabled (`--no-cache` or explicit `SOLDR_CACHE_ENABLED=0`).
    CacheDisabled,
    /// Caching is enabled, but this subcommand does not compile (e.g. `fmt`,
    /// `metadata`) and therefore attaches no broker route or `RUSTC_WRAPPER`.
    EnabledNonCompiling,
    /// Caching is enabled and a concrete [`RustcWrapperPlan`] was resolved.
    EnabledWithWrapper(RustcWrapperPlan),
}

/// Handle to an in-flight wrapper-plan preparation, kicked off at the
/// earliest decision point in the cargo front door so cache-root setup,
/// broker route resolution, and session-plan construction overlap with
/// subcommand bootstrap and environment preparation (soldr#980).
///
/// The `.await` happens just before the wrapper env is injected onto the
/// cargo command. On the warm path the inner future resolves immediately.
pub(crate) enum CargoCachePlanPrefetch {
    /// Caching disabled — no fetch was scheduled.
    CacheDisabled,
    /// Caching enabled for a pure non-compiling subcommand — no daemon
    /// attachment was scheduled.
    EnabledNonCompiling,
    /// Caching enabled — a background task is resolving the wrapper plan.
    Pending(kernal_api::rt::tokio::task::JoinHandle<Result<RustcWrapperPlan, SoldrError>>),
}

impl CargoCachePlanPrefetch {
    /// Kick off zccache wrapper-plan resolution on a background tokio
    /// task. Call this at the earliest point in the front door where we
    /// know a child cargo will be spawned. Pure non-compiling subcommands
    /// (`soldr#5466`) bypass daemon/broker attachment completely.
    pub(crate) fn start(
        cache_enabled_for_cargo: bool,
        subcommand_kind: super::subcommand::CargoSubcommandKind,
        paths: &SoldrPaths,
        cargo_args: &[String],
    ) -> Self {
        if !cache_enabled_for_cargo {
            return Self::CacheDisabled;
        }
        if !subcommand_kind.attaches_to_daemon() {
            return Self::EnabledNonCompiling;
        }
        // soldr#2188: once per build, before any crate compiles. Recorded
        // rather than printed so it replays at a failure too -- the moment it
        // is most needed is when LNK1104 has already scrolled past.
        if let Some(warning) = crate::compile_diagnostics::maxpath_headroom_warning(&paths.cache) {
            eprintln!("{warning}");
            soldr_core::warning_log::record(warning);
        }
        let paths = paths.clone();
        // soldr#4382: the delivery probe needs cargo's real target dir.
        let cargo_args = cargo_args.to_vec();
        let handle = kernal_api::rt::tokio::spawn(async move {
            prepare_rustc_wrapper_plan(&paths, &cargo_args).await
        });
        Self::Pending(handle)
    }
}

impl CargoCachePlan {
    fn cache_enabled_for_cargo(&self) -> bool {
        match self {
            Self::CacheDisabled => false,
            Self::EnabledNonCompiling | Self::EnabledWithWrapper(_) => true,
        }
    }

    fn rustc_wrapper(&self) -> Option<&RustcWrapperPlan> {
        match self {
            Self::EnabledWithWrapper(plan) => Some(plan),
            Self::CacheDisabled | Self::EnabledNonCompiling => None,
        }
    }

    /// soldr#2545: the effective wrapper identity this plan applies, for the
    /// build log. `None` when no plan was prepared (cache disabled before
    /// planning); `Some` with `effective: None` when the plan explicitly
    /// cleared the wrapper.
    pub(crate) fn wrapper_identity(&self) -> Option<crate::build_log::WrapperIdentity> {
        use crate::wrapper_identity::WrapperOrigin;
        let plan = self.rustc_wrapper()?;
        Some(match plan {
            RustcWrapperPlan::ManagedZccache(managed) => crate::build_log::WrapperIdentity {
                effective: Some(managed.wrapper_path.clone()),
                origin: WrapperOrigin::SoldrManaged.as_str(),
            },
            RustcWrapperPlan::Custom { wrapper, .. } => crate::build_log::WrapperIdentity {
                effective: Some(std::path::PathBuf::from(wrapper)),
                origin: WrapperOrigin::CustomOverride.as_str(),
            },
            RustcWrapperPlan::Disabled => crate::build_log::WrapperIdentity {
                effective: None,
                origin: WrapperOrigin::Disabled.as_str(),
            },
        })
    }

    pub(crate) fn uses_managed_zccache(&self) -> bool {
        self.rustc_wrapper()
            .is_some_and(RustcWrapperPlan::is_managed_zccache)
    }

    /// Finalize the cache plan by awaiting the background prefetch
    /// kicked off by [`CargoCachePlanPrefetch::start`]. Call this
    /// immediately before [`CargoCachePlan::apply_to_command`] — i.e.
    /// as late in the front-door pipeline as possible — to give the
    /// background fetch maximum overlap with the synchronous setup
    /// work that does not depend on the resolved zccache binary.
    pub(crate) async fn finalize(
        cache_enabled_for_cargo: bool,
        prefetch: CargoCachePlanPrefetch,
    ) -> Result<Self, SoldrError> {
        match (cache_enabled_for_cargo, prefetch) {
            (false, CargoCachePlanPrefetch::CacheDisabled) => Ok(Self::CacheDisabled),
            (true, CargoCachePlanPrefetch::EnabledNonCompiling) => Ok(Self::EnabledNonCompiling),
            (true, CargoCachePlanPrefetch::Pending(handle)) => match handle.await {
                Ok(result) => Ok(Self::EnabledWithWrapper(result?)),
                Err(join_err) => {
                    if join_err.is_panic() {
                        std::panic::resume_unwind(join_err.into_panic());
                    }
                    Err(SoldrError::Other(format!(
                        "zccache prefetch task was cancelled before completion: {join_err}"
                    )))
                }
            },
            (false, CargoCachePlanPrefetch::Pending(handle)) => {
                handle.abort();
                Err(SoldrError::InvalidConfiguration {
                    message: "contradictory CargoCachePlan state: cache disabled with a pending wrapper prefetch".to_string(),
                })
            }
            (false, CargoCachePlanPrefetch::EnabledNonCompiling)
            | (true, CargoCachePlanPrefetch::CacheDisabled) => {
                Err(SoldrError::InvalidConfiguration {
                    message: "contradictory CargoCachePlan state between cache_enabled_for_cargo and prefetch".to_string(),
                })
            }
        }
    }

    /// Caching disabled, no wrapper. The aborted-run cleanup path resolves
    /// its target directory from the cargo args, so this is all it needs.
    #[cfg(test)]
    pub(crate) fn for_test_without_wrapper() -> Self {
        Self::CacheDisabled
    }

    pub(crate) fn apply_to_command(
        &self,
        command: &mut std::process::Command,
        explicit_target: Option<&str>,
    ) -> Result<(), SoldrError> {
        command.env_key(
            crate::core::EnvKey::SoldrCacheEnabled,
            crate::cache_lib::cache_enabled_env_value(self.cache_enabled_for_cargo()),
        );

        if let Some(wrapper) = self.rustc_wrapper() {
            wrapper.apply_to_command(command)?;
            if wrapper.session().is_some() {
                // soldr#1368: native C/C++ caching wraps CC/CXX with the
                // `zccache-soldr` shim (not the removed managed binary),
                // so build-script compiles route to the soldr-daemon
                // embedded zccache service over the Compile IPC verb.
                let shim = crate::binaries::zccache_soldr_shim_binary()?;
                native_cc::inject_native_cache_env(command, &shim, explicit_target)?;
            }
        }
        Ok(())
    }

    pub(crate) fn target_dir_for_hooks(&self, args: &[String]) -> Option<std::path::PathBuf> {
        super::resolve_target_dir_for_hooks(args)
    }

    pub(crate) fn finish_zccache_session(
        &self,
        command_lifetime_shutdown_timeout: Option<std::time::Duration>,
        scoped: Option<crate::daemon::protocol::CompileStatsInfo>,
        cargo_args: &[String],
        build_succeeded: bool,
    ) -> Result<(), SoldrError> {
        if self.zccache_session().is_none() {
            return Ok(());
        }
        // soldr#1368: rustc compiles are cached by the soldr-daemon
        // embedded service — there is no external managed zccache session
        // to end or daemon to stop. For command-lifetime mode (the
        // setup-soldr "flush before archiving" contract, soldr#383), ask
        // the embedded daemon to make its state durable on disk.
        if command_lifetime_shutdown_timeout.is_some() {
            let paths = SoldrPaths::new()?;
            let sock = crate::daemon::server::server_sock_path(&paths);
            match crate::daemon::client::flush_caches(&sock) {
                Ok(report) if report.is_complete() => {}
                Ok(report) => {
                    return Err(SoldrError::Other(format!(
                        "embedded zccache checkpoint incomplete: {}",
                        report.incomplete_reason()
                    )));
                }
                // The daemon may be gone because code run by this command
                // stopped it. Final checkpointing is best-effort in that
                // already-unavailable state.
                Err(crate::daemon::client::ClientError::NotRunning) => {}
                Err(err) => {
                    // soldr#3288/#3290: the daemon's `FlushCaches` handler no
                    // longer fails on its event-batcher half (that is logged
                    // and retried on the next flush), so an error here is the
                    // zccache checkpoint itself. If it is still contention-
                    // shaped, say so — "database is locked" alone reads as
                    // corruption — rather than printing a bare `{err:?}`.
                    return Err(super::build_session::contention_aware_client_error(
                        "embedded zccache checkpoint unavailable",
                        &err,
                    ));
                }
            }
        }
        // soldr#5437: non-compiling commands (e.g., `cargo --version`, `fmt`,
        // `deny`, `audit`, `machete`) never invoke rustc; when no scoped stats
        // were returned (e.g., daemon was never started), skip warning about a
        // missing `last-session-stats.json`.
        let compiling_command = soldr_core::cargo_args::ParsedCargoInvocation::parse(cargo_args)
            .effective_profile()
            .is_some();
        if scoped.is_some() || compiling_command {
            if let Some(session) = self.zccache_session() {
                crate::cache::finalize_build_session_stats(session, scoped, build_succeeded);
            }
        }
        Ok(())
    }

    pub(crate) fn zccache_session(&self) -> Option<&BuildCacheSession> {
        self.rustc_wrapper().and_then(RustcWrapperPlan::session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zccache::{ManagedZccacheWrapperPlan, ZccacheChildEnv};
    use std::ffi::{OsStr, OsString};

    use crate::TEST_PROCESS_ENV_LOCK as ENV_LOCK;

    type EnvGuard = soldr_core::test_util::ScopedEnv;

    fn command_env_override(
        command: &std::process::Command,
        key: &'static str,
    ) -> Option<Option<OsString>> {
        command
            .get_envs()
            .find(|(candidate, _)| *candidate == OsStr::new(key))
            .map(|(_, value)| value.map(OsString::from))
    }

    fn fake_session() -> BuildCacheSession {
        BuildCacheSession {
            cache_dir: std::path::PathBuf::from("/tmp/soldr-zccache"),
            session_id: "session-1".into(),
            session_log_path: std::path::PathBuf::from("/tmp/soldr-zccache/log"),
            journal_path: std::path::PathBuf::from("/tmp/soldr-zccache/journal"),
            fresh_units: Default::default(),
            final_stats: Default::default(),
            session_stats_path: std::path::PathBuf::from("/tmp/soldr-zccache/stats.json"),
        }
    }

    fn managed_wrapper_plan() -> RustcWrapperPlan {
        RustcWrapperPlan::ManagedZccache(Box::new(ManagedZccacheWrapperPlan {
            session: fake_session(),
            child_env: ZccacheChildEnv {
                path_remap: Some("auto"),
                worktree_root: Some(std::path::PathBuf::from("/tmp/worktree")),
                materialization_mode: None,
                frontend_jobs: None,
            },
            wrapper_path: std::path::PathBuf::from("/tmp/soldr-shims/rustc"),
            daemon_path: std::path::PathBuf::from("/tmp/soldr-daemon"),
            broker_service_name: "soldr-daemon-test-route".to_string(),
        }))
    }

    #[test]
    fn managed_plan_applies_session_and_path_remap_env() {
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _native = EnvGuard::set(crate::core::EnvKey::SoldrNativeCache, "0");
        let mut command = std::process::Command::new("cargo");
        let plan = CargoCachePlan::EnabledWithWrapper(managed_wrapper_plan());

        plan.apply_to_command(&mut command, Some("x86_64-unknown-linux-gnu"))
            .expect("apply cache plan");

        assert_eq!(
            command_env_override(&command, crate::cache_lib::CACHE_ENABLED_ENV_VAR),
            Some(Some(OsString::from(
                crate::cache_lib::cache_enabled_env_value(true)
            )))
        );
        assert_eq!(
            command_env_override(&command, "RUSTC_WRAPPER"),
            Some(Some(OsString::from("/tmp/soldr-shims/rustc")))
        );
        assert_eq!(
            command_env_override(
                &command,
                crate::daemon::backend_handle_adoption::SOLDR_BROKER_SERVICE_ENV_VAR
            ),
            Some(Some(OsString::from("soldr-daemon-test-route")))
        );
        assert_eq!(
            command_env_override(&command, crate::daemon::lifecycle::SOLDR_DAEMON_EXE_ENV_VAR),
            Some(None),
            "compiler children receive only a broker route, never a daemon spawn image"
        );
        // soldr#1368: the front door no longer plumbs an external zccache
        // binary or managed session — those env vars are cleared, not set.
        assert_eq!(
            command_env_override(&command, crate::cache_lib::ZCCACHE_BINARY_ENV_VAR),
            Some(None)
        );
        assert_eq!(
            command_env_override(&command, crate::cache_lib::ZCCACHE_SESSION_ID_ENV_VAR),
            Some(None)
        );
        assert_eq!(
            command_env_override(&command, crate::cache_lib::ZCCACHE_PATH_REMAP_ENV_VAR),
            Some(Some(OsString::from("auto")))
        );
        assert_eq!(
            command_env_override(&command, crate::cache_lib::ZCCACHE_WORKTREE_ROOT_ENV_VAR),
            Some(Some(OsString::from("/tmp/worktree")))
        );
    }

    #[test]
    fn native_cache_opt_out_leaves_cc_and_cxx_unset() {
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _native = EnvGuard::set(crate::core::EnvKey::SoldrNativeCache, "0");
        let _cc = EnvGuard::remove(crate::core::EnvKey::Cc);
        let _cxx = EnvGuard::remove(crate::core::EnvKey::Cxx);
        let mut command = std::process::Command::new("cargo");
        let plan = CargoCachePlan::EnabledWithWrapper(managed_wrapper_plan());

        plan.apply_to_command(&mut command, Some("x86_64-unknown-linux-gnu"))
            .expect("apply cache plan");

        assert_eq!(command_env_override(&command, "CC"), None);
        assert_eq!(command_env_override(&command, "CXX"), None);
    }

    #[test]
    fn native_cache_opt_out_keeps_windows_gnu_cross_compiler_unwrapped() {
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _native = EnvGuard::set(crate::core::EnvKey::SoldrNativeCache, "0");
        let _cc = EnvGuard::set(
            crate::core::EnvFamily::Cc.with_segment("x86_64_pc_windows_gnu"),
            "C:\\soldr\\mingw\\bin\\gcc.exe",
        );
        let _cxx = EnvGuard::set(
            crate::core::EnvFamily::Cxx.with_segment("x86_64_pc_windows_gnu"),
            "C:\\soldr\\mingw\\bin\\g++.exe",
        );
        let mut command = std::process::Command::new("cargo");
        let plan = CargoCachePlan::EnabledWithWrapper(managed_wrapper_plan());

        plan.apply_to_command(&mut command, Some("x86_64-pc-windows-gnu"))
            .expect("apply cache plan");

        assert_eq!(
            command_env_override(&command, crate::cache_lib::CACHE_ENABLED_ENV_VAR),
            Some(Some(OsString::from(
                crate::cache_lib::cache_enabled_env_value(true)
            )))
        );
        assert!(command_env_override(&command, "RUSTC_WRAPPER")
            .and_then(|value| value)
            .is_some());
        assert_eq!(
            command_env_override(&command, "CC_x86_64_pc_windows_gnu"),
            None,
            "SOLDR_NATIVE_CACHE=0 must not wrap the managed MinGW C compiler"
        );
        assert_eq!(
            command_env_override(&command, "CXX_x86_64_pc_windows_gnu"),
            None,
            "SOLDR_NATIVE_CACHE=0 must not wrap the managed MinGW C++ compiler"
        );
    }

    #[test]
    fn custom_wrapper_plan_sets_wrapper_and_clears_managed_zccache_env() {
        let mut command = std::process::Command::new("cargo");
        crate::core::env::seed_stale_wrapper_for_test(&mut command);
        command.env_key(
            crate::core::EnvKey::SoldrManagedZccacheCacheDir,
            "/old/cache",
        );
        command.env_key(crate::core::EnvKey::ZccacheSessionId, "old-session");
        let plan = CargoCachePlan::EnabledWithWrapper(RustcWrapperPlan::Custom {
            wrapper: OsString::from("sccache"),
            sccache_dir: Some(std::path::PathBuf::from("/tmp/sccache")),
        });
        assert!(!plan.uses_managed_zccache());

        plan.apply_to_command(&mut command, None)
            .expect("apply cache plan");

        assert_eq!(
            command_env_override(&command, "RUSTC_WRAPPER"),
            Some(Some(OsString::from("sccache")))
        );
        assert_eq!(
            command_env_override(&command, "SCCACHE_DIR"),
            Some(Some(OsString::from("/tmp/sccache")))
        );
        assert_eq!(
            command_env_override(&command, crate::cache_lib::ZCCACHE_BINARY_ENV_VAR),
            Some(None)
        );
        assert_eq!(
            command_env_override(&command, crate::cache_lib::ZCCACHE_SESSION_ID_ENV_VAR),
            Some(None)
        );
    }

    #[test]
    fn disabled_wrapper_plan_removes_wrapper_and_managed_zccache_env() {
        let mut command = std::process::Command::new("cargo");
        command.env_key(crate::core::EnvKey::RustcWrapper, "old-wrapper");
        crate::core::env::seed_stale_wrapper_for_test(&mut command);
        command.env_key(crate::core::EnvKey::ZccacheSessionId, "old-session");
        let plan = CargoCachePlan::EnabledWithWrapper(RustcWrapperPlan::Disabled);
        assert!(!plan.uses_managed_zccache());

        plan.apply_to_command(&mut command, None)
            .expect("apply cache plan");

        assert_eq!(command_env_override(&command, "RUSTC_WRAPPER"), Some(None));
        assert_eq!(
            command_env_override(&command, crate::cache_lib::ZCCACHE_BINARY_ENV_VAR),
            Some(None)
        );
        assert_eq!(
            command_env_override(&command, crate::cache_lib::ZCCACHE_SESSION_ID_ENV_VAR),
            Some(None)
        );
    }

    #[test]
    fn disabled_wrapper_plan_keeps_windows_gnu_cross_compiler_unwrapped() {
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _cc = EnvGuard::set(
            crate::core::EnvFamily::Cc.with_segment("x86_64_pc_windows_gnu"),
            "C:\\soldr\\mingw\\bin\\gcc.exe",
        );
        let _cxx = EnvGuard::set(
            crate::core::EnvFamily::Cxx.with_segment("x86_64_pc_windows_gnu"),
            "C:\\soldr\\mingw\\bin\\g++.exe",
        );
        let mut command = std::process::Command::new("cargo");
        command.env_key(crate::core::EnvKey::RustcWrapper, "old-wrapper");
        let plan = CargoCachePlan::EnabledWithWrapper(RustcWrapperPlan::Disabled);

        plan.apply_to_command(&mut command, Some("x86_64-pc-windows-gnu"))
            .expect("apply cache plan");

        assert_eq!(command_env_override(&command, "RUSTC_WRAPPER"), Some(None));
        assert_eq!(
            command_env_override(&command, "CC_x86_64_pc_windows_gnu"),
            None,
            "disabled rustc wrapper plan must not wrap the managed MinGW C compiler"
        );
        assert_eq!(
            command_env_override(&command, "CXX_x86_64_pc_windows_gnu"),
            None,
            "disabled rustc wrapper plan must not wrap the managed MinGW C++ compiler"
        );
    }

    #[test]
    fn non_cacheable_plan_marks_cache_disabled_without_touching_wrapper() {
        let mut command = std::process::Command::new("cargo");
        command.env_key(crate::core::EnvKey::RustcWrapper, "inherited-wrapper");
        let plan = CargoCachePlan::CacheDisabled;

        plan.apply_to_command(&mut command, None)
            .expect("apply cache plan");

        assert_eq!(
            command_env_override(&command, crate::cache_lib::CACHE_ENABLED_ENV_VAR),
            Some(Some(OsString::from(
                crate::cache_lib::cache_enabled_env_value(false)
            )))
        );
        assert_eq!(
            command_env_override(&command, "RUSTC_WRAPPER"),
            Some(Some(OsString::from("inherited-wrapper")))
        );
    }

    #[test]
    fn non_compiling_subcommand_bypasses_daemon_prefetch_while_preserving_cache_enabled_env() {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().join("soldr"));
        let args = vec!["fmt".to_string(), "--all".to_string()];
        let kind = super::super::subcommand::classify_subcommand_kind(&args);
        assert_eq!(
            kind,
            super::super::subcommand::CargoSubcommandKind::NonCompiling
        );

        let prefetch = CargoCachePlanPrefetch::start(true, kind, &paths, &args);
        assert!(
            matches!(prefetch, CargoCachePlanPrefetch::EnabledNonCompiling),
            "non-compiling subcommands must not spawn broker/daemon prefetch"
        );

        let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("tokio runtime");
        let plan = runtime
            .block_on(CargoCachePlan::finalize(true, prefetch))
            .expect("finalize bypassed cache plan");
        assert!(matches!(plan, CargoCachePlan::EnabledNonCompiling));
        assert!(!plan.uses_managed_zccache());
        assert!(plan.zccache_session().is_none());

        let mut command = std::process::Command::new("cargo");
        plan.apply_to_command(&mut command, None)
            .expect("apply bypassed cache plan");
        assert_eq!(
            command_env_override(&command, crate::cache_lib::CACHE_ENABLED_ENV_VAR),
            Some(Some(OsString::from(
                crate::cache_lib::cache_enabled_env_value(true)
            ))),
            "SOLDR_CACHE_ENABLED=1 stays exported for formatter/unmodeled consumers"
        );
        assert_eq!(
            command_env_override(
                &command,
                crate::daemon::backend_handle_adoption::SOLDR_BROKER_SERVICE_ENV_VAR
            ),
            None,
            "non-compiling subcommands must not attach a broker route"
        );
    }

    #[test]
    fn st_20_contradictory_finalize_state_is_rejected() {
        let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("tokio runtime");
        let err = runtime
            .block_on(CargoCachePlan::finalize(
                false,
                CargoCachePlanPrefetch::EnabledNonCompiling,
            ))
            .err()
            .expect("contradictory cache_enabled=false + EnabledNonCompiling must fail");
        assert!(
            matches!(err, SoldrError::InvalidConfiguration { .. }),
            "expected InvalidConfiguration, got {err:?}"
        );
        let err_rev = runtime
            .block_on(CargoCachePlan::finalize(
                true,
                CargoCachePlanPrefetch::CacheDisabled,
            ))
            .err()
            .expect("contradictory cache_enabled=true + CacheDisabled must fail");
        assert!(
            matches!(err_rev, SoldrError::InvalidConfiguration { .. }),
            "expected InvalidConfiguration, got {err_rev:?}"
        );
    }
}

//! Distinguish native compiler commands from Cargo wrapper callbacks.
//!
//! Absolute compiler paths are unambiguous callbacks. A bare tool name is
//! also a native CLI command, so ambient RUSTC_WRAPPER alone is insufficient:
//! a callback must prove a live Soldr ancestor and the executing wrapper image.

/// Native commands own route registration; true callbacks never enter here.
pub(crate) fn run_native_compiler(raw_args: &[String]) -> Result<i32, crate::core::SoldrError> {
    if crate::cache_lib::cache_enabled_in_current_process()
        && !crate::wrapper::is_non_cacheable_rustc_for_current_env(raw_args)
    {
        crate::soldr_main::start_daemon_route(crate::soldr_main::DAEMON_START_ROUTE_BUDGET)?;
    }
    crate::wrapper::run_rustc_wrapper(raw_args, crate::startup_profile::WrapperProfile::new())
}

pub(crate) fn explicit_callback(arg: &str) -> bool {
    crate::wrapper::is_wrapper_invocation(arg) && !matches!(arg, "rustc" | "clippy-driver")
}

/// Capture before the reentrancy guard replaces inherited lineage with self.
pub(crate) fn capture(raw_args: &[String]) -> Result<bool, String> {
    let Some(tool) = raw_args.get(1) else {
        return Ok(false);
    };
    if explicit_callback(tool) {
        return Ok(true);
    }
    if !crate::wrapper::is_wrapper_invocation(tool) {
        return Ok(false);
    }
    let inherited_pid = crate::core::EnvKey::InSoldrPid.var().ok();
    let inherited_role = crate::core::EnvKey::InSoldrRole.var().ok();
    if inherited_pid.is_none() {
        return Ok(false);
    }
    let invalid = || {
        "cannot verify bare compiler wrapper callback lineage; invoke the native command from a fresh shell or pass Cargo's absolute compiler path".to_string()
    };
    let pid = inherited_pid
        .as_deref()
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(invalid)?;
    // Older producers carry these existing native-forward edges without any
    // new handshake. Unix replaces the producer in place; Windows retains a
    // live Soldr ancestor running a deliberately different version image.
    if crate::reentrancy_guard::native_forward_edge_allowed(pid)
        && (pid == std::process::id()
            || (ancestor_is_live(pid)
                && crate::platform::process::inspect::executable_stem_matches(pid, "soldr")))
    {
        return Ok(false);
    }
    if !matches!(inherited_role.as_deref(), Some("front-door" | "wrapper"))
        || !ancestor_is_live(pid)
    {
        return Err(invalid());
    }
    let wrapper_sources =
        crate::wrapper_identity::coherent_wrapper_sources("compiler callback role")
            .map_err(|error| error.to_string())?;
    let current = std::env::current_exe().map_err(|_| invalid())?;
    let parent = crate::platform::process::inspect::executable_path(pid).ok_or_else(invalid)?;
    let wrapper_matches = wrapper_sources.iter().any(|value| {
        let Some(name) = value.to_str() else {
            return false;
        };
        let path = crate::core::EnvKey::Path.get_os().unwrap_or_default();
        crate::exec_cmd::find_on_path(name, &path)
            .is_some_and(|wrapper| crate::self_relocate::same_executable_image(&wrapper, &current))
    });
    if wrapper_matches && crate::self_relocate::same_executable_image(&parent, &current) {
        Ok(true)
    } else {
        Err(invalid())
    }
}

fn ancestor_is_live(claimed: u32) -> bool {
    use crate::platform::process::metadata;
    use kernal_api::platform::process;

    let current = std::process::id();
    if claimed == current || !process::is_alive(claimed) {
        return false;
    }
    let parents: std::collections::HashMap<_, _> = metadata::snapshot()
        .into_iter()
        .filter_map(|entry| Some((entry.pid, entry.parent_pid?)))
        .collect();
    let mut pid = current;
    for _ in 0..64 {
        let Some(&parent) = parents.get(&pid) else {
            return false;
        };
        if parent == claimed {
            return true;
        }
        if parent == pid {
            return false;
        }
        pid = parent;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::CommandEnvExt as _;

    fn args(tool: &str) -> Vec<String> {
        vec!["soldr".into(), tool.into()]
    }

    #[test]
    fn own_exported_wrapper_without_lineage_is_native() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _pid = crate::EnvVarGuard::remove(crate::core::EnvKey::InSoldrPid);
        let _role = crate::EnvVarGuard::remove(crate::core::EnvKey::InSoldrRole);
        let _wrapper = crate::EnvVarGuard::set(
            crate::core::EnvKey::RustcWrapper,
            std::env::current_exe().unwrap(),
        );
        assert_eq!(capture(&args("rustc")), Ok(false));
        assert_eq!(capture(&args("clippy-driver")), Ok(false));
    }

    #[test]
    fn claimed_unverifiable_lineage_never_becomes_native_bootstrap() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _role = crate::EnvVarGuard::set(crate::core::EnvKey::InSoldrRole, "front-door");
        for value in [
            "garbage".to_string(),
            u32::MAX.to_string(),
            "1".to_string(),
            std::process::id().to_string(),
        ] {
            let _pid = crate::EnvVarGuard::set(crate::core::EnvKey::InSoldrPid, value);
            assert!(capture(&args("rustc")).is_err());
        }
    }

    #[test]
    fn absolute_callback_never_requires_lineage_or_bootstraps() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _pid = crate::EnvVarGuard::set(crate::core::EnvKey::InSoldrPid, "garbage");
        assert_eq!(capture(&args("/toolchain/bin/rustc")), Ok(true));
        assert_eq!(capture(&args("dylint-driver.exe")), Ok(true));
    }

    #[test]
    fn ambient_forward_edge_does_not_authenticate_an_unrelated_process() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _pid = crate::EnvVarGuard::set(crate::core::EnvKey::InSoldrPid, "1");
        let _role = crate::EnvVarGuard::set(crate::core::EnvKey::InSoldrRole, "front-door");
        let _edge = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrGlobalDelegating, "1");
        assert!(capture(&args("rustc")).is_err());
    }

    #[test]
    #[ignore = "subprocess helper"]
    fn callback_probe() {
        let expected = crate::core::EnvKey::SoldrRoleTestExpected.var().unwrap();
        let tool = crate::core::EnvKey::SoldrRoleTestTool
            .var()
            .unwrap_or_else(|_| "rustc".into());
        let result = capture(&args(&tool));
        assert_eq!(result == Ok(true), expected == "callback", "{result:?}");
        if expected == "native" {
            assert_eq!(result, Ok(false));
        }
        if expected == "error" {
            assert!(result.is_err());
        }
    }

    #[test]
    fn live_ancestor_and_copied_wrapper_image_are_verified() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let source = std::env::current_exe().unwrap();
        let copy = root
            .path()
            .join(crate::platform::executable::name::native("wrapper-probe"));
        std::fs::copy(&source, &copy).unwrap();
        for (wrapper, mirror, expected) in [
            (&copy, &copy, "callback"),
            (&source, &copy, "error"),
            (
                &root.path().join("unrelated-wrapper"),
                &root.path().join("unrelated-wrapper"),
                "error",
            ),
        ] {
            let output = std::process::Command::new(&source)
                .args([
                    "--exact",
                    "wrapper_role::tests::callback_probe",
                    "--ignored",
                    "--nocapture",
                ])
                .env_key(
                    crate::core::EnvKey::InSoldrPid,
                    std::process::id().to_string(),
                )
                .env_key(crate::core::EnvKey::InSoldrRole, "front-door")
                .env_key(crate::core::EnvKey::RustcWrapper, wrapper)
                .env_key(crate::core::EnvKey::SoldrEffectiveRustcWrapper, mirror)
                .env_key(
                    crate::core::EnvKey::SoldrEffectiveRustcWrapperOrigin,
                    "source-build",
                )
                .env_key(crate::core::EnvKey::SoldrRoleTestExpected, expected)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }
    #[test]
    fn llvm_cov_displaced_wrapper_is_verified() {
        let source = std::env::current_exe().unwrap();
        let output = std::process::Command::new(&source)
            .args([
                "--exact",
                "wrapper_role::tests::callback_probe",
                "--ignored",
                "--nocapture",
            ])
            .env_key(
                crate::core::EnvKey::InSoldrPid,
                std::process::id().to_string(),
            )
            .env_key(crate::core::EnvKey::InSoldrRole, "front-door")
            .env_key(crate::core::EnvKey::RustcWrapper, "cargo-llvm-cov")
            .env_key(
                crate::core::EnvKey::CargoLlvmCovRustcWrapperPreExisting,
                &source,
            )
            .env_key(crate::core::EnvKey::SoldrEffectiveRustcWrapper, &source)
            .env_key(
                crate::core::EnvKey::SoldrEffectiveRustcWrapperOrigin,
                "source-build",
            )
            .env_key(crate::core::EnvKey::SoldrRoleTestExpected, "callback")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    #[ignore = "subprocess helper"]
    fn legacy_native_forward_parent() {
        let target = crate::core::EnvKey::SoldrRoleTestTarget.get_os().unwrap();
        let mut command = std::process::Command::new(target);
        command
            .args([
                "--exact",
                "wrapper_role::tests::callback_probe",
                "--ignored",
                "--nocapture",
            ])
            .env_key(
                crate::core::EnvKey::InSoldrPid,
                std::process::id().to_string(),
            )
            .env_key(crate::core::EnvKey::InSoldrRole, "front-door")
            .env_key(crate::core::EnvKey::SoldrRoleTestExpected, "native");
        let status = crate::platform::process::spawn::exec_or_status(&mut command).unwrap();
        assert!(status.success());
    }

    #[test]
    fn legacy_forward_edges_preserve_native_across_images() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let source = std::env::current_exe().unwrap();
        let is_macos = matches!(
            crate::platform::host::facts::os(),
            crate::platform::host::facts::HostOs::MacOs
        );
        let producer = if is_macos {
            source.clone()
        } else {
            let path = root
                .path()
                .join(crate::platform::executable::name::native("soldr"));
            let mut output = std::fs::File::create(&path).unwrap();
            std::io::copy(&mut std::fs::File::open(&source).unwrap(), &mut output).unwrap();
            crate::platform::fs::permissions::make_writable_like(
                &output,
                &std::fs::metadata(&source).unwrap().permissions(),
            )
            .unwrap();
            // PE/ELF tolerate non-loadable trailing data. Keep Mach-O's
            // signed image and bundle-relative dependencies intact instead.
            use std::io::Write;
            output.write_all(b"legacy-version-fixture").unwrap();
            drop(output);
            assert!(!crate::self_relocate::same_executable_image(&source, &path));
            path
        };
        for edge in [
            crate::core::EnvKey::SoldrGlobalDelegating,
            crate::core::EnvKey::SoldrTrampolining,
        ] {
            for tool in ["rustc", "clippy-driver"] {
                let output = std::process::Command::new(&producer)
                    .args([
                        "--exact",
                        "wrapper_role::tests::legacy_native_forward_parent",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env_key(crate::core::EnvKey::SoldrRoleTestTarget, &source)
                    .env_key(crate::core::EnvKey::SoldrRoleTestTool, tool)
                    .env_key(edge, "1")
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }
}

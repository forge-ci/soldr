//! Explicit reviewed passthrough invocation manifest (`soldr#5662`).
//!
//! All process construction and argv forwarding for delegated/user/shim
//! binaries lives here so callers outside `tools/passthrough/` never touch
//! `std::process::Command::new` directly and can never smuggle known fixed
//! tools (`git`, `gh`, `rustup`, `curl`, `aria2c`, `tar`, `powershell`,
//! `pwsh`, `cmd`, `sh`, `bash`) through the passthrough boundary.

use std::ffi::OsStr;
use std::process::Command;
use std::time::Duration;

use super::{
    DelegatedBinary, ForwardedArgv, PassthroughError, PassthroughKind, PassthroughRequest,
    FETCHED_FRONT_DOOR_ALLOWED_TOOLS, FORBIDDEN_FIXED_TOOLS,
};
use crate::core::tools::ToolManifest;
use crate::core::ManagedCommand;

/// Validate that `program` is non-empty, NUL-free, and does not resolve to a
/// hardcoded fixed-tool binary that has (or must have) a dedicated typed
/// `ToolManifest` or platform shell owner.
pub(super) fn validate_program(
    kind: PassthroughKind,
    program: &OsStr,
) -> Result<(), PassthroughError> {
    if program.is_empty() {
        return Err(PassthroughError::EmptyProgram);
    }
    let lossy = program.to_string_lossy();
    if lossy.contains('\0') {
        return Err(PassthroughError::NullByteInProgram);
    }
    let basename = lossy
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(lossy.as_ref())
        .trim();
    if basename.is_empty() {
        return Err(PassthroughError::EmptyProgram);
    }
    if kind.forbids_fixed_tools() {
        let lowered = basename.to_ascii_lowercase();
        let stem = crate::core::tools::registry::canonical_stem(&lowered);
        // Cargo supplies the absolute RUSTC_WORKSPACE_WRAPPER alongside
        // rustc to the outer soldr-dylint shim. This is a compiler trampoline,
        // distinct from a fixed driver version probe (#5716).
        if kind == PassthroughKind::ToolchainTrampoline
            && stem == "dylint-driver"
            && std::path::Path::new(program).is_absolute()
        {
            return Ok(());
        }
        if kind == PassthroughKind::FetchedToolFrontDoor
            && FETCHED_FRONT_DOOR_ALLOWED_TOOLS.contains(&stem)
        {
            return Ok(());
        }
        if let Some(&tool) = FORBIDDEN_FIXED_TOOLS.iter().find(|&&fixed| fixed == stem) {
            return Err(PassthroughError::ForbiddenFixedTool {
                kind,
                tool,
                program: lossy.into_owned(),
            });
        }
    }
    Ok(())
}

/// Registered `ToolManifest` backing [`super::PassthroughCommand`].
#[derive(Clone, Debug)]
pub struct PassthroughManifest {
    binary: DelegatedBinary,
    deadline: Duration,
}

impl PassthroughManifest {
    pub(super) fn new(binary: DelegatedBinary) -> Self {
        Self {
            binary,
            deadline: crate::platform::wait::LONG_CHILD,
        }
    }

    pub(super) fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    pub(super) fn binary(&self) -> &DelegatedBinary {
        &self.binary
    }
}

impl ToolManifest for PassthroughManifest {
    type Request<'a> = PassthroughRequest<'a>;

    fn deadline(&self) -> Duration {
        self.deadline
    }

    fn context(&self) -> &'static str {
        self.binary.kind().context()
    }

    fn render(&self, request: PassthroughRequest<'_>) -> Command {
        debug_assert!(
            validate_program(self.binary.kind(), self.binary.program()).is_ok(),
            "DelegatedBinary must always satisfy passthrough fixed-tool validation"
        );
        let mut cmd = ManagedCommand::new(self.binary.program(), request.env_policy).into_command();
        if let Some(dir) = request.working_dir {
            cmd.current_dir(dir);
        }
        match request.forwarded {
            ForwardedArgv::None => {}
            ForwardedArgv::Strings(items) => {
                cmd.args(items);
            }
            ForwardedArgv::OsStrings(items) => {
                cmd.args(items);
            }
            ForwardedArgv::StrSlices(items) => {
                cmd.args(items);
            }
            ForwardedArgv::PrefixAndStrings { prefix, suffix } => {
                cmd.args(prefix).args(suffix);
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::path::Path;

    use super::*;
    use crate::core::{ChildEnvPolicy, WrapperEnvAction};

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn env_map(cmd: &Command) -> HashMap<OsString, Option<OsString>> {
        cmd.get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
            .collect()
    }

    #[test]
    fn golden_render_linker_broker_and_probe_passthrough_kinds() {
        let linker = DelegatedBinary::new(PassthroughKind::LinkerOrCompiler, "/usr/bin/clang")
            .expect("clang allowed");
        let manifest = PassthroughManifest::new(linker);
        let prefix = vec!["-target".to_owned(), "x86_64-unknown-linux-gnu".to_owned()];
        let suffix = vec!["-O2".to_owned(), "foo.c".to_owned()];
        let cmd = manifest.render(PassthroughRequest {
            env_policy: ChildEnvPolicy::Passthrough,
            forwarded: ForwardedArgv::PrefixAndStrings {
                prefix: &prefix,
                suffix: &suffix,
            },
            working_dir: Some(Path::new("/work")),
        });
        assert_eq!(cmd.get_program(), OsStr::new("/usr/bin/clang"));
        assert_eq!(
            args_of(&cmd),
            vec!["-target", "x86_64-unknown-linux-gnu", "-O2", "foo.c"]
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/work")));
        assert!(env_map(&cmd).is_empty());

        let broker = DelegatedBinary::new(PassthroughKind::BrokerDaemon, "/opt/soldr/soldr-broker")
            .expect("broker binary allowed");
        let broker_manifest = PassthroughManifest::new(broker);
        let broker_cmd = broker_manifest.render(PassthroughRequest {
            env_policy: ChildEnvPolicy::Passthrough,
            forwarded: ForwardedArgv::StrSlices(&["broker", "serve"]),
            working_dir: Some(Path::new("/opt/soldr")),
        });
        assert_eq!(
            broker_cmd.get_program(),
            OsStr::new("/opt/soldr/soldr-broker")
        );
        assert_eq!(args_of(&broker_cmd), vec!["broker", "serve"]);

        let probe_bin =
            DelegatedBinary::new(PassthroughKind::ToolchainTrampoline, "/toolchain/rustc")
                .expect("rustc allowed");
        let probe_manifest = PassthroughManifest::new(probe_bin);
        let probe_cmd = probe_manifest.render(PassthroughRequest {
            env_policy: ChildEnvPolicy::Probe,
            forwarded: ForwardedArgv::StrSlices(&["--version"]),
            working_dir: None,
        });
        assert_eq!(probe_cmd.get_program(), OsStr::new("/toolchain/rustc"));
        assert_eq!(args_of(&probe_cmd), vec!["--version"]);
        let probe_envs = env_map(&probe_cmd);
        assert_eq!(probe_envs.get(OsStr::new("SOLDR_PORCELAIN")), Some(&None));
        assert_eq!(probe_envs.get(OsStr::new("MAKEFLAGS")), Some(&None));
    }

    #[test]
    fn golden_render_nested_multicall_remote_and_user_passthrough_kinds() {
        let nested_bin =
            DelegatedBinary::new(PassthroughKind::CargoFrontDoor, "/usr/local/bin/soldr")
                .expect("soldr allowed");
        let nested_manifest = PassthroughManifest::new(nested_bin);
        let retry_args = vec![
            "--no-cache".to_owned(),
            "cargo".to_owned(),
            "test".to_owned(),
        ];
        let nested_cmd = nested_manifest.render(PassthroughRequest {
            env_policy: ChildEnvPolicy::NestedSoldr {
                preserve_dylint_scope: true,
                inherit_process_group: false,
                wrapper: WrapperEnvAction::Inherit,
            },
            forwarded: ForwardedArgv::Strings(&retry_args),
            working_dir: None,
        });
        assert_eq!(args_of(&nested_cmd), vec!["--no-cache", "cargo", "test"]);
        let nested_envs = env_map(&nested_cmd);
        assert_eq!(
            nested_envs.get(OsStr::new("SOLDR_INTERNAL_SELF_SPAWN_EDGE")),
            Some(&Some(OsString::from("1")))
        );

        let multicall_bin =
            DelegatedBinary::new(PassthroughKind::MulticallDispatch, "/opt/llvm/bin/ld.lld")
                .expect("ld.lld allowed");
        let os_args = vec![OsString::from("-o"), OsString::from("a.out")];
        let multicall_cmd = PassthroughManifest::new(multicall_bin).render(PassthroughRequest {
            env_policy: ChildEnvPolicy::Passthrough,
            forwarded: ForwardedArgv::OsStrings(&os_args),
            working_dir: None,
        });
        assert_eq!(args_of(&multicall_cmd), vec!["-o", "a.out"]);

        let remote_bin =
            DelegatedBinary::new(PassthroughKind::RemoteTestHarness, "/tmp/remote-test-1234")
                .expect("test binary allowed");
        let remote_cmd = PassthroughManifest::new(remote_bin).render(PassthroughRequest {
            env_policy: ChildEnvPolicy::Passthrough,
            forwarded: ForwardedArgv::None,
            working_dir: None,
        });
        assert_eq!(
            remote_cmd.get_program(),
            OsStr::new("/tmp/remote-test-1234")
        );
        assert!(args_of(&remote_cmd).is_empty());

        let user_bin = DelegatedBinary::new(
            PassthroughKind::UserExec,
            "/home/dev/.cargo/bin/fake-user-tool",
        )
        .expect("non-registered user tool allowed");
        let user_cmd = PassthroughManifest::new(user_bin).render(PassthroughRequest {
            env_policy: ChildEnvPolicy::Passthrough,
            forwarded: ForwardedArgv::StrSlices(&["build", "--release"]),
            working_dir: None,
        });
        assert_eq!(args_of(&user_cmd), vec!["build", "--release"]);
    }

    #[test]
    fn golden_render_fetched_front_door_nextest_and_agent_probe_kinds() {
        let fetched_bin = DelegatedBinary::new(
            PassthroughKind::FetchedToolFrontDoor,
            "/home/dev/.cache/soldr/bin/maturin-1.8.0/maturin",
        )
        .expect("catalogued fetched maturin front-door allowed");
        let fetched_cmd = PassthroughManifest::new(fetched_bin).render(PassthroughRequest {
            env_policy: ChildEnvPolicy::Passthrough,
            forwarded: ForwardedArgv::StrSlices(&["build", "--release"]),
            working_dir: None,
        });
        assert_eq!(args_of(&fetched_cmd), vec!["build", "--release"]);

        let nextest_bin = DelegatedBinary::new(
            PassthroughKind::NextestTestBinary,
            "/work/target/debug/deps/soldr_core-deadbeef",
        )
        .expect("nextest test binary allowed");
        let test_args = vec![OsString::from("--exact"), OsString::from("my_test")];
        let nextest_cmd = PassthroughManifest::new(nextest_bin).render(PassthroughRequest {
            env_policy: ChildEnvPolicy::Passthrough,
            forwarded: ForwardedArgv::OsStrings(&test_args),
            working_dir: None,
        });
        assert_eq!(
            nextest_cmd.get_program(),
            OsStr::new("/work/target/debug/deps/soldr_core-deadbeef")
        );
        assert_eq!(args_of(&nextest_cmd), vec!["--exact", "my_test"]);

        let agent_probe_bin = DelegatedBinary::new(
            PassthroughKind::AgentHealthProbe,
            "/usr/local/bin/dist-status-probe",
        )
        .expect("agent health probe allowed");
        let probe_args = vec!["--format".to_owned(), "json".to_owned()];
        let agent_probe_cmd =
            PassthroughManifest::new(agent_probe_bin).render(PassthroughRequest {
                env_policy: ChildEnvPolicy::Probe,
                forwarded: ForwardedArgv::Strings(&probe_args),
                working_dir: None,
            });
        assert_eq!(
            agent_probe_cmd.get_program(),
            OsStr::new("/usr/local/bin/dist-status-probe")
        );
        assert_eq!(args_of(&agent_probe_cmd), vec!["--format", "json"]);
        let agent_probe_envs = env_map(&agent_probe_cmd);
        assert_eq!(
            agent_probe_envs.get(OsStr::new("SOLDR_PORCELAIN")),
            Some(&None)
        );
    }

    const FORBIDDEN_SAMPLES: &[(&str, &str)] = &[
        ("git", "git"),
        ("/usr/bin/git", "git"),
        ("C:\\Program Files\\Git\\cmd\\GIT.EXE", "git"),
        ("gh", "gh"),
        ("/usr/local/bin/gh", "gh"),
        ("rustup", "rustup"),
        ("C:\\Users\\dev\\.cargo\\bin\\rustup.exe", "rustup"),
        ("curl", "curl"),
        ("/usr/bin/curl", "curl"),
        ("aria2c", "aria2c"),
        ("aria2c.exe", "aria2c"),
        ("tar", "tar"),
        ("/bin/tar", "tar"),
        ("powershell", "powershell"),
        (
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\PowerShell.exe",
            "powershell",
        ),
        ("pwsh", "pwsh"),
        ("pwsh.exe", "pwsh"),
        ("cmd", "cmd"),
        ("C:\\Windows\\System32\\cmd.exe", "cmd"),
        ("sh", "sh"),
        ("/bin/sh", "sh"),
        ("bash", "bash"),
        ("/usr/bin/bash", "bash"),
        ("docker", "docker"),
        ("/usr/bin/docker", "docker"),
        ("C:\\Program Files\\Docker\\docker.exe", "docker"),
        ("podman", "podman"),
        ("zstd", "zstd"),
        ("7z", "7z"),
        ("btrfs", "btrfs"),
        ("mkfs.erofs", "mkfs.erofs"),
        ("llvm-objcopy", "llvm-objcopy"),
        ("objcopy", "objcopy"),
        ("ldd", "ldd"),
        ("chmod", "chmod"),
        ("xcrun", "xcrun"),
        ("rustup-init", "rustup-init"),
        ("uv", "uv"),
        ("uvx", "uvx"),
        ("prooft", "prooft"),
        ("vswhere.exe", "vswhere"),
        ("twine", "twine"),
        ("maturin", "maturin"),
        ("tailscale", "tailscale"),
        ("tailscaled", "tailscaled"),
        ("cargo-dylint", "cargo-dylint"),
        ("dylint-driver", "dylint-driver"),
        ("ps", "ps"),
        ("tasklist.exe", "tasklist"),
        ("taskset", "taskset"),
        ("sysctl", "sysctl"),
        ("vm_stat", "vm_stat"),
        ("fsutil.exe", "fsutil"),
        ("df", "df"),
        ("du", "du"),
        ("secret-tool", "secret-tool"),
        ("reg.exe", "reg"),
        ("open", "open"),
        ("xdg-open", "xdg-open"),
        ("rundll32.exe", "rundll32"),
        ("dash", "dash"),
        ("zsh", "zsh"),
        ("env", "env"),
        ("systemctl", "systemctl"),
        ("systemd-run", "systemd-run"),
        ("gdb", "gdb"),
        ("perf", "perf"),
        ("llvm-nm", "llvm-nm"),
        ("llvm-symbolizer", "llvm-symbolizer"),
    ];

    #[test]
    fn rejects_all_hardcoded_fixed_tools_across_paths_case_and_extensions() {
        for kind in [
            PassthroughKind::CargoFrontDoor,
            PassthroughKind::LinkerOrCompiler,
            PassthroughKind::MulticallDispatch,
            PassthroughKind::RemoteTestHarness,
            PassthroughKind::ToolchainTrampoline,
            PassthroughKind::BrokerDaemon,
            PassthroughKind::UserExec,
            PassthroughKind::NextestTestBinary,
            PassthroughKind::AgentHealthProbe,
        ] {
            for &(sample, expected_tool) in FORBIDDEN_SAMPLES {
                let err = DelegatedBinary::new(kind, sample).expect_err(sample);
                assert_eq!(
                    err,
                    PassthroughError::ForbiddenFixedTool {
                        kind,
                        tool: expected_tool,
                        program: sample.to_owned(),
                    },
                    "kind={kind:?} sample={sample}"
                );
            }
            assert_eq!(
                DelegatedBinary::new(kind, ""),
                Err(PassthroughError::EmptyProgram)
            );
            assert_eq!(
                DelegatedBinary::new(kind, "   "),
                Err(PassthroughError::EmptyProgram)
            );
            assert_eq!(
                DelegatedBinary::new(kind, "bad\0bin"),
                Err(PassthroughError::NullByteInProgram)
            );
        }
    }

    #[test]
    fn driver_only_passes_as_an_explicit_toolchain_wrapper() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        for file in ["dylint-driver", "dylint-driver.exe"] {
            let path = dir.path().join(file);
            assert!(DelegatedBinary::new(PassthroughKind::ToolchainTrampoline, &path).is_ok());
            assert!(DelegatedBinary::new(PassthroughKind::ToolchainTrampoline, file).is_err());
            assert!(DelegatedBinary::new(PassthroughKind::UserExec, &path).is_err());
        }
    }

    #[test]
    fn preserves_dynamic_passthrough_and_fetched_front_door_allowances() {
        assert!(DelegatedBinary::new(PassthroughKind::FetchedToolFrontDoor, "maturin").is_ok());
        assert!(
            DelegatedBinary::new(PassthroughKind::FetchedToolFrontDoor, "cargo-dylint").is_ok()
        );
        for non_fetched in ["git", "sh", "bash", "docker", "curl", "zstd", "uv", "chmod"] {
            assert!(
                matches!(
                    DelegatedBinary::new(PassthroughKind::FetchedToolFrontDoor, non_fetched),
                    Err(PassthroughError::ForbiddenFixedTool { .. })
                ),
                "FetchedToolFrontDoor must still reject `{non_fetched}`"
            );
        }

        for (kind, allowed) in [
            (PassthroughKind::CargoFrontDoor, "/usr/bin/cargo"),
            (PassthroughKind::ToolchainTrampoline, "/toolchain/rustc"),
            (PassthroughKind::ToolchainTrampoline, "/toolchain/rustdoc"),
            (
                PassthroughKind::ToolchainTrampoline,
                "/toolchain/clippy-driver",
            ),
            (PassthroughKind::ToolchainTrampoline, "/toolchain/rustfmt"),
            (PassthroughKind::MulticallDispatch, "/opt/soldr/soldr"),
            (PassthroughKind::BrokerDaemon, "/opt/soldr/soldr-broker"),
            (PassthroughKind::LinkerOrCompiler, "/usr/bin/clang"),
            (PassthroughKind::LinkerOrCompiler, "/usr/bin/ld.lld"),
            (PassthroughKind::UserExec, "/usr/local/bin/fake-user-tool"),
        ] {
            assert!(
                DelegatedBinary::new(kind, allowed).is_ok(),
                "dynamic passthrough `{allowed}` must remain allowed for {kind:?}"
            );
        }
    }

    #[test]
    fn golden_render_operator_configured_passthrough_kinds() {
        for (kind, program, args) in [
            (
                PassthroughKind::PythonTestRunner,
                "/opt/custom/pytest-wrapper",
                vec!["-k".to_owned(), "fast suite".to_owned()],
            ),
            (
                PassthroughKind::LintExtra,
                "sh",
                vec!["-c".to_owned(), "echo lint".to_owned()],
            ),
            (
                PassthroughKind::TestCapacityRunner,
                "/tmp/target/debug/deps/unit-1234",
                vec!["--nocapture".to_owned(), "--exact".to_owned()],
            ),
            (
                PassthroughKind::VerdictProbe,
                "git",
                vec!["--version".to_owned()],
            ),
        ] {
            assert!(!kind.forbids_fixed_tools());
            let bin = DelegatedBinary::new(kind, program).expect("operator binary allowed");
            let cmd = PassthroughManifest::new(bin).render(PassthroughRequest {
                env_policy: ChildEnvPolicy::Probe,
                forwarded: ForwardedArgv::Strings(&args),
                working_dir: Some(Path::new("/repo/sub dir")),
            });
            assert_eq!(cmd.get_program(), OsStr::new(program));
            assert_eq!(cmd.get_current_dir(), Some(Path::new("/repo/sub dir")));
            assert_eq!(args_of(&cmd), args);
            assert_eq!(
                DelegatedBinary::new(kind, ""),
                Err(PassthroughError::EmptyProgram)
            );
            assert_eq!(
                DelegatedBinary::new(kind, "bad\0bin"),
                Err(PassthroughError::NullByteInProgram)
            );
        }
    }
}

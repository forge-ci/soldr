//! RED -> GREEN unit tests for typed platform operations (soldr#5520, #5524, #5548).
//!
//! Uses a recording [`StubRunner`] for deterministic argv, quoting, exit-code,
//! absent-tool, privilege-class, and secret-redaction checks with zero live
//! privilege changes or external mutation, plus bounded live-process tests on
//! a single-thread Tokio runtime verifying timeout cleanup, async cancellation,
//! and foreign process group isolation.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::container::{
    ContainerCleanupMode, ContainerClient, ContainerCommand, ContainerCopySpec, ContainerEngine,
    ContainerId, ContainerOptions, ContainerPath, ContainerRunSpec, HostCopyPath, HostMountPath,
    ImageRef, MountMode, MountSpec, ResourceLimits, VolumeName,
};
use super::host::{
    DesktopOpenLauncher, DesktopOpenSpec, DevDriveState, HostOpsClient, LddFlavor, SafePath,
    SecretLookupQuery, SysctlKey, WindowsDefenderStatus, WindowsOsVersion, WindowsRegistryProbe,
    WindowsUacRelaunchSpec,
};
use super::process::{CpuAffinityList, ProcessId, ProcessOpsClient, ProcessTreeEntry};
use super::shell::{
    posix_shell_quote, powershell_arg_array_literal, powershell_single_quote, FixtureCommand,
    ShellClient, ShellCommand, ShellDialect, ShellLoginMode,
};
use super::systemd::{parse_systemd_unit_state, SystemdTool, SystemdUnitName, SystemdUnitState};
use super::{
    CommandError, CommandOutput, CommandRunner, EnvPolicy, EnvVarName, EnvVarValue, InvocationPlan,
    PrivilegeClass, SecretValue, StreamPolicy,
};
use crate::platform::host::facts::HostOs;
use crate::platform::sync::Mutex;

struct StubRunner {
    recorded: Mutex<Vec<InvocationPlan>>,
    responses: Mutex<VecDeque<Result<CommandOutput, CommandError>>>,
}

impl StubRunner {
    fn with_responses(responses: Vec<Result<CommandOutput, CommandError>>) -> Arc<Self> {
        Arc::new(Self {
            recorded: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::from(responses)),
        })
    }

    fn take_recorded(&self) -> Vec<InvocationPlan> {
        std::mem::take(&mut *self.recorded.lock())
    }
}

impl CommandRunner for StubRunner {
    fn execute(&self, plan: &InvocationPlan) -> Result<CommandOutput, CommandError> {
        self.recorded.lock().push(plan.clone());
        self.responses
            .lock()
            .pop_front()
            .unwrap_or_else(|| Ok(ok_output("")))
    }
}

fn ok_output(stdout: &str) -> CommandOutput {
    CommandOutput {
        exit_code: Some(0),
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
    }
}

fn exit_output(code: i32, stdout: &str, stderr: &str) -> CommandOutput {
    CommandOutput {
        exit_code: Some(code),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

fn block_on_single_thread<F: std::future::Future>(future: F) -> F::Output {
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("single-thread tokio runtime");
    rt.block_on(future)
}

fn lossy_args(plan: &InvocationPlan) -> Vec<String> {
    plan.args()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

// ---------------------------------------------------------------------------
// Container operations
// ---------------------------------------------------------------------------

#[test]
fn container_version_and_inspect_separate_absence_malformed_and_absent_tool() {
    let stub = StubRunner::with_responses(vec![
        Ok(ok_output("27.1.1\n")),
        Ok(ok_output(
            r#"{"Id":"abc123","State":{"Running":true,"ExitCode":0}}"#,
        )),
        Ok(exit_output(1, "", "Error: No such object: deadbeef\n")),
        Ok(ok_output("{not-json")),
        Err(CommandError::AbsentTool {
            context: "container engine version probe",
            program: "docker".to_owned(),
        }),
    ]);
    let client = ContainerClient::with_runner(ContainerOptions::default(), Arc::clone(&stub));

    block_on_single_thread(async {
        let ver = client.version().await.expect("version");
        assert_eq!(ver.version, "27.1.1");

        let id = ContainerId::parse("abc123").expect("valid id");
        let info = client
            .inspect(&id)
            .await
            .expect("inspect")
            .expect("present");
        assert_eq!(info.id, id);
        assert!(info.running);
        assert_eq!(info.exit_code, None);

        let missing = ContainerId::parse("deadbeef").expect("valid id");
        assert_eq!(client.inspect(&missing).await.expect("absent"), None);

        let err = client
            .inspect(&id)
            .await
            .expect_err("malformed json must fail");
        assert!(matches!(err, CommandError::MalformedOutput { .. }));

        let absent_tool = client.version().await.expect_err("absent docker");
        assert!(matches!(absent_tool, CommandError::AbsentTool { .. }));
    });

    let plans = stub.take_recorded();
    assert_eq!(plans[0].program(), "docker");
    assert_eq!(
        lossy_args(&plans[0]),
        ["version", "--format", "{{.Client.Version}}"]
    );
    assert_eq!(plans[0].privilege(), PrivilegeClass::ReadOnlyProbe);
    assert_eq!(
        lossy_args(&plans[1]),
        ["inspect", "--format", "{{json .}}", "abc123"]
    );
}

#[test]
fn container_run_preserves_spaces_limits_and_secret_redaction() {
    let stub = StubRunner::with_responses(vec![Ok(ok_output("built\n"))]);
    let client = ContainerClient::with_runner(
        ContainerOptions {
            engine: ContainerEngine::Podman,
            probe_deadline: Duration::from_secs(15),
        },
        Arc::clone(&stub),
    );

    let run_spec = ContainerRunSpec {
        image: ImageRef::parse("python:3.12-slim-bookworm").expect("image"),
        workdir: Some(ContainerPath::parse("/work").expect("workdir")),
        mounts: vec![
            MountSpec::Bind {
                host_path: HostMountPath::parse(r"C:\Users\Alice Smith\My Project")
                    .expect("host mount"),
                container_path: ContainerPath::parse("/work").expect("work"),
                mode: MountMode::ReadWrite,
            },
            MountSpec::NamedVolume {
                volume: VolumeName::parse("soldr-cross-cargo").expect("vol"),
                container_path: ContainerPath::parse("/root/.cargo").expect("cargo"),
                mode: MountMode::ReadOnly,
            },
        ],
        env: vec![
            (
                EnvVarName::parse("SOLDR_MODE").expect("env"),
                EnvVarValue::plain("ci"),
            ),
            (
                EnvVarName::parse("REGISTRY_TOKEN").expect("env"),
                EnvVarValue::secret(SecretValue::new("ghp_super_secret_token_123")),
            ),
        ],
        resources: ResourceLimits {
            memory_bytes: Some(4 * 1024 * 1024 * 1024),
            cpus: Some(4),
            pids_limit: Some(512),
        },
        remove_on_exit: true,
        command: ContainerCommand::BashLoginScript {
            script: "soldr build --target x86_64-unknown-linux-gnu".to_owned(),
            passthrough_args: vec!["--features".to_owned(), "a'b c".to_owned()],
        },
        stream_policy: StreamPolicy::Capture,
        deadline: Duration::from_secs(600),
    };

    block_on_single_thread(async {
        let out = client.run(&run_spec).await.expect("run");
        assert!(out.success());
    });

    let plans = stub.take_recorded();
    assert_eq!(plans[0].program(), "podman");
    assert_eq!(plans[0].privilege(), PrivilegeClass::LocalMutation);
    assert_eq!(
        lossy_args(&plans[0]),
        [
            "run",
            "--rm",
            "--memory",
            "4294967296",
            "--cpus",
            "4",
            "--pids-limit",
            "512",
            "-v",
            "C:/Users/Alice Smith/My Project:/work",
            "-v",
            "soldr-cross-cargo:/root/.cargo:ro",
            "-w",
            "/work",
            "-e",
            "SOLDR_MODE=ci",
            "-e",
            "REGISTRY_TOKEN=ghp_super_secret_token_123",
            "python:3.12-slim-bookworm",
            "bash",
            "-lc",
            "soldr build --target x86_64-unknown-linux-gnu --features 'a'\\''b c'",
        ]
    );

    // Redaction must strip the secret from redacted invocation and stderr excerpts.
    let redacted = plans[0].redacted();
    assert!(
        !redacted
            .args
            .iter()
            .any(|arg| arg.contains("ghp_super_secret_token_123")),
        "secret leaked in redacted args: {:?}",
        redacted.args
    );
    assert!(redacted.args.iter().any(|arg| arg == "[REDACTED]"));
    let leaky = exit_output(
        1,
        "",
        "failed auth with REGISTRY_TOKEN=ghp_super_secret_token_123",
    );
    let excerpt = leaky.redacted_stderr_excerpt(&plans[0]);
    assert!(!excerpt.contains("ghp_super_secret_token_123"));
    assert!(excerpt.contains("[REDACTED]"));
}

#[test]
fn container_copy_and_cleanup_render_exact_argv() {
    let stub = StubRunner::with_responses(vec![Ok(ok_output("")), Ok(ok_output(""))]);
    let client = ContainerClient::with_runner(
        ContainerOptions {
            engine: ContainerEngine::Podman,
            probe_deadline: Duration::from_secs(15),
        },
        Arc::clone(&stub),
    );
    let copy_spec = ContainerCopySpec::FromHost {
        host_path: HostCopyPath::parse("/tmp/dir with spaces/file.txt").expect("host copy"),
        container: ContainerId::parse("build-ctr").expect("id"),
        container_path: ContainerPath::parse("/work/file.txt").expect("dst"),
    };
    let cid = ContainerId::parse("build-ctr").expect("id");

    block_on_single_thread(async {
        client.copy(&copy_spec).await.expect("copy");
        client
            .remove(&cid, ContainerCleanupMode::Force)
            .await
            .expect("remove");
    });

    let plans = stub.take_recorded();
    assert_eq!(
        lossy_args(&plans[0]),
        [
            "cp",
            "/tmp/dir with spaces/file.txt",
            "build-ctr:/work/file.txt"
        ]
    );
    assert_eq!(lossy_args(&plans[1]), ["rm", "--force", "build-ctr"]);
}

#[test]
fn container_inputs_reject_flag_injection_and_invalid_paths() {
    assert!(ContainerId::parse("").is_err());
    assert!(ContainerId::parse("--force").is_err());
    assert!(ContainerId::parse("bad id").is_err());
    assert!(ImageRef::parse("-it").is_err());
    assert!(VolumeName::parse("bad/volume").is_err());
    assert!(ContainerPath::parse("relative/path").is_err());
    assert!(ContainerPath::parse("/bad:colon").is_err());

    // Host mount paths reject `:` smuggling, empty, and NUL, while allowing Windows drive prefix
    // and preserving POSIX backslashes verbatim.
    assert!(HostMountPath::parse("").is_err());
    assert!(HostMountPath::parse("/tmp/a:b").is_err());
    assert!(HostMountPath::parse("/tmp/a:/work:ro").is_err());
    assert!(HostMountPath::parse(r"C:\repo:ro").is_err());
    assert!(HostMountPath::parse("/tmp/a\0b").is_err());
    assert!(HostMountPath::parse(r"C:\Users\dev\repo").is_ok());

    let posix_backslash = HostMountPath::parse(r"/tmp/dir\with\backslash").expect("posix mount");
    let client = ContainerClient::default();
    let plan = client.plan_run(&ContainerRunSpec {
        image: ImageRef::parse("alpine:3.20").expect("image"),
        workdir: None,
        mounts: vec![MountSpec::Bind {
            host_path: posix_backslash,
            container_path: ContainerPath::parse("/work").expect("work"),
            mode: MountMode::ReadOnly,
        }],
        env: Vec::new(),
        resources: ResourceLimits::default(),
        remove_on_exit: true,
        command: ContainerCommand::Exec {
            program: OsString::from("true"),
            args: Vec::new(),
        },
        stream_policy: StreamPolicy::Capture,
        deadline: Duration::from_secs(30),
    });
    assert!(
        lossy_args(&plan).contains(&r"/tmp/dir\with\backslash:/work:ro".to_owned()),
        "POSIX backslashes must not be rewritten to `/`: {:?}",
        lossy_args(&plan)
    );

    // Host copy paths reject leading `-`, `:`, empty, and NUL.
    assert!(HostCopyPath::parse("").is_err());
    assert!(HostCopyPath::parse("-L").is_err());
    assert!(HostCopyPath::parse("--archive").is_err());
    assert!(HostCopyPath::parse("/tmp/foo:bar").is_err());
    assert!(HostCopyPath::parse("/tmp/foo\0bar").is_err());
    assert!(HostCopyPath::parse(r"C:\temp\out.bin").is_ok());
}

// ---------------------------------------------------------------------------
// Shell passthrough, quoting & fixture classification
// ---------------------------------------------------------------------------

#[test]
fn shell_quoting_and_manifest_rendering_handle_spaces_and_special_chars() {
    assert_eq!(posix_shell_quote("plain-flag=1"), "plain-flag=1");
    assert_eq!(posix_shell_quote(""), "''");
    assert_eq!(posix_shell_quote("two words"), "'two words'");
    assert_eq!(posix_shell_quote("a'b"), "'a'\\''b'");
    assert_eq!(posix_shell_quote("$HOME`id`"), "'$HOME`id`'");

    assert_eq!(powershell_single_quote("a'b"), "'a''b'");
    assert_eq!(powershell_arg_array_literal(&[]), "@(' ')");
    assert_eq!(
        powershell_arg_array_literal(&["a".to_owned(), "b'c d".to_owned()]),
        "@('a','b''c d')"
    );

    let client = ShellClient::new();
    let posix = ShellCommand::new(
        ShellDialect::PosixSh,
        "printf '%s' \"$1\"",
        Duration::from_secs(5),
    )
    .expect("valid")
    .with_positional_args(vec![OsString::from("value with spaces")]);
    let plan = client.plan_passthrough(&posix);
    assert_eq!(plan.program(), "sh");
    assert_eq!(
        lossy_args(&plan),
        ["-c", "printf '%s' \"$1\"", "_", "value with spaces"]
    );

    let bash_login = ShellCommand::new(ShellDialect::Bash, "echo ok", Duration::from_secs(5))
        .expect("valid")
        .with_login_mode(ShellLoginMode::Login)
        .expect("login ok on bash");
    assert_eq!(
        lossy_args(&client.plan_passthrough(&bash_login)),
        ["-lc", "echo ok"]
    );

    assert!(
        ShellCommand::new(ShellDialect::CmdExe, "echo ok", Duration::from_secs(5))
            .expect("valid")
            .with_login_mode(ShellLoginMode::Login)
            .is_err()
    );
    assert!(ShellCommand::new(ShellDialect::PosixSh, "   ", Duration::from_secs(5)).is_err());

    let fixture_plan = client.plan_fixture(
        &FixtureCommand::Echo("hi".to_owned()),
        Duration::from_secs(5),
    );
    assert_eq!(fixture_plan.program(), "echo");
    assert_eq!(lossy_args(&fixture_plan), ["hi"]);
    assert_eq!(fixture_plan.privilege(), PrivilegeClass::ReadOnlyProbe);
}

// ---------------------------------------------------------------------------
// Process operations
// ---------------------------------------------------------------------------

#[test]
fn process_id_rejects_zero_and_negative_pid_t_overflow() {
    assert!(ProcessId::new(0).is_err());
    assert!(ProcessId::new(u32::MAX).is_err());
    assert!(ProcessId::new(i32::MAX as u32 + 1).is_err());
    assert_eq!(ProcessId::new(42).expect("valid pid").get(), 42);
}

#[test]
fn process_ops_render_exact_argv_and_decode_ps_tasklist_and_taskset() {
    let stub = StubRunner::with_responses(vec![
        Ok(ok_output("  2048 \n")),
        Ok(exit_output(1, "", "")),
        Ok(ok_output("not-a-number\n")),
        Ok(ok_output("/Applications/My App/bin/tool\n")),
        Ok(ok_output(
            "\"soldr-daemon.exe\",\"1234\",\"Console\",\"1\",\"12,000 K\"\r\n\
             \"System Idle Process\",\"0\",\"Services\",\"0\",\"8 K\"\r\n",
        )),
        Ok(ok_output("  42 /usr/local/bin/my tool\n  99 soldr\n")),
        Ok(ok_output("pid 42's current affinity list: 0,2\n")),
    ]);
    let client = ProcessOpsClient::with_runner(Arc::clone(&stub));
    let pid = ProcessId::new(42).expect("pid");
    let cpus = CpuAffinityList::new(vec![2, 0, 2]).expect("cpus");

    block_on_single_thread(async {
        assert_eq!(
            client.ps_rss_bytes(pid).await.expect("rss"),
            Some(2048 * 1024)
        );
        assert_eq!(client.ps_rss_bytes(pid).await.expect("exited pid"), None);
        assert!(matches!(
            client.ps_rss_bytes(pid).await.expect_err("malformed rss"),
            CommandError::MalformedOutput { .. }
        ));
        assert_eq!(
            client.ps_image_path(pid).await.expect("image"),
            Some(PathBuf::from("/Applications/My App/bin/tool"))
        );

        let win_tasks = client.windows_tasklist().await.expect("tasklist");
        assert_eq!(win_tasks.len(), 1);
        assert_eq!(win_tasks[0].pid.get(), 1234);
        assert_eq!(win_tasks[0].name, "soldr-daemon.exe");

        let unix_tasks = client.unix_process_table().await.expect("ps table");
        assert_eq!(unix_tasks.len(), 2);
        assert_eq!(unix_tasks[0].pid.get(), 42);
        assert_eq!(unix_tasks[0].name, "/usr/local/bin/my tool");

        client
            .apply_cpu_affinity(pid, &cpus)
            .await
            .expect("taskset");
    });

    assert!(CpuAffinityList::new(Vec::new()).is_err());

    let plans = stub.take_recorded();
    assert_eq!(plans[0].program(), "/bin/ps");
    assert_eq!(lossy_args(&plans[0]), ["-o", "rss=", "-p", "42"]);
    assert_eq!(plans[3].program(), "/bin/ps");
    assert_eq!(lossy_args(&plans[3]), ["-p", "42", "-o", "comm="]);
    assert_eq!(plans[4].program(), "tasklist");
    assert_eq!(lossy_args(&plans[4]), ["/FO", "CSV", "/NH"]);
    assert_eq!(plans[5].program(), "ps");
    assert_eq!(lossy_args(&plans[5]), ["-eo", "pid=,comm="]);
    assert_eq!(plans[6].program(), "taskset");
    assert_eq!(lossy_args(&plans[6]), ["-pc", "0,2", "42"]);
    assert_eq!(plans[6].privilege(), PrivilegeClass::LocalMutation);
}

// ---------------------------------------------------------------------------
// Host operations: read-only probes vs mutating/privileged actions
// ---------------------------------------------------------------------------

#[test]
fn host_os_and_registry_probes_handle_platform_exit_semantics() {
    let stub = StubRunner::with_responses(vec![
        // musl ldd prints to stderr and exits 1
        Ok(exit_output(1, "", "musl libc (x86_64)\nVersion 1.2.5\n")),
        Ok(ok_output("ldd (Ubuntu GLIBC 2.39-0ubuntu8) 2.39\n")),
        Ok(ok_output("12\n")),
        Ok(ok_output(
            "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\r\n    CurrentBuildNumber    REG_SZ    22621\r\n",
        )),
        Ok(ok_output(r#"{"Major":10,"Minor":0,"Build":19045}"#)),
        Ok(exit_output(1, "", "ERROR: Access is denied.")),
    ]);
    let client = HostOpsClient::with_runner(Arc::clone(&stub));

    block_on_single_thread(async {
        assert_eq!(
            client.probe_ldd_flavor().await.expect("musl"),
            LddFlavor::Musl
        );
        assert_eq!(
            client.probe_ldd_flavor().await.expect("glibc"),
            LddFlavor::Gnu
        );
        assert_eq!(
            client.probe_macos_physical_cores().await.expect("cores"),
            12
        );
        assert_eq!(
            client
                .probe_windows_registry_os_version()
                .await
                .expect("reg"),
            WindowsOsVersion {
                major: 10,
                minor: 0,
                build: 22621
            }
        );
        assert_eq!(
            client
                .probe_windows_powershell_os_version()
                .await
                .expect("ps ver"),
            WindowsOsVersion {
                major: 10,
                minor: 0,
                build: 19045
            }
        );
        assert!(!client.probe_windows_is_elevated().await.expect("elevated"));
    });

    let plans = stub.take_recorded();
    for plan in &plans {
        assert_eq!(plan.privilege(), PrivilegeClass::ReadOnlyProbe);
    }
    assert_eq!(plans[0].program(), "ldd");
    assert_eq!(lossy_args(&plans[0]), ["--version"]);
    assert_eq!(plans[2].program(), "/usr/sbin/sysctl");
    assert_eq!(lossy_args(&plans[2]), ["-n", "hw.physicalcpu"]);
    assert_eq!(plans[3].program(), "reg");
    assert_eq!(
        lossy_args(&plans[3]),
        [
            "query",
            r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
            "/v",
            "CurrentBuildNumber",
        ]
    );
    assert_eq!(plans[5].program(), "reg");
    assert_eq!(lossy_args(&plans[5]), ["query", r"HKLM\SECURITY"]);
    assert_eq!(
        client.plan_macos_sysctl(SysctlKey::HwPhysicalCpu).program(),
        "/usr/sbin/sysctl"
    );
    assert_eq!(
        client
            .plan_windows_registry(WindowsRegistryProbe::SecurityHiveElevation)
            .privilege(),
        PrivilegeClass::ReadOnlyProbe
    );
}

#[test]
fn host_storage_and_dev_drive_probes_preserve_spaces() {
    let stub = StubRunner::with_responses(vec![
        Ok(exit_output(1, "Error: C: is not a Dev Drive.", "")),
        Ok(ok_output("C: is a Dev Drive and is trusted.\n")),
        Ok(ok_output(
            "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
             /dev/my disk 1000 400 600 40% /mnt/my dir\n",
        )),
        Ok(ok_output("128\t/tmp/dir with spaces\n")),
    ]);
    let client = HostOpsClient::with_runner(Arc::clone(&stub));

    block_on_single_thread(async {
        assert_eq!(
            client
                .probe_windows_dev_drive(Path::new("C:"))
                .await
                .expect("not dev drive"),
            DevDriveState::NotDevDrive
        );
        assert_eq!(
            client
                .probe_windows_dev_drive(Path::new("D:"))
                .await
                .expect("trusted"),
            DevDriveState::Trusted
        );
        let df = client
            .probe_disk_free(Path::new("/mnt/my dir"))
            .await
            .expect("df");
        assert_eq!(df.total_bytes, 1000 * 1024);
        assert_eq!(df.used_bytes, 400 * 1024);
        assert_eq!(df.available_bytes, 600 * 1024);

        let du = client
            .probe_directory_usage_bytes(Path::new("/tmp/dir with spaces"))
            .await
            .expect("du");
        assert_eq!(du, 128 * 1024);
    });

    let plans = stub.take_recorded();
    for plan in &plans {
        assert_eq!(plan.privilege(), PrivilegeClass::ReadOnlyProbe);
    }
    assert_eq!(plans[0].program(), "fsutil");
    assert_eq!(lossy_args(&plans[0]), ["devdrv", "query", "C:"]);
    assert_eq!(plans[2].program(), "df");
    assert_eq!(lossy_args(&plans[2]), ["-Pk", "--", "/mnt/my dir"]);
    assert_eq!(plans[3].program(), "du");
    assert_eq!(lossy_args(&plans[3]), ["-sk", "--", "/tmp/dir with spaces"]);
    assert_eq!(
        lossy_args(&client.plan_disk_free(Path::new("-leading-dash-mnt"))),
        ["-Pk", "--", "-leading-dash-mnt"]
    );
    assert_eq!(
        lossy_args(&client.plan_directory_usage(Path::new("-leading-dash-dir"))),
        ["-sk", "--", "-leading-dash-dir"]
    );
}

#[test]
fn privileged_uac_relaunch_desktop_open_and_secret_lookup_enforce_boundaries() {
    let stub = StubRunner::with_responses(vec![
        Ok(exit_output(7, "", "")),
        Ok(ok_output("")),
        Ok(ok_output("top-secret-password\n")),
        Ok(exit_output(1, "", "")),
    ]);
    let client = HostOpsClient::with_runner(Arc::clone(&stub));

    // EnvVarName rejects shell/PowerShell injection before any command is rendered.
    assert!(EnvVarName::parse("FOO; whoami").is_err());
    assert!(EnvVarName::parse("123BAD").is_err());

    let uac_spec = WindowsUacRelaunchSpec::new(
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        Path::new(r"C:\Program Files\Soldr's Dir\soldr.exe"),
        vec!["optimize".to_owned(), "path with spaces".to_owned()],
        Path::new(r"C:\Temp\out's.json"),
        EnvVarName::parse("SOLDR_HELPER_OUT").expect("valid env"),
        Duration::from_secs(300),
    )
    .expect("valid uac spec");
    let open_spec = DesktopOpenSpec::new(
        DesktopOpenLauncher::WindowsRundll32Url,
        "https://example.test/my docs",
        Duration::from_secs(10),
    )
    .expect("open");
    let secret_query =
        SecretLookupQuery::new(vec![("service".to_owned(), "soldr".to_owned())]).expect("query");

    block_on_single_thread(async {
        let code = client
            .relaunch_windows_elevated(&uac_spec)
            .await
            .expect("uac");
        assert_eq!(code, 7);

        client
            .open_desktop_target(&open_spec)
            .await
            .expect("desktop open");

        let secret = client
            .lookup_linux_secret(&secret_query)
            .await
            .expect("secret")
            .expect("present");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(secret.expose(), "top-secret-password");

        assert_eq!(
            client
                .lookup_linux_secret(&secret_query)
                .await
                .expect("absent secret"),
            None
        );
    });

    assert!(SecretLookupQuery::new(vec![]).is_err());
    assert!(SecretLookupQuery::new(vec![("-x".to_owned(), "v".to_owned())]).is_err());
    assert!(DesktopOpenSpec::new(
        DesktopOpenLauncher::LinuxXdgOpen,
        "   ",
        Duration::from_secs(5)
    )
    .is_err());

    let plans = stub.take_recorded();
    assert_eq!(plans[0].privilege(), PrivilegeClass::PrivilegedElevation);
    assert_eq!(plans[0].stream_policy(), StreamPolicy::Inherit);
    let uac_args = lossy_args(&plans[0]);
    assert_eq!(&uac_args[..2], ["-NoProfile", "-Command"]);
    assert!(uac_args[2].contains("$env:SOLDR_HELPER_OUT='C:\\Temp\\out''s.json'"));
    assert!(uac_args[2].contains("-FilePath 'C:\\Program Files\\Soldr''s Dir\\soldr.exe'"));
    assert!(uac_args[2].contains("-ArgumentList @('optimize','path with spaces')"));
    assert!(uac_args[2].contains("-Verb RunAs -Wait -PassThru"));

    assert_eq!(plans[1].privilege(), PrivilegeClass::LocalMutation);
    assert_eq!(plans[1].program(), "rundll32.exe");
    assert_eq!(
        lossy_args(&plans[1]),
        [
            "url.dll,FileProtocolHandler",
            "https://example.test/my docs"
        ]
    );

    assert_eq!(plans[2].privilege(), PrivilegeClass::ReadOnlyProbe);
    assert_eq!(plans[2].program(), "secret-tool");
    assert_eq!(lossy_args(&plans[2]), ["lookup", "--", "service", "soldr"]);
}

#[test]
fn uac_relaunch_and_desktop_open_reject_unsafe_inputs() {
    let client = HostOpsClient::new();
    for bad in ["", "   ", "C:\\a\nb.exe", "C:\\a\rb.exe", "C:\\a\0b.exe"] {
        assert!(
            WindowsUacRelaunchSpec::new(
                r"C:\Windows\powershell.exe",
                Path::new(bad),
                vec![],
                Path::new(r"C:\Temp\out.json"),
                EnvVarName::parse("SOLDR_HELPER_OUT").expect("env"),
                Duration::from_secs(30),
            )
            .is_err(),
            "UAC executable {bad:?} must be rejected"
        );
        assert!(
            WindowsUacRelaunchSpec::new(
                r"C:\Windows\powershell.exe",
                Path::new(r"C:\soldr.exe"),
                vec![],
                Path::new(bad),
                EnvVarName::parse("SOLDR_HELPER_OUT").expect("env"),
                Duration::from_secs(30),
            )
            .is_err(),
            "UAC helper output path {bad:?} must be rejected"
        );
    }
    assert!(
        DesktopOpenSpec::new(DesktopOpenLauncher::MacOsOpen, "-a", Duration::from_secs(5)).is_err()
    );
    assert!(DesktopOpenSpec::new(
        DesktopOpenLauncher::LinuxXdgOpen,
        "--version",
        Duration::from_secs(5)
    )
    .is_err());

    let leading_dash_val_query =
        SecretLookupQuery::new(vec![("service".to_owned(), "-leading-val".to_owned())])
            .expect("query");
    assert_eq!(
        lossy_args(&client.plan_linux_secret_lookup(&leading_dash_val_query)),
        ["lookup", "--", "service", "-leading-val"]
    );
}

#[test]
fn env_policy_redacts_secrets_in_redacted_plan_and_debug() {
    let secret = EnvVarValue::secret(SecretValue::new("s3cr3t-value"));
    assert!(!format!("{secret:?}").contains("s3cr3t-value"));
    assert!(format!("{secret:?}").contains("[REDACTED]"));

    let plan = InvocationPlan::new(
        "echo",
        vec![OsString::from("ok")],
        Duration::from_secs(5),
        StreamPolicy::Capture,
        PrivilegeClass::ReadOnlyProbe,
        "redaction test",
    )
    .with_env_policy(EnvPolicy::Clean(vec![
        (
            EnvVarName::parse("PUBLIC_KEY").expect("key"),
            EnvVarValue::plain("visible"),
        ),
        (EnvVarName::parse("API_SECRET").expect("key"), secret),
    ]));

    let redacted = plan.redacted();
    assert_eq!(
        redacted.env_entries,
        vec![
            ("PUBLIC_KEY".to_owned(), "visible".to_owned()),
            ("API_SECRET".to_owned(), "[REDACTED]".to_owned()),
        ]
    );
}

// ---------------------------------------------------------------------------
// Live async execution, single-thread progress, absent tool, timeout cleanup,
// async cancellation & foreign process-group isolation
// ---------------------------------------------------------------------------

#[test]
fn live_single_thread_executor_makes_progress_and_classifies_absent_tool() {
    if crate::platform::host::facts::os() == HostOs::Windows {
        return;
    }
    let client = ShellClient::new();
    block_on_single_thread(async {
        let ticker = kernal_api::rt::tokio::spawn(async {
            let mut ticks = 0u32;
            for _ in 0..5 {
                kernal_api::rt::tokio::time::sleep(Duration::from_millis(10)).await;
                ticks += 1;
            }
            ticks
        });

        let cmd = ShellCommand::new(
            ShellDialect::PosixSh,
            "printf 'hello %s' \"$1\"",
            Duration::from_secs(5),
        )
        .expect("valid")
        .with_positional_args(vec![OsString::from("world with spaces")]);

        let out = client.run_passthrough(&cmd).await.expect("live sh");
        assert!(out.success());
        assert_eq!(
            out.stdout_utf8("sh").expect("utf8"),
            "hello world with spaces"
        );
        assert_eq!(ticker.await.expect("ticker"), 5);

        let absent = ShellCommand::new(ShellDialect::PosixSh, "true", Duration::from_secs(5))
            .expect("valid")
            .with_program_override(PathBuf::from("/nonexistent-soldr-tool-5520"));
        let err = client
            .run_passthrough(&absent)
            .await
            .expect_err("absent tool");
        assert!(
            matches!(err, CommandError::AbsentTool { .. }),
            "got {err:?}"
        );
    });
}

#[test]
fn live_timeout_cleans_up_child_tree_without_touching_foreign_process_group() {
    if crate::platform::host::facts::os() == HostOs::Windows {
        return;
    }

    // Spawn an unrelated foreign process in its own process group.
    let mut foreign_cmd = std::process::Command::new("sleep");
    foreign_cmd.arg("30");
    let mut foreign = crate::platform::wait::spawn_owned(&mut foreign_cmd).expect("foreign sleep");
    let foreign_pid = foreign.id();

    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let grandchild_pid_file = tmp.path().join("grandchild.pid");

    let client = ShellClient::new();
    let script = "sleep 30 & echo $! > \"$1\"; wait";
    let cmd = ShellCommand::new(ShellDialect::PosixSh, script, Duration::from_millis(350))
        .expect("valid")
        .with_positional_args(vec![grandchild_pid_file.as_os_str().to_owned()]);

    let started = Instant::now();
    let err = block_on_single_thread(async { client.run_passthrough(&cmd).await })
        .expect_err("must time out");
    assert!(matches!(err, CommandError::TimedOut { .. }), "got {err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout cleanup took {:?}",
        started.elapsed()
    );

    // Grandchild inside the timed-out child's process group must be gone.
    if let Ok(raw) = std::fs::read_to_string(&grandchild_pid_file) {
        if let Ok(gpid) = raw.trim().parse::<u32>() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while crate::platform::process::inspect::is_alive(gpid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(
                !crate::platform::process::inspect::is_alive(gpid),
                "timed-out grandchild {gpid} leaked"
            );
        }
    }

    // Unrelated foreign process group MUST remain completely untouched!
    assert!(
        crate::platform::process::inspect::is_alive(foreign_pid),
        "foreign process {foreign_pid} was unexpectedly killed"
    );

    // Clean up our foreign test process.
    let _ = crate::platform::process::terminate::terminate_tree(&mut foreign);
    let _ = crate::platform::wait::try_wait_for(&mut foreign, Duration::from_secs(5));
}

#[test]
fn live_dropped_async_future_cancels_child_tree_without_touching_foreign_group() {
    if crate::platform::host::facts::os() == HostOs::Windows {
        return;
    }

    let mut foreign_cmd = std::process::Command::new("sleep");
    foreign_cmd.arg("30");
    let mut foreign = crate::platform::wait::spawn_owned(&mut foreign_cmd).expect("foreign sleep");
    let foreign_pid = foreign.id();

    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let child_pid_file = tmp.path().join("child.pid");

    let client = ShellClient::new();
    let cmd = ShellCommand::new(
        ShellDialect::PosixSh,
        "echo $$ > \"$1\"; exec sleep 30",
        Duration::from_secs(30),
    )
    .expect("valid")
    .with_positional_args(vec![child_pid_file.as_os_str().to_owned()]);

    block_on_single_thread(async {
        let mut fut = Box::pin(client.run_passthrough(&cmd));
        let start = Instant::now();
        // Drive the future until the child has written its PID, then drop it!
        let _ = kernal_api::rt::tokio::time::timeout(Duration::from_millis(300), &mut fut).await;
        drop(fut);
        assert!(start.elapsed() < Duration::from_secs(5));
    });

    if let Ok(raw) = std::fs::read_to_string(&child_pid_file) {
        if let Ok(cpid) = raw.trim().parse::<u32>() {
            let deadline = Instant::now() + Duration::from_secs(3);
            while crate::platform::process::inspect::is_alive(cpid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(
                !crate::platform::process::inspect::is_alive(cpid),
                "cancelled child {cpid} survived dropped future"
            );
        }
    }

    assert!(
        crate::platform::process::inspect::is_alive(foreign_pid),
        "foreign process {foreign_pid} was unexpectedly killed by cancellation"
    );

    let _ = crate::platform::process::terminate::terminate_tree(&mut foreign);
    let _ = crate::platform::wait::try_wait_for(&mut foreign, Duration::from_secs(5));
}

#[test]
fn windows_defender_status_and_exclusions_decode_responses_and_errors() {
    let powershell = Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");

    let stub = StubRunner::with_responses(vec![
        Ok(ok_output(
            r#"{"AntivirusEnabled":true,"RealTimeProtectionEnabled":false}"#,
        )),
        Ok(ok_output("not-json")),
        Ok(ok_output(
            "  C:\\Users\\Alice\\.soldr\\cache \r\n\r\nC:\\work\\target\r\n",
        )),
    ]);
    let client = HostOpsClient::with_runner(Arc::clone(&stub));

    block_on_single_thread(async {
        let status = client
            .probe_defender_status(powershell, Duration::from_secs(5))
            .await
            .expect("defender status");
        assert_eq!(
            status,
            WindowsDefenderStatus {
                present: true,
                active: false,
            }
        );

        let bad_json = client
            .probe_defender_status(powershell, Duration::from_secs(5))
            .await
            .expect_err("malformed json must error");
        assert!(matches!(bad_json, CommandError::MalformedOutput { .. }));

        let exclusions = client
            .list_defender_exclusions(powershell)
            .await
            .expect("exclusions");
        assert_eq!(
            exclusions,
            vec![
                r"C:\Users\Alice\.soldr\cache".to_owned(),
                r"C:\work\target".to_owned(),
            ]
        );
    });

    let plans = stub.take_recorded();
    assert_eq!(plans[0].program(), powershell.as_os_str());
    assert_eq!(plans[0].privilege(), PrivilegeClass::ReadOnlyProbe);
    assert_eq!(plans[0].deadline(), Duration::from_secs(5));
    assert_eq!(
        lossy_args(&plans[0]),
        [
            "-NoProfile",
            "-Command",
            "Get-MpComputerStatus | Select-Object AntivirusEnabled, RealTimeProtectionEnabled | ConvertTo-Json -Compress",
        ]
    );
    assert_eq!(plans[2].privilege(), PrivilegeClass::ReadOnlyProbe);
    assert_eq!(
        lossy_args(&plans[2]),
        [
            "-NoProfile",
            "-Command",
            "(Get-MpPreference).ExclusionPath | ForEach-Object { $_ }",
        ]
    );
}

#[test]
fn windows_defender_safe_path_rejects_invalid_and_quotes_exclusions() {
    assert!(SafePath::parse("").is_err());
    assert!(SafePath::parse("   ").is_err());
    assert!(SafePath::parse("C:\\bad\0path").is_err());
    assert!(SafePath::parse("C:\\bad\nRemove-MpPreference").is_err());
    assert!(SafePath::parse("C:\\bad\rpath").is_err());

    let quoted_path =
        SafePath::parse(r"C:\Users\Alice's Cache\target dir").expect("valid safe path");
    let powershell = Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");

    let stub = StubRunner::with_responses(vec![
        Ok(ok_output("")),
        Ok(ok_output("")),
        Ok(exit_output(1, "", "Access is denied")),
    ]);
    let client = HostOpsClient::with_runner(Arc::clone(&stub));

    block_on_single_thread(async {
        client
            .add_defender_exclusion(powershell, &quoted_path)
            .await
            .expect("add exclusion");
        client
            .remove_defender_exclusion(powershell, &quoted_path)
            .await
            .expect("remove exclusion");

        let denied = client
            .add_defender_exclusion(powershell, &quoted_path)
            .await
            .expect_err("non-zero exit must fail");
        assert!(matches!(
            denied,
            CommandError::UnexpectedExit {
                exit_code: Some(1),
                ..
            }
        ));
    });

    let plans = stub.take_recorded();
    assert_eq!(plans[0].privilege(), PrivilegeClass::LocalMutation);
    assert_eq!(
        lossy_args(&plans[0]),
        [
            "-NoProfile",
            "-Command",
            "Add-MpPreference -ExclusionPath 'C:\\Users\\Alice''s Cache\\target dir'",
        ]
    );
    assert_eq!(plans[1].privilege(), PrivilegeClass::LocalMutation);
    assert_eq!(
        lossy_args(&plans[1]),
        [
            "-NoProfile",
            "-Command",
            "Remove-MpPreference -ExclusionPath 'C:\\Users\\Alice''s Cache\\target dir'",
        ]
    );
}

// ---------------------------------------------------------------------------
// Process tree RSS table, macOS vm_stat, and systemd probes (soldr#5722)
// ---------------------------------------------------------------------------

#[test]
fn process_ops_ps_tree_rss_table_golden_plan_and_decoder() {
    let stub = StubRunner::with_responses(vec![
        Ok(ok_output(
            "  0   0 100\n 10   1 2048\n 11  10 1024\nbad line\n",
        )),
        Ok(exit_output(1, "", "ps failed")),
    ]);
    let client = ProcessOpsClient::with_runner(Arc::clone(&stub));

    let plan = client.plan_ps_tree_rss_table();
    assert_eq!(plan.program(), "/bin/ps");
    assert_eq!(lossy_args(&plan), ["-A", "-o", "pid=,ppid=,rss="]);
    assert_eq!(plan.privilege(), PrivilegeClass::ReadOnlyProbe);
    assert_eq!(plan.stream_policy(), StreamPolicy::Capture);

    block_on_single_thread(async {
        let rows = client.ps_tree_rss_table().await.expect("ps tree table");
        assert_eq!(
            rows,
            vec![
                ProcessTreeEntry {
                    pid: 0,
                    ppid: 0,
                    rss_kib: 100,
                },
                ProcessTreeEntry {
                    pid: 10,
                    ppid: 1,
                    rss_kib: 2048,
                },
                ProcessTreeEntry {
                    pid: 11,
                    ppid: 10,
                    rss_kib: 1024,
                },
            ]
        );
        let err = client
            .ps_tree_rss_table()
            .await
            .expect_err("non-zero ps must error");
        assert!(matches!(
            err,
            CommandError::UnexpectedExit {
                exit_code: Some(1),
                ..
            }
        ));
    });
}

#[test]
fn host_ops_macos_vm_stat_golden_plan_and_decoder() {
    let sample = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                  Pages free:                               10.\n\
                  Pages active:                            999.\n\
                  Pages inactive:                           20.\n\
                  Pages speculative:                         3.\n\
                  Pages purgeable:                           1.\n";
    let stub = StubRunner::with_responses(vec![
        Ok(ok_output(sample)),
        Ok(ok_output("unparseable banner\n")),
    ]);
    let client = HostOpsClient::with_runner(Arc::clone(&stub));

    let plan = client.plan_macos_vm_stat();
    assert_eq!(plan.program(), "/usr/bin/vm_stat");
    assert!(plan.args().is_empty());
    assert_eq!(plan.privilege(), PrivilegeClass::ReadOnlyProbe);
    assert_eq!(plan.stream_policy(), StreamPolicy::Capture);

    block_on_single_thread(async {
        let bytes = client
            .probe_macos_vm_stat_available_bytes()
            .await
            .expect("vm_stat");
        assert_eq!(bytes, Some((10 + 20 + 3 + 1) * 16384));
        let malformed = client
            .probe_macos_vm_stat_available_bytes()
            .await
            .expect("unparseable vm_stat yields None");
        assert_eq!(malformed, None);
    });
}

#[test]
fn systemd_tool_validates_unit_names_and_renders_golden_is_active_plan() {
    assert!(SystemdUnitName::parse("").is_err());
    assert!(SystemdUnitName::parse("--help").is_err());
    assert!(SystemdUnitName::parse("-q").is_err());
    assert!(SystemdUnitName::parse("soldr agent.service").is_err());
    assert!(SystemdUnitName::parse("soldr\0agent").is_err());
    assert!(SystemdUnitName::parse("soldr\nagent").is_err());

    let unit = SystemdUnitName::parse("soldr-agent@main.service").expect("valid unit name");
    let stub = StubRunner::with_responses(vec![
        Ok(ok_output("active\n")),
        Ok(exit_output(3, "inactive\n", "")),
        Ok(exit_output(4, "unknown\n", "Unit missing")),
        Err(CommandError::TimedOut {
            context: "systemd unit is-active probe",
            deadline: Duration::from_millis(500),
        }),
    ]);
    let tool = SystemdTool::with_runner(Arc::clone(&stub));
    let deadline = Duration::from_millis(500);

    let plan = tool.plan_is_active(&unit, deadline);
    assert_eq!(plan.program(), "systemctl");
    assert_eq!(
        lossy_args(&plan),
        ["is-active", "--", "soldr-agent@main.service"]
    );
    assert_eq!(plan.deadline(), deadline);
    assert_eq!(plan.privilege(), PrivilegeClass::ReadOnlyProbe);
    assert_eq!(plan.stream_policy(), StreamPolicy::Capture);

    block_on_single_thread(async {
        let active = tool.is_active(&unit, deadline).await.expect("active");
        assert!(active.active);
        assert_eq!(active.state, SystemdUnitState::Active);
        assert_eq!(active.exit_code, Some(0));

        let inactive = tool.is_active(&unit, deadline).await.expect("inactive");
        assert!(!inactive.active);
        assert_eq!(inactive.state, SystemdUnitState::Inactive);
        assert_eq!(inactive.exit_code, Some(3));

        let unknown = tool.is_active(&unit, deadline).await.expect("unknown");
        assert!(!unknown.active);
        assert_eq!(unknown.state, SystemdUnitState::Other("unknown".to_owned()));
        assert_eq!(unknown.exit_code, Some(4));
        assert!(unknown.stderr.contains("Unit missing"));

        let timed_out = tool
            .is_active(&unit, deadline)
            .await
            .expect_err("timeout must surface");
        assert!(matches!(timed_out, CommandError::TimedOut { .. }));
    });

    assert_eq!(
        parse_systemd_unit_state("failed\n"),
        SystemdUnitState::Failed
    );
    assert_eq!(
        parse_systemd_unit_state("activating"),
        SystemdUnitState::Activating
    );
}

//! Typed host probes and explicitly separated mutating/privileged host actions
//! (soldr#5520, #5524).
//!
//! Read-only host probes (`ldd`, `sysctl`, `reg query`, PowerShell OS version,
//! `fsutil devdrv query`, `df`, `du`, `secret-tool lookup`) are modeled
//! separately from local mutations (`open`, `xdg-open`, `rundll32.exe`) and
//! privileged UAC elevation (`Start-Process -Verb RunAs`). Only the private
//! [`HostOpsManifest`] spells executable names and flags.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use super::host_parsers::{
    parse_defender_exclusions, parse_defender_status_json, parse_dev_drive_query,
    parse_df_pk_bytes, parse_du_sk_bytes, parse_ldd_flavor, parse_sysctl_positive_usize,
    parse_vm_stat_available_bytes, parse_windows_powershell_version_json,
    parse_windows_registry_os_version,
};
use super::shell::{powershell_arg_array_literal, powershell_single_quote};
use super::{
    execute_async, CommandError, CommandRunner, EnvVarName, InvocationPlan, PlatformManifest,
    PrivilegeClass, SecretValue, StreamPolicy, SystemRunner,
};
use crate::platform::wait;

/// Dynamic linker libc flavor decoded from `ldd --version`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LddFlavor {
    /// GNU libc `ldd`.
    Gnu,
    /// musl libc `ldd`.
    Musl,
    /// Unrecognized `ldd` banner.
    Unknown,
}

/// Typed macOS `sysctl` probe keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SysctlKey {
    /// `hw.physicalcpu` (physical CPU cores allowed to this process).
    HwPhysicalCpu,
}

impl SysctlKey {
    fn key_name(self) -> &'static str {
        match self {
            Self::HwPhysicalCpu => "hw.physicalcpu",
        }
    }
}

/// Typed Windows Registry read-only probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowsRegistryProbe {
    /// `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion /v CurrentBuildNumber`.
    CurrentBuildNumber,
    /// `HKLM\SECURITY` readability probe for administrator elevation.
    SecurityHiveElevation,
}

/// Dotted Windows version (`Major.Minor.Build`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowsOsVersion {
    /// Major version (e.g. `10`).
    pub major: u32,
    /// Minor version (e.g. `0`).
    pub minor: u32,
    /// OS build number (e.g. `22621`).
    pub build: u32,
}

impl WindowsOsVersion {
    /// Format as `major.minor.build`.
    #[must_use]
    pub fn to_dotted(self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.build)
    }
}

/// Decoded `fsutil devdrv query <volume>` status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DevDriveState {
    /// Volume is a trusted Windows Dev Drive.
    Trusted,
    /// Volume is a Dev Drive but not marked trusted.
    Untrusted,
    /// Volume is not a Dev Drive.
    NotDevDrive,
}

/// Decoded Windows Defender antivirus status from `Get-MpComputerStatus`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowsDefenderStatus {
    /// `AntivirusEnabled` reported by Windows Defender.
    pub present: bool,
    /// `RealTimeProtectionEnabled` reported by Windows Defender.
    pub active: bool,
}

/// Validated filesystem path argument safe for single-quoted PowerShell
/// rendering (non-empty, no NUL or CR/LF control characters).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SafePath(String);

impl SafePath {
    /// Validate a path string for sealed PowerShell single-quoted rendering.
    pub fn parse(raw: &str) -> Result<Self, CommandError> {
        if raw.trim().is_empty() || raw.contains(['\0', '\r', '\n']) {
            return Err(CommandError::InvalidInput {
                context: "PowerShell safe path",
                detail: "path must be non-empty and contain no NUL or newline characters"
                    .to_owned(),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Validate an OS [`Path`] as UTF-8 safe for PowerShell single-quoted
    /// rendering (rejecting non-UTF-8 lossy coercion, empty, NUL, CR, and LF).
    pub fn from_path(path: &Path) -> Result<Self, CommandError> {
        let Some(raw) = path.to_str() else {
            return Err(CommandError::InvalidInput {
                context: "PowerShell safe path",
                detail: "path must be valid UTF-8 for PowerShell quoting".to_owned(),
            });
        };
        Self::parse(raw)
    }

    /// Borrow the validated path text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Decoded filesystem capacity snapshot from `df -Pk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpaceBytes {
    /// Total filesystem capacity in bytes.
    pub total_bytes: u64,
    /// Used bytes on the filesystem.
    pub used_bytes: u64,
    /// Available bytes for non-privileged users.
    pub available_bytes: u64,
}

/// Explicit privileged Windows UAC relaunch specification.
///
/// Separate from all read-only probe types and tagged with
/// [`PrivilegeClass::PrivilegedElevation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsUacRelaunchSpec {
    /// Resolved PowerShell executable path.
    pub powershell: PathBuf,
    /// Validated executable path to relaunch with `-Verb RunAs`.
    pub executable: SafePath,
    /// Arguments forwarded to the elevated child.
    pub args: Vec<String>,
    /// Validated status output file path communicated via `helper_output_env`.
    pub helper_output_path: SafePath,
    /// Validated environment variable name for `helper_output_path`.
    pub helper_output_env: EnvVarName,
    /// Execution deadline (defaults to `wait::LONG_CHILD`).
    pub deadline: Duration,
}

impl WindowsUacRelaunchSpec {
    /// Validate and construct a [`WindowsUacRelaunchSpec`], rejecting empty,
    /// non-UTF-8, NUL, CR, or LF path/argument inputs before PowerShell quoting.
    pub fn new(
        powershell: impl Into<PathBuf>,
        executable: &Path,
        args: Vec<String>,
        helper_output_path: &Path,
        helper_output_env: EnvVarName,
        deadline: Duration,
    ) -> Result<Self, CommandError> {
        let powershell = powershell.into();
        SafePath::from_path(&powershell)?;
        let executable = SafePath::from_path(executable)?;
        let helper_output_path = SafePath::from_path(helper_output_path)?;
        if args.iter().any(|arg| arg.contains(['\0', '\r', '\n'])) {
            return Err(CommandError::InvalidInput {
                context: "Windows UAC relaunch",
                detail: "relaunch arguments must not contain NUL or newline characters".to_owned(),
            });
        }
        Ok(Self {
            powershell,
            executable,
            args,
            helper_output_path,
            helper_output_env,
            deadline,
        })
    }
}

/// Platform desktop URI/file opener binary selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DesktopOpenLauncher {
    /// macOS `open`.
    MacOsOpen,
    /// Linux `xdg-open`.
    LinuxXdgOpen,
    /// Windows `rundll32.exe url.dll,FileProtocolHandler`.
    WindowsRundll32Url,
}

/// Explicit local-mutation request to open a file or URI in the user's desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopOpenSpec {
    /// Platform launcher binary.
    pub launcher: DesktopOpenLauncher,
    /// Target path or URI (validated non-empty, no NUL).
    pub target: OsString,
    /// Execution deadline.
    pub deadline: Duration,
}

impl DesktopOpenSpec {
    /// Validate a desktop open request.
    pub fn new(
        launcher: DesktopOpenLauncher,
        target: impl Into<OsString>,
        deadline: Duration,
    ) -> Result<Self, CommandError> {
        let target = target.into();
        let bytes = target.as_encoded_bytes();
        let text = target.to_string_lossy();
        if bytes.is_empty()
            || text.trim().is_empty()
            || bytes.starts_with(b"-")
            || bytes.iter().any(|b| matches!(b, 0 | b'\r' | b'\n'))
        {
            return Err(CommandError::InvalidInput {
                context: "desktop open request",
                detail: "target must be non-empty, not start with `-`, and omit NUL/newlines"
                    .to_owned(),
            });
        }
        Ok(Self {
            launcher,
            target,
            deadline,
        })
    }
}

/// Validated `secret-tool lookup` attribute pair (`key`, `value`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretLookupQuery {
    attributes: Vec<(String, String)>,
}

impl SecretLookupQuery {
    /// Validate non-empty attribute pairs for `secret-tool lookup`.
    pub fn new(attributes: Vec<(String, String)>) -> Result<Self, CommandError> {
        if attributes.is_empty() {
            return Err(CommandError::InvalidInput {
                context: "secret-tool lookup",
                detail: "at least one attribute key/value pair is required".to_owned(),
            });
        }
        for (key, value) in &attributes {
            if key.is_empty()
                || key.starts_with('-')
                || key.contains('\0')
                || value.is_empty()
                || value.contains('\0')
            {
                return Err(CommandError::InvalidInput {
                    context: "secret-tool lookup",
                    detail: format!("invalid attribute key/value pair for key `{key}`"),
                });
            }
        }
        Ok(Self { attributes })
    }

    /// Borrow the validated attribute pairs.
    #[must_use]
    pub fn attributes(&self) -> &[(String, String)] {
        &self.attributes
    }
}

enum HostRequest<'a> {
    LddVersion,
    MacOsSysctl(SysctlKey),
    MacOsVmStat,
    WindowsRegistry(WindowsRegistryProbe),
    WindowsPowerShellOsVersion,
    WindowsDevDriveQuery(&'a Path),
    DiskFree(&'a Path),
    DirectoryUsage(&'a Path),
    LinuxSecretLookup(&'a SecretLookupQuery),
    WindowsUacRelaunch(&'a WindowsUacRelaunchSpec),
    DesktopOpen(&'a DesktopOpenSpec),
    WindowsDefenderStatus {
        powershell: &'a Path,
        deadline: Duration,
    },
    WindowsDefenderListExclusions {
        powershell: &'a Path,
    },
    WindowsDefenderAddExclusion {
        powershell: &'a Path,
        path: &'a SafePath,
    },
    WindowsDefenderRemoveExclusion {
        powershell: &'a Path,
        path: &'a SafePath,
    },
}

struct HostOpsManifest;

impl PlatformManifest for HostOpsManifest {
    type Request<'a> = HostRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> InvocationPlan {
        match request {
            HostRequest::LddVersion => read_only_probe(
                "ldd",
                vec![OsString::from("--version")],
                wait::PROBE,
                "Linux ldd libc probe",
            ),
            HostRequest::MacOsSysctl(key) => read_only_probe(
                "/usr/sbin/sysctl",
                vec![OsString::from("-n"), OsString::from(key.key_name())],
                wait::PROBE,
                "macOS sysctl host probe",
            ),
            HostRequest::MacOsVmStat => read_only_probe(
                "/usr/bin/vm_stat",
                Vec::new(),
                Duration::from_secs(5),
                "macOS vm_stat memory probe",
            ),
            HostRequest::WindowsRegistry(probe) => render_windows_registry(probe),
            HostRequest::WindowsPowerShellOsVersion => read_only_probe(
                "powershell",
                vec![
                    OsString::from("-NoProfile"),
                    OsString::from("-Command"),
                    OsString::from(
                        "[System.Environment]::OSVersion.Version | Select-Object -Property Major,Minor,Build | ConvertTo-Json -Compress",
                    ),
                ],
                wait::PROBE,
                "Windows PowerShell OS version probe",
            ),
            HostRequest::WindowsDevDriveQuery(volume) => read_only_probe(
                "fsutil",
                vec![
                    OsString::from("devdrv"),
                    OsString::from("query"),
                    volume.as_os_str().to_owned(),
                ],
                wait::PROBE,
                "Windows Dev Drive probe",
            ),
            HostRequest::DiskFree(path) => read_only_probe(
                "df",
                vec![
                    OsString::from("-Pk"),
                    OsString::from("--"),
                    path.as_os_str().to_owned(),
                ],
                wait::PROBE,
                "disk free space probe",
            ),
            HostRequest::DirectoryUsage(path) => read_only_probe(
                "du",
                vec![
                    OsString::from("-sk"),
                    OsString::from("--"),
                    path.as_os_str().to_owned(),
                ],
                wait::PROBE,
                "directory disk usage probe",
            ),
            HostRequest::LinuxSecretLookup(query) => render_linux_secret_lookup(query),
            HostRequest::WindowsUacRelaunch(spec) => render_windows_uac_relaunch(spec),
            HostRequest::DesktopOpen(spec) => render_desktop_open(spec),
            HostRequest::WindowsDefenderStatus {
                powershell,
                deadline,
            } => render_windows_defender_status(powershell, deadline),
            HostRequest::WindowsDefenderListExclusions { powershell } => {
                render_windows_defender_list_exclusions(powershell)
            }
            HostRequest::WindowsDefenderAddExclusion { powershell, path } => {
                render_windows_defender_exclusion_mutation(
                    powershell,
                    WindowsDefenderMutation::Add,
                    path,
                )
            }
            HostRequest::WindowsDefenderRemoveExclusion { powershell, path } => {
                render_windows_defender_exclusion_mutation(
                    powershell,
                    WindowsDefenderMutation::Remove,
                    path,
                )
            }
        }
    }
}

fn read_only_probe(
    program: &'static str,
    args: Vec<OsString>,
    deadline: Duration,
    context: &'static str,
) -> InvocationPlan {
    InvocationPlan::new(
        program,
        args,
        deadline,
        StreamPolicy::Capture,
        PrivilegeClass::ReadOnlyProbe,
        context,
    )
}

#[derive(Clone, Copy)]
enum WindowsDefenderMutation {
    Add,
    Remove,
}

fn render_linux_secret_lookup(query: &SecretLookupQuery) -> InvocationPlan {
    let mut args = vec![OsString::from("lookup"), OsString::from("--")];
    for (key, value) in query.attributes() {
        args.push(OsString::from(key));
        args.push(OsString::from(value));
    }
    InvocationPlan::new(
        "secret-tool",
        args,
        wait::PROBE,
        StreamPolicy::Capture,
        PrivilegeClass::ReadOnlyProbe,
        "Linux secret-tool lookup",
    )
}

fn render_windows_defender_status(powershell: &Path, deadline: Duration) -> InvocationPlan {
    InvocationPlan::new(
        powershell.as_os_str().to_owned(),
        vec![
            OsString::from("-NoProfile"),
            OsString::from("-Command"),
            OsString::from(
                "Get-MpComputerStatus | Select-Object AntivirusEnabled, RealTimeProtectionEnabled | ConvertTo-Json -Compress",
            ),
        ],
        deadline,
        StreamPolicy::Capture,
        PrivilegeClass::ReadOnlyProbe,
        "Windows Defender status probe",
    )
}

fn render_windows_defender_list_exclusions(powershell: &Path) -> InvocationPlan {
    InvocationPlan::new(
        powershell.as_os_str().to_owned(),
        vec![
            OsString::from("-NoProfile"),
            OsString::from("-Command"),
            OsString::from("(Get-MpPreference).ExclusionPath | ForEach-Object { $_ }"),
        ],
        wait::PROBE,
        StreamPolicy::Capture,
        PrivilegeClass::ReadOnlyProbe,
        "Windows Defender exclusion list probe",
    )
}

fn render_windows_defender_exclusion_mutation(
    powershell: &Path,
    mutation: WindowsDefenderMutation,
    path: &SafePath,
) -> InvocationPlan {
    let (cmdlet, context) = match mutation {
        WindowsDefenderMutation::Add => ("Add-MpPreference", "Windows Defender add exclusion"),
        WindowsDefenderMutation::Remove => {
            ("Remove-MpPreference", "Windows Defender remove exclusion")
        }
    };
    InvocationPlan::new(
        powershell.as_os_str().to_owned(),
        vec![
            OsString::from("-NoProfile"),
            OsString::from("-Command"),
            OsString::from(format!(
                "{cmdlet} -ExclusionPath {}",
                powershell_single_quote(path.as_str())
            )),
        ],
        wait::PROBE,
        StreamPolicy::Capture,
        PrivilegeClass::LocalMutation,
        context,
    )
}

fn render_windows_registry(probe: WindowsRegistryProbe) -> InvocationPlan {
    match probe {
        WindowsRegistryProbe::CurrentBuildNumber => InvocationPlan::new(
            "reg",
            vec![
                OsString::from("query"),
                OsString::from(r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
                OsString::from("/v"),
                OsString::from("CurrentBuildNumber"),
            ],
            wait::PROBE,
            StreamPolicy::Capture,
            PrivilegeClass::ReadOnlyProbe,
            "Windows registry CurrentBuildNumber probe",
        ),
        WindowsRegistryProbe::SecurityHiveElevation => InvocationPlan::new(
            "reg",
            vec![OsString::from("query"), OsString::from(r"HKLM\SECURITY")],
            wait::PROBE,
            StreamPolicy::Capture,
            PrivilegeClass::ReadOnlyProbe,
            "Windows registry elevation probe",
        ),
    }
}

fn render_windows_uac_relaunch(spec: &WindowsUacRelaunchSpec) -> InvocationPlan {
    let arg_list = powershell_arg_array_literal(&spec.args);
    let exe_quoted = powershell_single_quote(spec.executable.as_str());
    let output_env_quoted = powershell_single_quote(spec.helper_output_path.as_str());
    let script = format!(
        "$env:{env_name}={out_lit}; $p = Start-Process -FilePath {exe} -ArgumentList {args} -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
        env_name = spec.helper_output_env.as_str(),
        out_lit = output_env_quoted,
        exe = exe_quoted,
        args = arg_list,
    );
    InvocationPlan::new(
        spec.powershell.as_os_str().to_owned(),
        vec![
            OsString::from("-NoProfile"),
            OsString::from("-Command"),
            OsString::from(script),
        ],
        spec.deadline,
        StreamPolicy::Inherit,
        PrivilegeClass::PrivilegedElevation,
        "Windows UAC elevated relaunch",
    )
}

fn render_desktop_open(spec: &DesktopOpenSpec) -> InvocationPlan {
    match spec.launcher {
        DesktopOpenLauncher::MacOsOpen => InvocationPlan::new(
            "open",
            vec![spec.target.clone()],
            spec.deadline,
            StreamPolicy::Capture,
            PrivilegeClass::LocalMutation,
            "macOS desktop open",
        ),
        DesktopOpenLauncher::LinuxXdgOpen => InvocationPlan::new(
            "xdg-open",
            vec![spec.target.clone()],
            spec.deadline,
            StreamPolicy::Capture,
            PrivilegeClass::LocalMutation,
            "Linux xdg-open",
        ),
        DesktopOpenLauncher::WindowsRundll32Url => InvocationPlan::new(
            "rundll32.exe",
            vec![
                OsString::from("url.dll,FileProtocolHandler"),
                spec.target.clone(),
            ],
            spec.deadline,
            StreamPolicy::Capture,
            PrivilegeClass::LocalMutation,
            "Windows rundll32 URL open",
        ),
    }
}

/// Async client for typed host probes and explicit mutating/privileged actions.
#[derive(Debug, Clone)]
pub struct HostOpsClient<R: CommandRunner = SystemRunner> {
    runner: Arc<R>,
}

impl Default for HostOpsClient<SystemRunner> {
    fn default() -> Self {
        Self::new()
    }
}

impl HostOpsClient<SystemRunner> {
    /// Construct a host operations client backed by [`SystemRunner`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_runner(Arc::new(SystemRunner::new()))
    }
}

impl<R: CommandRunner + 'static> HostOpsClient<R> {
    /// Construct a host operations client backed by an injected [`CommandRunner`].
    #[must_use]
    pub fn with_runner(runner: Arc<R>) -> Self {
        Self { runner }
    }

    /// Render the pure invocation plan for `ldd --version`.
    #[must_use]
    pub fn plan_ldd_version(&self) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::LddVersion)
    }

    /// Render the pure invocation plan for macOS `sysctl -n <key>`.
    #[must_use]
    pub fn plan_macos_sysctl(&self, key: SysctlKey) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::MacOsSysctl(key))
    }

    /// Render the pure invocation plan for macOS `/usr/bin/vm_stat`.
    #[must_use]
    pub fn plan_macos_vm_stat(&self) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::MacOsVmStat)
    }

    /// Render the pure invocation plan for a Windows Registry probe.
    #[must_use]
    pub fn plan_windows_registry(&self, probe: WindowsRegistryProbe) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::WindowsRegistry(probe))
    }

    /// Render the pure invocation plan for PowerShell OS version discovery.
    #[must_use]
    pub fn plan_windows_powershell_os_version(&self) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::WindowsPowerShellOsVersion)
    }

    /// Render the pure invocation plan for `fsutil devdrv query`.
    #[must_use]
    pub fn plan_windows_dev_drive(&self, volume: &Path) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::WindowsDevDriveQuery(volume))
    }

    /// Render the pure invocation plan for `df -Pk`.
    #[must_use]
    pub fn plan_disk_free(&self, path: &Path) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::DiskFree(path))
    }

    /// Render the pure invocation plan for `du -sk`.
    #[must_use]
    pub fn plan_directory_usage(&self, path: &Path) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::DirectoryUsage(path))
    }

    /// Render the pure invocation plan for `secret-tool lookup`.
    #[must_use]
    pub fn plan_linux_secret_lookup(&self, query: &SecretLookupQuery) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::LinuxSecretLookup(query))
    }

    /// Render the pure invocation plan for an explicit Windows UAC relaunch.
    #[must_use]
    pub fn plan_windows_uac_relaunch(&self, spec: &WindowsUacRelaunchSpec) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::WindowsUacRelaunch(spec))
    }

    /// Render the pure invocation plan for opening a desktop file or URI.
    #[must_use]
    pub fn plan_desktop_open(&self, spec: &DesktopOpenSpec) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::DesktopOpen(spec))
    }

    /// Render the pure invocation plan for `Get-MpComputerStatus`.
    #[must_use]
    pub fn plan_defender_status(&self, powershell: &Path, deadline: Duration) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::WindowsDefenderStatus {
            powershell,
            deadline,
        })
    }

    /// Render the pure invocation plan for listing Windows Defender exclusion paths.
    #[must_use]
    pub fn plan_list_defender_exclusions(&self, powershell: &Path) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::WindowsDefenderListExclusions { powershell })
    }

    /// Render the pure invocation plan for `Add-MpPreference -ExclusionPath`.
    #[must_use]
    pub fn plan_add_defender_exclusion(
        &self,
        powershell: &Path,
        path: &SafePath,
    ) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::WindowsDefenderAddExclusion { powershell, path })
    }

    /// Render the pure invocation plan for `Remove-MpPreference -ExclusionPath`.
    #[must_use]
    pub fn plan_remove_defender_exclusion(
        &self,
        powershell: &Path,
        path: &SafePath,
    ) -> InvocationPlan {
        HostOpsManifest.render(HostRequest::WindowsDefenderRemoveExclusion { powershell, path })
    }

    /// Probe `ldd --version` to classify glibc vs musl (`ReadOnlyProbe`).
    ///
    /// Note: musl's `ldd --version` prints to stderr and exits non-zero, so
    /// both stdout and stderr are inspected regardless of exit status.
    pub async fn probe_ldd_flavor(&self) -> Result<LddFlavor, CommandError> {
        let plan = self.plan_ldd_version();
        let out = execute_async(Arc::clone(&self.runner), plan).await?;
        Ok(parse_ldd_flavor(&out.stdout, &out.stderr))
    }

    /// Probe physical CPU cores via macOS `/usr/sbin/sysctl -n hw.physicalcpu`.
    pub async fn probe_macos_physical_cores(&self) -> Result<usize, CommandError> {
        let plan = self.plan_macos_sysctl(SysctlKey::HwPhysicalCpu);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        parse_sysctl_positive_usize(out.stdout_utf8(plan.context())?)
    }

    /// Probe reclaimable memory bytes via macOS `/usr/bin/vm_stat`.
    pub async fn probe_macos_vm_stat_available_bytes(&self) -> Result<Option<u64>, CommandError> {
        let plan = self.plan_macos_vm_stat();
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        Ok(parse_vm_stat_available_bytes(&String::from_utf8_lossy(
            &out.stdout,
        )))
    }

    /// Probe Windows OS version via `reg query ... CurrentBuildNumber`.
    pub async fn probe_windows_registry_os_version(
        &self,
    ) -> Result<WindowsOsVersion, CommandError> {
        let plan = self.plan_windows_registry(WindowsRegistryProbe::CurrentBuildNumber);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        parse_windows_registry_os_version(&String::from_utf8_lossy(&out.stdout))
    }

    /// Probe Windows OS version via PowerShell JSON output.
    pub async fn probe_windows_powershell_os_version(
        &self,
    ) -> Result<WindowsOsVersion, CommandError> {
        let plan = self.plan_windows_powershell_os_version();
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        parse_windows_powershell_version_json(&String::from_utf8_lossy(&out.stdout))
    }

    /// Probe whether the process holds Windows Administrator elevation via
    /// `reg query HKLM\SECURITY` (`ReadOnlyProbe`).
    pub async fn probe_windows_is_elevated(&self) -> Result<bool, CommandError> {
        let plan = self.plan_windows_registry(WindowsRegistryProbe::SecurityHiveElevation);
        let out = execute_async(Arc::clone(&self.runner), plan).await?;
        Ok(out.success())
    }

    /// Probe Windows Dev Drive status via `fsutil devdrv query <volume>`.
    pub async fn probe_windows_dev_drive(
        &self,
        volume: &Path,
    ) -> Result<DevDriveState, CommandError> {
        let plan = self.plan_windows_dev_drive(volume);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if combined.to_ascii_lowercase().contains("not a dev drive") {
                return Ok(DevDriveState::NotDevDrive);
            }
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        Ok(parse_dev_drive_query(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Probe filesystem capacity via `df -Pk <path>`.
    pub async fn probe_disk_free(&self, path: &Path) -> Result<DiskSpaceBytes, CommandError> {
        let plan = self.plan_disk_free(path);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        parse_df_pk_bytes(out.stdout_utf8(plan.context())?)
    }

    /// Probe directory disk usage in bytes via `du -sk <path>`.
    pub async fn probe_directory_usage_bytes(&self, path: &Path) -> Result<u64, CommandError> {
        let plan = self.plan_directory_usage(path);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        parse_du_sk_bytes(out.stdout_utf8(plan.context())?)
    }

    /// Look up a secret via Linux `secret-tool lookup`.
    /// Returns `Ok(None)` when no matching entry exists (exit 1 with empty stdout).
    pub async fn lookup_linux_secret(
        &self,
        query: &SecretLookupQuery,
    ) -> Result<Option<SecretValue>, CommandError> {
        let plan = self.plan_linux_secret_lookup(query);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if out.exit_code == Some(1) && out.stdout.is_empty() {
            return Ok(None);
        }
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        let secret = out
            .stdout_utf8(plan.context())?
            .trim_end_matches(['\r', '\n']);
        if secret.is_empty() {
            return Ok(None);
        }
        Ok(Some(SecretValue::new(secret)))
    }

    /// Execute an explicit privileged Windows UAC relaunch (`PrivilegedElevation`).
    pub async fn relaunch_windows_elevated(
        &self,
        spec: &WindowsUacRelaunchSpec,
    ) -> Result<i32, CommandError> {
        let plan = self.plan_windows_uac_relaunch(spec);
        let out = execute_async(Arc::clone(&self.runner), plan).await?;
        Ok(out.exit_code.unwrap_or(1))
    }

    /// Open a target path or URI in the user's desktop (`LocalMutation`).
    pub async fn open_desktop_target(&self, spec: &DesktopOpenSpec) -> Result<(), CommandError> {
        let plan = self.plan_desktop_open(spec);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        Ok(())
    }

    /// Probe Windows Defender antivirus presence and real-time protection
    /// via `Get-MpComputerStatus` (`ReadOnlyProbe`).
    pub async fn probe_defender_status(
        &self,
        powershell: &Path,
        deadline: Duration,
    ) -> Result<WindowsDefenderStatus, CommandError> {
        let plan = self.plan_defender_status(powershell, deadline);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        parse_defender_status_json(&String::from_utf8_lossy(&out.stdout))
    }

    /// Query the current Windows Defender exclusion list via
    /// `(Get-MpPreference).ExclusionPath` (`ReadOnlyProbe`).
    pub async fn list_defender_exclusions(
        &self,
        powershell: &Path,
    ) -> Result<Vec<String>, CommandError> {
        let plan = self.plan_list_defender_exclusions(powershell);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        Ok(parse_defender_exclusions(&String::from_utf8_lossy(
            &out.stdout,
        )))
    }

    /// Add one validated path to Windows Defender's exclusion list via
    /// `Add-MpPreference -ExclusionPath` (`LocalMutation`).
    pub async fn add_defender_exclusion(
        &self,
        powershell: &Path,
        path: &SafePath,
    ) -> Result<(), CommandError> {
        let plan = self.plan_add_defender_exclusion(powershell, path);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        Ok(())
    }

    /// Remove one validated path from Windows Defender's exclusion list via
    /// `Remove-MpPreference -ExclusionPath` (`LocalMutation`).
    pub async fn remove_defender_exclusion(
        &self,
        powershell: &Path,
        path: &SafePath,
    ) -> Result<(), CommandError> {
        let plan = self.plan_remove_defender_exclusion(powershell, path);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        Ok(())
    }
}

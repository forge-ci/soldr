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
    /// Current executable to relaunch with `-Verb RunAs`.
    pub executable: PathBuf,
    /// Arguments forwarded to the elevated child.
    pub args: Vec<String>,
    /// Status output file path communicated via `helper_output_env`.
    pub helper_output_path: PathBuf,
    /// Validated environment variable name for `helper_output_path`.
    pub helper_output_env: EnvVarName,
    /// Execution deadline (defaults to `wait::LONG_CHILD`).
    pub deadline: Duration,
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
        let text = target.to_string_lossy();
        if text.trim().is_empty() || text.contains('\0') {
            return Err(CommandError::InvalidInput {
                context: "desktop open request",
                detail: "target must be non-empty and contain no NUL bytes".to_owned(),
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
    WindowsRegistry(WindowsRegistryProbe),
    WindowsPowerShellOsVersion,
    WindowsDevDriveQuery(&'a Path),
    DiskFree(&'a Path),
    DirectoryUsage(&'a Path),
    LinuxSecretLookup(&'a SecretLookupQuery),
    WindowsUacRelaunch(&'a WindowsUacRelaunchSpec),
    DesktopOpen(&'a DesktopOpenSpec),
}

struct HostOpsManifest;

impl PlatformManifest for HostOpsManifest {
    type Request<'a> = HostRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> InvocationPlan {
        match request {
            HostRequest::LddVersion => InvocationPlan::new(
                "ldd",
                vec![OsString::from("--version")],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "Linux ldd libc probe",
            ),
            HostRequest::MacOsSysctl(key) => InvocationPlan::new(
                "/usr/sbin/sysctl",
                vec![OsString::from("-n"), OsString::from(key.key_name())],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "macOS sysctl host probe",
            ),
            HostRequest::WindowsRegistry(probe) => render_windows_registry(probe),
            HostRequest::WindowsPowerShellOsVersion => InvocationPlan::new(
                "powershell",
                vec![
                    OsString::from("-NoProfile"),
                    OsString::from("-Command"),
                    OsString::from(
                        "[System.Environment]::OSVersion.Version | Select-Object -Property Major,Minor,Build | ConvertTo-Json -Compress",
                    ),
                ],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "Windows PowerShell OS version probe",
            ),
            HostRequest::WindowsDevDriveQuery(volume) => InvocationPlan::new(
                "fsutil",
                vec![
                    OsString::from("devdrv"),
                    OsString::from("query"),
                    volume.as_os_str().to_owned(),
                ],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "Windows Dev Drive probe",
            ),
            HostRequest::DiskFree(path) => InvocationPlan::new(
                "df",
                vec![OsString::from("-Pk"), path.as_os_str().to_owned()],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "disk free space probe",
            ),
            HostRequest::DirectoryUsage(path) => InvocationPlan::new(
                "du",
                vec![OsString::from("-sk"), path.as_os_str().to_owned()],
                wait::PROBE,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "directory disk usage probe",
            ),
            HostRequest::LinuxSecretLookup(query) => {
                let mut args = vec![OsString::from("lookup")];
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
            HostRequest::WindowsUacRelaunch(spec) => render_windows_uac_relaunch(spec),
            HostRequest::DesktopOpen(spec) => render_desktop_open(spec),
        }
    }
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
    let exe_quoted = powershell_single_quote(&spec.executable.display().to_string());
    let output_env_quoted = powershell_single_quote(&spec.helper_output_path.display().to_string());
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
}

/// Classify `ldd --version` stdout/stderr as musl, GNU libc, or unknown.
#[must_use]
pub fn parse_ldd_flavor(stdout: &[u8], stderr: &[u8]) -> LddFlavor {
    let mentions = |bytes: &[u8], needle: &str| {
        std::str::from_utf8(bytes)
            .ok()
            .is_some_and(|s| s.to_ascii_lowercase().contains(needle))
    };
    if mentions(stdout, "musl") || mentions(stderr, "musl") {
        LddFlavor::Musl
    } else if mentions(stdout, "glibc")
        || mentions(stdout, "gnu libc")
        || mentions(stderr, "glibc")
        || mentions(stderr, "gnu libc")
    {
        LddFlavor::Gnu
    } else {
        LddFlavor::Unknown
    }
}

/// Parse a positive integer from `sysctl -n` output.
pub fn parse_sysctl_positive_usize(raw: &str) -> Result<usize, CommandError> {
    let trimmed = raw.trim();
    let value = trimmed
        .parse::<usize>()
        .map_err(|err| CommandError::MalformedOutput {
            context: "macOS sysctl host probe",
            detail: format!("expected positive integer, got `{trimmed}`: {err}"),
        })?;
    if value == 0 {
        return Err(CommandError::MalformedOutput {
            context: "macOS sysctl host probe",
            detail: "sysctl reported 0".to_owned(),
        });
    }
    Ok(value)
}

/// Parse `reg query ... CurrentBuildNumber` output into a [`WindowsOsVersion`].
pub fn parse_windows_registry_os_version(stdout: &str) -> Result<WindowsOsVersion, CommandError> {
    let build: u32 = stdout
        .lines()
        .find_map(|line| {
            let mut tokens = line.split_whitespace();
            let first = tokens.next()?;
            if first.eq_ignore_ascii_case("CurrentBuildNumber") {
                tokens.last()?.parse().ok()
            } else {
                line.split_whitespace().last()?.parse().ok()
            }
        })
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "Windows registry CurrentBuildNumber probe",
            detail: "could not locate numeric CurrentBuildNumber token".to_owned(),
        })?;
    Ok(WindowsOsVersion {
        major: 10,
        minor: 0,
        build,
    })
}

/// Parse PowerShell `ConvertTo-Json` OSVersion output into a [`WindowsOsVersion`].
pub fn parse_windows_powershell_version_json(
    stdout: &str,
) -> Result<WindowsOsVersion, CommandError> {
    #[derive(serde::Deserialize)]
    struct Version {
        #[serde(rename = "Major")]
        major: u32,
        #[serde(rename = "Minor")]
        minor: u32,
        #[serde(rename = "Build")]
        build: u32,
    }
    let parsed: Version =
        serde_json::from_str(stdout.trim()).map_err(|err| CommandError::MalformedOutput {
            context: "Windows PowerShell OS version probe",
            detail: format!("invalid PowerShell version JSON: {err}"),
        })?;
    Ok(WindowsOsVersion {
        major: parsed.major,
        minor: parsed.minor,
        build: parsed.build,
    })
}

/// Classify `fsutil devdrv query` output into [`DevDriveState`].
#[must_use]
pub fn parse_dev_drive_query(stdout: &str) -> DevDriveState {
    let lower = stdout.to_ascii_lowercase();
    if lower.contains("not a dev drive") {
        DevDriveState::NotDevDrive
    } else if lower.contains("untrusted") || lower.contains("not trusted") {
        DevDriveState::Untrusted
    } else if lower.contains("trusted") {
        DevDriveState::Trusted
    } else {
        DevDriveState::NotDevDrive
    }
}

/// Parse POSIX `df -Pk` output (1024-byte blocks) into [`DiskSpaceBytes`].
pub fn parse_df_pk_bytes(stdout: &str) -> Result<DiskSpaceBytes, CommandError> {
    let data_line = stdout
        .lines()
        .skip(1)
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "disk free space probe",
            detail: "df output missing data row".to_owned(),
        })?;
    // Anchor on the `Capacity%` column (e.g. `40%`) so spaces in both the
    // filesystem name (left) and the mountpoint (right) parse unambiguously.
    let tokens: Vec<&str> = data_line.split_whitespace().collect();
    let pct_idx = tokens
        .iter()
        .position(|tok| {
            tok.strip_suffix('%')
                .is_some_and(|prefix| prefix.parse::<u32>().is_ok())
        })
        .filter(|&idx| idx >= 4)
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "disk free space probe",
            detail: format!("could not locate capacity percentage column in `{data_line}`"),
        })?;
    let parse_kib = |tok: &str| -> Result<u64, CommandError> {
        tok.parse::<u64>()
            .map_err(|err| CommandError::MalformedOutput {
                context: "disk free space probe",
                detail: format!("invalid KiB column `{tok}`: {err}"),
            })?
            .checked_mul(1024)
            .ok_or_else(|| CommandError::MalformedOutput {
                context: "disk free space probe",
                detail: format!("KiB value `{tok}` overflows u64"),
            })
    };
    let available_bytes = parse_kib(tokens[pct_idx - 1])?;
    let used_bytes = parse_kib(tokens[pct_idx - 2])?;
    let total_bytes = parse_kib(tokens[pct_idx - 3])?;
    Ok(DiskSpaceBytes {
        total_bytes,
        used_bytes,
        available_bytes,
    })
}

/// Parse `du -sk` output (leading KiB integer) into bytes.
pub fn parse_du_sk_bytes(stdout: &str) -> Result<u64, CommandError> {
    let first = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "directory disk usage probe",
            detail: "du output was empty".to_owned(),
        })?;
    first
        .parse::<u64>()
        .map_err(|err| CommandError::MalformedOutput {
            context: "directory disk usage probe",
            detail: format!("expected KiB integer, got `{first}`: {err}"),
        })?
        .checked_mul(1024)
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "directory disk usage probe",
            detail: format!("KiB value `{first}` overflows u64"),
        })
}

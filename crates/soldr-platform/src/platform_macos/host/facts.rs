//! macOS host facts.

/// The host operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostOs {
    /// Microsoft Windows.
    Windows,
    /// Apple macOS.
    MacOs,
    /// Linux.
    Linux,
}

impl HostOs {
    /// Canonical lowercase Rust OS name (`"windows"`, `"macos"`, `"linux"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Linux => "linux",
        }
    }
}

impl std::fmt::Display for HostOs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl serde::Serialize for HostOs {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// The host CPU architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostArch {
    /// x86-64.
    X86_64,
    /// 64-bit ARM.
    Aarch64,
    /// Anything else; carries the `std::env::consts::ARCH` string.
    Unknown(&'static str),
}

impl HostArch {
    /// Canonical lowercase Rust architecture name (`"x86_64"`, `"aarch64"`, etc.).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
            Self::Unknown(other) => other,
        }
    }
}

impl std::fmt::Display for HostArch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl serde::Serialize for HostArch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// The host's C library environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostLibc {
    /// Not applicable (Windows, macOS).
    None,
    /// GNU libc.
    Gnu,
    /// musl.
    Musl,
}

/// The raw compile-host facts `TargetTriple::host()` consumes. The
/// triple construction itself is the caller's policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostInfo {
    /// Host operating system.
    pub os: HostOs,
    /// Host architecture.
    pub arch: HostArch,
    /// Host libc environment.
    pub libc: HostLibc,
}

/// The host operating system (this tree compiles only on macOS).
pub fn os() -> HostOs {
    HostOs::MacOs
}

/// The host architecture.
pub fn arch() -> HostArch {
    if cfg!(target_arch = "x86_64") {
        HostArch::X86_64
    } else if cfg!(target_arch = "aarch64") {
        HostArch::Aarch64
    } else {
        HostArch::Unknown(std::env::consts::ARCH)
    }
}

/// The compile-time libc environment (the `target_env` of this build).
pub fn libc() -> HostLibc {
    HostLibc::None
}

/// The OS's dominant libc, probed at runtime. Not applicable here.
pub fn os_libc() -> HostLibc {
    HostLibc::None
}

/// The compile-time host triple (the target this binary was built for).
pub fn triple() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64-apple-darwin"
    } else {
        "x86_64-apple-darwin"
    }
}

/// macOS has no MAX_PATH-style ceiling worth projecting against.
pub fn max_path() -> Option<usize> {
    None
}

/// The PATH list separator for this host.
pub fn path_list_separator() -> &'static str {
    ":"
}

/// The running glibc's version string (for example `2.39`). macOS has no
/// glibc, so this is always `None`.
pub fn glibc_version() -> Option<String> {
    None
}

/// The OS version string. Soldr's macOS host facts have no version
/// probe — the Windows-specific registry/PowerShell queries live in the
/// Windows tree — so this is always `None` on macOS.
pub fn os_version() -> Option<String> {
    None
}

/// The `names` this host cannot load. macOS binaries delay-load nothing, so
/// there is nothing to probe (soldr#5308).
pub fn missing_system_libraries<'a>(_names: &[&'a str]) -> Vec<&'a str> {
    Vec::new()
}

/// All host facts in one probe.
pub fn info() -> HostInfo {
    HostInfo {
        os: os(),
        arch: arch(),
        libc: libc(),
    }
}

//! Target-triple types and host-detection plumbing.
//!
//! Holds the `Arch`/`Os`/`Env` triplet, the public `TargetTriple` value
//! type with its parsing/formatting impls, and the compile-time host
//! probes (`compile_time_arch`, `compile_time_host_os`,
//! `compile_time_fallback_triple`). The runtime detection entry point
//! `TargetTriple::detect_from_dir` reaches across into
//! `super::toolchain_resolve` for explicit-override discovery and
//! runtime rustc probing.

use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::toolchain_resolve::{detect_runtime_rustc_triple, read_explicit_target_override};
use super::SoldrError;
use crate::platform::host::facts::{HostArch, HostLibc, HostOs};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Arch {
    X86_64,
    Aarch64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Os {
    Linux,
    MacOs,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Env {
    Gnu,
    Musl,
    Msvc,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TargetTriple {
    pub arch: Arch,
    pub os: Os,
    pub env: Env,
}

/// Soldr's canonical 9-target list as typed [`TargetTriple`] values.
/// Order matches [`super::CANONICAL_TARGETS`] byte-for-byte.
pub const CANONICAL_TARGET_TRIPLES: &[TargetTriple] = &[
    TargetTriple::X86_64_PC_WINDOWS_MSVC,
    TargetTriple::X86_64_PC_WINDOWS_GNU,
    TargetTriple::AARCH64_PC_WINDOWS_MSVC,
    TargetTriple::X86_64_APPLE_DARWIN,
    TargetTriple::AARCH64_APPLE_DARWIN,
    TargetTriple::X86_64_UNKNOWN_LINUX_GNU,
    TargetTriple::AARCH64_UNKNOWN_LINUX_GNU,
    TargetTriple::X86_64_UNKNOWN_LINUX_MUSL,
    TargetTriple::AARCH64_UNKNOWN_LINUX_MUSL,
];

impl TargetTriple {
    pub const X86_64_PC_WINDOWS_MSVC: Self = Self {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    pub const X86_64_PC_WINDOWS_GNU: Self = Self {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Gnu,
    };
    pub const AARCH64_PC_WINDOWS_MSVC: Self = Self {
        arch: Arch::Aarch64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    pub const AARCH64_PC_WINDOWS_GNU: Self = Self {
        arch: Arch::Aarch64,
        os: Os::Windows,
        env: Env::Gnu,
    };
    pub const X86_64_APPLE_DARWIN: Self = Self {
        arch: Arch::X86_64,
        os: Os::MacOs,
        env: Env::None,
    };
    pub const AARCH64_APPLE_DARWIN: Self = Self {
        arch: Arch::Aarch64,
        os: Os::MacOs,
        env: Env::None,
    };
    pub const X86_64_UNKNOWN_LINUX_GNU: Self = Self {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    pub const AARCH64_UNKNOWN_LINUX_GNU: Self = Self {
        arch: Arch::Aarch64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    pub const X86_64_UNKNOWN_LINUX_MUSL: Self = Self {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Musl,
    };
    pub const AARCH64_UNKNOWN_LINUX_MUSL: Self = Self {
        arch: Arch::Aarch64,
        os: Os::Linux,
        env: Env::Musl,
    };

    /// Resolve a supported host triple from typed `soldr-platform` host facts.
    #[must_use]
    pub const fn from_host_facts(os: HostOs, arch: HostArch, libc: HostLibc) -> Option<Self> {
        let arch = match arch {
            HostArch::X86_64 => Arch::X86_64,
            HostArch::Aarch64 => Arch::Aarch64,
            HostArch::Unknown(_) => return None,
        };
        let (os, env) = match os {
            HostOs::Windows => (Os::Windows, Env::Msvc),
            HostOs::MacOs => (Os::MacOs, Env::None),
            HostOs::Linux => match libc {
                HostLibc::Musl => (Os::Linux, Env::Musl),
                HostLibc::Gnu | HostLibc::None => (Os::Linux, Env::Gnu),
            },
        };
        Some(Self { arch, os, env })
    }

    /// Detect the host triple for the currently-running soldr binary.
    ///
    /// Unlike [`TargetTriple::detect`], this intentionally ignores project
    /// target overrides from `.cargo/config.toml` or `rust-toolchain.toml`.
    /// Host-executed tools fetched by soldr, such as `cargo-zigbuild`, must
    /// match the runner that will execute them, not the Rust target being
    /// built.
    pub fn host() -> Result<Self, SoldrError> {
        compile_time_host_triple()
    }

    /// Detect the active target for the current project context.
    pub fn detect() -> Result<Self, SoldrError> {
        let current_dir = std::env::current_dir().ok();
        Self::detect_from_dir(current_dir.as_deref())
    }

    pub fn detect_in_dir(start_dir: &Path) -> Result<Self, SoldrError> {
        Self::detect_from_dir(Some(start_dir))
    }

    fn detect_from_dir(start_dir: Option<&Path>) -> Result<Self, SoldrError> {
        if let Some(triple) = read_explicit_target_override(start_dir) {
            return Self::from_triple(&triple);
        }

        if crate::platform::host::facts::os() == HostOs::Windows {
            return Ok(Self {
                arch: compile_time_arch()?,
                os: Os::Windows,
                env: Env::Msvc,
            });
        }

        if let Some(triple) = detect_runtime_rustc_triple(start_dir) {
            return Self::from_triple(&triple);
        }

        compile_time_fallback_triple()
    }

    /// Parse a Rust target triple. Accepts only the exact supported triples
    /// and rejects ABI variants such as `-gnullvm` / `-gnux32` instead of
    /// collapsing them onto `-gnu` (soldr#3641).
    pub fn from_triple(triple: &str) -> Result<Self, SoldrError> {
        let triple = triple.trim();
        let (arch, rest) = if let Some(rest) = triple.strip_prefix("x86_64-") {
            (Arch::X86_64, rest)
        } else if let Some(rest) = triple.strip_prefix("aarch64-") {
            (Arch::Aarch64, rest)
        } else {
            return Err(SoldrError::UnsupportedPlatform(format!(
                "unsupported target arch in triple: {triple}"
            )));
        };

        let (os, env) = match rest {
            "pc-windows-msvc" => (Os::Windows, Env::Msvc),
            "pc-windows-gnu" => (Os::Windows, Env::Gnu),
            "unknown-linux-musl" => (Os::Linux, Env::Musl),
            "unknown-linux-gnu" => (Os::Linux, Env::Gnu),
            "apple-darwin" => (Os::MacOs, Env::None),
            _ => {
                return Err(SoldrError::UnsupportedPlatform(format!(
                    "unsupported target triple: {triple}"
                )))
            }
        };

        Ok(Self { arch, os, env })
    }

    /// Split an optional `.major.minor[.patch]` glibc floor suffix from a
    /// Linux GNU target triple (e.g. `aarch64-unknown-linux-gnu.2.17` ->
    /// `(TargetTriple::AARCH64_UNKNOWN_LINUX_GNU, Some("2.17"))`).
    pub fn parse_with_optional_glibc_floor(raw: &str) -> Result<(Self, Option<&str>), SoldrError> {
        let trimmed = raw.trim();
        if let Ok(exact) = Self::from_triple(trimmed) {
            return Ok((exact, None));
        }
        if let Some((base, suffix)) = trimmed.split_once('.') {
            if !suffix.is_empty()
                && suffix
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            {
                let parsed = Self::from_triple(base)?;
                if parsed.is_linux_gnu() {
                    return Ok((parsed, Some(suffix)));
                }
            }
        }
        Self::from_triple(trimmed).map(|triple| (triple, None))
    }

    /// Parse a Rust target triple, tolerating a trailing `.major.minor` glibc
    /// floor suffix (e.g. `x86_64-unknown-linux-gnu.2.17`) on GNU Linux triples.
    pub fn parse_ignoring_glibc_floor(raw: &str) -> Result<Self, SoldrError> {
        Self::parse_with_optional_glibc_floor(raw).map(|(triple, _)| triple)
    }

    /// Canonical static Rust target triple string, e.g. `"x86_64-pc-windows-msvc"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match (self.arch, self.os, self.env) {
            (Arch::X86_64, Os::Windows, Env::Msvc) => "x86_64-pc-windows-msvc",
            (Arch::Aarch64, Os::Windows, Env::Msvc) => "aarch64-pc-windows-msvc",
            (Arch::X86_64, Os::Windows, Env::Gnu) => "x86_64-pc-windows-gnu",
            (Arch::Aarch64, Os::Windows, Env::Gnu) => "aarch64-pc-windows-gnu",
            (Arch::X86_64, Os::Linux, Env::Gnu) => "x86_64-unknown-linux-gnu",
            (Arch::Aarch64, Os::Linux, Env::Gnu) => "aarch64-unknown-linux-gnu",
            (Arch::X86_64, Os::Linux, Env::Musl) => "x86_64-unknown-linux-musl",
            (Arch::Aarch64, Os::Linux, Env::Musl) => "aarch64-unknown-linux-musl",
            (Arch::X86_64, Os::MacOs, _) => "x86_64-apple-darwin",
            (Arch::Aarch64, Os::MacOs, _) => "aarch64-apple-darwin",
            (Arch::X86_64, _, _) => "x86_64-unknown-unknown",
            (Arch::Aarch64, _, _) => "aarch64-unknown-unknown",
        }
    }

    /// Full Rust target triple, e.g. `x86_64-pc-windows-msvc`.
    pub fn triple(&self) -> String {
        self.as_str().to_owned()
    }

    #[must_use]
    pub const fn is_windows(self) -> bool {
        matches!(self.os, Os::Windows)
    }

    #[must_use]
    pub const fn is_windows_msvc(self) -> bool {
        matches!((self.os, self.env), (Os::Windows, Env::Msvc))
    }

    #[must_use]
    pub const fn is_windows_gnu(self) -> bool {
        matches!((self.os, self.env), (Os::Windows, Env::Gnu))
    }

    #[must_use]
    pub const fn is_darwin(self) -> bool {
        matches!(self.os, Os::MacOs)
    }

    #[must_use]
    pub const fn is_linux(self) -> bool {
        matches!(self.os, Os::Linux)
    }

    #[must_use]
    pub const fn is_linux_gnu(self) -> bool {
        matches!((self.os, self.env), (Os::Linux, Env::Gnu))
    }

    #[must_use]
    pub const fn is_linux_musl(self) -> bool {
        matches!((self.os, self.env), (Os::Linux, Env::Musl))
    }

    #[must_use]
    pub const fn is_x86_64(self) -> bool {
        matches!(self.arch, Arch::X86_64)
    }

    #[must_use]
    pub const fn is_aarch64(self) -> bool {
        matches!(self.arch, Arch::Aarch64)
    }

    #[must_use]
    pub const fn archive_ext(self) -> &'static str {
        match self.os {
            Os::Windows => "zip",
            Os::Linux | Os::MacOs => "tar.gz",
        }
    }

    #[must_use]
    pub const fn exe_suffix(self) -> &'static str {
        match self.os {
            Os::Windows => ".exe",
            Os::Linux | Os::MacOs => "",
        }
    }

    #[must_use]
    pub const fn binary_ext(self) -> &'static str {
        self.exe_suffix()
    }
}

impl AsRef<str> for TargetTriple {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for TargetTriple {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TargetTriple {
    type Err = SoldrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_triple(s)
    }
}

impl Serialize for TargetTriple {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TargetTriple {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_triple(&raw).map_err(serde::de::Error::custom)
    }
}

pub(super) fn compile_time_arch() -> Result<Arch, SoldrError> {
    match crate::platform::host::facts::arch() {
        HostArch::X86_64 => Ok(Arch::X86_64),
        HostArch::Aarch64 => Ok(Arch::Aarch64),
        HostArch::Unknown(other) => Err(SoldrError::UnsupportedPlatform(format!(
            "unsupported arch: {other}"
        ))),
    }
}

pub(super) fn compile_time_host_os() -> Result<Os, SoldrError> {
    // Only the three supported OS trees compile at all (the crate's
    // cfg_select has no fallback), so this can never be anything else.
    match crate::platform::host::facts::os() {
        HostOs::Windows => Ok(Os::Windows),
        HostOs::MacOs => Ok(Os::MacOs),
        HostOs::Linux => Ok(Os::Linux),
    }
}

fn compile_time_fallback_triple() -> Result<TargetTriple, SoldrError> {
    let info = crate::platform::host::facts::info();
    TargetTriple::from_host_facts(info.os, info.arch, info.libc)
        .ok_or_else(|| SoldrError::UnsupportedPlatform(format!("unsupported arch: {}", info.arch)))
}

fn compile_time_host_triple() -> Result<TargetTriple, SoldrError> {
    let os = crate::platform::host::facts::os();
    let arch = crate::platform::host::facts::arch();
    let libc = crate::platform::host::facts::libc();
    TargetTriple::from_host_facts(os, arch, libc)
        .ok_or_else(|| SoldrError::UnsupportedPlatform(format!("unsupported arch: {arch}")))
}

/// Pick the Linux libc to encode in the fallback target triple when no
/// explicit override and no runtime `rustc` are available. Without this
/// detection, soldr defaults to `*-unknown-linux-gnu` and downloads
/// glibc-linked prebuilt assets (cargo-nextest, etc.) that fail to
/// `execve()` on a musl host with the misleading `os error 2`. Issue #806.
///
/// Resolution order:
/// 1. **Compile-time**: if soldr itself was built for musl
///    (`cfg!(target_env = "musl")`), the host has to be musl-compatible
///    or soldr could not have started — pick Musl, skip the probes.
/// 2. **`ldd --version`**: POSIX, available on every glibc host and
///    most musl distributions (Alpine ships it as a busybox shim).
///    Musl's stderr line includes the word `musl`.
/// 3. **Filesystem probe**: `/lib/ld-musl-<arch>.so.1` is the musl
///    dynamic linker's well-known path. Treat it as dispositive only
///    when a glibc dynamic linker is not also present; Ubuntu release
///    runners install `musl-tools` for cross-compile lanes, and that
///    drops a musl linker onto an otherwise glibc host.
/// 4. **Default**: glibc. Most Linux distributions ship glibc — only
///    musl distros need the override.
#[cfg(test)]
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
pub(crate) fn detect_linux_libc() -> Env {
    // The ldd/linker probes and the classification table live in the
    // platform crate's Linux facts (where the host cfg belongs); this
    // keeps the soldr-core `Env` mapping for the triple construction.
    match crate::platform::host::facts::info().libc {
        crate::platform::host::facts::HostLibc::Musl => Env::Musl,
        _ => Env::Gnu,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_target() {
        use crate::platform::host::facts::{arch, os, HostArch, HostOs};

        let t = TargetTriple::detect().unwrap();
        match os() {
            HostOs::Windows => {
                if arch() == HostArch::X86_64 {
                    assert_eq!(t.os, Os::Windows);
                    assert_eq!(t.env, Env::Msvc);
                    assert_eq!(t.arch, Arch::X86_64);
                    assert_eq!(t.triple(), "x86_64-pc-windows-msvc");
                }
            }
            HostOs::MacOs => assert_eq!(t.os, Os::MacOs),
            HostOs::Linux => assert_eq!(t.os, Os::Linux),
        }
        let _ = t.triple();
    }

    #[test]
    fn test_triple_strings() {
        let t = TargetTriple {
            arch: Arch::X86_64,
            os: Os::Windows,
            env: Env::Msvc,
        };
        assert_eq!(t.triple(), "x86_64-pc-windows-msvc");
        assert_eq!(t.archive_ext(), "zip");
        assert_eq!(t.binary_ext(), ".exe");

        let t = TargetTriple {
            arch: Arch::Aarch64,
            os: Os::MacOs,
            env: Env::None,
        };
        assert_eq!(t.triple(), "aarch64-apple-darwin");
        assert_eq!(t.archive_ext(), "tar.gz");
        assert_eq!(t.binary_ext(), "");
    }

    #[test]
    fn host_ignores_project_target_override() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let cargo_dir = dir.path().join(".cargo");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        let override_triple = if crate::platform::host::facts::os()
            == crate::platform::host::facts::HostOs::Windows
        {
            "aarch64-unknown-linux-musl"
        } else {
            "x86_64-pc-windows-msvc"
        };
        std::fs::write(
            cargo_dir.join("config.toml"),
            format!("[build]\ntarget = \"{override_triple}\"\n"),
        )
        .unwrap();

        assert_eq!(
            TargetTriple::detect_in_dir(dir.path()).unwrap().triple(),
            override_triple
        );
        assert_ne!(TargetTriple::host().unwrap().triple(), override_triple);
    }

    #[test]
    #[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
    fn host_triple_uses_compile_time_target_env() {
        use crate::platform::host::facts::{libc, os, HostLibc, HostOs};

        if os() == HostOs::Linux {
            let host = TargetTriple::host().unwrap();
            match libc() {
                HostLibc::Musl => assert_eq!(host.env, Env::Musl),
                _ => assert_eq!(host.env, Env::Gnu),
            }
        }
    }

    #[test]
    fn defaults_to_msvc_without_explicit_override() {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let target = TargetTriple::detect_in_dir(dir.path()).unwrap();
        // Runtime arch: Windows runners come in x86_64 AND aarch64 on
        // GitHub Actions. Both are valid host triples — the test must
        // expect the runner's actual arch, not a hardcoded x86_64.
        let expected_arch = match crate::platform::host::facts::arch() {
            HostArch::X86_64 => "x86_64",
            HostArch::Aarch64 => "aarch64",
            HostArch::Unknown(other) => other,
        };
        assert_eq!(target.triple(), format!("{expected_arch}-pc-windows-msvc"));
    }

    // The ldd banner helpers and the classification table moved to
    // soldr-platform's Linux facts, where their tests now live beside
    // the implementation.

    /// linux-musl only: when soldr itself is built for musl, the
    /// fallback target triple MUST resolve to `*-unknown-linux-musl`
    /// so the prebuilt-asset matcher in `fetch::github::match_asset`
    /// picks the musl variant of cargo-nextest et al. Without this
    /// the Alpine docker harness from `zackees/running-process#514`
    /// hits the `os error 2` execve failure described in #806.
    #[test]
    fn musl_host_resolves_to_musl_target_triple() {
        use crate::platform::host::facts::{libc, os, HostLibc, HostOs};

        // The original assertion is gated on the binary being built for
        // linux-musl; any other host cannot promise a musl answer.
        if os() != HostOs::Linux || libc() != HostLibc::Musl {
            return;
        }
        // Pure helper: compile-time short-circuit must kick in.
        assert_eq!(detect_linux_libc(), Env::Musl);

        // End-to-end: detection in an empty dir (no explicit override,
        // no .cargo/config, no rust-toolchain.toml). The fallback path
        // is what the Alpine docker repro hits — there's no rustc on
        // PATH yet because the user just downloaded soldr.
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        // Wipe RUSTUP_TOOLCHAIN/PATH-driven probes by pointing at the
        // temp dir, which has no .cargo/.rustup so detect_runtime_rustc
        // is short-circuited unless the runner happens to have a global
        // rustc installed. If a global rustc IS present, that's fine —
        // it would itself be a musl rustc on a musl host, so the answer
        // is still musl.
        let target = TargetTriple::detect_in_dir(dir.path()).unwrap();
        assert_eq!(
            target.env,
            Env::Musl,
            "musl host produced non-musl target triple {} — cargo-nextest fetch would download a glibc ELF that fails execve with os error 2 (#806)",
            target.triple(),
        );
        assert!(
            target.triple().ends_with("-unknown-linux-musl"),
            "expected *-unknown-linux-musl, got {}",
            target.triple(),
        );
    }

    #[test]
    fn from_triple_rejects_abi_variants_soldr_3641() {
        for t in [
            "x86_64-pc-windows-gnullvm",
            "aarch64-pc-windows-gnullvm",
            "x86_64-unknown-linux-gnux32",
            "x86_64-unknown-linux-gnueabihf",
            "x86_64-pc-windows-msvc-extra",
            "x86_64-apple-darwin-foo",
        ] {
            assert!(
                TargetTriple::from_triple(t).is_err(),
                "{t} must be rejected"
            );
        }
    }

    #[test]
    fn from_triple_round_trips_supported_triples() {
        for arch in ["x86_64", "aarch64"] {
            for rest in [
                "pc-windows-msvc",
                "pc-windows-gnu",
                "unknown-linux-gnu",
                "unknown-linux-musl",
                "apple-darwin",
            ] {
                let t = format!("{arch}-{rest}");
                assert_eq!(TargetTriple::from_triple(&t).unwrap().triple(), t);
            }
        }
        assert!(TargetTriple::from_triple("  x86_64-unknown-linux-gnu\n").is_ok());
    }

    #[test]
    fn canonical_target_triples_matches_canonical_targets_str_list() {
        let from_typed: Vec<&str> = CANONICAL_TARGET_TRIPLES
            .iter()
            .map(|t| t.as_str())
            .collect();
        assert_eq!(from_typed, super::super::CANONICAL_TARGETS);
    }

    #[test]
    fn predicates_and_serde_and_from_str_roundtrip() {
        let msvc = TargetTriple::X86_64_PC_WINDOWS_MSVC;
        assert!(msvc.is_windows());
        assert!(msvc.is_windows_msvc());
        assert!(!msvc.is_windows_gnu());
        assert!(!msvc.is_darwin());
        assert!(!msvc.is_linux());
        assert!(msvc.is_x86_64());
        assert!(!msvc.is_aarch64());
        assert_eq!(msvc.exe_suffix(), ".exe");
        assert_eq!(msvc.archive_ext(), "zip");

        let musl: TargetTriple = "aarch64-unknown-linux-musl".parse().unwrap();
        assert!(musl.is_linux());
        assert!(musl.is_linux_musl());
        assert!(!musl.is_linux_gnu());
        assert!(musl.is_aarch64());
        assert_eq!(musl.exe_suffix(), "");
        assert_eq!(musl.archive_ext(), "tar.gz");

        let json = serde_json::to_string(&musl).unwrap();
        assert_eq!(json, "\"aarch64-unknown-linux-musl\"");
        let parsed: TargetTriple = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, musl);

        let floor =
            TargetTriple::parse_ignoring_glibc_floor("x86_64-unknown-linux-gnu.2.17").unwrap();
        assert_eq!(floor, TargetTriple::X86_64_UNKNOWN_LINUX_GNU);

        assert_eq!(
            TargetTriple::parse_with_optional_glibc_floor("aarch64-unknown-linux-gnu.2.17")
                .unwrap(),
            (TargetTriple::AARCH64_UNKNOWN_LINUX_GNU, Some("2.17"))
        );
        assert_eq!(
            TargetTriple::parse_with_optional_glibc_floor("x86_64-unknown-linux-gnu").unwrap(),
            (TargetTriple::X86_64_UNKNOWN_LINUX_GNU, None)
        );
        assert!(
            TargetTriple::parse_with_optional_glibc_floor("aarch64-unknown-linux-musl.2.17")
                .is_err()
        );
        assert!(
            TargetTriple::parse_with_optional_glibc_floor("aarch64-unknown-linux-gnu.2..17")
                .is_err()
        );
        assert!(
            TargetTriple::parse_with_optional_glibc_floor("aarch64-unknown-linux-gnu.").is_err()
        );
    }
}

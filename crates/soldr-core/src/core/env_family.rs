//! Typed per-target environment families (soldr#4856, forge-ci/ci.yml#647).
//!
//! Some environment names are computed: `CC_<target>`,
//! `CARGO_TARGET_<TRIPLE>_LINKER`, `PKG_CONFIG_PATH_<target>` and so on. A
//! fixed [`EnvKey`](super::env::EnvKey) cannot name them, so the typed-env
//! design gives them payload variants instead: the family owns the prefix and
//! the spelling rule, and the call site supplies only the target. No general
//! string-key escape hatch is public.
//!
//! Spellings are the consumers' own:
//!
//! - cc-rs and pkg-config look a family up by the target triple verbatim and
//!   by the triple with `-` replaced by `_` ([`EnvFamily::target`] and
//!   [`EnvFamily::target_underscored`]).
//! - Cargo reads `CARGO_TARGET_<TRIPLE>_<FIELD>` with the triple uppercased and
//!   every `-` and `.` replaced by `_` ([`EnvFamily::target`] does this for the
//!   `CargoTarget*` families).

use std::ffi::{OsStr, OsString};
use std::process::Command;

use super::env::EnvKey;

/// A family of environment variables keyed by a compilation target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EnvFamily {
    /// cc-rs `AR_<target>`.
    Ar,
    /// bindgen `BINDGEN_EXTRA_CLANG_ARGS_<target>`.
    BindgenExtraClangArgs,
    /// Cargo integration test binary path by executable name.
    CargoBinExe,
    /// Absolute executable handed off to a toolchain shim.
    SoldrRealTool,
    /// Code generation units for a named Cargo profile.
    CargoProfileCodegenUnits,
    /// cc-rs `CC_<target>`.
    Cc,
    /// cc-rs `CFLAGS_<target>`.
    Cflags,
    /// Target-scoped `CMAKE_SYSROOT_<target>` in Clippy batches.
    CmakeSysroot,
    /// Target-scoped `PKG_CONFIG_LIBDIR_<target>` in Clippy batches.
    PkgConfigLibdir,
    /// cmake-rs `CMAKE_TOOLCHAIN_FILE_<target>`.
    CmakeToolchainFile,
    /// cc-rs `CXX_<target>`.
    Cxx,
    /// cc-rs `CXXFLAGS_<target>`.
    Cxxflags,
    /// cc-rs `CXXSTDLIB_<target>`.
    Cxxstdlib,
    /// `DLLTOOL_<target>` (raw-dylib import libraries).
    Dlltool,
    /// `LD_<target>`.
    Ld,
    /// openssl-sys `<TARGET>_OPENSSL_DIR`.
    OpensslDir,
    /// openssl-sys `<TARGET>_OPENSSL_INCLUDE_DIR`.
    OpensslIncludeDir,
    /// openssl-sys `<TARGET>_OPENSSL_LIB_DIR`.
    OpensslLibDir,
    /// openssl-sys `<TARGET>_OPENSSL_NO_VENDOR`.
    OpensslNoVendor,
    /// openssl-sys `<TARGET>_OPENSSL_STATIC`.
    OpensslStatic,
    /// pkg-config-rs `PKG_CONFIG_ALLOW_CROSS_<target>`.
    PkgConfigAllowCross,
    /// pkg-config-rs `PKG_CONFIG_PATH_<target>`.
    PkgConfigPath,
    /// cc-rs `RANLIB_<target>`.
    Ranlib,
    /// embed-resource `WINDRES_<target>`.
    Windres,
    /// Cargo `CARGO_TARGET_<TRIPLE>_LINKER`.
    CargoTargetLinker,
    /// Cargo `CARGO_TARGET_<TRIPLE>_RUNNER`.
    CargoTargetRunner,
    /// Cargo `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`.
    CargoTargetRustflags,
    /// A Linux SDK bundle key scoped to one target in a Clippy batch:
    /// `<registered key>_<underscored target>` (`CMAKE_AR_aarch64_unknown_linux_gnu`).
    /// The prefix varies per member, so this family is built only through
    /// [`EnvFamily::linux_bundle_scoped`] and is not listed in [`EnvFamily::ALL`].
    LinuxBundleScoped,
}

impl EnvFamily {
    /// Every family, for scans over an environment map.
    pub const ALL: &'static [EnvFamily] = &[
        Self::Ar,
        Self::CargoBinExe,
        Self::SoldrRealTool,
        Self::CargoProfileCodegenUnits,
        Self::Cc,
        Self::Cflags,
        Self::CmakeSysroot,
        Self::PkgConfigLibdir,
        Self::CmakeToolchainFile,
        Self::Cxx,
        Self::BindgenExtraClangArgs,
        Self::Cxxflags,
        Self::Cxxstdlib,
        Self::Dlltool,
        Self::Ld,
        Self::OpensslDir,
        Self::OpensslIncludeDir,
        Self::OpensslLibDir,
        Self::OpensslNoVendor,
        Self::OpensslStatic,
        Self::PkgConfigAllowCross,
        Self::PkgConfigPath,
        Self::Ranlib,
        Self::Windres,
        Self::CargoTargetLinker,
        Self::CargoTargetRunner,
        Self::CargoTargetRustflags,
    ];

    /// `(prefix, suffix)` around the target in this family's names.
    #[must_use]
    pub const fn affixes(self) -> (&'static str, &'static str) {
        match self {
            Self::CargoProfileCodegenUnits => ("CARGO_PROFILE_", "_CODEGEN_UNITS"),
            Self::SoldrRealTool => ("SOLDR_REAL_", ""),
            Self::CargoBinExe => ("CARGO_BIN_EXE_", ""),
            Self::Ar => ("AR_", ""),
            Self::BindgenExtraClangArgs => ("BINDGEN_EXTRA_CLANG_ARGS_", ""),
            Self::Cc => ("CC_", ""),
            Self::Cflags => ("CFLAGS_", ""),
            Self::CmakeSysroot => ("CMAKE_SYSROOT_", ""),
            Self::PkgConfigLibdir => ("PKG_CONFIG_LIBDIR_", ""),
            Self::CmakeToolchainFile => ("CMAKE_TOOLCHAIN_FILE_", ""),
            Self::Cxx => ("CXX_", ""),
            Self::Cxxflags => ("CXXFLAGS_", ""),
            Self::Cxxstdlib => ("CXXSTDLIB_", ""),
            Self::Dlltool => ("DLLTOOL_", ""),
            Self::Ld => ("LD_", ""),
            Self::OpensslDir => ("", "_OPENSSL_DIR"),
            Self::OpensslIncludeDir => ("", "_OPENSSL_INCLUDE_DIR"),
            Self::OpensslLibDir => ("", "_OPENSSL_LIB_DIR"),
            Self::OpensslNoVendor => ("", "_OPENSSL_NO_VENDOR"),
            Self::OpensslStatic => ("", "_OPENSSL_STATIC"),
            Self::PkgConfigAllowCross => ("PKG_CONFIG_ALLOW_CROSS_", ""),
            Self::PkgConfigPath => ("PKG_CONFIG_PATH_", ""),
            Self::Ranlib => ("RANLIB_", ""),
            Self::Windres => ("WINDRES_", ""),
            Self::CargoTargetLinker => ("CARGO_TARGET_", "_LINKER"),
            Self::CargoTargetRunner => ("CARGO_TARGET_", "_RUNNER"),
            Self::CargoTargetRustflags => ("CARGO_TARGET_", "_RUSTFLAGS"),
            // The base key is the prefix; see `linux_bundle_scoped`.
            Self::LinuxBundleScoped => ("", ""),
        }
    }

    const fn is_cargo_target(self) -> bool {
        matches!(
            self,
            Self::CargoTargetLinker | Self::CargoTargetRunner | Self::CargoTargetRustflags
        )
    }

    const fn is_openssl(self) -> bool {
        matches!(
            self,
            Self::OpensslDir
                | Self::OpensslIncludeDir
                | Self::OpensslLibDir
                | Self::OpensslNoVendor
                | Self::OpensslStatic
        )
    }

    /// This family's name for `target` in its consumer's canonical spelling:
    /// Cargo families uppercase the triple and map `-`/`.` to `_`; openssl-sys
    /// uppercases it and maps only `-` to `_`; the other families use the
    /// triple verbatim.
    #[must_use]
    pub fn target(self, target: &str) -> TargetEnvKey {
        if self.is_cargo_target() {
            self.with_segment(&cargo_target_segment(target))
        } else if self.is_openssl() {
            self.with_segment(&target.to_uppercase().replace('-', "_"))
        } else {
            self.with_segment(target)
        }
    }

    /// cc-rs / pkg-config's alternate spelling: the triple with `-` replaced
    /// by `_` (`CC_x86_64_unknown_linux_gnu`).
    #[must_use]
    pub fn target_underscored(self, target: &str) -> TargetEnvKey {
        self.with_segment(&target.replace('-', "_"))
    }

    /// The name with an already-normalized target segment, for callers that
    /// computed the segment once and reuse it across several families.
    ///
    /// # Panics
    ///
    /// When `segment` is empty or contains a character no target spelling
    /// produces (only ASCII alphanumerics, `_`, `-` and `.` are accepted).
    #[must_use]
    pub fn with_segment(self, segment: &str) -> TargetEnvKey {
        self.try_with_segment(segment)
            .unwrap_or_else(|| panic!("invalid target segment {segment:?} for {self:?}"))
    }

    /// Build a family member from untrusted command-line input.
    #[must_use]
    pub fn try_with_segment(self, segment: &str) -> Option<TargetEnvKey> {
        if !is_target_segment(segment) {
            return None;
        }
        let (prefix, suffix) = self.affixes();
        Some(TargetEnvKey {
            family: self,
            name: format!("{prefix}{segment}{suffix}"),
        })
    }

    /// `base` scoped to one target for a Clippy batch: `<base>_<underscored
    /// target>`. `None` unless `base` is a registered key that
    /// [`is_linux_bundle_scoped_base`] scopes and `target` is a valid segment.
    #[must_use]
    pub fn linux_bundle_scoped(base: &str, target: &str) -> Option<TargetEnvKey> {
        let segment = target.replace('-', "_");
        let registered = EnvKey::from_name(base).is_some();
        (registered && is_linux_bundle_scoped_base(base) && is_target_segment(&segment)).then(
            || TargetEnvKey {
                family: Self::LinuxBundleScoped,
                name: format!("{base}_{segment}"),
            },
        )
    }

    /// Recognize a [`EnvFamily::LinuxBundleScoped`] name: the longest
    /// registered, scoped base key followed by `_` and a target segment.
    fn parse_linux_bundle_scoped(name: &str) -> Option<TargetEnvKey> {
        EnvKey::ALL
            .iter()
            .map(|key| key.name())
            .filter(|base| is_linux_bundle_scoped_base(base))
            .filter_map(|base| {
                let segment = name.strip_prefix(base)?.strip_prefix('_')?;
                is_target_segment(segment).then_some(base)
            })
            .max_by_key(|base| base.len())
            .map(|_| TargetEnvKey {
                family: Self::LinuxBundleScoped,
                name: name.to_owned(),
            })
    }

    /// Recognize a name of this family, returning its target segment.
    #[must_use]
    pub fn parse(self, name: &str) -> Option<&str> {
        let (prefix, suffix) = self.affixes();
        let segment = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
        is_target_segment(segment).then_some(segment)
    }
}

/// Keys a Clippy batch scopes to one target so one target's Linux SDK bundle
/// cannot leak into another target or a host build script.
#[must_use]
pub fn is_linux_bundle_scoped_base(name: &str) -> bool {
    name == "PKG_CONFIG_LIBDIR"
        || name.starts_with("CMAKE_")
        || name.starts_with("SOLDR_GNU_LINUX_")
        || name.starts_with("SOLDR_MUSL_LINUX_")
}

/// Cargo's `CARGO_TARGET_<TRIPLE>_*` segment: uppercase, `-` and `.` to `_`.
#[must_use]
pub fn cargo_target_segment(target: &str) -> String {
    target
        .chars()
        .map(|c| match c {
            '-' | '.' => '_',
            other => other.to_ascii_uppercase(),
        })
        .collect()
}

fn is_target_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// One computed name of an [`EnvFamily`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TargetEnvKey {
    family: EnvFamily,
    name: String,
}

impl TargetEnvKey {
    /// The family this name belongs to.
    #[must_use]
    pub fn family(&self) -> EnvFamily {
        self.family
    }

    /// The exact environment variable name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// True when `os` equals this name.
    #[must_use]
    pub fn matches(&self, os: &OsStr) -> bool {
        os == OsStr::new(&self.name)
    }

    /// Read the raw OS value from the current process environment.
    #[must_use]
    pub fn get_os(&self) -> Option<OsString> {
        std::env::var_os(&self.name)
    }

    /// Read as UTF-8 with exactly `std::env::var`'s contract.
    pub fn var(&self) -> Result<String, std::env::VarError> {
        std::env::var(&self.name)
    }

    /// Set in the current process environment (`std::env::set_var`).
    pub fn set_var<V: AsRef<OsStr>>(&self, value: V) {
        std::env::set_var(&self.name, value);
    }

    /// Remove from the current process environment (`std::env::remove_var`).
    pub fn remove_var(&self) {
        std::env::remove_var(&self.name);
    }
}

impl std::fmt::Display for TargetEnvKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

/// Either a registered [`EnvKey`] or a computed [`TargetEnvKey`]: the name
/// type for code that handles both, such as test guards and env plans.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EnvName {
    /// A registered fixed key.
    Key(EnvKey),
    /// A computed per-target family name.
    Target(TargetEnvKey),
}

impl From<EnvKey> for EnvName {
    fn from(key: EnvKey) -> Self {
        Self::Key(key)
    }
}

impl From<TargetEnvKey> for EnvName {
    fn from(key: TargetEnvKey) -> Self {
        Self::Target(key)
    }
}

impl From<&TargetEnvKey> for EnvName {
    fn from(key: &TargetEnvKey) -> Self {
        Self::Target(key.clone())
    }
}

impl EnvName {
    /// Require a key produced by a build plan to belong to the registry.
    pub fn from_plan(name: &str) -> Result<Self, crate::core::SoldrError> {
        Self::parse(name).ok_or_else(|| crate::core::SoldrError::UnregisteredEnvKey {
            key: name.to_owned(),
            message: format!("unregistered environment key in build plan: {name:?}"),
        })
    }

    pub fn remove_from(&self, command: &mut std::process::Command) {
        command.env_remove(self.name());
    }

    /// Install a registered or computed assignment on the child.
    pub fn set_on(&self, command: &mut std::process::Command, value: impl AsRef<OsStr>) {
        command.env(self.name(), value);
    }

    /// The exact environment variable name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Key(key) => key.name(),
            Self::Target(key) => key.name(),
        }
    }

    /// Read the raw OS value from the current process environment.
    #[must_use]
    pub fn get_os(&self) -> Option<OsString> {
        std::env::var_os(self.name())
    }

    /// Read as UTF-8 with exactly `std::env::var`'s contract.
    pub fn var(&self) -> Result<String, std::env::VarError> {
        std::env::var(self.name())
    }

    /// Set in the current process environment (`std::env::set_var`).
    pub fn set_var<V: AsRef<OsStr>>(&self, value: V) {
        std::env::set_var(self.name(), value);
    }

    /// Remove from the current process environment (`std::env::remove_var`).
    pub fn remove_var(&self) {
        std::env::remove_var(self.name());
    }
}

impl EnvName {
    /// Resolve an exact name to a registered key or a recognised family
    /// member. Unknown names are `None`: this validates a name against the
    /// typed registry, it is not a way to mint arbitrary keys.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        if let Some(key) = EnvKey::from_name(name) {
            return Some(Self::Key(key));
        }
        EnvFamily::ALL
            .iter()
            .find_map(|family| {
                family
                    .parse(name)
                    .map(|segment| Self::Target(family.with_segment(segment)))
            })
            .or_else(|| EnvFamily::parse_linux_bundle_scoped(name).map(Self::Target))
    }
}

impl std::fmt::Display for EnvName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Child-process environment mutation for computed family names.
pub trait CommandTargetEnvExt {
    /// `Command::env` with a typed family name.
    fn env_target<V: AsRef<OsStr>>(&mut self, key: &TargetEnvKey, value: V) -> &mut Self;
    /// `Command::env_remove` with a typed family name.
    fn env_remove_target(&mut self, key: &TargetEnvKey) -> &mut Self;
}

impl CommandTargetEnvExt for Command {
    fn env_target<V: AsRef<OsStr>>(&mut self, key: &TargetEnvKey, value: V) -> &mut Self {
        self.env(key.name(), value)
    }

    fn env_remove_target(&mut self, key: &TargetEnvKey) -> &mut Self {
        self.env_remove(key.name())
    }
}

impl CommandTargetEnvExt for kernal_api::rt::tokio::process::Command {
    fn env_target<V: AsRef<OsStr>>(&mut self, key: &TargetEnvKey, value: V) -> &mut Self {
        self.env(key.name(), value)
    }

    fn env_remove_target(&mut self, key: &TargetEnvKey) -> &mut Self {
        self.env_remove(key.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cc_families_use_the_triple_verbatim_or_underscored() {
        let triple = "aarch64-unknown-linux-gnu";
        assert_eq!(
            EnvFamily::Cc.target(triple).name(),
            "CC_aarch64-unknown-linux-gnu"
        );
        assert_eq!(
            EnvFamily::Cxxflags.target_underscored(triple).name(),
            "CXXFLAGS_aarch64_unknown_linux_gnu"
        );
        assert_eq!(
            EnvFamily::PkgConfigPath.target(triple).name(),
            "PKG_CONFIG_PATH_aarch64-unknown-linux-gnu"
        );
    }

    #[test]
    fn cargo_target_families_use_cargo_spelling() {
        assert_eq!(
            EnvFamily::CargoTargetLinker
                .target("thumbv7em-none-eabihf")
                .name(),
            "CARGO_TARGET_THUMBV7EM_NONE_EABIHF_LINKER"
        );
        assert_eq!(
            EnvFamily::CargoTargetRustflags
                .target("wasm32-wasip1.0")
                .name(),
            "CARGO_TARGET_WASM32_WASIP1_0_RUSTFLAGS"
        );
        assert_eq!(
            EnvFamily::CargoTargetRunner
                .with_segment("X86_64_UNKNOWN_LINUX_GNU")
                .name(),
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER"
        );
    }

    #[test]
    fn parse_round_trips_every_family() {
        for family in EnvFamily::ALL {
            let key = family.with_segment("x86_64_pc_windows_msvc");
            assert_eq!(family.parse(key.name()), Some("x86_64_pc_windows_msvc"));
            assert_eq!(key.family(), *family);
        }
        assert_eq!(EnvFamily::Cc.parse("CC_"), None);
        assert_eq!(EnvFamily::Cc.parse("CXX_x86_64"), None);
        assert_eq!(
            EnvFamily::CargoTargetLinker.parse("CARGO_TARGET_X_RUNNER"),
            None
        );
    }

    #[test]
    #[should_panic(expected = "invalid target segment")]
    fn an_empty_segment_is_rejected() {
        let _ = EnvFamily::Cc.with_segment("");
    }

    #[test]
    #[should_panic(expected = "invalid target segment")]
    fn a_separator_in_the_segment_is_rejected() {
        let _ = EnvFamily::Cc.with_segment("x86_64=evil");
    }

    #[test]
    fn env_name_spans_fixed_keys_and_families() {
        let fixed = EnvName::from(EnvKey::SoldrCacheDir);
        assert_eq!(fixed.name(), "SOLDR_CACHE_DIR");
        let family = EnvName::from(EnvFamily::Cc.target("x86_64-unknown-linux-gnu"));
        assert_eq!(family.name(), "CC_x86_64-unknown-linux-gnu");
        assert_eq!(family.to_string(), family.name());
    }

    #[test]
    fn openssl_families_prefix_the_uppercased_target() {
        assert_eq!(
            EnvFamily::OpensslDir
                .target("x86_64-pc-windows-msvc")
                .name(),
            "X86_64_PC_WINDOWS_MSVC_OPENSSL_DIR"
        );
        assert_eq!(
            EnvFamily::OpensslNoVendor
                .target("thumbv8m.main-none-eabi")
                .name(),
            "THUMBV8M.MAIN_NONE_EABI_OPENSSL_NO_VENDOR"
        );
    }

    #[test]
    fn parse_resolves_registered_keys_and_family_members_only() {
        assert_eq!(
            EnvName::parse("SOLDR_CACHE_DIR"),
            Some(EnvName::Key(EnvKey::SoldrCacheDir))
        );
        let linker = EnvName::parse("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER").unwrap();
        assert!(
            matches!(&linker, EnvName::Target(key) if key.family() == EnvFamily::CargoTargetLinker)
        );
        assert_eq!(EnvName::parse("NOT_A_REGISTERED_NAME"), None);
    }

    #[test]
    fn linux_bundle_scoped_names_parse_only_for_registered_bases() {
        let scoped = EnvFamily::linux_bundle_scoped("CMAKE_AR", "aarch64-unknown-linux-gnu")
            .expect("CMAKE_AR is registered and scoped");
        assert_eq!(scoped.name(), "CMAKE_AR_aarch64_unknown_linux_gnu");
        assert_eq!(
            EnvName::parse("CMAKE_AR_aarch64_unknown_linux_gnu"),
            Some(EnvName::Target(scoped))
        );
        let root = EnvName::parse("SOLDR_GNU_LINUX_TOOLCHAIN_ROOT_aarch64_unknown_linux_gnu")
            .expect("registered SOLDR_GNU_LINUX_ base");
        assert_eq!(
            root.name(),
            "SOLDR_GNU_LINUX_TOOLCHAIN_ROOT_aarch64_unknown_linux_gnu"
        );
        // An unregistered base, or a registered base the batch never scopes,
        // stays outside the typed registry.
        assert_eq!(
            EnvName::parse("CMAKE_NOT_A_KEY_aarch64_unknown_linux_gnu"),
            None
        );
        assert_eq!(
            EnvFamily::linux_bundle_scoped("SOLDR_CACHE_DIR", "x86_64-unknown-linux-gnu"),
            None
        );
        assert_eq!(
            EnvName::parse("SOLDR_CACHE_DIR_x86_64_unknown_linux_gnu"),
            None
        );
    }

    #[test]
    fn command_builders_set_and_remove_family_names() {
        let key = EnvFamily::Ar.target_underscored("x86_64-unknown-linux-musl");
        let mut command = Command::new("true");
        command.env_target(&key, "llvm-ar");
        assert!(command
            .get_envs()
            .any(|(k, v)| key.matches(k) && v == Some(OsStr::new("llvm-ar"))));
        command.env_remove_target(&key);
        assert!(command
            .get_envs()
            .any(|(k, v)| key.matches(k) && v.is_none()));
    }
}

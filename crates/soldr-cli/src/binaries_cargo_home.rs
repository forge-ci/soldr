use crate::core::CommandEnvExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::core::{scope, SoldrPaths};

// Track the injected path so a descendant that supplies a different
// CARGO_HOME still gets the caller's normal direct tool lookup.

pub(super) fn apply_build_cargo_home(command: &mut Command, start_dir: Option<&Path>) {
    if let Some((home, source)) = build_cargo_home(start_dir) {
        if matches!(source, "host" | "scope" | "managed") {
            command.env_key(crate::core::EnvKey::SoldrRegistryCargoHome, &home);
        }
        command.env_key(crate::core::EnvKey::CargoHome, home);
    }
}

/// Toolchain tools that rustup installs as proxies inside `$CARGO_HOME/bin`.
const RUSTUP_PROXY_SIBLING_TOOLS: &[&str] = &[
    "rustc",
    "cargo",
    "rustdoc",
    "rustfmt",
    "clippy-driver",
    "cargo-clippy",
    "cargo-fmt",
];

/// Verified non-proxy toolchain executable (`ADV-7-11`, forge-ci/soldr#5834).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RealToolchainBinary(PathBuf);

impl RealToolchainBinary {
    pub(super) fn into_path_buf(self) -> PathBuf {
        self.0
    }

    pub(super) fn resolve_in_bin_dir(bin_dir: &Path, tool: &str) -> Option<Self> {
        if is_rustup_proxy_bin_dir(bin_dir, tool) {
            return None;
        }
        let candidate = super::executable_in_dir(bin_dir, tool)?;
        if is_rustup_proxy_binary(&candidate, bin_dir, tool) {
            return None;
        }
        Some(Self(candidate))
    }
}

fn stem_is_rustup(path: &Path) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| {
            stem.eq_ignore_ascii_case("rustup") || stem.eq_ignore_ascii_case("rustup-init")
        })
}

/// True when `candidate` is a rustup proxy executable even when distro-packaged
/// `/usr/bin/rustup` lives outside `bin_dir` (`ADV-7-11`).
fn is_rustup_proxy_binary(candidate: &Path, bin_dir: &Path, tool: &str) -> bool {
    if tool == "rustup" {
        return false;
    }
    // 1. Symlink pointing directly or canonically to `rustup` / `rustup-init`.
    if let Ok(target) = std::fs::read_link(candidate) {
        if stem_is_rustup(&target) {
            return true;
        }
    }
    if let Ok(canonical) = std::fs::canonicalize(candidate) {
        if stem_is_rustup(&canonical) {
            return true;
        }
    }
    // 2. Hardlinked or identical inode to the host `rustup` binary on PATH
    //    (e.g. distro `/usr/bin/rustup` + `~/.cargo/bin/{rustc,cargo}`).
    let rustup_path = crate::binaries::rustup_binary();
    if crate::platform::fs::identity::same_file(candidate, &rustup_path) {
        return true;
    }
    // 3. Hardlinked to another distinct rustup-managed tool in the same bin dir
    //    (real `rustc` and `cargo` binaries never share an inode; proxies do).
    for &sibling in RUSTUP_PROXY_SIBLING_TOOLS {
        if sibling == tool {
            continue;
        }
        if let Some(sibling_path) = super::executable_in_dir(bin_dir, sibling) {
            if crate::platform::fs::identity::same_file(candidate, &sibling_path) {
                return true;
            }
        }
    }
    false
}

/// True when `bin_dir` contains rustup proxy binaries — either because `rustup`
/// sits beside `<tool>` in `bin_dir` (`soldr#5766` META-06) OR because the
/// `<tool>` entry itself is a symlink/hardlink to distro `/usr/bin/rustup` or
/// hardlinked to another rustup proxy sibling (`ADV-7-11`).
pub(super) fn is_rustup_proxy_bin_dir(bin_dir: &Path, tool: &str) -> bool {
    if tool == "rustup" {
        return false;
    }
    if super::executable_in_dir(bin_dir, "rustup").is_some() {
        return true;
    }
    super::executable_in_dir(bin_dir, tool)
        .is_some_and(|candidate| is_rustup_proxy_binary(&candidate, bin_dir, tool))
}

pub(super) fn explicit_cargo_home_binary(tool: &str) -> Option<PathBuf> {
    let home = super::non_empty_env_path(crate::core::EnvKey::CargoHome)?;
    // The shared registry home can contain rustup proxies. Give the resolved
    // Rustup context first choice when Soldr supplied this home for storage.
    if super::non_empty_env_path(crate::core::EnvKey::SoldrRegistryCargoHome).as_ref()
        == Some(&home)
    {
        return None;
    }
    let bin_dir = home.join("bin");
    // soldr#5766 (META-06) / ADV-7-11: never return a rustup proxy from
    // `$CARGO_HOME/bin`, including distro-packaged `/usr/bin/rustup` proxies.
    RealToolchainBinary::resolve_in_bin_dir(&bin_dir, tool).map(RealToolchainBinary::into_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adv_7_11_rejects_distro_rustup_symlink_and_hardlinked_proxies() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let distro_bin = tmp.path().join("usr-bin");
        let cargo_home = tmp.path().join("cargo-home");
        let cargo_bin = cargo_home.join("bin");
        std::fs::create_dir_all(&distro_bin).expect("mkdir usr-bin");
        std::fs::create_dir_all(&cargo_bin).expect("mkdir cargo-bin");

        let exe_suffix = std::env::consts::EXE_SUFFIX;
        let distro_rustup = distro_bin.join(format!("rustup{exe_suffix}"));
        std::fs::write(&distro_rustup, b"fake-rustup-binary").expect("write rustup");

        // Case 1: symlink `~/.cargo/bin/rustc -> /usr/bin/rustup` (no rustup in cargo_bin).
        let sym_rustc = cargo_bin.join(format!("rustc{exe_suffix}"));
        if crate::platform::fs::links::create(
            &distro_rustup.to_string_lossy(),
            &sym_rustc,
            false,
        )
        .is_ok()
        {
            let _home = crate::EnvVarGuard::set(crate::core::EnvKey::CargoHome, &cargo_home);
            let _reg = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrRegistryCargoHome);
            assert!(
                is_rustup_proxy_bin_dir(&cargo_bin, "rustc"),
                "ADV-7-11: symlinked rustup proxy must be detected without sibling rustup binary"
            );
            assert_eq!(explicit_cargo_home_binary("rustc"), None);
        }

        // Case 2: hardlinked proxies `~/.cargo/bin/rustc` and `~/.cargo/bin/cargo`
        // sharing one inode (distro rustup proxy layout without `rustup` in cargo_bin).
        let hard_home = tmp.path().join("hard-home");
        let hard_bin = hard_home.join("bin");
        std::fs::create_dir_all(&hard_bin).expect("mkdir hard-bin");
        let hard_rustc = hard_bin.join(format!("rustc{exe_suffix}"));
        let hard_cargo = hard_bin.join(format!("cargo{exe_suffix}"));
        std::fs::write(&hard_rustc, b"proxy-bytes").expect("write hard rustc");
        if std::fs::hard_link(&hard_rustc, &hard_cargo).is_ok() {
            let _home = crate::EnvVarGuard::set(crate::core::EnvKey::CargoHome, &hard_home);
            let _reg = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrRegistryCargoHome);
            assert!(
                is_rustup_proxy_bin_dir(&hard_bin, "rustc"),
                "ADV-7-11: hardlinked rustc/cargo proxy pair must be detected"
            );
            assert_eq!(explicit_cargo_home_binary("rustc"), None);
        }
    }
}

/// Default Cargo registry storage for a resolved toolchain build.
pub(crate) fn build_cargo_home(start_dir: Option<&Path>) -> Option<(PathBuf, &'static str)> {
    if let Some(explicit) = crate::core::toolchain_homes::ToolchainEnv::from_process().cargo_home {
        return Some((explicit.into(), "explicit"));
    }
    if scope::current_scope().is_some() {
        let paths = SoldrPaths::new().ok()?;
        return Some((crate::fetch::managed_cargo_home(&paths), "scope"));
    }
    // Headless invocations can supply a Soldr state root without a user home.
    let Ok(home) = crate::core::user_home_dir() else {
        let paths = SoldrPaths::new().ok()?;
        return Some((crate::fetch::managed_cargo_home(&paths), "managed"));
    };
    // Cargo reads project config using its own config search. Only an
    // ancestor with a .cargo/bin is a project-local home. The search stops
    // before inspecting the user's home, which is host state.
    if let Some(project_bin) =
        start_dir.and_then(|dir| super::find_ancestor_dir_bounded(dir, ".cargo/bin", Some(&home)))
    {
        return Some((project_bin.parent()?.to_path_buf(), "project"));
    }
    Some((home.join(".cargo"), "host"))
}

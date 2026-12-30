//! Soldr-owned effective-wrapper identity mirror (soldr#2545, soldr#5133).
//!
//! Cargo fingerprints the `RUSTC_WRAPPER` executable path; changing it
//! between invocations silently invalidates every otherwise-warm artifact
//! and turns a warm build into a full-workspace recompile with no error.
//! The observed failure was two Soldr generations driving one shared
//! `target/`: each wrote a different versioned shim path and the "hang"
//! before tests was cargo rebuilding the world, twice.
//!
//! `SOLDR_RUSTC_WRAPPER` stays the public policy *input* and is untouched.
//! This module owns the sealed private exact mirror of the *resolved* value:
//! every boundary across `soldr-core`, `soldr-fetch`, `soldr-cli-build`, and
//! `soldr-cli` that sets or clears `RUSTC_WRAPPER` on a child MUST go through
//! these helpers (or [`crate::core::ManagedCommand`]), enforced at compile
//! time by the `ban_direct_rustc_wrapper_env_mutation` Dylint rule.
//!
//! The one sanctioned mid-build mutation is cargo-llvm-cov's documented
//! chained-wrapper protocol (soldr#3504): it points `RUSTC_WRAPPER` at
//! itself, stashes the wrapper it displaced in
//! `__CARGO_LLVM_COV_RUSTC_WRAPPER_PRE_EXISTING`, and execs that wrapper
//! as a chain. The guard recognizes that chain when it resolves back to
//! the mirror instead of calling it drift.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::core::{CommandEnvExt as _, EnvKey, SoldrError};

/// Private exact mirror of the effective `RUSTC_WRAPPER` Soldr resolved.
pub const EFFECTIVE_WRAPPER_ENV: &str = "SOLDR_EFFECTIVE_RUSTC_WRAPPER";

/// Which Soldr path produced the effective wrapper value.
pub const EFFECTIVE_WRAPPER_ORIGIN_ENV: &str = "SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN";

/// cargo-llvm-cov's stash for the `RUSTC_WRAPPER` it displaced before
/// pointing the variable at itself (`src/wrapper.rs` `ENV_PRE_EXISTING`;
/// soldr#3504).
pub const LLVM_COV_PRE_EXISTING_ENV: &str = "__CARGO_LLVM_COV_RUSTC_WRAPPER_PRE_EXISTING";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapperOrigin {
    /// The managed compiler-named multicall shim (the normal cached path).
    SoldrManaged,
    /// A caller-supplied `SOLDR_RUSTC_WRAPPER` override Soldr applied.
    CustomOverride,
    /// The build-from-source cache shim.
    SourceBuild,
    /// Soldr explicitly cleared the wrapper (caching disabled).
    Disabled,
}

impl WrapperOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SoldrManaged => "soldr-managed",
            Self::CustomOverride => "custom-override",
            Self::SourceBuild => "source-build",
            Self::Disabled => "disabled",
        }
    }
}

/// Set `RUSTC_WRAPPER` and its private mirror from the same bytes.
///
/// The single `OsStr` source is the point: no `String` round trip, so
/// non-UTF-8 paths mirror byte-for-byte on Unix.
pub fn set_owned_rustc_wrapper<C: crate::core::CommandEnvExt>(
    command: &mut C,
    wrapper: &OsStr,
    origin: WrapperOrigin,
) {
    command.env_key(EnvKey::RustcWrapper, wrapper);
    command.env_key(EnvKey::SoldrEffectiveRustcWrapper, wrapper);
    command.env_key(EnvKey::SoldrEffectiveRustcWrapperOrigin, origin.as_str());
}

/// Remove `RUSTC_WRAPPER` and the mirror together, recording why.
pub fn remove_owned_rustc_wrapper<C: crate::core::CommandEnvExt>(command: &mut C) {
    command.env_remove_key(EnvKey::RustcWrapper);
    command.env_remove_key(EnvKey::SoldrEffectiveRustcWrapper);
    command.env_key(
        EnvKey::SoldrEffectiveRustcWrapperOrigin,
        WrapperOrigin::Disabled.as_str(),
    );
}

/// Pin an inherited bare `RUSTC_WRAPPER=soldr` (e.g. from the PEP 517 backend)
/// to `current_exe`, keeping any inherited Soldr-owned mirror coherent.
///
/// Returns `true` when `inherited` was bare `soldr` (or `soldr.exe` on Windows)
/// and pinned on `command`.
pub fn pin_caller_bare_soldr_wrapper(
    command: &mut Command,
    inherited: &OsStr,
    current_exe: &Path,
) -> bool {
    let Some(pinned) = pin_bare_soldr_wrapper(inherited, current_exe) else {
        return false;
    };
    if EnvKey::SoldrEffectiveRustcWrapper.get_os().is_some() {
        set_owned_rustc_wrapper(command, pinned.as_os_str(), WrapperOrigin::CustomOverride);
    } else {
        command.env_key(EnvKey::RustcWrapper, pinned);
    }
    true
}

/// Fail closed when Soldr-owned wrapper state drifted (soldr#2545).
///
/// Reads the *process* environment: called at re-entry boundaries where the
/// current process inherited a Soldr-owned lineage. A mirror with no (or a
/// different) `RUSTC_WRAPPER` means something between the owning Soldr and
/// this process mutated exactly the pair this invariant exists to protect —
/// continuing would hand cargo a different wrapper identity and silently
/// recompile the world. Caller-owned or unmirrored environments pass.
/// cargo-llvm-cov's sanctioned chained-wrapper protocol passes too when the
/// chain resolves back to the mirror (soldr#3504).
pub fn assert_inherited_wrapper_coherent(boundary: &str) -> Result<(), SoldrError> {
    let Some(mirror) = EnvKey::SoldrEffectiveRustcWrapper.get_os() else {
        return Ok(());
    };
    let origin = EnvKey::SoldrEffectiveRustcWrapperOrigin
        .var()
        .unwrap_or_else(|_| "<origin missing>".to_string());
    if origin == WrapperOrigin::Disabled.as_str() {
        // A disabled origin leaves no mirror; seeing one anyway is drift.
        return Err(drift_error(boundary, &origin, Some(&mirror), None));
    }
    match EnvKey::RustcWrapper.get_os() {
        Some(actual) if actual == mirror => Ok(()),
        actual => {
            // soldr#3504: cargo-llvm-cov is the one sanctioned mid-build
            // mutation of this pair. When its chain resolves back to the
            // mirror it is not drift; anything else still fails closed.
            let pre_existing = EnvKey::CargoLlvmCovRustcWrapperPreExisting.get_os();
            if llvm_cov_chain_is_coherent(&mirror, actual.as_deref(), pre_existing.as_deref()) {
                return Ok(());
            }
            Err(drift_error(
                boundary,
                &origin,
                Some(&mirror),
                actual.as_deref(),
            ))
        }
    }
}

/// Wrapper sources after validating the owned mirror and sanctioned chains.
/// The mirror remains the effective wrapper when cargo-llvm-cov temporarily
/// installs its own outer wrapper and chains back to the displaced image.
pub fn coherent_wrapper_sources(boundary: &str) -> Result<Vec<OsString>, SoldrError> {
    assert_inherited_wrapper_coherent(boundary)?;
    Ok(EnvKey::SoldrEffectiveRustcWrapper
        .get_os()
        .or_else(|| EnvKey::RustcWrapper.get_os())
        .into_iter()
        .chain(EnvKey::RustcWorkspaceWrapper.get_os())
        .collect())
}

/// Whether a mismatched `RUSTC_WRAPPER`/mirror pair is cargo-llvm-cov's
/// sanctioned chained-wrapper protocol rather than drift (soldr#3504).
fn llvm_cov_chain_is_coherent(
    mirror: &OsStr,
    actual: Option<&OsStr>,
    pre_existing: Option<&OsStr>,
) -> bool {
    let Some(actual) = actual else {
        // A mirror with no `RUSTC_WRAPPER` at all is the original
        // soldr#2545 drift; a lingering stash does not rescue it.
        return false;
    };
    match pre_existing {
        Some(pre_existing) => pre_existing == mirror,
        None => is_cargo_llvm_cov(actual),
    }
}

/// Whether `wrapper` names the cargo-llvm-cov binary: its file stem,
/// with any `.exe`/`.bat` suffix dropped, matched case-insensitively
/// because Windows installs are.
fn is_cargo_llvm_cov(wrapper: &OsStr) -> bool {
    Path::new(wrapper)
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cargo-llvm-cov"))
}

fn drift_error(
    boundary: &str,
    origin: &str,
    mirror: Option<&OsStr>,
    actual: Option<&OsStr>,
) -> SoldrError {
    let show = |value: Option<&OsStr>| {
        value
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| "<unset>".to_string())
    };
    SoldrError::InvalidConfiguration {
        message: format!(
            "soldr-owned RUSTC_WRAPPER identity drifted (observed at {boundary}): \
             {EFFECTIVE_WRAPPER_ENV}={} ({EFFECTIVE_WRAPPER_ORIGIN_ENV}={origin}) but \
             RUSTC_WRAPPER={}. Cargo fingerprints the wrapper path, so continuing \
             would silently invalidate every warm artifact and recompile the \
             workspace (soldr#2545). Fix whatever mutated one of the pair without \
             the other; Soldr never does.",
            show(mirror),
            show(actual),
        ),
    }
}

/// Resolve a caller-owned `RUSTC_WRAPPER` spelled as the bare name `soldr`
/// to this process's own image.
pub fn pin_bare_soldr_wrapper(inherited: &OsStr, current_exe: &Path) -> Option<PathBuf> {
    let bare = inherited == OsStr::new("soldr")
        || (crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows
            && inherited.eq_ignore_ascii_case("soldr.exe"));
    bare.then(|| current_exe.to_path_buf())
}

/// Owned-state view for callers that only need to report identity.
pub fn inherited_identity() -> Option<(OsString, String)> {
    let mirror = EnvKey::SoldrEffectiveRustcWrapper.get_os()?;
    let origin = EnvKey::SoldrEffectiveRustcWrapperOrigin.var().ok()?;
    Some((mirror, origin))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_pairs(command: &Command) -> Vec<(String, Option<OsString>)> {
        command
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(OsString::from)))
            .collect()
    }

    #[test]
    fn set_updates_wrapper_and_mirror_byte_for_byte() {
        let mut command = Command::new("true");
        let path = OsString::from("/root/.soldr/v9.9.9/shims/rustc");
        set_owned_rustc_wrapper(&mut command, &path, WrapperOrigin::SoldrManaged);
        let envs = env_pairs(&command);
        let get = |name: &str| {
            envs.iter()
                .find(|(k, _)| k == name)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(get("RUSTC_WRAPPER"), Some(path.clone()));
        assert_eq!(get(EFFECTIVE_WRAPPER_ENV), Some(path));
        assert_eq!(
            get(EFFECTIVE_WRAPPER_ORIGIN_ENV),
            Some(OsString::from("soldr-managed"))
        );
    }

    #[test]
    fn remove_clears_both_and_records_disabled() {
        let mut command = Command::new("true");
        set_owned_rustc_wrapper(
            &mut command,
            OsStr::new("/x/rustc"),
            WrapperOrigin::SoldrManaged,
        );
        remove_owned_rustc_wrapper(&mut command);
        let envs = env_pairs(&command);
        let get = |name: &str| {
            envs.iter()
                .rev()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("RUSTC_WRAPPER"), Some(None), "removed, not just unset");
        assert_eq!(get(EFFECTIVE_WRAPPER_ENV), Some(None));
        assert_eq!(
            get(EFFECTIVE_WRAPPER_ORIGIN_ENV).flatten(),
            Some(OsString::from("disabled"))
        );
    }

    #[test]
    fn bare_soldr_wrapper_pins_to_current_image() {
        let exe = Path::new("/home/u/.venv/bin/soldr");
        assert_eq!(
            pin_bare_soldr_wrapper(OsStr::new("soldr"), exe),
            Some(exe.to_path_buf())
        );
    }

    #[test]
    fn pin_caller_bare_soldr_wrapper_updates_mirror_even_when_origin_missing() {
        let _lock = crate::test_util::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let exe = Path::new("/home/u/.venv/bin/soldr");
        let _mirror = crate::test_util::ScopedEnv::set(
            EnvKey::SoldrEffectiveRustcWrapper,
            "/old/shims/rustc",
        );
        let _origin = crate::test_util::ScopedEnv::remove(EnvKey::SoldrEffectiveRustcWrapperOrigin);
        let mut command = Command::new("true");
        assert!(pin_caller_bare_soldr_wrapper(
            &mut command,
            OsStr::new("soldr"),
            exe
        ));
        let envs = env_pairs(&command);
        let get = |name: &str| {
            envs.iter()
                .rev()
                .find(|(k, _)| k == name)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(get("RUSTC_WRAPPER"), Some(exe.as_os_str().to_owned()));
        assert_eq!(get(EFFECTIVE_WRAPPER_ENV), Some(exe.as_os_str().to_owned()));
        assert_eq!(
            get(EFFECTIVE_WRAPPER_ORIGIN_ENV),
            Some(OsString::from("custom-override"))
        );
    }

    #[test]
    fn other_wrappers_are_left_to_the_caller() {
        let exe = Path::new("/home/u/.venv/bin/soldr");
        for wrapper in ["/opt/build-env/bin/soldr", "sccache", "soldr-ci", ""] {
            assert_eq!(
                pin_bare_soldr_wrapper(OsStr::new(wrapper), exe),
                None,
                "{wrapper:?} must not be rewritten"
            );
        }
    }

    const MIRROR: &str = "/home/u/.soldr/0.9.30/shims/rustc";
    const LLVM_COV: &str = "/home/u/.cargo/bin/cargo-llvm-cov";
    const OTHER: &str = "/some/other/versioned/shims/rustc";

    #[test]
    fn llvm_cov_chain_resolving_back_to_the_mirror_is_accepted() {
        assert!(llvm_cov_chain_is_coherent(
            OsStr::new(MIRROR),
            Some(OsStr::new(LLVM_COV)),
            Some(OsStr::new(MIRROR)),
        ));
        assert!(llvm_cov_chain_is_coherent(
            OsStr::new(MIRROR),
            Some(OsStr::new(OTHER)),
            Some(OsStr::new(MIRROR)),
        ));
        assert!(llvm_cov_chain_is_coherent(
            OsStr::new(MIRROR),
            Some(OsStr::new(LLVM_COV)),
            None,
        ));
    }

    #[test]
    fn wrapper_drift_without_a_coherent_chain_is_rejected() {
        assert!(!llvm_cov_chain_is_coherent(
            OsStr::new(MIRROR),
            Some(OsStr::new(LLVM_COV)),
            Some(OsStr::new(OTHER)),
        ));
        assert!(!llvm_cov_chain_is_coherent(
            OsStr::new(MIRROR),
            Some(OsStr::new(OTHER)),
            Some(OsStr::new(OTHER)),
        ));
        assert!(!llvm_cov_chain_is_coherent(
            OsStr::new(MIRROR),
            Some(OsStr::new(OTHER)),
            None,
        ));
        assert!(!llvm_cov_chain_is_coherent(
            OsStr::new(MIRROR),
            None,
            Some(OsStr::new(MIRROR)),
        ));
        assert!(!llvm_cov_chain_is_coherent(OsStr::new(MIRROR), None, None));
    }

    #[test]
    fn chain_head_recognizes_cargo_llvm_cov_binary_name() {
        for path in [
            LLVM_COV,
            "cargo-llvm-cov",
            "cargo-llvm-cov.exe",
            "/c/Users/u/.cargo/bin/cargo-llvm-cov.exe",
        ] {
            assert!(
                is_cargo_llvm_cov(OsStr::new(path)),
                "{path} must be recognized as cargo-llvm-cov"
            );
        }
        for path in [
            OTHER,
            "/w/sccache",
            "/shims/rustc",
            "cargo-llvm-cov-nextest",
        ] {
            assert!(
                !is_cargo_llvm_cov(OsStr::new(path)),
                "{path} must not be recognized as cargo-llvm-cov"
            );
        }
    }
}

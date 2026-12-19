//! Detect a codegen backend the caller already chose through Cargo's flags.
//!
//! Soldr no longer edits Cargo's flags to select Forge (soldr#5173): a
//! RUSTFLAGS entry changes `-C metadata` and the fingerprint of every unit,
//! build scripts and proc-macros included, so Forge and LLVM builds shared
//! nothing. The wrapper adds the plugin to code-generating units only, and
//! the unit's dep-info carries the backend identity (see `codegen.rs`).
//! What remains here is refusing to fight a backend chosen in RUSTFLAGS,
//! `CARGO_*RUSTFLAGS` or `.cargo/config.toml`.
use crate::core::{EnvFamily, EnvKey, SoldrError};
use std::{ffi::OsString, process::Command};

fn names_backend(value: &toml::Value, host: &str) -> bool {
    let build = value
        .get("build")
        .and_then(|b| b.get("rustflags"))
        .is_some_and(|flags| flags.to_string().contains("codegen-backend"));
    let target = value
        .get("target")
        .and_then(toml::Value::as_table)
        .is_some_and(|targets| {
            targets.iter().any(|(key, target)| {
                (key == host || key.starts_with("cfg("))
                    && target
                        .get("rustflags")
                        .is_some_and(|flags| flags.to_string().contains("codegen-backend"))
            })
        });
    build || target
}

fn effective(command: &Command, name: &str, inherited: Option<OsString>) -> Option<OsString> {
    command
        .get_envs()
        .find(|(key, _)| *key == name)
        .map(|(_, v)| v.map(ToOwned::to_owned))
        .unwrap_or(inherited)
}

/// Whether the caller's Cargo flags already select a codegen backend.
///
/// Follows Cargo's precedence: `CARGO_ENCODED_RUSTFLAGS`, then `RUSTFLAGS`,
/// replace every other source; otherwise target and build flags apply.
pub(super) fn explicit_backend(command: &Command, host: &str) -> Result<bool, SoldrError> {
    let mentions = |value: &OsString| value.to_string_lossy().contains("codegen-backend");
    for key in [EnvKey::CargoEncodedRustflags, EnvKey::Rustflags] {
        if let Some(value) = effective(command, key.name(), key.get_os()) {
            return Ok(mentions(&value));
        }
    }
    let target = EnvFamily::CargoTargetRustflags.target(host);
    let build = EnvKey::CargoBuildRustflags;
    if [
        effective(command, target.name(), target.get_os()),
        effective(command, build.name(), build.get_os()),
    ]
    .iter()
    .flatten()
    .any(mentions)
    {
        return Ok(true);
    }
    for file in crate::trampoline::discover_cargo_config_files(&std::env::current_dir()?) {
        let text = std::fs::read_to_string(file)?;
        if toml::from_str(&text).is_ok_and(|value| names_backend(&value, host)) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::CommandEnvExt;

    #[test]
    fn config_backends_are_found_in_build_exact_and_cfg_tables() {
        let host = "x86_64-unknown-linux-gnu";
        let parse = |text: &str| toml::from_str::<toml::Value>(text).unwrap();
        assert!(!names_backend(
            &parse(
                r#"[target.'cfg(target_os = "linux")']
rustflags=["--cfg","project_specific"]"#
            ),
            host
        ));
        assert!(names_backend(
            &parse(
                r#"[build]
rustflags="-Zcodegen-backend=my_backend""#
            ),
            host
        ));
        assert!(names_backend(
            &parse(
                r#"[target.x86_64-unknown-linux-gnu]
rustflags=["-Zcodegen-backend=cranelift"]"#
            ),
            host
        ));
        assert!(!names_backend(
            &parse(
                r#"[target.aarch64-unknown-linux-gnu]
rustflags=["-Zcodegen-backend=cranelift"]"#
            ),
            host
        ));
    }

    /// soldr#5173: selecting Forge leaves the caller's flags untouched.
    #[test]
    fn environment_backends_are_explicit_and_flags_are_not_rewritten() {
        let mut cmd = Command::new("unused");
        cmd.env_key(EnvKey::CargoEncodedRustflags, "--cfg\x1fwith_spaces");
        assert!(!explicit_backend(&cmd, "x86_64-unknown-linux-gnu").unwrap());
        assert_eq!(
            effective(&cmd, EnvKey::CargoEncodedRustflags.name(), None).unwrap(),
            "--cfg\x1fwith_spaces"
        );
        let mut cmd = Command::new("unused");
        cmd.env_key(EnvKey::CargoEncodedRustflags, "-Zcodegen-backend=cranelift");
        assert!(explicit_backend(&cmd, "x86_64-unknown-linux-gnu").unwrap());
    }
}

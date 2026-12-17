//! Keep Cargo in charge of merging flags. A global RUSTFLAGS override would
//! discard project flags, including Soldr's own --cfg tokio_unstable.
use crate::core::{
    CommandEnvExt, CommandTargetEnvExt, EnvFamily, EnvKey, SoldrError, TargetEnvKey,
};
use std::{ffi::OsString, process::Command};

#[derive(Debug, Default)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
struct Config {
    exact: bool,
    conditional: bool,
    build: bool,
    explicit: bool,
}

impl Config {
    fn include(&mut self, value: &toml::Value, host: &str) {
        if let Some(build) = value.get("build").and_then(|b| b.get("rustflags")) {
            self.build = true;
            self.explicit |= build.to_string().contains("codegen-backend");
        }
        if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
            for (key, target) in targets {
                if let Some(flags) = target.get("rustflags") {
                    if key == host || key.starts_with("cfg(") {
                        self.exact |= key == host;
                        self.conditional |= key.starts_with("cfg(");
                        self.explicit |= flags.to_string().contains("codegen-backend");
                    }
                }
            }
        }
    }
}

pub(super) enum Flags {
    Global(EnvKey, OsString),
    Target(TargetEnvKey, OsString),
    Build(OsString),
    Explicit,
    Ambiguous,
}

fn effective(command: &Command, name: &str, inherited: Option<OsString>) -> Option<OsString> {
    command
        .get_envs()
        .find(|(key, _)| *key == name)
        .map(|(_, v)| v.map(ToOwned::to_owned))
        .unwrap_or(inherited)
}

impl Flags {
    pub(super) fn resolve(command: &Command, host: &str) -> Result<Self, SoldrError> {
        for key in [EnvKey::CargoEncodedRustflags, EnvKey::Rustflags] {
            if let Some(value) = effective(command, key.name(), key.get_os()) {
                return Ok(if value.to_string_lossy().contains("codegen-backend") {
                    Self::Explicit
                } else {
                    Self::Global(key, value)
                });
            }
        }
        let mut cfg = Config::default();
        for file in crate::trampoline::discover_cargo_config_files(&std::env::current_dir()?) {
            let text = std::fs::read_to_string(file)?;
            if let Ok(value) = toml::from_str(&text) {
                cfg.include(&value, host);
            }
        }
        let target = EnvFamily::CargoTargetRustflags.target(host);
        let target_value = effective(command, target.name(), target.get_os());
        let build = EnvKey::CargoBuildRustflags;
        let build_value = effective(command, build.name(), build.get_os());
        if cfg.explicit
            || [target_value.as_ref(), build_value.as_ref()]
                .into_iter()
                .flatten()
                .any(|v| v.to_string_lossy().contains("codegen-backend"))
        {
            return Ok(Self::Explicit);
        }
        if cfg.exact || target_value.is_some() {
            return Ok(Self::Target(target, target_value.unwrap_or_default()));
        }
        if cfg.conditional {
            // A forced target flag would hide build.rustflags if no cfg matches.
            if cfg.build || build_value.is_some() {
                return Ok(Self::Ambiguous);
            }
            return Ok(Self::Target(target, OsString::new()));
        }
        Ok(Self::Build(build_value.unwrap_or_default()))
    }

    pub(super) fn apply(self, command: &mut Command, digest: &str) {
        let append = |mut value: OsString, sep: &str| {
            if !value.is_empty() {
                value.push(sep);
            }
            value.push(format!("--cfg=soldr_forge_{digest}"));
            value
        };
        match self {
            Self::Global(key, value) => {
                command.env_key(
                    key,
                    append(
                        value,
                        if key == EnvKey::CargoEncodedRustflags {
                            "\x1f"
                        } else {
                            " "
                        },
                    ),
                );
            }
            Self::Build(value) => {
                command.env_key(EnvKey::CargoBuildRustflags, append(value, " "));
            }
            Self::Target(key, value) => {
                command.env_target(&key, append(value, " "));
            }
            Self::Explicit | Self::Ambiguous => unreachable!("caller checked flag compatibility"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguish_cfg_from_exact_target_and_build_flags() {
        let mut cfg = Config::default();
        let host = "x86_64-unknown-linux-gnu";
        cfg.include(
            &toml::from_str(
                r#"[target.'cfg(target_os = "linux")']
rustflags=["--cfg","project_specific"]"#,
            )
            .unwrap(),
            host,
        );
        assert!(cfg.conditional && !cfg.exact && !cfg.build);
        cfg.include(
            &toml::from_str(
                r#"[target.x86_64-unknown-linux-gnu]
rustflags=["--cfg=another"]
[build]
rustflags="-Zcodegen-backend=my_backend""#,
            )
            .unwrap(),
            host,
        );
        assert!(cfg.exact && cfg.build && cfg.explicit);
    }
    #[test]
    fn encoded_flags_are_appended_without_retokenizing() {
        let mut cmd = Command::new("unused");
        let key = EnvKey::CargoEncodedRustflags;
        cmd.env_key(key, "--cfg\x1fwith_spaces=\"one two\"");
        Flags::resolve(&cmd, "x86_64-unknown-linux-gnu")
            .unwrap()
            .apply(&mut cmd, "abc");
        assert_eq!(
            effective(&cmd, key.name(), None).unwrap(),
            "--cfg\x1fwith_spaces=\"one two\"\x1f--cfg=soldr_forge_abc"
        );
    }
}

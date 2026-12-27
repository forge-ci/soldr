//! Standard-library view of the canonical Soldr registry for bootstrap code.
//! Build scripts run before soldr-core exists, and soldr-core depends on
//! soldr-platform. Expand the same table here without the schema machinery.

use std::ffi::{OsStr, OsString};
use std::process::Command;

macro_rules! env_keys {
    ($($key:ident = $name:literal : $kind:ident $(= $default:literal)?,
       $owner:ident, $visibility:ident, $help:literal;)*) => {
        #[derive(Clone, Copy)]
        pub(crate) enum EnvKey { $($key,)* }

        impl EnvKey {
            pub(crate) const fn name(self) -> &'static str {
                match self { $(Self::$key => $name,)* }
            }
        }
    };
}

include!("../../soldr-core/src/core/env_keys.rs");

impl EnvKey {
    pub(crate) fn var(self) -> Result<String, std::env::VarError> {
        std::env::var(self.name())
    }

    pub(crate) fn get_os(self) -> Option<OsString> {
        std::env::var_os(self.name())
    }

    pub(crate) fn set_on(self, command: &mut Command, value: impl AsRef<OsStr>) -> &mut Command {
        command.env(self.name(), value)
    }

    #[cfg(test)]
    pub(crate) fn set_on_spec(
        self,
        spec: kernal_api::SpawnSpec,
        value: &str,
    ) -> kernal_api::SpawnSpec {
        spec.env(self.name(), value)
    }
}

/// Clear all inherited environment variables on `command` (boundary adapter for
/// `ops::EnvPolicy::Clean`).
pub(crate) fn clear_command_env(command: &mut Command) {
    command.env_clear();
}

/// Set one validated environment variable on `command` (boundary adapter for
/// `ops::EnvPolicy`).
pub(crate) fn set_command_env(
    command: &mut Command,
    key: impl AsRef<OsStr>,
    value: impl AsRef<OsStr>,
) {
    command.env(key, value);
}

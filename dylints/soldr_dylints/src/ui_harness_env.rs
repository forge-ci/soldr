//! Standard-library view of the canonical Soldr env registry for `soldr_dylints`
//! UI test harness (`soldr#5466`). Mirrors `soldr-platform/src/bootstrap_env.rs`
//! so the standalone nightly lint crate never touches raw string env names.

use std::ffi::{OsStr, OsString};

macro_rules! env_keys {
    ($($key:ident = $name:literal : $kind:ident $(= $default:literal)?,
       $owner:ident, $visibility:ident, $help:literal;)*) => {
        #[allow(dead_code)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum EnvKey { $($key,)* }

        impl EnvKey {
            pub(crate) const fn name(self) -> &'static str {
                match self { $(Self::$key => $name,)* }
            }
        }
    };
}

include!("../../../crates/soldr-core/src/core/env_keys.rs");

impl EnvKey {
    pub(crate) fn var(self) -> Result<String, std::env::VarError> {
        std::env::var(self.name())
    }

    pub(crate) fn get_os(self) -> Option<OsString> {
        std::env::var_os(self.name())
    }

    pub(crate) fn set_process_var(self, value: impl AsRef<OsStr>) {
        // SAFETY: Only called once during `OnceLock` initialization under the UI test mutex.
        unsafe {
            std::env::set_var(self.name(), value);
        }
    }
}

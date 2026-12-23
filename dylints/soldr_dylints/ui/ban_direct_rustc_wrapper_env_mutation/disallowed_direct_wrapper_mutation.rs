use std::ffi::OsStr;
use std::process::Command;

const EFFECTIVE_WRAPPER_ENV: &str = "SOLDR_EFFECTIVE_RUSTC_WRAPPER";

#[derive(Clone, Copy)]
enum EnvKey {
    RustcWrapper,
    SoldrEffectiveRustcWrapper,
    SoldrEffectiveRustcWrapperOrigin,
}

impl EnvKey {
    fn name(self) -> &'static str {
        match self {
            Self::RustcWrapper => "RUSTC_WRAPPER",
            Self::SoldrEffectiveRustcWrapper => "SOLDR_EFFECTIVE_RUSTC_WRAPPER",
            Self::SoldrEffectiveRustcWrapperOrigin => "SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN",
        }
    }
}

trait CommandEnvExt {
    fn env_key(&mut self, key: EnvKey, val: &str) -> &mut Self;
    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self;
}

impl CommandEnvExt for Command {
    fn env_key(&mut self, _key: EnvKey, _val: &str) -> &mut Self {
        self
    }

    fn env_remove_key(&mut self, _key: EnvKey) -> &mut Self {
        self
    }
}

struct ManagedCommand(Command);

impl ManagedCommand {
    fn env_remove_key(&mut self, _key: EnvKey) -> &mut Self {
        self
    }
}

fn main() {
    let mut cmd = Command::new("cargo");
    cmd.env_remove_key(EnvKey::RustcWrapper);
    cmd.env_key(EnvKey::SoldrEffectiveRustcWrapper, "/tmp/shim");
    cmd.env_key(EnvKey::SoldrEffectiveRustcWrapperOrigin, "disabled");
    cmd.env_remove("RUSTC_WRAPPER");
    cmd.env_remove(OsStr::new("RUSTC_WRAPPER"));
    cmd.env_remove(EnvKey::RustcWrapper.name());
    cmd.env_remove(EFFECTIVE_WRAPPER_ENV);
    CommandEnvExt::env_remove_key(&mut cmd, EnvKey::RustcWrapper);
    let mut managed = ManagedCommand(cmd);
    managed.env_remove_key(EnvKey::RustcWrapper);
}

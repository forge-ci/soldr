use std::process::Command;

#[derive(Clone, Copy)]
enum EnvKey {
    RustcWrapper,
    SoldrEffectiveRustcWrapper,
    SoldrPorcelain,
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

fn main() {
    let mut cmd = Command::new("cargo");
    cmd.env_remove_key(EnvKey::SoldrPorcelain);
    cmd.env("OTHER_VAR", "1");
    let _ = (EnvKey::RustcWrapper, EnvKey::SoldrEffectiveRustcWrapper);
}

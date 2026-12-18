//! Select the backend once per Cargo command. Cargo sees a content fingerprint,
//! while only code-generating rustc units receive the unstable plugin option.
use crate::core::{CommandEnvExt, EnvKey, SoldrError, SoldrPaths, TargetTriple};
use std::{borrow::Cow, path::Path, process::Command, time::Duration};

fn fallback(mode: &str, reason: &str) -> Result<bool, SoldrError> {
    if mode == "forge" {
        return Err(SoldrError::Other(format!(
            "Forge unavailable: {reason}. Select SOLDR_CODEGEN_BACKEND=llvm to use LLVM."
        )));
    }
    eprintln!("soldr: info: codegen backend=llvm ({reason})");
    Ok(false)
}

fn candidate(mode: &str, verb: &str, host: &str, args: &[String]) -> Result<bool, SoldrError> {
    match mode {
        "auto" | "forge" => {}
        "llvm" => return fallback(mode, "explicit selection"),
        _ => {
            return Err(SoldrError::Other(format!(
                "invalid SOLDR_CODEGEN_BACKEND={mode}, expected auto, forge or llvm"
            )))
        }
    }
    if !matches!(
        verb,
        "build" | "test" | "nextest" | "bench" | "run" | "rustc" | "install"
    ) {
        return Ok(false);
    }
    match host {
        "x86_64-unknown-linux-gnu" | "aarch64-unknown-linux-gnu" => {}
        // Plugins are published, but `auto` keeps LLVM here until a native
        // Forge vs LLVM evaluation backs flipping it (soldr#5161).
        "aarch64-apple-darwin" if mode == "forge" => {}
        "aarch64-apple-darwin" => {
            return fallback(
                mode,
                &format!("Forge on {host} is opt-in; set SOLDR_CODEGEN_BACKEND=forge"),
            );
        }
        // The plugin is published, but upstream gates this target behind
        // FORGE_EXPERIMENTAL_WINDOWS; Soldr does not opt users in (soldr#5161).
        "x86_64-pc-windows-msvc" => {
            return fallback(mode, &format!("Forge marks {host} experimental upstream"));
        }
        _ => return fallback(mode, &format!("no Forge plugin for {host}")),
    }
    let target = soldr_core::cargo_args::cargo_target_triple(args, host);
    if target != host {
        return fallback(
            mode,
            &format!("unsupported Forge target {target} on {host}"),
        );
    }
    Ok(true)
}

#[path = "codegen_flags.rs"]
mod flags;
use flags::Flags;

pub(crate) async fn configure(
    command: &mut Command,
    paths: &SoldrPaths,
    rustc: &Path,
    verb: &str,
    args: &[String],
    managed: bool,
) -> Result<(), SoldrError> {
    command.env_remove_key(EnvKey::SoldrForgePlugin);
    let mode = EnvKey::SoldrCodegenBackend
        .var()
        .unwrap_or_else(|_| "auto".into());
    let host = TargetTriple::host()?.triple();
    if !candidate(&mode, verb, &host, args)? {
        return Ok(());
    }
    if !managed {
        return fallback(&mode, "requires the managed Soldr rustc wrapper").map(drop);
    }
    let flags = Flags::resolve(command, &host)?;
    if matches!(flags, Flags::Ambiguous) {
        return fallback(
            &mode,
            "mixed conditional and build flags must be resolved by Cargo",
        )
        .map(drop);
    }
    if matches!(flags, Flags::Explicit)
        || args
            .iter()
            .take_while(|x| *x != "--")
            .any(|arg| arg.contains("codegen-backend"))
    {
        if mode != "auto" {
            return Err(SoldrError::Other(
                "explicit rustc codegen backend conflicts with Forge".into(),
            ));
        }
        eprintln!("soldr: info: preserving explicit rustc codegen backend");
        return Ok(());
    }
    let output = crate::core::command_output_with_timeout_duration(
        Command::new(rustc).arg("-vV"),
        "Forge compiler identity",
        Duration::from_secs(10),
    )?;
    let version = String::from_utf8_lossy(&output.stdout);
    let field = |key: &str| version.lines().find_map(|line| line.strip_prefix(key));
    if !output.status.success() || field("host: ") != Some(&host) {
        return fallback(&mode, "incompatible compiler host").map(drop);
    }
    let commit = field("commit-hash: ").unwrap_or("unknown");
    let Some((path, digest)) = crate::fetch::forge::resolve(paths, &host, commit).await? else {
        return fallback(
            &mode,
            &format!("no installed or catalogued Forge plugin for rustc {commit} on {host}"),
        )
        .map(drop);
    };
    let stable = !version.contains("nightly");
    if stable && EnvKey::RustcBootstrap.get_os().is_some() {
        return fallback(&mode, "respecting existing RUSTC_BOOTSTRAP").map(drop);
    }
    flags.apply(command, &digest);
    command.env_key(
        EnvKey::SoldrForgePlugin,
        format!(
            "{}:{}",
            if stable { "stable" } else { "nightly" },
            path.display()
        ),
    );
    eprintln!("soldr: info: codegen backend=forge ({mode}, {host}, rustc {commit}, plugin sha256={digest})");
    Ok(())
}

fn codegen_unit(args: &[String]) -> bool {
    args.iter().any(|a| {
        a.starts_with("--emit=")
            && a.split(['=', ','])
                .any(|s| matches!(s, "link" | "obj" | "asm"))
    }) && !args.iter().any(|a| {
        matches!(
            a.as_str(),
            "proc-macro" | "--crate-type=proc-macro" | "build_script_build"
        ) || a.starts_with("build_script_")
            || a.contains("codegen-backend")
    })
}

// cc-rs understands "wrapper compiler". Forge passes the entire value
// to Command::new, so unwrap Soldr's native driver only inside rustc.
fn assembler_driver(cc: &str) -> Option<&str> {
    cc.rsplit_once("/zccache-soldr ").map(|(_, driver)| driver)
}

pub(crate) fn inject(args: Cow<'_, [String]>) -> Cow<'_, [String]> {
    let Ok(plugin) = EnvKey::SoldrForgePlugin.var() else {
        return args;
    };
    let Some((channel, path)) = plugin.split_once(':') else {
        return args;
    };
    let Some(digest) = Path::new(path)
        .parent()
        .and_then(Path::file_name)
        .and_then(|p| p.to_str())
        .and_then(|p| p.rsplit('-').next())
    else {
        return args;
    };
    if !codegen_unit(&args)
        || !args
            .iter()
            .any(|a| a.strip_prefix("--cfg=soldr_forge_") == Some(digest))
    {
        return args;
    }
    let Some(name) = args
        .windows(2)
        .find(|w| w[0] == "--crate-name")
        .map(|w| w[1].clone())
    else {
        return args;
    };
    let mut result = args.into_owned();
    if channel == "stable" {
        EnvKey::RustcBootstrap.set_var(name);
        result.push("-Zallow-features=".into());
    }
    if let Ok(cc) = EnvKey::Cc.var() {
        if let Some(driver) = assembler_driver(&cc) {
            EnvKey::Cc.set_var(driver);
        }
    }
    result.push(format!("-Zcodegen-backend={path}"));
    Cow::Owned(result)
}

#[cfg(test)]
#[path = "codegen_tests.rs"]
mod tests;

//! Select the backend once per Cargo command; apply it per rustc unit.
//!
//! Only code-generating units for the host receive the unstable plugin
//! option. Build scripts and proc-macros keep rustc's own backend, so their
//! output, Cargo metadata and cache keys are the same under Forge and LLVM,
//! and a plugin bump does not touch them (soldr#5173). Cargo must still never
//! treat a unit built by one backend as fresh for the other, so the wrapper
//! records the backend in each code-generating unit's dep-info as an
//! `env-dep` on `SOLDR_CODEGEN_IDENTITY`, which Cargo fingerprints for that
//! unit alone.
use crate::core::{
    CodegenBackend, CommandEnvExt, EnvKey, NormalizedPath, SoldrError, SoldrPaths, TargetTriple,
};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

fn fallback(mode: CodegenBackend, reason: &str) -> Result<bool, SoldrError> {
    if mode == CodegenBackend::Forge {
        return Err(SoldrError::Other(format!(
            "Forge unavailable: {reason}. Select SOLDR_CODEGEN_BACKEND=llvm to use LLVM."
        )));
    }
    eprintln!("soldr: info: codegen backend=llvm ({reason})");
    Ok(false)
}

fn candidate(mode: &str, verb: &str, host: &str, args: &[String]) -> Result<bool, SoldrError> {
    let backend = CodegenBackend::parse(mode).ok_or_else(|| {
        SoldrError::Other(format!(
            "invalid SOLDR_CODEGEN_BACKEND={mode}, expected auto, forge or llvm"
        ))
    })?;
    if backend == CodegenBackend::Llvm {
        return fallback(backend, "explicit selection");
    }
    // `soldr cook` runs `cargo chef cook`; it selects like the build after it,
    // or every cooked code-generating unit is rebuilt by that build.
    // `clippy` and `check` also compile host `[build-dependencies]` libraries
    // (such as `kernal_api` for `soldr-fetch/build.rs`) with `--emit=...,link`;
    // selecting the same backend keeps those units fresh into `nextest-compile`
    // / `build` while leaving metadata-only units untouched (`codegen_unit`
    // requires `link`/`obj`/`asm`, soldr#5671).
    let cook = verb == "chef" && args.first().is_some_and(|a| a == "cook");
    if !cook
        && !matches!(
            verb,
            "build"
                | "check"
                | "clippy"
                | "test"
                | "nextest"
                | "bench"
                | "run"
                | "rustc"
                | "install"
        )
    {
        return Ok(false);
    }
    match TargetTriple::from_triple(host) {
        Ok(TargetTriple::X86_64_UNKNOWN_LINUX_GNU | TargetTriple::AARCH64_UNKNOWN_LINUX_GNU) => {}
        // Plugins are published, but `auto` keeps LLVM here: optimized Forge
        // builds have no variable debug info for lldb (soldr#5165).
        Ok(TargetTriple::AARCH64_APPLE_DARWIN) if backend == CodegenBackend::Forge => {}
        Ok(TargetTriple::AARCH64_APPLE_DARWIN) => {
            return fallback(
                backend,
                &format!("Forge on {host} is opt-in; set SOLDR_CODEGEN_BACKEND=forge"),
            );
        }
        // The plugin is published, but upstream gates this target behind
        // FORGE_EXPERIMENTAL_WINDOWS; Soldr does not opt users in (soldr#5161).
        Ok(TargetTriple::X86_64_PC_WINDOWS_MSVC) => {
            return fallback(
                backend,
                &format!("Forge marks {host} experimental upstream"),
            );
        }
        _ => return fallback(backend, &format!("no Forge plugin for {host}")),
    }
    let target = soldr_core::cargo_args::cargo_target_triple(args, host);
    if target != host {
        return fallback(
            backend,
            &format!("unsupported Forge target {target} on {host}"),
        );
    }
    Ok(true)
}

/// Whether this host's glibc can load the plugin. An old one, such as in a
/// manylinux_2_28 container, cannot, and then rustc fails on every unit.
fn plugin_loads(
    backend: CodegenBackend,
    plugin: &crate::fetch::forge::Plugin,
    host_glibc: Option<&str>,
) -> Result<bool, SoldrError> {
    let Some(host) = host_glibc.and_then(crate::fetch::forge::GlibcVersion::parse) else {
        return Ok(true);
    };
    match plugin.needs_newer_glibc_than(host) {
        Some(required) => fallback(
            backend,
            &format!("the Forge plugin needs glibc {required} and this host has {host}"),
        ),
        None => Ok(true),
    }
}

#[path = "codegen_flags.rs"]
mod flags;

pub(crate) async fn configure(
    command: &mut Command,
    paths: &SoldrPaths,
    rustc: &Path,
    verb: &str,
    args: &[String],
    managed: bool,
) -> Result<(), SoldrError> {
    command.env_remove_key(EnvKey::SoldrForgePlugin);
    command.env_remove_key(EnvKey::SoldrCodegenIdentity);
    let mode = EnvKey::SoldrCodegenBackend
        .var()
        .unwrap_or_else(|_| CodegenBackend::Auto.as_str().into());
    let host = TargetTriple::host()?.triple();
    if !candidate(&mode, verb, &host, args)? {
        return Ok(());
    }
    let backend = CodegenBackend::parse(&mode).unwrap_or(CodegenBackend::Auto);
    if !managed {
        return fallback(backend, "requires the managed Soldr rustc wrapper").map(drop);
    }
    if flags::explicit_backend(command, &host)?
        || args
            .iter()
            .take_while(|x| *x != "--")
            .any(|arg| arg.contains("codegen-backend"))
    {
        if backend != CodegenBackend::Auto {
            return Err(SoldrError::Other(
                "explicit rustc codegen backend conflicts with Forge".into(),
            ));
        }
        eprintln!("soldr: info: preserving explicit rustc codegen backend");
        return Ok(());
    }
    let info = match crate::core::tools::rustc::Rustc::with_options(
        crate::core::tools::rustc::RustcOptions {
            executable: crate::core::tools::rustc::RustcExecutable::Path(rustc),
            deadline: crate::core::tools::rustc::RustcDeadline::Custom(Duration::from_secs(10)),
            ..crate::core::tools::rustc::RustcOptions::default()
        },
    )
    .verbose_version()
    .await
    {
        Ok(info) => info,
        Err(crate::core::tools::rustc::RustcError::Run(err)) => return Err(err),
        Err(_) => return fallback(backend, "incompatible compiler host").map(drop),
    };
    if info.host.as_deref() != Some(host.as_str()) {
        return fallback(backend, "incompatible compiler host").map(drop);
    }
    let commit = info.commit_hash.as_deref().unwrap_or("unknown");
    let pins = pin_set(project_dir(command, args).as_path())?;
    let Some(plugin) = crate::fetch::forge::resolve(paths, &pins, &host, commit).await? else {
        return fallback(
            backend,
            &format!("no installed or catalogued Forge plugin for rustc {commit} on {host}"),
        )
        .map(drop);
    };
    let host_glibc = crate::platform::host::facts::glibc_version();
    if !plugin_loads(backend, &plugin, host_glibc.as_deref())? {
        return Ok(());
    }
    let crate::fetch::forge::Plugin { path, digest, .. } = plugin;
    let stable = !info.is_nightly();
    if stable && EnvKey::RustcBootstrap.get_os().is_some() {
        return fallback(backend, "respecting existing RUSTC_BOOTSTRAP").map(drop);
    }
    command.env_key(EnvKey::SoldrCodegenIdentity, format!("forge:{digest}"));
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

/// Where lock-file discovery starts: the manifest's directory, else the
/// directory Cargo runs in.
fn project_dir(command: &Command, args: &[String]) -> NormalizedPath {
    let cwd = command
        .get_current_dir()
        .map(NormalizedPath::new)
        .or_else(|| NormalizedPath::current_dir().ok())
        .unwrap_or_else(|| NormalizedPath::new("."));
    match manifest_path(args).map(|manifest| cwd.join(manifest)) {
        Some(manifest) => manifest
            .as_path()
            .parent()
            .map_or_else(|| cwd.clone(), NormalizedPath::new),
        None => cwd,
    }
}

fn manifest_path(args: &[String]) -> Option<&str> {
    let mut args = args.iter().take_while(|arg| *arg != "--");
    while let Some(arg) = args.next() {
        if arg == "--manifest-path" {
            return args.next().map(String::as_str);
        }
        if let Some(value) = arg.strip_prefix("--manifest-path=") {
            return Some(value);
        }
    }
    None
}

/// The pins in force for a project.
pub(crate) fn pin_set(dir: &Path) -> Result<crate::fetch::forge_index::PinSet, SoldrError> {
    crate::fetch::forge_index::PinSet::discover(dir, EnvKey::SoldrForgeIndex.get_os().as_deref())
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

/// The rustc unit's own `--target`, when it names one.
fn unit_target(args: &[String]) -> Option<&str> {
    args.iter().enumerate().find_map(|(i, a)| {
        if a == "--target" {
            args.get(i + 1).map(String::as_str)
        } else {
            a.strip_prefix("--target=")
        }
    })
}

/// Add the selected plugin to a code-generating unit for the host.
///
/// Returns the unit's dep-info record when it is a code-generating unit,
/// whichever backend built it, so the caller can stamp the backend into the
/// dep-info Cargo reads after a successful compile.
pub(crate) fn inject(args: Cow<'_, [String]>) -> (Cow<'_, [String]>, Option<DepInfoIdentity>) {
    let plugin = EnvKey::SoldrForgePlugin.var().ok();
    inject_with(args, plugin.as_deref(), crate::pyo3_detect::host_triple())
}

pub(crate) fn inject_with<'a>(
    args: Cow<'a, [String]>,
    plugin: Option<&str>,
    host: &str,
) -> (Cow<'a, [String]>, Option<DepInfoIdentity>) {
    if !codegen_unit(&args) {
        return (args, None);
    }
    let Some(path) = dep_info_path(&args) else {
        return (args, None);
    };
    let llvm = DepInfoIdentity { path, forge: false };
    // Configure selects Forge only when Cargo builds for the host; a unit for
    // another target (a nested cargo in a build script, say) keeps LLVM.
    let host_unit = unit_target(&args).is_none_or(|target| target == host);
    let Some((channel, path)) = plugin.and_then(|p| p.split_once(':')) else {
        return (args, Some(llvm));
    };
    if !host_unit {
        return (args, Some(llvm));
    }
    let Some(name) = args
        .windows(2)
        .find(|w| w[0] == "--crate-name")
        .map(|w| w[1].clone())
    else {
        return (args, Some(llvm));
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
    (
        Cow::Owned(result),
        Some(DepInfoIdentity {
            forge: true,
            ..llvm
        }),
    )
}

/// Where rustc writes this unit's dep-info, if it writes one.
fn dep_info_path(args: &[String]) -> Option<PathBuf> {
    let mut wanted = false;
    for emit in args.iter().filter_map(|a| a.strip_prefix("--emit=")) {
        for kind in emit.split(',') {
            if let Some(path) = kind.strip_prefix("dep-info=") {
                return Some(PathBuf::from(path));
            }
            wanted |= kind == "dep-info";
        }
    }
    if !wanted {
        return None;
    }
    let value = |flag: &str| {
        args.iter().enumerate().find_map(|(i, a)| {
            if a == flag {
                args.get(i + 1).map(String::as_str)
            } else {
                a.strip_prefix(flag).and_then(|v| v.strip_prefix('='))
            }
        })
    };
    let out_dir = value("--out-dir")?;
    let name = value("--crate-name")?;
    let extra = args
        .iter()
        .enumerate()
        .find_map(|(i, a)| {
            let option = if a == "-C" {
                args.get(i + 1).map(String::as_str)
            } else {
                a.strip_prefix("-C")
            }?;
            option.strip_prefix("extra-filename=")
        })
        .unwrap_or("");
    Some(Path::new(out_dir).join(format!("{name}{extra}.d")))
}

const IDENTITY_DEP: &str = "# env-dep:SOLDR_CODEGEN_IDENTITY";

/// The backend of one code-generating unit, stamped into its dep-info.
#[derive(Debug)]
pub(crate) struct DepInfoIdentity {
    path: PathBuf,
    pub(crate) forge: bool,
}

impl DepInfoIdentity {
    /// Record the backend after a successful compile. Cargo reads the
    /// dep-info once rustc exits and rebuilds the unit when the variable's
    /// value differs on a later build.
    pub(crate) fn record(&self) -> std::io::Result<()> {
        let value = self
            .forge
            .then(|| EnvKey::SoldrCodegenIdentity.var().ok())
            .flatten();
        self.record_with(value.as_deref())
    }

    pub(crate) fn record_with(&self, value: Option<&str>) -> std::io::Result<()> {
        let text = std::fs::read_to_string(&self.path)?;
        let line = match value {
            Some(value) => format!("{IDENTITY_DEP}={value}"),
            None => IDENTITY_DEP.to_owned(),
        };
        let mut lines: Vec<&str> = text
            .lines()
            .filter(|l| *l != IDENTITY_DEP && !l.starts_with(&format!("{IDENTITY_DEP}=")))
            .collect();
        lines.push(&line);
        let updated = lines.join("\n") + "\n";
        if updated == text {
            return Ok(());
        }
        // Replace, never append in place: the dep-info may be a hard link
        // to a cached copy.
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let mut temp = kernal_api::fs::TemporaryFile::new_in(dir)?;
        std::io::Write::write_all(&mut temp, updated.as_bytes())?;
        temp.persist(&self.path).map_err(|e| e.error)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "codegen_tests.rs"]
mod tests;

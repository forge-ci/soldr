//! Standalone catalogue-backed C/C++ compiler driver (soldr#2335).
//!
//! `soldr cc` and `soldr c++` deliberately prepare only the native compiler
//! toolchain. Routing through `target_lifecycle::prepare_target` would also
//! install Rust std targets, provision CMake, and probe every `*-sys` library
//! override on every compiler process CMake starts.

use crate::core::CommandEnvExt as _;
use std::path::{Path, PathBuf};

use crate::core::{SoldrError, SoldrPaths};

#[derive(Debug, Clone, clap::Args)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
pub(crate) struct CcArgs {
    /// Compilation target (friendly alias or Rust triple, optionally `.2.17`)
    #[arg(long, default_value = "host", value_name = "TARGET")]
    pub(crate) target: String,

    /// Print the prepared C compiler path instead of invoking it
    #[arg(long, group = "print_tool")]
    pub(crate) print_cc: bool,

    /// Print the prepared C++ compiler path instead of invoking it
    #[arg(long, group = "print_tool")]
    pub(crate) print_cxx: bool,

    /// Print the prepared archiver path instead of invoking the compiler
    #[arg(long, group = "print_tool")]
    pub(crate) print_ar: bool,

    /// Print the prepared linker-driver path instead of invoking the compiler
    #[arg(long, group = "print_tool")]
    pub(crate) print_linker: bool,

    /// Print the target's SDK/sysroot root (Apple SDK, xwin root, ...) instead
    /// of invoking the compiler
    #[arg(long, group = "print_tool")]
    pub(crate) print_sysroot: bool,

    /// Print the Windows resource compiler (`llvm-rc`, `win-*` MSVC targets)
    /// for `CMAKE_RC_COMPILER` instead of invoking the compiler
    #[arg(long, group = "print_tool")]
    pub(crate) print_rc: bool,

    /// Print the runtime DLLs a built binary needs next to it (one absolute
    /// path per line; `x86_64-pc-windows-gnu` only) instead of invoking the
    /// compiler. Copy them beside the `.exe` to run it on Windows.
    #[arg(long, group = "print_tool")]
    pub(crate) print_runtime_dlls: bool,

    /// Print the IDL compiler (Wine's `widl`, `win-*` targets) that stands in
    /// for `midl.exe` on a Linux host instead of invoking the compiler
    #[arg(long, group = "print_tool")]
    pub(crate) print_widl: bool,

    /// Print the directory with `mkfs.hfsplus`, `hfsplus` and `dmg` (`mac-*`
    /// targets), which make a disk image on a Linux host, instead of invoking
    /// the compiler
    #[arg(long, group = "print_tool")]
    pub(crate) print_dmg_tools: bool,

    /// Use the managed LLVM clang (and `ld.lld`) instead of the catalogue GCC
    /// (soldr#4127). On the host Linux target the driver links against the
    /// host libraries: no conda sysroot or `-L` flags are injected.
    /// `soldr clang` / `soldr clang++` imply it.
    #[arg(long)]
    pub(crate) clang: bool,

    /// Select the MSVC-compatible frontend (MSVC targets only).
    #[arg(long)]
    pub(crate) driver_mode: Option<crate::core::DriverMode>,

    /// Arguments forwarded verbatim to the selected compiler
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Language {
    C,
    Cxx,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeToolchain {
    pub(crate) cc: PathBuf,
    pub(crate) cxx: PathBuf,
    pub(crate) ar: PathBuf,
    pub(crate) linker: PathBuf,
    pub(crate) bin_dir: PathBuf,
    /// The SDK / sysroot root, when the target has one.
    pub(crate) sysroot: Option<PathBuf>,
    pub(crate) compiler_args: Vec<String>,
    /// The Windows resource compiler, for MSVC targets (soldr#3810).
    pub(crate) rc: Option<PathBuf>,
    /// Runtime DLLs a binary linked by this toolchain imports and that
    /// Windows does not provide (MinGW `libstdc++-6.dll`, ...).
    pub(crate) runtime_dlls: Vec<PathBuf>,
}

pub(crate) async fn run(args: CcArgs, language: Language) -> Result<i32, SoldrError> {
    if requests_print(&args) && !args.args.is_empty() {
        return Err(SoldrError::Other(format!(
            "soldr {}: compiler arguments cannot be combined with --print-*",
            language.command_name()
        )));
    }

    let paths = SoldrPaths::new()?;
    if args.print_widl || args.print_dmg_tools {
        println!(
            "{}",
            cross_tool_path(&paths, &args, language).await?.display()
        );
        return Ok(0);
    }
    let (rust_triple, mut tools) = if args.clang {
        prepare_clang_for_target(&paths, &args.target, language).await?
    } else {
        prepare_for_target(&paths, &args.target, language).await?
    };
    let resolved_triple = rust_triple.as_str();
    if args.driver_mode == Some(crate::core::DriverMode::Cl) {
        apply_cl_driver_mode(&mut tools, resolved_triple)?;
    }

    if args.print_rc {
        let rc = tools.rc.as_ref().ok_or_else(|| {
            SoldrError::Other(format!(
                "soldr {}: target {resolved_triple} has no resource compiler \
                 (only win-* MSVC targets ship llvm-rc)",
                language.command_name()
            ))
        })?;
        println!("{}", rc.display());
        return Ok(0);
    }
    if args.print_runtime_dlls {
        if tools.runtime_dlls.is_empty() {
            return Err(SoldrError::Other(format!(
                "soldr {}: target {resolved_triple} ships no runtime DLLs to print \
                 (only x86_64-pc-windows-gnu does)",
                language.command_name()
            )));
        }
        for dll in &tools.runtime_dlls {
            println!("{}", dll.display());
        }
        return Ok(0);
    }
    if args.print_sysroot {
        let sysroot = tools.sysroot.as_ref().ok_or_else(|| {
            SoldrError::Other(format!(
                "soldr {}: target {resolved_triple} has no SDK/sysroot to print",
                language.command_name()
            ))
        })?;
        println!("{}", sysroot.display());
        return Ok(0);
    }
    if let Some(path) = selected_print_path(&args, &tools) {
        println!("{}", path.display());
        return Ok(0);
    }

    let compiler = match language {
        Language::C => &tools.cc,
        Language::Cxx => &tools.cxx,
    };
    let mut command = crate::core::tools::passthrough::PassthroughCommand::from_program(
        crate::core::tools::passthrough::PassthroughKind::LinkerOrCompiler,
        compiler,
    )?
    .render_prefixed_strings(
        crate::core::ChildEnvPolicy::Passthrough,
        &tools.compiler_args,
        &args.args,
    );
    command.env_key(
        crate::core::EnvKey::Path,
        path_with_prepend(&tools.bin_dir)?,
    );

    let status = kernal_api::rt::tokio::task::spawn_blocking(move || {
        crate::platform::wait::status_for(&mut command, crate::platform::wait::LONG_CHILD)
    })
    .await
    .map_err(std::io::Error::other)
    .and_then(|result| result)
    .map_err(|error| {
        SoldrError::Other(format!(
            "soldr {}: failed to start compiler {} for target {}: {error}",
            language.command_name(),
            compiler.display(),
            resolved_triple
        ))
    })?;
    Ok(status.code().unwrap_or(1))
}

fn requests_print(args: &CcArgs) -> bool {
    args.print_cc
        || args.print_cxx
        || args.print_ar
        || args.print_linker
        || args.print_sysroot
        || args.print_rc
        || args.print_runtime_dlls
        || args.print_widl
        || args.print_dmg_tools
}

/// `--print-widl` / `--print-dmg-tools` (soldr#5299). These programs need no
/// compiler, so nothing else is prepared for the target.
async fn cross_tool_path(
    paths: &SoldrPaths,
    args: &CcArgs,
    language: Language,
) -> Result<PathBuf, SoldrError> {
    use crate::core::TargetTriple;
    use crate::fetch::cross_tools;

    let target = normalize_driver_target(&args.target);
    let resolved = crate::target_alias::resolve_soldr_target(&target)
        .map_err(|error| error.into_soldr_error(language.target_surface()))?;
    let known = resolved.rust_triple.as_known().copied();
    if args.print_widl && known.is_some_and(TargetTriple::is_windows) {
        cross_tools::ensure_widl(paths).await
    } else if args.print_dmg_tools && known.is_some_and(TargetTriple::is_darwin) {
        cross_tools::ensure_dmg_tools(paths).await
    } else {
        let (flag, system) = if args.print_widl {
            ("--print-widl", "Windows")
        } else {
            ("--print-dmg-tools", "Apple macOS")
        };
        Err(SoldrError::UnsupportedPlatform(format!(
            "soldr {}: {flag} is for {system} targets, not {}",
            language.command_name(),
            resolved.rust_triple
        )))
    }
}

/// Resolve a user-facing `--target` spelling and prepare the compiler
/// toolchain `soldr cc` / `soldr c++` (and `toolchain prepare --target`,
/// soldr#3806) expose for it. Returns the canonical Rust triple too.
pub(crate) async fn prepare_for_target(
    paths: &SoldrPaths,
    target: &str,
    language: Language,
) -> Result<(String, NativeToolchain), SoldrError> {
    let target = normalize_driver_target(target);
    let resolved = crate::target_alias::resolve_soldr_target(&target)
        .map_err(|error| error.into_soldr_error(language.target_surface()))?;
    let tools = prepare_native_toolchain(paths, &resolved.rust_triple).await?;
    Ok((resolved.rust_triple.triple(), tools))
}

/// `soldr cc --clang` / `soldr clang` (soldr#4127): the managed LLVM bundle
/// as the compiler. Apple and MSVC targets already use it; the host Linux
/// target gets the bare bundle drivers with no sysroot, so it behaves like a
/// system clang + lld whose shared-library deps ship inside the bundle.
pub(crate) async fn prepare_clang_for_target(
    paths: &SoldrPaths,
    target: &str,
    language: Language,
) -> Result<(String, NativeToolchain), SoldrError> {
    let target = normalize_driver_target(target);
    let resolved = crate::target_alias::resolve_soldr_target(&target)
        .map_err(|error| error.into_soldr_error(language.target_surface()))?;
    let triple = resolved.rust_triple;
    if crate::cc_clang_cross::handles_target(&triple) {
        let tools = prepare_native_toolchain(paths, &triple).await?;
        return Ok((triple.triple(), tools));
    }
    if !clang_host_target(&triple, crate::platform::host::facts::triple()) {
        return Err(SoldrError::UnsupportedPlatform(format!(
            "soldr {} --clang: target `{triple}` is not supported; clang mode covers \
             the host Linux target plus Apple Darwin and MSVC Windows targets",
            language.command_name()
        )));
    }
    let bin_dir = crate::fetch::ensure_llvm_toolchain(paths).await?;
    Ok((triple.triple(), host_clang_toolchain(&bin_dir)))
}

/// Clang mode drives the host linker environment, so only the host's own
/// GNU/Linux triple qualifies.
fn clang_host_target(triple: &str, host: &str) -> bool {
    crate::core::TargetTriple::from_triple(triple)
        .is_ok_and(crate::core::TargetTriple::is_linux_gnu)
        && triple == host
}

fn host_clang_toolchain(bin_dir: &Path) -> NativeToolchain {
    let tool = |name: &str| bin_dir.join(crate::platform::executable::name::native(name));
    NativeToolchain {
        cc: tool("clang"),
        cxx: tool("clang++"),
        ar: tool("llvm-ar"),
        linker: tool("ld.lld"),
        bin_dir: bin_dir.to_path_buf(),
        sysroot: None,
        compiler_args: Vec::new(),
        rc: None,
        runtime_dlls: Vec::new(),
    }
}

impl Language {
    pub(crate) fn command_name(self) -> &'static str {
        match self {
            Self::C => "cc",
            Self::Cxx => "c++",
        }
    }

    /// soldr#3390: the [`crate::target_alias::TargetSurface`] this language's
    /// standalone compiler driver is invoked as, so an `AliasError` renders
    /// with the verb the user actually typed.
    pub(crate) fn target_surface(self) -> crate::target_alias::TargetSurface {
        match self {
            Self::C => crate::target_alias::TargetSurface::Cc,
            Self::Cxx => crate::target_alias::TargetSurface::Cxx,
        }
    }
}

fn selected_print_path<'a>(args: &CcArgs, tools: &'a NativeToolchain) -> Option<&'a Path> {
    if args.print_cc {
        Some(&tools.cc)
    } else if args.print_cxx {
        Some(&tools.cxx)
    } else if args.print_ar {
        Some(&tools.ar)
    } else if args.print_linker {
        Some(&tools.linker)
    } else {
        None
    }
}

pub(crate) async fn prepare_native_toolchain(
    paths: &SoldrPaths,
    target: &str,
) -> Result<NativeToolchain, SoldrError> {
    if crate::core::TargetTriple::from_triple(target)
        .is_ok_and(crate::core::TargetTriple::is_linux_gnu)
    {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return Err(unsupported_host(target));
        }
        let toolchain = crate::fetch::gnu_linux_toolchain::ensure(paths, target).await?;
        return Ok(NativeToolchain {
            cc: toolchain.tool_path("gcc"),
            cxx: toolchain.tool_path("g++"),
            ar: toolchain.tool_path("ar"),
            linker: toolchain.tool_path("gcc"),
            bin_dir: toolchain.bin_dir,
            sysroot: Some(toolchain.sysroot.clone()),
            compiler_args: vec![format!("--sysroot={}", toolchain.sysroot.display())],
            rc: None,
            runtime_dlls: Vec::new(),
        });
    }

    if crate::core::TargetTriple::from_triple(target)
        .is_ok_and(crate::core::TargetTriple::is_linux_musl)
    {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return Err(unsupported_host(target));
        }
        let toolchain = crate::fetch::musl_linux_toolchain::ensure(paths, target).await?;
        return Ok(NativeToolchain {
            cc: toolchain.tool_path("gcc"),
            cxx: toolchain.tool_path("g++"),
            ar: toolchain.tool_path("ar"),
            linker: toolchain.tool_path("gcc"),
            bin_dir: toolchain.bin_dir,
            sysroot: Some(toolchain.sysroot.clone()),
            compiler_args: vec![format!("--sysroot={}", toolchain.sysroot.display())],
            rc: None,
            runtime_dlls: Vec::new(),
        });
    }

    if target == crate::fetch::mingw_w64_gcc::MINGW_W64_GCC_TARGET {
        let (bin_dir, env) =
            crate::fetch::mingw_w64_gcc::prepare_win_gnu_env(paths, target).await?;
        let runtime_dlls = bin_dir
            .parent()
            .map(crate::fetch::mingw_w64_gcc::runtime_dlls)
            .unwrap_or_default();
        let suffix = target.replace('-', "_");
        let upper = suffix.to_ascii_uppercase();
        return Ok(NativeToolchain {
            cc: env_path(&env, &format!("CC_{suffix}"))?,
            cxx: env_path(&env, &format!("CXX_{suffix}"))?,
            ar: env_path(&env, &format!("AR_{suffix}"))?,
            linker: env_path(&env, &format!("CARGO_TARGET_{upper}_LINKER"))?,
            bin_dir,
            sysroot: None,
            compiler_args: Vec::new(),
            rc: None,
            runtime_dlls,
        });
    }

    if crate::cc_clang_cross::handles_target(target) {
        let cross = crate::cc_clang_cross::prepare(paths, target).await?;
        return Ok(NativeToolchain {
            cc: cross.cc,
            cxx: cross.cxx,
            ar: cross.ar,
            linker: cross.linker,
            bin_dir: cross.bin_dir,
            sysroot: Some(cross.sysroot),
            compiler_args: Vec::new(),
            rc: cross.rc,
            runtime_dlls: Vec::new(),
        });
    }

    Err(SoldrError::UnsupportedPlatform(format!(
        "soldr C/C++ does not yet expose a standalone compiler for `{target}`; \
         supported: GNU/Linux, musl/Linux, x86_64-pc-windows-gnu, \
         Apple Darwin and MSVC Windows targets"
    )))
}

fn env_path(env: &[(String, String)], key: &str) -> Result<PathBuf, SoldrError> {
    env.iter()
        .find(|(candidate, _)| candidate == key)
        .map(|(_, value)| PathBuf::from(value))
        .ok_or_else(|| {
            SoldrError::Other(format!(
                "soldr C/C++: prepared toolchain did not provide required `{key}`"
            ))
        })
}

fn unsupported_host(target: &str) -> SoldrError {
    SoldrError::UnsupportedPlatform(format!(
        "the catalogue compiler for `{target}` is a Linux executable; \
         standalone `soldr cc`/`soldr c++` for this host/target pair is tracked in soldr#2319"
    ))
}

fn path_with_prepend(dir: &Path) -> Result<std::ffi::OsString, SoldrError> {
    path_with_prepend_from(dir, crate::core::EnvKey::Path.get_os().as_deref())
}

fn path_with_prepend_from(
    dir: &Path,
    existing: Option<&std::ffi::OsStr>,
) -> Result<std::ffi::OsString, SoldrError> {
    let mut entries = vec![dir.to_path_buf()];
    if let Some(path) = existing {
        entries.extend(std::env::split_paths(path).filter(|entry| entry != dir));
    }
    std::env::join_paths(entries)
        .map_err(|error| SoldrError::Other(format!("soldr C/C++: failed to prepare PATH: {error}")))
}

/// Accept the concise compiler-driver spellings used by GCC/Zig in addition
/// to Soldr's Rust triples. The target lifecycle remains keyed by canonical
/// Rust triples after this boundary.
fn normalize_driver_target(input: &str) -> String {
    let trimmed = input.trim();
    let lower = trimmed.to_ascii_lowercase();
    for (driver, rust) in [
        ("x86_64-linux-gnu", "x86_64-unknown-linux-gnu"),
        ("aarch64-linux-gnu", "aarch64-unknown-linux-gnu"),
        ("x86_64-linux-musl", "x86_64-unknown-linux-musl"),
        ("aarch64-linux-musl", "aarch64-unknown-linux-musl"),
    ] {
        if lower == driver {
            return rust.to_string();
        }
        if let Some(suffix) = lower.strip_prefix(&format!("{driver}.")) {
            return format!("{rust}.{suffix}");
        }
    }
    trimmed.to_string()
}

/// `--driver-mode=cl`: the clang-cl driver compiles; the printed linker is
/// the sibling content-addressed shim the compiler's own directory holds.
fn apply_cl_driver_mode(tools: &mut NativeToolchain, triple: &str) -> Result<(), SoldrError> {
    if !crate::core::TargetTriple::from_triple(triple)
        .is_ok_and(crate::core::TargetTriple::is_windows_msvc)
    {
        return Err(SoldrError::Other(
            "--driver-mode=cl requires a Windows MSVC target".into(),
        ));
    }
    let suffix = crate::platform::executable::name::script_suffix();
    let cl = tools
        .cc
        .with_file_name(format!("{triple}-clang-cl{suffix}"));
    tools.linker = cl.with_file_name(format!("lld-link{suffix}"));
    tools.cxx = cl.clone();
    tools.cc = cl;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // CMake's MSVC frontend runs CMAKE_LINKER directly with link.exe syntax,
    // so cl mode must print the lld-link shim that carries the xwin libpaths
    // and compiler-rt builtins (__udivti3), not the clang-cl compiler.
    #[test]
    fn cl_driver_mode_prints_the_lld_link_shim_as_linker() {
        let dir = PathBuf::from("/cache/cc-driver/v2/x86_64-pc-windows-msvc/0123");
        let suffix = crate::platform::executable::name::script_suffix();
        let mut tools = NativeToolchain {
            cc: dir.join(format!("x86_64-pc-windows-msvc-clang{suffix}")),
            cxx: dir.join(format!("x86_64-pc-windows-msvc-clang++{suffix}")),
            ar: PathBuf::from("/llvm/llvm-lib"),
            linker: dir.join(format!("x86_64-pc-windows-msvc-clang{suffix}")),
            bin_dir: PathBuf::from("/llvm"),
            sysroot: None,
            compiler_args: Vec::new(),
            rc: None,
            runtime_dlls: Vec::new(),
        };
        apply_cl_driver_mode(&mut tools, "x86_64-pc-windows-msvc").unwrap();
        let cl = dir.join(format!("x86_64-pc-windows-msvc-clang-cl{suffix}"));
        assert_eq!((&tools.cc, &tools.cxx), (&cl, &cl));
        assert_eq!(tools.linker, dir.join(format!("lld-link{suffix}")));
        assert!(apply_cl_driver_mode(&mut tools, "x86_64-pc-windows-gnu").is_err());
    }

    #[test]
    fn print_tool_selection_is_unambiguous() {
        let tools = NativeToolchain {
            cc: PathBuf::from("/sdk/cc"),
            cxx: PathBuf::from("/sdk/c++"),
            ar: PathBuf::from("/sdk/ar"),
            linker: PathBuf::from("/sdk/linker"),
            bin_dir: PathBuf::from("/sdk"),
            sysroot: None,
            compiler_args: Vec::new(),
            rc: None,
            runtime_dlls: Vec::new(),
        };
        let args = CcArgs {
            target: "host".to_string(),
            print_cc: false,
            print_cxx: true,
            print_ar: false,
            print_linker: false,
            print_sysroot: false,
            print_rc: false,
            print_runtime_dlls: false,
            print_widl: false,
            print_dmg_tools: false,
            clang: false,
            driver_mode: None,
            args: Vec::new(),
        };
        assert_eq!(
            selected_print_path(&args, &tools),
            Some(Path::new("/sdk/c++"))
        );
    }

    #[test]
    fn host_clang_toolchain_uses_bundle_tools_without_a_sysroot() {
        let bin = PathBuf::from("/llvm/bin");
        let tools = host_clang_toolchain(&bin);
        let exe = |n: &str| bin.join(crate::platform::executable::name::native(n));
        assert_eq!(tools.cc, exe("clang"));
        assert_eq!(tools.cxx, exe("clang++"));
        assert_eq!(tools.linker, exe("ld.lld"));
        assert_eq!(tools.ar, exe("llvm-ar"));
        assert!(tools.sysroot.is_none());
        assert!(
            tools.compiler_args.is_empty(),
            "no conda --sysroot / -L in clang mode"
        );
    }

    #[test]
    fn clang_mode_accepts_only_the_host_gnu_linux_triple() {
        let host = "x86_64-unknown-linux-gnu";
        assert!(clang_host_target(host, host));
        assert!(!clang_host_target("aarch64-unknown-linux-gnu", host));
        assert!(!clang_host_target(
            "x86_64-unknown-linux-musl",
            "x86_64-unknown-linux-musl"
        ));
        assert!(!clang_host_target("x86_64-pc-windows-gnu", host));
    }

    #[test]
    fn alias_errors_name_the_cc_surface() {
        let message = crate::target_alias::resolve_soldr_target("not-target")
            .unwrap_err()
            .into_soldr_error(Language::C.target_surface())
            .to_string();
        assert!(message.starts_with("soldr cc --target"));
        assert!(!message.contains("soldr build"));
    }

    #[test]
    fn alias_errors_name_the_cxx_surface() {
        let message = crate::target_alias::resolve_soldr_target("not-target")
            .unwrap_err()
            .into_soldr_error(Language::Cxx.target_surface())
            .to_string();
        assert!(message.starts_with("soldr c++ --target"));
        assert!(!message.contains("soldr build"));
    }

    #[test]
    fn print_request_with_compiler_args_is_detectable_early() {
        let args = CcArgs {
            target: "host".to_string(),
            print_cc: true,
            print_cxx: false,
            print_ar: false,
            print_linker: false,
            print_sysroot: false,
            print_rc: false,
            print_runtime_dlls: false,
            print_widl: false,
            print_dmg_tools: false,
            clang: false,
            driver_mode: None,
            args: vec!["hello.c".to_string()],
        };
        assert!(requests_print(&args));
        assert!(!args.args.is_empty());
    }

    #[test]
    fn zig_style_gnu_target_normalizes_to_the_rust_triple() {
        assert_eq!(
            normalize_driver_target("x86_64-linux-gnu.2.17"),
            "x86_64-unknown-linux-gnu.2.17"
        );
        assert_eq!(
            normalize_driver_target("aarch64-linux-gnu"),
            "aarch64-unknown-linux-gnu"
        );
    }

    #[test]
    fn path_prefix_keeps_the_managed_bin_first() {
        let (managed, host, other) = if crate::platform::host::facts::os()
            == crate::platform::host::facts::HostOs::Windows
        {
            (r"C:\managed\bin", r"C:\host\bin", r"C:\other")
        } else {
            ("/managed/bin", "/host/bin", "/other")
        };
        let existing = std::env::join_paths([host, other]).unwrap();
        let value = path_with_prepend_from(Path::new(managed), Some(existing.as_os_str())).unwrap();
        let entries = std::env::split_paths(&value).collect::<Vec<_>>();
        assert_eq!(entries.first(), Some(&PathBuf::from(managed)));
        assert_eq!(entries.get(1), Some(&PathBuf::from(host)));
        assert_eq!(entries.get(2), Some(&PathBuf::from(other)));
    }
}

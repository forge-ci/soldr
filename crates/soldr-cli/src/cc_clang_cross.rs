//! `soldr cc` / `soldr c++` for the Apple and MSVC targets (soldr#3806).
//!
//! The managed LLVM, the Apple SDK and the xwin MSVC CRT + Windows SDK are
//! the ones `soldr cargo --target` already provisions (`blessed_build`); this
//! module only exposes them as a standalone compiler. `--print-cc` must name
//! ONE executable usable as `CC` / `CMAKE_C_COMPILER`, so the printed driver
//! is a content-addressed shim that carries the target and sysroot flags
//! itself, the same mechanism the linker-driver shims use. Flags that only
//! matter when linking (`-fuse-ld=lld`, library search paths) live in a clang
//! `--config` file so a `-c` compile stays clean under `-Werror` (soldr#3776).

use crate::fetch::host_contract::BUNDLE_STAMP;
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher;

use crate::core::{SoldrError, SoldrPaths, TargetTriple};

#[path = "cc_msvc_driver.rs"]
mod msvc_driver;
use msvc_driver::{config_quote, msvc_runtime_policy, render_msvc_driver};

const DRIVER_FORMAT_VERSION: &str = "v2";

/// True when `value` is a soldr-generated target cc-driver
/// (`<bin>/cc-driver/<version>/<target>/<digest>/...`) other than `ours`.
/// Such a shim carries a specific soldr root's SDK flags; any other
/// compiler a caller exports is an explicit choice and is honoured.
pub(crate) fn is_foreign_soldr_cc_driver(value: &Path, ours: &Path) -> bool {
    if value == ours {
        return false;
    }
    let parts: Vec<_> = value.components().collect();
    parts.windows(2).any(|w| {
        w[0].as_os_str() == "cc-driver"
            && w[1].as_os_str().to_str().is_some_and(|v| {
                v.len() > 1 && v.starts_with('v') && v[1..].bytes().all(|b| b.is_ascii_digit())
            })
    })
}

/// `CC_<t>` / `CXX_<t>` for a blessed MSVC build from the current process env,
/// using typed [`crate::core::EnvFamily`] lookups (raw env-access ratchet).
pub(crate) fn msvc_compiler_env_from_process(
    target: TargetTriple,
    driver: &Path,
) -> Vec<(String, String)> {
    let target_str = target.as_str();
    let mut table = std::collections::HashMap::new();
    for family in [crate::core::EnvFamily::Cc, crate::core::EnvFamily::Cxx] {
        for key in [
            family.target(target_str),
            family.target_underscored(target_str),
        ] {
            if let Some(value) = key.get_os() {
                table.insert(key.name().to_owned(), value);
            }
        }
    }
    msvc_compiler_env(target_str, driver, |name| table.get(name).cloned())
}

/// `CC_<t>` / `CXX_<t>` for a blessed MSVC build whose driver is `driver`.
///
/// cc-rs checks the dashed spelling before the underscored one. Either
/// explicit setting is inherited (including non-UTF-8 paths), EXCEPT another
/// soldr root's cc-driver: it bakes that root's `-resource-dir` + `/imsvc`
/// paths, and next to this root's `CFLAGS_<t>` clang sees two resource dirs.
/// `<stdint.h>`'s `#include_next` then reaches the other copy, whose guard is
/// already set, and `int32_t` / `uintptr_t` vanish (ring, blake3). A
/// setup-soldr-exported `CC_<t>` broke the v0.9.67 release that way.
pub(crate) fn msvc_compiler_env(
    target: &str,
    driver: &Path,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(String, String)> {
    let target_u = target.replace('-', "_");
    let driver_value = driver.to_string_lossy().into_owned();
    let mut env = Vec::new();
    for prefix in ["CC", "CXX"] {
        let key = format!("{prefix}_{target_u}");
        let dashed = format!("{prefix}_{target}");
        let inherited: Vec<(String, std::ffi::OsString)> = [&dashed, &key]
            .into_iter()
            .filter_map(|name| lookup(name).map(|value| (name.clone(), value)))
            .collect();
        if inherited
            .iter()
            .any(|(_, value)| !is_foreign_soldr_cc_driver(Path::new(value), driver))
        {
            continue;
        }
        for (name, value) in &inherited {
            eprintln!(
                "soldr build: replacing inherited {name}={} (another soldr root's \
                 cc-driver; its baked SDK paths conflict with this build's) with {driver_value}",
                Path::new(value).display()
            );
            if name != &key {
                env.push((name.clone(), driver_value.clone()));
            }
        }
        env.push((key, driver_value.clone()));
    }
    env
}

/// What `soldr cc --target T` needs for an Apple or MSVC target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClangCross {
    pub cc: PathBuf,
    pub cxx: PathBuf,
    pub ar: PathBuf,
    pub linker: PathBuf,
    pub bin_dir: PathBuf,
    pub sysroot: PathBuf,
    /// The Windows resource compiler (`llvm-rc`) for MSVC targets: CMake's
    /// Windows-Clang module requires one and looks for it only on `PATH`
    /// (soldr#3810).
    pub rc: Option<PathBuf>,
}

pub(crate) fn handles_target_triple(target: TargetTriple) -> bool {
    target.is_darwin() || target.is_windows_msvc()
}

pub(crate) fn handles_target(target: &str) -> bool {
    TargetTriple::from_triple(target).is_ok_and(handles_target_triple)
}

/// The flags a target's driver shim carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DriverSpec {
    /// MSVC frontend arguments, selected by driver name or --driver-mode=cl.
    pub cl: Option<ClSpec>,
    /// Compile + link flags for both C and C++.
    pub common: Vec<String>,
    /// Extra flags for the C++ driver only.
    pub cxx_extra: Vec<String>,
    /// Link-only lines of the clang config file.
    pub config_lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClSpec {
    pub common: Vec<String>,
    pub config_lines: Vec<String>,
    /// `lld-link` arguments ahead of the caller's.
    pub linker_args: Vec<String>,
    /// `lld-link` inputs behind the caller's, so they only fill what the
    /// caller's inputs leave undefined (soldr#5291).
    pub linker_tail: Vec<String>,
}

pub(crate) async fn prepare(paths: &SoldrPaths, target: &str) -> Result<ClangCross, SoldrError> {
    let parsed = TargetTriple::from_triple(target)?;
    prepare_triple(paths, parsed).await
}

pub(crate) async fn prepare_triple(
    paths: &SoldrPaths,
    target: TargetTriple,
) -> Result<ClangCross, SoldrError> {
    if !handles_target_triple(target) {
        return Err(SoldrError::UnsupportedPlatform(format!(
            "soldr C/C++ clang cross-driver supports only Apple Darwin and Windows MSVC targets, got `{target}`"
        )));
    }
    let bin_dir = crate::fetch::ensure_llvm_toolchain(paths).await?;
    let (sysroot, spec, ar) = if target.is_darwin() {
        let sdk = crate::fetch::apple_sdk::ensure_apple_sdk(paths, Some(target.as_str())).await?;
        let spec = apple_spec(target, &sdk);
        (sdk, spec, "llvm-ar")
    } else {
        let xwin = crate::fetch::xwin_cache::ensure_xwin_cache(paths, target.as_str()).await?;
        let resource =
            crate::fetch::msvc_resources::ensure(paths, &bin_dir, target.as_str()).await?;
        let spec = msvc_spec(target, &xwin, &resource)?;
        (xwin.into_path_buf(), spec, "llvm-lib")
    };
    let (cc, cxx) = write_drivers(paths, target, &bin_dir, &spec)?;
    let ar = bin_dir.join(crate::platform::executable::name::native(ar));
    if !ar.is_file() {
        return Err(SoldrError::Other(format!(
            "soldr C/C++: managed LLVM at {} has no {}",
            bin_dir.display(),
            ar.file_name().unwrap_or_default().to_string_lossy()
        )));
    }
    let rc = bin_dir.join(crate::platform::executable::name::native("llvm-rc"));
    let rc = (target.is_windows_msvc() && rc.is_file()).then_some(rc);
    Ok(ClangCross {
        linker: cc.clone(),
        cc,
        cxx,
        ar,
        bin_dir,
        sysroot,
        rc,
    })
}

pub(crate) fn apple_spec(target: TargetTriple, sdk: &Path) -> DriverSpec {
    let clang_target = crate::blessed_build::darwin_arch::clang_target(target);
    let min_os = crate::blessed_build::darwin_arch::deployment_target(target);
    DriverSpec {
        cl: None,
        common: vec![
            format!("--target={clang_target}"),
            "-isysroot".to_string(),
            sdk.display().to_string(),
            format!("-mmacosx-version-min={min_os}"),
        ],
        cxx_extra: vec!["-stdlib=libc++".to_string()],
        config_lines: vec!["-fuse-ld=lld".to_string()],
    }
}

pub(crate) fn msvc_spec(
    target: TargetTriple,
    xwin: &crate::core::BundleLocation,
    resource: &Path,
) -> Result<DriverSpec, SoldrError> {
    // The include/lib directory lists are shared with the cargo path
    // (`blessed_build_xwin.rs`) and `soldr link`, so the three cannot drift.
    let xwin_path = xwin.as_path();
    let include_roots = crate::blessed_build::xwin_include_dirs(xwin_path);
    let mut common = vec![
        format!("--target={target}"),
        "-fms-compatibility".to_string(),
        "-fms-extensions".to_string(),
        // Embed `/DEFAULTLIB:msvcrt` in every object, as `cl /MD` does, so a
        // raw `soldr link` of a `soldr cc` object finds the CRT. The dynamic
        // CRT matches Rust's MSVC default (no `crt-static`).
        "-fms-runtime-lib=dll".to_string(),
    ];
    common.extend([
        format!("-resource-dir={}", resource.display()),
        "-isystem".into(),
        resource.join("include").display().to_string(),
    ]);
    let mut cl_common = vec![
        "--driver-mode=cl".into(),
        format!("--target={target}"),
        "/MD".into(),
        format!("/clang:-resource-dir={}", resource.display()),
        format!("/imsvc{}", resource.join("include").display()),
    ];
    for dir in &include_roots {
        cl_common.push(format!("/imsvc{}", dir.display()));
        common.push("-isystem".to_string());
        common.push(dir.display().to_string());
    }
    let mut config_lines = vec!["-fuse-ld=lld".to_string()];
    let mut cl_config = vec!["/clang:-fuse-ld=lld".into()];
    let mut linker_args = Vec::new();
    let mut linker_tail = Vec::new();
    let lib_dirs = crate::blessed_build::xwin_lib_dirs(xwin_path, target);
    if let Some(overlay) = crate::blessed_build::xwin_case_overlay(xwin, &lib_dirs) {
        let flag = format!("/vfsoverlay:{}", overlay.display());
        linker_args.push(flag.clone());
        for config in [&mut config_lines, &mut cl_config] {
            config.extend(["$-Xlinker".into(), config_quote(&format!("${flag}"))]);
        }
    }
    if target == TargetTriple::X86_64_PC_WINDOWS_MSVC {
        // The builtins stay behind every other input: before a whole Rust
        // staticlib their members clash with its own compiler-rt objects
        // (soldr#5291). So no `--rtlib=compiler-rt`, which makes Clang put them
        // first; CMake's Windows-Clang GNU link rule (-nostdlib) drops that
        // copy anyway. Clang keeps the `$` config entries last.
        linker_tail.push(
            resource
                .join("lib/windows/clang_rt.builtins-x86_64.lib")
                .display()
                .to_string(),
        );
        let builtins = config_quote(&format!(
            "${}",
            resource
                .join("lib/windows/clang_rt.builtins-x86_64.lib")
                .display()
        ));
        for config in [&mut config_lines, &mut cl_config] {
            config.extend(["$-Xlinker".into(), builtins.clone()]);
        }
    }
    // Both tokens need the link-only prefix: CL otherwise counts a linker
    // input during /c and rejects /Fo as a multiple-source invocation.
    for lib in lib_dirs {
        linker_args.push(format!("/LIBPATH:{}", lib.display()));
        config_lines.push(config_quote(&format!("-L{}", lib.display())));
        cl_config.extend([
            "$-Xlinker".into(),
            config_quote(&format!("$/LIBPATH:{}", lib.display())),
        ]);
    }
    // soldr#3415: resolve any `#include` casing against the case-folded SDK.
    // In the config file, not on the command line: clang never reports a
    // config-file option as unused, so a link-only invocation stays quiet.
    if let Some(overlay) = crate::blessed_build::xwin_case_overlay(xwin, &include_roots) {
        config_lines.push(format!(
            "-ivfsoverlay {}",
            config_quote(&overlay.display().to_string())
        ));
        cl_config.push(format!(
            "-Xclang -ivfsoverlay -Xclang {}",
            config_quote(&overlay.display().to_string())
        ));
    }
    Ok(DriverSpec {
        cl: Some(ClSpec {
            common: cl_common,
            config_lines: cl_config,
            linker_args,
            linker_tail,
        }),
        common,
        cxx_extra: Vec::new(),
        config_lines,
    })
}

fn write_drivers(
    paths: &SoldrPaths,
    target: TargetTriple,
    bin_dir: &Path,
    spec: &DriverSpec,
) -> Result<(PathBuf, PathBuf), SoldrError> {
    let target_str = target.as_str();
    let clang = bin_dir.join(crate::platform::executable::name::native("clang"));
    let clangxx = bin_dir.join(crate::platform::executable::name::native("clang++"));
    for tool in [&clang, &clangxx] {
        if !tool.is_file() {
            return Err(SoldrError::Other(format!(
                "soldr C/C++: managed LLVM at {} has no {}",
                bin_dir.display(),
                tool.file_name().unwrap_or_default().to_string_lossy()
            )));
        }
    }
    let config_body = format!("{}\n", spec.config_lines.join("\n"));
    let digest = {
        let mut hasher = Sha256Hasher::new();
        hasher.update(clang.display().to_string());
        hasher.update(format!("{spec:?}"));
        hasher.finalize().to_hex()
    };
    let dir = paths
        .bin
        .join("cc-driver")
        .join(DRIVER_FORMAT_VERSION)
        .join(target_str)
        .join(&digest[..16]);
    let suffix = crate::platform::executable::name::script_suffix();
    let cc = dir.join(format!("{target}-clang{suffix}"));
    let cxx = dir.join(format!("{target}-clang++{suffix}"));
    let parent = dir.parent().unwrap();
    let _lock = crate::fetch::syslib_common::acquire_install_lock(parent, &digest)?;
    if dir.join(BUNDLE_STAMP).is_file() {
        return Ok((cc, cxx));
    }
    let staging = kernal_api::fs::TemporaryDirectory::in_directory(parent, ".staging-")?;
    let staged = staging.path();
    link_sibling_tools(bin_dir, staged)?;
    let config = dir.join(format!("{target}.cfg"));
    crate::linker_shim::write_content_addressed_shim(
        &staged.join(config.file_name().unwrap()),
        &config_body,
    )?;
    let cl_config = dir.join(format!("{target}-cl.cfg"));
    if let Some(cl) = &spec.cl {
        crate::linker_shim::write_content_addressed_shim(
            &staged.join(cl_config.file_name().unwrap()),
            &format!("{}\n", cl.config_lines.join("\n")),
        )?;
    }
    let config_arg = format!("--config={}", config.display());

    let mut written = Vec::new();
    for (name, real, extra) in [
        ("clang", &clang, &spec.cxx_extra[..0]),
        ("clang++", &clangxx, &spec.cxx_extra[..]),
    ] {
        let mut args = spec.common.clone();
        args.extend(extra.iter().cloned());
        args.push(config_arg.clone());
        let path = dir.join(format!("{target}-{name}{suffix}"));
        let body = if let Some(cl) = &spec.cl {
            let mut cl_args = cl.common.clone();
            cl_args.push(format!("--config={}", cl_config.display()));
            render_msvc_driver(real, &args, &cl_args)?
        } else {
            render_driver(real, &args)?
        };
        crate::linker_shim::write_content_addressed_shim(
            &staged.join(path.file_name().unwrap()),
            &body,
        )?;
        written.push(path);
    }
    if let Some(cl) = &spec.cl {
        write_msvc_tools(bin_dir, staged, &cc, target, cl)?;
    }
    std::fs::write(staged.join(BUNDLE_STAMP), &digest)?;
    crate::platform::fs::permissions::restore_mode(staged, Some(0o755))?;
    // soldr#4185: a directory without `.complete` (killed writer, partial
    // cache restore) is never in use: readers return early only on
    // `.complete`, and we hold the install lock. Replace it.
    if dir.exists() {
        crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&dir)?;
    }
    std::fs::rename(staged, &dir)?;
    let cxx = written.pop().expect("two drivers written");
    let cc = written.pop().expect("two drivers written");
    Ok((cc, cxx))
}

fn write_msvc_tools(
    bin: &Path,
    staged: &Path,
    cc: &Path,
    target: TargetTriple,
    cl: &ClSpec,
) -> Result<(), SoldrError> {
    let suffix = crate::platform::executable::name::script_suffix();
    let body = std::fs::read_to_string(staged.join(cc.file_name().unwrap()))?;
    crate::linker_shim::write_content_addressed_shim(
        &staged.join(format!("{target}-clang-cl{suffix}")),
        &body,
    )?;
    std::fs::write(
        staged.join("windows-runtime.json"),
        msvc_runtime_policy(target.as_str()),
    )?;
    // CMake's MSVC frontend invokes a linker directly. Give that separate
    // stage the same SDK and builtins without relying on an ambient LIB.
    let lld = bin.join(crate::platform::executable::name::native("lld-link"));
    if lld.is_file() {
        crate::linker_shim::write_content_addressed_shim(
            &staged.join(format!("lld-link{suffix}")),
            &render_driver_with_tail(&lld, &cl.linker_args, &cl.linker_tail)?,
        )?;
    }
    Ok(())
}

/// LLVM binutils linked next to the drivers. CMake looks for `llvm-ar` /
/// `llvm-ranlib` / ... in the compiler's own directory when the compiler is
/// clang; without them it falls back to the host's GNU `ranlib`, which
/// corrupts a Mach-O or COFF static archive (found by the soldr#3806 CMake
/// cross test).
const SIBLING_TOOLS: &[&str] = &[
    "llvm-ar",
    "llvm-ranlib",
    "llvm-nm",
    "llvm-objcopy",
    "llvm-objdump",
    "llvm-strip",
    "llvm-lib",
    "llvm-rc",
    "llvm-mt",
];

trait SiblingLinkOps {
    fn hard_link(&self, source: &Path, dest: &Path) -> std::io::Result<()>;
    fn symlink(&self, target: &str, dest: &Path) -> std::io::Result<()>;
    fn copy(&self, source: &Path, dest: &Path) -> std::io::Result<u64>;
}

struct StdSiblingLinkOps;

impl SiblingLinkOps for StdSiblingLinkOps {
    fn hard_link(&self, source: &Path, dest: &Path) -> std::io::Result<()> {
        std::fs::hard_link(source, dest)
    }

    fn symlink(&self, target: &str, dest: &Path) -> std::io::Result<()> {
        crate::platform::fs::links::create(target, dest, false)
    }

    fn copy(&self, source: &Path, dest: &Path) -> std::io::Result<u64> {
        std::fs::copy(source, dest)
    }
}

fn link_sibling_tools(bin_dir: &Path, dir: &Path) -> Result<(), SoldrError> {
    link_sibling_tools_with_ops(&StdSiblingLinkOps, bin_dir, dir)
}

fn link_sibling_tools_with_ops(
    ops: &dyn SiblingLinkOps,
    bin_dir: &Path,
    dir: &Path,
) -> Result<(), SoldrError> {
    for name in SIBLING_TOOLS {
        let name = crate::platform::executable::name::native(name);
        let (source, dest) = (bin_dir.join(&name), dir.join(&name));
        if source.is_file() && !dest.exists() {
            link_or_copy_with_ops(ops, &source, &dest)?;
        }
    }
    Ok(())
}

/// Resolve `source` to an absolute path while preserving its final filename
/// (so multicall LLVM symlinks such as `llvm-ranlib -> llvm-ar` keep their
/// tool name intact).
fn absolute_link_target(source: &Path) -> PathBuf {
    if let (Some(parent), Some(file_name)) = (source.parent(), source.file_name()) {
        if let Ok(canon_parent) = parent.canonicalize() {
            return canon_parent.join(file_name);
        }
    }
    if source.is_absolute() {
        source.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(source)
    } else {
        source.to_path_buf()
    }
}

/// Hard-link `source` to `dest` (same file system under the soldr root),
/// falling back on Unix to a symlink (avoiding ~96 MiB/target copies from a
/// read-only `SOLDR_TOOLCHAIN_LOWER`, soldr#5123), and copying only when
/// linking is impossible. Tolerates a concurrent writer.
fn link_or_copy_with_ops(
    ops: &dyn SiblingLinkOps,
    source: &Path,
    dest: &Path,
) -> Result<(), SoldrError> {
    if ops.hard_link(source, dest).is_ok() || dest.exists() {
        return Ok(());
    }
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
        let target = absolute_link_target(source);
        if let Some(target_str) = target.to_str() {
            if ops.symlink(target_str, dest).is_ok() || dest.exists() {
                return Ok(());
            }
        }
    }
    let staged = dest.with_extension(format!("tmp-{}", std::process::id()));
    ops.copy(source, &staged)?;
    match std::fs::rename(&staged, dest) {
        Ok(()) => Ok(()),
        Err(_) if dest.exists() => {
            let _ = std::fs::remove_file(&staged);
            Ok(())
        }
        Err(error) => Err(SoldrError::Io(error)),
    }
}

/// The driver body: execs the absolute managed clang with the target flags
/// ahead of the caller's arguments.
pub(crate) fn render_driver(clang: &Path, args: &[String]) -> Result<String, SoldrError> {
    render_driver_with_tail(clang, args, &[])
}

/// [`render_driver`] with more arguments behind the caller's, for a linker
/// whose input order matters (soldr#5291).
pub(crate) fn render_driver_with_tail(
    clang: &Path,
    args: &[String],
    tail: &[String],
) -> Result<String, SoldrError> {
    let clang = clang.to_str().ok_or_else(|| {
        SoldrError::Other(format!(
            "clang path is not valid UTF-8: {}",
            clang.display()
        ))
    })?;
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        let quote = |value: &str| format!("\"{}\"", value.replace('%', "%%"));
        let rendered = args
            .iter()
            .map(|arg| quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let tail: String = tail.iter().map(|arg| format!(" {}", quote(arg))).collect();
        return Ok(format!(
            "@echo off\r\n{} {rendered} %*{tail}\r\n",
            quote(clang)
        ));
    }
    let rendered = args
        .iter()
        .map(|arg| crate::linker_shim::shell_single_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let tail: String = tail
        .iter()
        .map(|arg| format!(" {}", crate::linker_shim::shell_single_quote(arg)))
        .collect();
    Ok(format!(
        "#!/bin/sh\n# generated by soldr; content-addressed cc driver (soldr#3806)\nexec {} {rendered} \"$@\"{tail}\n",
        crate::linker_shim::shell_single_quote(clang)
    ))
}

#[cfg(test)]
#[path = "cc_clang_cross_tests.rs"]
mod tests;

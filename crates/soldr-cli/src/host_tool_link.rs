//! Build-script and proc-macro links use the system `cc` (soldr#3801).
//!
//! Cargo applies the target's `-C linker=` to host tools too, so on a native
//! build the first build script links through the managed clang shim within a
//! second of cargo starting and would wait on the background LLVM download.
//! A build script or proc-macro runs only on the host and needs no managed
//! LLVM, so the wrapper rewrites its link to the system `cc` whenever one is
//! on `PATH` -- **regardless of fetch state**, so the argv the compiler is
//! keyed on never depends on download timing. zccache keys a linked unit by
//! `<linker> --version`; the system `cc` gives one stable key per host. Only
//! final artifact links still go through the shim and wait.
//!
//! The rewrite also drops the Fast linker's driver arguments
//! (`--ld-path=...`, `-fuse-ld=...`): rustflags apply to every unit, and gcc
//! rejects both. On an `x86_64-unknown-linux-gnu` host it appends
//! `-C linker-features=-lld` as well: rustc itself emits `-fuse-ld=lld` there,
//! and when `-C link-self-contained=-linker` withholds its bundled `gcc-ld`
//! dir, gcc fails with `cannot find 'ld'` on any host without an `ld.lld`.
//! The flag is stable only for that triple, so no other host gets it.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// A build-script or proc-macro unit, the two host-only link shapes.
fn is_host_tool_unit(args: &[String]) -> bool {
    let build_script = args
        .windows(2)
        .any(|w| w[0] == "--crate-name" && w[1].starts_with("build_script_"))
        || args.iter().any(|a| {
            a.strip_prefix("--crate-name=")
                .is_some_and(|n| n.starts_with("build_script_"))
        });
    let proc_macro = args
        .windows(2)
        .any(|w| w[0] == "--crate-type" && w[1] == "proc-macro")
        || args.iter().any(|a| {
            a.strip_prefix("--crate-type=")
                .is_some_and(|v| v.split(',').any(|t| t == "proc-macro"))
        });
    build_script || proc_macro
}

/// Is this `link-arg(s)` value a clang-driver argument gcc would reject, or
/// a catalogue Linux sysroot / libuuid flag that must not leak onto system `cc`
/// when rewriting a host tool (`ADV-7-10`)?
fn incompatible(value: &str, strip_catalogue_sysroot: bool) -> bool {
    if value.starts_with("--ld-path=") || value.starts_with("-fuse-ld=") {
        return true;
    }
    if strip_catalogue_sysroot {
        let normalized = value.replace('\\', "/");
        if let Some(sysroot) = normalized.strip_prefix("--sysroot=") {
            if sysroot.contains("/syslib/gnu-linux-toolchain/")
                || sysroot.contains("/syslib/musl-linux-toolchain/")
            {
                return true;
            }
        }
        if let Some(lib_dir) = normalized.strip_prefix("-L") {
            if lib_dir.contains("/syslib/libuuid-sysroot/")
                || lib_dir.contains("/syslib/libuuid/")
                || lib_dir.contains("/syslib/alsa/")
                || lib_dir.contains("/syslib/xcb/")
            {
                return true;
            }
        }
    }
    false
}

/// `Some(replacement)` for a codegen option of `-C link-arg=` / `link-args=`
/// that is wholly incompatible (`None` inside = drop it), or a filtered
/// `link-args=` value.
enum LinkArgEdit {
    Keep,
    Drop,
    Replace(String),
}

fn edit_link_arg(codegen: &str, strip_catalogue_sysroot: bool) -> LinkArgEdit {
    if let Some(value) = codegen.strip_prefix("link-arg=") {
        return if incompatible(value, strip_catalogue_sysroot) {
            LinkArgEdit::Drop
        } else {
            LinkArgEdit::Keep
        };
    }
    if let Some(value) = codegen.strip_prefix("link-args=") {
        let kept: Vec<&str> = value
            .split_whitespace()
            .filter(|w| !incompatible(w, strip_catalogue_sysroot))
            .collect();
        let total = value.split_whitespace().count();
        return match kept.len() {
            0 if total > 0 => LinkArgEdit::Drop,
            n if n == total => LinkArgEdit::Keep,
            _ => LinkArgEdit::Replace(format!("link-args={}", kept.join(" "))),
        };
    }
    LinkArgEdit::Keep
}

fn has_catalogue_sysroot_link_arg(args: &[String]) -> bool {
    args.iter().any(|arg| {
        let normalized = arg.replace('\\', "/");
        (normalized.contains("--sysroot=")
            && (normalized.contains("/syslib/gnu-linux-toolchain/")
                || normalized.contains("/syslib/musl-linux-toolchain/")))
            || normalized.contains("/syslib/libuuid-sysroot/")
            || normalized.contains("/syslib/libuuid/")
            || normalized.contains("/syslib/alsa/")
            || normalized.contains("/syslib/xcb/")
    })
}

fn has_linker_features_no_lld(args: &[String]) -> bool {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let codegen = if arg == "-C" || arg == "--codegen" {
            iter.next().map(String::as_str)
        } else if let Some(rest) = arg.strip_prefix("--codegen=") {
            Some(rest)
        } else {
            arg.strip_prefix("-C")
        };
        if let Some(opt) = codegen {
            if let Some(features) = opt.strip_prefix("linker-features=") {
                if features.split(',').any(|f| f.trim() == "-lld") {
                    return true;
                }
            }
        }
    }
    false
}

/// The one triple where rustc emits `-fuse-ld=lld` on its own and where
/// `-C linker-features` is stable.
const RUSTC_LLD_TRIPLE: &str = "x86_64-unknown-linux-gnu";

/// The value of the last `--target` in `args`, any spelling.
fn target_arg(args: &[String]) -> Option<&str> {
    let mut found = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--target" {
            found = iter.next().map(String::as_str);
        } else if let Some(value) = arg.strip_prefix("--target=") {
            found = Some(value);
        }
    }
    found
}

/// Is `linker` one of soldr's own managed linkers that should normalize to
/// system `cc` on host-only `build_script_*` and `proc-macro` units?
///
/// Recognizes managed `clang-<20 hex>` shims, host `cc-<20 hex>` shims, and
/// soldr's catalogue Linux GNU/musl toolchain drivers under
/// `syslib/{gnu,musl}-linux-toolchain/.../*-gcc` (soldr#5766, BS-02 / META-07).
/// User-chosen linkers (e.g. `/usr/bin/gcc`, `dylint-link`) are left alone.
fn is_catalogue_linux_gcc(linker: &str) -> bool {
    let Some(name) = Path::new(linker).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let suffix = crate::platform::executable::name::script_suffix();
    let stem = name.strip_suffix(suffix).unwrap_or(name);
    let normalized = linker.replace('\\', "/");
    let is_catalogue_linux_dir = normalized.contains("/syslib/gnu-linux-toolchain/")
        || normalized.contains("/syslib/musl-linux-toolchain/");
    let is_catalogue_gcc = stem
        .strip_suffix("-gcc")
        .is_some_and(|prefix| !prefix.is_empty());
    is_catalogue_linux_dir && is_catalogue_gcc
}

fn is_soldr_managed_linker(linker: &str) -> bool {
    if crate::llvm_fetch_wait::names_managed_shim(linker) {
        return true;
    }
    let Some(name) = Path::new(linker).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let suffix = crate::platform::executable::name::script_suffix();
    let stem = name.strip_suffix(suffix).unwrap_or(name);
    if stem
        .strip_prefix("cc-")
        .is_some_and(|digest| digest.len() == 20 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return true;
    }
    is_catalogue_linux_gcc(linker)
}

/// Rewrite one host-tool link: `-C linker=` becomes `cc` (and is added when
/// the unit names no linker), incompatible link-args are removed, and on an
/// x86_64 GNU/Linux `host` rustc's own lld feature is switched off. Returns
/// `None` when `args` is not a build-script or proc-macro link through a
/// soldr-managed linker or the default linker, or `cc` is `None`.
///
/// Pure: reads no fetch state, so the result is the same whether the managed
/// LLVM is pending or complete.
pub(crate) fn rewrite_host_tool_link(
    args: &[String],
    cc: Option<&Path>,
    host: &str,
) -> Option<Vec<String>> {
    let cc = cc?.to_str()?;
    let linker = crate::llvm_fetch_wait::linker_arg(args);
    // soldr#4774 / soldr#5766 (BS-02, META-07): a host-tool link that names no
    // linker (Dylint), a managed shim (`clang-<digest>` / `cc-<digest>`), or a
    // catalogue Linux toolchain driver (`x86_64-conda-linux-gnu-gcc`) all
    // normalize to the exact same system-`cc` link invocation so build scripts
    // and proc-macros share one cache key across build, clippy, nextest, and
    // dylint. A linker the user chose explicitly is still left alone.
    if !is_host_tool_unit(args)
        || !crate::llvm_fetch_wait::invocation_links(args)
        || !linker.is_none_or(is_soldr_managed_linker)
    {
        return None;
    }
    let add_linker = linker.is_none();
    let strip_catalogue_sysroot =
        linker.is_some_and(is_catalogue_linux_gcc) || has_catalogue_sysroot_link_arg(args);
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let separate = arg == "-C" || arg == "--codegen";
        let codegen = if separate {
            iter.clone().next().map(String::as_str)
        } else if let Some(rest) = arg.strip_prefix("--codegen=") {
            Some(rest)
        } else {
            arg.strip_prefix("-C")
        };
        let Some(codegen) = codegen else {
            out.push(arg.clone());
            continue;
        };
        let prefix = if separate {
            None
        } else if arg.starts_with("--codegen=") {
            Some("--codegen=")
        } else {
            Some("-C")
        };
        let rebuilt = |value: &str| match prefix {
            Some(p) => vec![format!("{p}{value}")],
            None => vec![arg.clone(), value.to_string()],
        };
        let new_value = if codegen.starts_with("linker=") {
            Some(format!("linker={cc}"))
        } else if strip_catalogue_sysroot && codegen == "link-self-contained=no" {
            if separate {
                iter.next();
            }
            continue;
        } else {
            match edit_link_arg(codegen, strip_catalogue_sysroot) {
                LinkArgEdit::Keep => None,
                LinkArgEdit::Replace(v) => Some(v),
                LinkArgEdit::Drop => {
                    if separate {
                        iter.next();
                    }
                    continue;
                }
            }
        };
        match new_value {
            Some(v) => {
                if separate {
                    iter.next();
                }
                out.extend(rebuilt(&v));
            }
            None => out.push(arg.clone()),
        }
    }
    if add_linker {
        out.extend(["-C".to_string(), format!("linker={cc}")]);
    }
    if host == RUSTC_LLD_TRIPLE
        && target_arg(args).is_none_or(|target| target == host)
        && !has_linker_features_no_lld(&out)
    {
        out.extend(["-C".to_string(), "linker-features=-lld".to_string()]);
    }
    Some(out)
}

/// Origin of a verified system `cc` executable (`ADV-7-10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CcOrigin {
    /// Standard system `/usr/bin/cc` present on `PATH`.
    StandardSystem,
    /// Executable `cc` resolved from another directory on `PATH`.
    PathFallback,
}

/// Verified, executable system `cc` driver (`ADV-7-10`, forge-ci/soldr#5834).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedSystemCc {
    path: PathBuf,
    origin: CcOrigin,
}

impl VerifiedSystemCc {
    pub(crate) fn into_path(self) -> PathBuf {
        self.path
    }

    fn verify_executable(candidate: PathBuf, origin: CcOrigin) -> Option<Self> {
        if !candidate.is_file() {
            return None;
        }
        // Check Unix execute permission bits via the cross-platform
        // `soldr_platform` boundary (returns `None` on Windows).
        if let Some(mode) = crate::platform::fs::permissions::mode(&candidate) {
            if (mode & 0o111) == 0 {
                return None;
            }
        }
        // Keep `/usr/bin/cc` stable when standard system cc is selected;
        // canonicalize non-standard PATH entries so symlinked wrappers settle
        // to one deterministic path.
        let path = match origin {
            CcOrigin::StandardSystem => candidate,
            CcOrigin::PathFallback => std::fs::canonicalize(&candidate).unwrap_or(candidate),
        };
        Some(Self { path, origin })
    }

    pub(crate) fn resolve_on_path(path: Option<&OsStr>) -> Option<Self> {
        let name = format!("cc{}", std::env::consts::EXE_SUFFIX);
        let dirs: Vec<PathBuf> = std::env::split_paths(path?).collect();
        // ADV-7-10: prefer standard `/usr/bin/cc` whenever `/usr/bin` appears
        // on PATH so Nix/conda/user-local PATH ordering never splits build-script
        // or proc-macro linker cache keys across shells.
        if let Some(std_dir) = dirs
            .iter()
            .find(|dir| dir.as_path() == Path::new("/usr/bin"))
        {
            if let Some(verified) =
                Self::verify_executable(std_dir.join(&name), CcOrigin::StandardSystem)
            {
                return Some(verified);
            }
        }
        dirs.into_iter()
            .find_map(|dir| Self::verify_executable(dir.join(&name), CcOrigin::PathFallback))
    }
}

/// The first verified executable `cc` on `path` (preferring standard
/// `/usr/bin/cc` when `/usr/bin` is on `path`), or `None`.
pub(crate) fn find_cc(path: Option<&OsStr>) -> Option<PathBuf> {
    VerifiedSystemCc::resolve_on_path(path).map(VerifiedSystemCc::into_path)
}

/// [`rewrite_host_tool_link`] with the system `cc` from this process's `PATH`.
/// Never rewrites on Windows, where `cc` is not the link driver.
pub(crate) fn rewrite_with_system_cc(args: &[String]) -> Option<Vec<String>> {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return None;
    }
    let path = crate::core::EnvKey::Path.get_os();
    rewrite_host_tool_link(
        args,
        find_cc(path.as_deref()).as_deref(),
        crate::platform::host::facts::triple(),
    )
}

#[cfg(test)]
#[path = "host_tool_link_tests.rs"]
mod tests;

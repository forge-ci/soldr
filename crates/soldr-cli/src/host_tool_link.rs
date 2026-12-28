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

/// Is this `link-arg(s)` value a clang-driver argument gcc would reject?
fn incompatible(value: &str) -> bool {
    value.starts_with("--ld-path=") || value.starts_with("-fuse-ld=")
}

/// `Some(replacement)` for a codegen option of `-C link-arg=` / `link-args=`
/// that is wholly incompatible (`None` inside = drop it), or a filtered
/// `link-args=` value.
enum LinkArgEdit {
    Keep,
    Drop,
    Replace(String),
}

fn edit_link_arg(codegen: &str) -> LinkArgEdit {
    if let Some(value) = codegen.strip_prefix("link-arg=") {
        return if incompatible(value) {
            LinkArgEdit::Drop
        } else {
            LinkArgEdit::Keep
        };
    }
    if let Some(value) = codegen.strip_prefix("link-args=") {
        let kept: Vec<&str> = value
            .split_whitespace()
            .filter(|w| !incompatible(w))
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
    let normalized = linker.replace('\\', "/");
    let is_catalogue_linux_dir = normalized.contains("/syslib/gnu-linux-toolchain/")
        || normalized.contains("/syslib/musl-linux-toolchain/");
    let is_catalogue_gcc = stem.ends_with("-conda-linux-gnu-gcc")
        || stem.ends_with("-linux-musl-gcc")
        || stem.ends_with("-linux-gnu-gcc");
    is_catalogue_linux_dir && is_catalogue_gcc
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
        } else {
            match edit_link_arg(codegen) {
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
    if host == RUSTC_LLD_TRIPLE && target_arg(args).is_none_or(|target| target == host) {
        out.extend(["-C".to_string(), "linker-features=-lld".to_string()]);
    }
    Some(out)
}

/// The first executable `cc` on `path`, or `None`.
pub(crate) fn find_cc(path: Option<&OsStr>) -> Option<PathBuf> {
    let name = format!("cc{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(path?)
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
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

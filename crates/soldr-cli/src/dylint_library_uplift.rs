//! Uplift Dylint's toolchain-suffixed library copy (soldr#3989).
//!
//! `cargo-dylint` looks for `lib<name>@<toolchain>.<ext>` in the profile
//! directory (`<target>/release/`). `dylint-link` writes that copy itself
//! (soldr sets `DYLINT_LINK_ENABLE_COPY_LIBRARY`, see `dylint_toolchain.rs`),
//! deriving the profile directory from rustc's output path. Under the cached
//! rustc wrapper, the copy is materialized as a link output beside the plain
//! library in rustc's `--out-dir`, which with Cargo's build-dir layout is
//! `<profile>/build/<package>/<hash>/out`. Cargo uplifts only the plain
//! library, so the suffixed copy never reached `<profile>/` and cargo-dylint
//! failed with "Could not find ... despite successful build".
//!
//! After a successful `soldr-dylint` rustc invocation this module copies any
//! suffixed library from such an out-dir up to the profile directory, which is
//! what `dylint-link`'s own `strip_build` would have done.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static PUBLISH_TMP_NONCE: AtomicU64 = AtomicU64::new(0);

/// Copies every `lib<crate>@*<dll suffix>` in rustc's build-dir-layout
/// `--out-dir` up to the profile directory. Best effort: the build already
/// succeeded, and cargo-dylint reports a missing library on its own.
pub(crate) fn uplift_suffixed_library(rustc_args: &[String]) {
    let Some(plan) = UpliftPlan::from_rustc_args(rustc_args) else {
        return;
    };
    for source in plan.suffixed_libraries() {
        let Some(name) = source.file_name() else {
            continue;
        };
        let dest = plan.profile_dir.join(name);
        if let Err(err) = crate::core::ValidatedDylintLibrary::validate(&source) {
            eprintln!("soldr-dylint: refusing to uplift invalid Dylint library ({err})");
            let _ = std::fs::remove_file(&dest);
            continue;
        }
        if files_equal(&source, &dest) {
            continue;
        }
        if let Err(err) = publish_copy(&source, &dest) {
            eprintln!(
                "soldr-dylint: could not copy {} to {}: {err}",
                source.display(),
                dest.display()
            );
        }
    }
}

/// Atomically pre-place `lib<name>@<toolchain><ext>` beside every built plain
/// lint library in a `DYLINT_BUILDING_LIBRARIES=1` cargo build's profile
/// directory (soldr#4488).
///
/// Upstream `cargo-dylint` 6.6.0 calls `dylint_internal::link::copy_library`
/// right after Cargo exits when `DYLINT_LINK_ENABLE_COPY_LIBRARY` is unset. If
/// the suffixed destination differs from the plain library, upstream calls
/// `std::fs::copy`, truncating the shared `.so` inode in place and crashing
/// concurrent `dylint-driver` readers with `SIGBUS`/`SIGSEGV`. Pre-placing the
/// exact bytes through a same-directory temp file and atomic rename ensures
/// existing readers keep their old inode intact and upstream's equality check
/// skips the in-place copy.
pub(crate) fn preplace_suffixed_libraries_for_successful_build(
    output: crate::core::SuccessfulBuildOutput<&[String]>,
    fallback_toolchain: Option<&str>,
) {
    preplace_suffixed_libraries_for_library_build(output.into_inner(), fallback_toolchain);
}

pub(crate) fn preplace_suffixed_libraries_for_library_build(
    cargo_args: &[String],
    fallback_toolchain: Option<&str>,
) {
    let Some(plan) = LibraryBuildPreplacePlan::from_cargo_args(cargo_args, fallback_toolchain)
    else {
        return;
    };
    publish_plain_libraries_as_suffixed(&plan.profile_dir, &plan.toolchain);
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LibraryBuildPreplacePlan {
    pub(crate) profile_dir: PathBuf,
    pub(crate) toolchain: String,
}

impl LibraryBuildPreplacePlan {
    pub(crate) fn from_cargo_args(
        cargo_args: &[String],
        fallback_toolchain: Option<&str>,
    ) -> Option<Self> {
        let parsed = soldr_core::cargo_args::ParsedCargoInvocation::parse(cargo_args);
        let target_dir = PathBuf::from(parsed.target_dir.as_deref()?);
        let toolchain = target_dir
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| looks_like_dylint_toolchain_dir(name))
            .or(fallback_toolchain)
            .filter(|name| !name.is_empty())?
            .to_string();
        let profile = parsed
            .effective_profile()
            .unwrap_or(soldr_core::cargo_args::CargoProfile::Dev);
        Some(Self {
            profile_dir: target_dir.join(profile.target_dir_name()),
            toolchain,
        })
    }
}

fn looks_like_dylint_toolchain_dir(name: &str) -> bool {
    name.starts_with("nightly-") || crate::dylint_libraries::is_dated_nightly(name)
}

pub(crate) fn publish_plain_libraries_as_suffixed(profile_dir: &Path, toolchain: &str) {
    let Ok(entries) = std::fs::read_dir(profile_dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let source = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = source.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(lib_name) = plain_library_stem(name) else {
            continue;
        };
        let dest = profile_dir.join(suffixed_library_filename(lib_name, toolchain));
        // soldr#5656: never publish a symbol-less stub dylib into the
        // toolchain-suffixed path that `cargo-dylint` loads.
        if let Err(err) = crate::core::ValidatedDylintLibrary::validate(&source) {
            eprintln!("soldr-dylint: refusing to publish invalid Dylint library ({err})");
            let _ = std::fs::remove_file(&dest);
            continue;
        }
        if files_equal(&source, &dest) {
            continue;
        }
        if let Err(err) = publish_copy(&source, &dest) {
            eprintln!(
                "soldr-dylint: could not atomically publish {} to {}: {err}",
                source.display(),
                dest.display()
            );
        }
    }
}

pub(crate) fn plain_library_stem(file_name: &str) -> Option<&str> {
    if file_name.starts_with('.') {
        return None;
    }
    let without_prefix = file_name.strip_prefix(std::env::consts::DLL_PREFIX)?;
    let stem = without_prefix.strip_suffix(std::env::consts::DLL_SUFFIX)?;
    if stem.is_empty() || stem.contains('@') {
        return None;
    }
    Some(stem)
}

pub(crate) fn suffixed_library_filename(lib_name: &str, toolchain: &str) -> String {
    format!(
        "{}{lib_name}@{toolchain}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UpliftPlan {
    pub(crate) out_dir: PathBuf,
    pub(crate) profile_dir: PathBuf,
    pub(crate) crate_name: String,
}

impl UpliftPlan {
    /// A plan only for a cdylib whose `--out-dir` is
    /// `<profile>/build/<package>/<16-hex hash>/out`.
    pub(crate) fn from_rustc_args(args: &[String]) -> Option<Self> {
        let crate_name = flag_value(args, "--crate-name")?;
        if !flag_values(args, "--crate-type").any(|value| value == "cdylib") {
            return None;
        }
        let out_dir = PathBuf::from(flag_value(args, "--out-dir")?);
        let profile_dir = profile_dir_of_build_out(&out_dir)?;
        Some(Self {
            out_dir,
            profile_dir,
            crate_name: crate_name.to_string(),
        })
    }

    fn suffixed_libraries(&self) -> Vec<PathBuf> {
        let prefix = format!("{}{}@", std::env::consts::DLL_PREFIX, self.crate_name);
        let Ok(entries) = std::fs::read_dir(&self.out_dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| is_suffixed_library_name(name, &prefix))
            })
            .collect()
    }
}

pub(crate) fn is_suffixed_library_name(name: &str, prefix: &str) -> bool {
    name.starts_with(prefix) && name.ends_with(std::env::consts::DLL_SUFFIX)
}

/// `<profile>/build/<package>/<hash>/out` -> `<profile>`.
pub(crate) fn profile_dir_of_build_out(out_dir: &Path) -> Option<PathBuf> {
    if out_dir.file_name()? != "out" {
        return None;
    }
    let hash_dir = out_dir.parent()?;
    let hash = hash_dir.file_name()?.to_str()?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let build_dir = hash_dir.parent()?.parent()?;
    if build_dir.file_name()? != "build" {
        return None;
    }
    build_dir.parent().map(Path::to_path_buf)
}

/// soldr#4400 / soldr#4488: copy to a unique temporary file beside `dest`, then
/// atomically replace `dest`. Checkouts with the same lints share one library
/// store, so another run's cargo-dylint may have `dest` mapped right now;
/// `fs::copy` would truncate that inode in place and trigger `SIGBUS`.
pub(crate) fn publish_copy(source: &Path, dest: &Path) -> std::io::Result<()> {
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    let nonce = PUBLISH_TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let temporary = dest.with_file_name(format!(".{name}.{}.{nonce}.tmp", std::process::id()));
    let result = std::fs::copy(source, &temporary)
        .and_then(|_| crate::platform::fs::replace::atomic_replace(&temporary, dest));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Equal content means no copy, so the uplifted file's mtime does not change
/// and Cargo does not rebuild the crates rustc recorded it as a dependency of.
pub(crate) fn files_equal(lhs: &Path, rhs: &Path) -> bool {
    match (std::fs::read(lhs), std::fs::read(rhs)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn flag_values<'a>(args: &'a [String], flag: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    let eq_prefix = format!("{flag}=");
    args.iter().enumerate().filter_map(move |(index, arg)| {
        if arg == flag {
            args.get(index + 1).map(String::as_str)
        } else {
            arg.strip_prefix(eq_prefix.as_str())
        }
    })
}

fn flag_value<'a>(args: &'a [String], flag: &'a str) -> Option<&'a str> {
    flag_values(args, flag).next()
}

#[cfg(test)]
#[path = "dylint_library_uplift_tests.rs"]
mod tests;

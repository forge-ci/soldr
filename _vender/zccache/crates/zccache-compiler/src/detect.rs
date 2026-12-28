//! Compiler family detection from the compiler executable path.

use super::CompilerFamily;

/// Source file extensions we recognize as C/C++.
#[cfg(feature = "native")]
pub(crate) const SOURCE_EXTENSIONS: &[&str] = &[
    "c", "cc", "cpp", "cxx", "c++", "C", "m", "mm", "i", "ii", "cppm", "ixx", "s", "S",
];

/// File extensions that imply module-interface mode even without `-x c++-module`.
#[cfg(feature = "native")]
pub(crate) const MODULE_EXTENSIONS: &[&str] = &["cppm", "ixx"];

fn executable_stem(executable: &str) -> &str {
    let basename = executable.rsplit(['/', '\\']).next().unwrap_or(executable);
    basename
        .strip_suffix(".exe")
        .or_else(|| basename.strip_suffix(".EXE"))
        .unwrap_or(basename)
}

/// Whether `executable` is Dylint's compiler driver.
///
/// Keep this deliberately exact. Treating arbitrary `*-driver` programs as
/// rustc-compatible would let an unrelated executable enter the Rust cache
/// path without a modeled argv or cache-key contract.
#[must_use]
pub fn is_dylint_driver(executable: &str) -> bool {
    executable_stem(executable) == "dylint-driver"
}

/// Return the inner rustc argv from Dylint's nested compiler shape.
///
/// Dylint invokes `<dylint-driver> <rustc> <rustc-args...>`. The outer
/// driver and complete argv must still be executed unchanged; this slice is
/// only for rustc-style parsing and key construction.
pub fn dylint_inner_rustc_args<'a>(
    compiler: &str,
    args: &'a [String],
) -> Result<Option<(&'a str, &'a [String])>, &'static str> {
    if !is_dylint_driver(compiler) {
        return Ok(None);
    }
    let Some((inner, rustc_args)) = args.split_first() else {
        return Err("dylint-driver requires an inner rustc executable");
    };
    let inner_stem = executable_stem(inner);
    if inner_stem != "rustc" && !inner_stem.starts_with("rustc-") {
        return Err("dylint-driver inner rustc executable is missing or unsupported");
    }
    Ok(Some((inner.as_str(), rustc_args)))
}

/// Recognized compiler or tool driver parsed from an executable basename.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompilerDriver {
    /// `rustfmt` / `rustfmt-<ver>`
    Rustfmt,
    /// `rustc` / `rustc-<ver>`
    Rustc,
    /// `clippy-driver` / `clippy-driver-<ver>`
    ClippyDriver,
    /// Exact `dylint-driver`
    DylintDriver,
    /// `clang-cl`, `clang-cl-<ver>`, or target-prefixed `<target>-clang-cl[-<ver>]`
    ClangCl,
    /// `clang`, `clang++`, `<target>-clang[-<ver>]`, etc.
    Clang,
    /// Emscripten `emcc` / `em++`
    Emcc,
    /// Microsoft's `cl` / `cl.exe` (case-insensitive)
    MsvcCl,
    /// GCC, `g++`, `cc`, or other GNU-compatible driver
    Gcc,
}

impl CompilerDriver {
    /// Compiler family corresponding to this driver.
    #[must_use]
    pub const fn family(self) -> CompilerFamily {
        match self {
            Self::Rustfmt => CompilerFamily::Rustfmt,
            Self::Rustc | Self::ClippyDriver | Self::DylintDriver => CompilerFamily::Rustc,
            Self::ClangCl | Self::MsvcCl => CompilerFamily::Msvc,
            Self::Clang | Self::Emcc => CompilerFamily::Clang,
            Self::Gcc => CompilerFamily::Gcc,
        }
    }
}

/// Structured compiler identity parsed from an executable path or basename.
///
/// Decomposes names such as `x86_64-pc-windows-msvc-clang-cl-19.exe` into:
/// - `target_prefix`: `Some("x86_64-pc-windows-msvc")`
/// - `driver`: [`CompilerDriver::ClangCl`]
/// - `version_suffix`: `Some("19")`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompilerIdentity {
    pub target_prefix: Option<String>,
    pub driver: CompilerDriver,
    pub version_suffix: Option<String>,
}

impl CompilerIdentity {
    /// Parse a compiler executable path or basename into a typed identity.
    #[must_use]
    pub fn parse(executable: &str) -> Self {
        if is_dylint_driver(executable) {
            return Self {
                target_prefix: None,
                driver: CompilerDriver::DylintDriver,
                version_suffix: None,
            };
        }
        let stem = strip_executable_extension(executable);
        if let Some(identity) = parse_unprefixed_driver(stem, "rustfmt", CompilerDriver::Rustfmt) {
            return identity;
        }
        if let Some(identity) = parse_unprefixed_driver(stem, "rustc", CompilerDriver::Rustc) {
            return identity;
        }
        if let Some(identity) =
            parse_unprefixed_driver(stem, "clippy-driver", CompilerDriver::ClippyDriver)
        {
            return identity;
        }
        // `clang-cl` speaks MSVC argument syntax. Classify both bare
        // `clang-cl[-<ver>]` and target-prefixed `<target>-clang-cl[-<ver>]`
        // as `ClangCl` -> `CompilerFamily::Msvc` so the MSVC parser handles
        // `/Fo`, `/c`, etc. and GCC `-MF` depfiles are never injected
        // (zccache#261, soldr#5345).
        if let Some(identity) = parse_clang_cl_identity(stem) {
            return identity;
        }
        if stem == "emcc" || stem == "em++" {
            return Self {
                target_prefix: None,
                driver: CompilerDriver::Emcc,
                version_suffix: None,
            };
        }
        if let Some(identity) = parse_clang_identity(stem) {
            return identity;
        }
        if stem.eq_ignore_ascii_case("cl") {
            return Self {
                target_prefix: None,
                driver: CompilerDriver::MsvcCl,
                version_suffix: None,
            };
        }
        parse_gcc_identity(stem)
    }

    /// Compiler family implied by this identity's driver.
    #[must_use]
    pub const fn family(&self) -> CompilerFamily {
        self.driver.family()
    }
}

/// Detect the compiler family from the compiler path.
#[must_use]
pub fn detect_family(compiler: &str) -> CompilerFamily {
    CompilerIdentity::parse(compiler).family()
}

/// Whether `compiler` is Microsoft's own `cl.exe` rather than `clang-cl`.
///
/// Both classify as [`CompilerFamily::Msvc`] because they share the argument
/// syntax, but they differ where it matters for system-include discovery:
/// `clang-cl` is a clang driver and answers `-v -E`, while `cl.exe` has no
/// discovery mode at all and takes its search roots from `%INCLUDE%`.
#[must_use]
pub fn is_msvc_cl(compiler: &str) -> bool {
    CompilerIdentity::parse(compiler).driver == CompilerDriver::MsvcCl
}

/// Strip a non-numeric trailing `.<ext>` (`.exe`, `.cmd`, `.sh`, etc.) while
/// preserving dotted numeric version suffixes like `clang-cl-19.1` or
/// `clippy-driver-1.78`.
fn strip_executable_extension(compiler: &str) -> &str {
    let basename = compiler.rsplit(['/', '\\']).next().unwrap_or(compiler);
    match basename.rsplit_once('.') {
        Some((stem, ext)) if !ext.is_empty() && !ext.bytes().all(|byte| byte.is_ascii_digit()) => {
            stem
        }
        _ => basename,
    }
}

fn parse_unprefixed_driver(
    stem: &str,
    driver_name: &str,
    driver: CompilerDriver,
) -> Option<CompilerIdentity> {
    if stem == driver_name {
        return Some(CompilerIdentity {
            target_prefix: None,
            driver,
            version_suffix: None,
        });
    }
    let suffix = stem.strip_prefix(driver_name)?.strip_prefix('-')?;
    Some(CompilerIdentity {
        target_prefix: None,
        driver,
        version_suffix: (!suffix.is_empty()).then(|| suffix.to_string()),
    })
}

fn parse_clang_cl_identity(stem: &str) -> Option<CompilerIdentity> {
    let lower = stem.to_ascii_lowercase();
    if lower == "clang-cl" {
        return Some(CompilerIdentity {
            target_prefix: None,
            driver: CompilerDriver::ClangCl,
            version_suffix: None,
        });
    }
    if let Some(rest) = lower.strip_prefix("clang-cl-") {
        if !rest.is_empty() {
            let suffix = &stem["clang-cl-".len()..];
            return Some(CompilerIdentity {
                target_prefix: None,
                driver: CompilerDriver::ClangCl,
                version_suffix: Some(suffix.to_string()),
            });
        }
    }
    if lower.ends_with("-clang-cl") {
        let prefix_len = stem.len() - "-clang-cl".len();
        if prefix_len > 0 {
            return Some(CompilerIdentity {
                target_prefix: Some(stem[..prefix_len].to_string()),
                driver: CompilerDriver::ClangCl,
                version_suffix: None,
            });
        }
    }
    if let Some(idx) = lower.rfind("-clang-cl-") {
        let suffix_start = idx + "-clang-cl-".len();
        if idx > 0 && suffix_start < stem.len() {
            return Some(CompilerIdentity {
                target_prefix: Some(stem[..idx].to_string()),
                driver: CompilerDriver::ClangCl,
                version_suffix: Some(stem[suffix_start..].to_string()),
            });
        }
    }
    None
}

fn parse_clang_identity(stem: &str) -> Option<CompilerIdentity> {
    if !stem.contains("clang") {
        return None;
    }
    for token in ["clang++", "clang"] {
        if let Some(idx) = stem.rfind(token) {
            let prefix = if idx > 0 {
                stem[..idx].strip_suffix('-').map(str::to_string)
            } else {
                None
            };
            let rest = &stem[idx + token.len()..];
            let version_suffix = rest
                .strip_prefix('-')
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            return Some(CompilerIdentity {
                target_prefix: prefix,
                driver: CompilerDriver::Clang,
                version_suffix,
            });
        }
    }
    Some(CompilerIdentity {
        target_prefix: None,
        driver: CompilerDriver::Clang,
        version_suffix: None,
    })
}

fn parse_gcc_identity(stem: &str) -> CompilerIdentity {
    for token in ["g++", "gcc", "c++", "cc"] {
        if stem == token {
            return CompilerIdentity {
                target_prefix: None,
                driver: CompilerDriver::Gcc,
                version_suffix: None,
            };
        }
        if let Some(rest) = stem.strip_prefix(token).and_then(|r| r.strip_prefix('-')) {
            if !rest.is_empty() && rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                return CompilerIdentity {
                    target_prefix: None,
                    driver: CompilerDriver::Gcc,
                    version_suffix: Some(rest.to_string()),
                };
            }
        }
        let needle = format!("-{token}");
        if let Some(prefix) = stem.strip_suffix(&needle) {
            if !prefix.is_empty() {
                return CompilerIdentity {
                    target_prefix: Some(prefix.to_string()),
                    driver: CompilerDriver::Gcc,
                    version_suffix: None,
                };
            }
        }
        let mid = format!("-{token}-");
        if let Some(idx) = stem.rfind(&mid) {
            let suffix = &stem[idx + mid.len()..];
            if idx > 0
                && !suffix.is_empty()
                && suffix.bytes().next().is_some_and(|b| b.is_ascii_digit())
            {
                return CompilerIdentity {
                    target_prefix: Some(stem[..idx].to_string()),
                    driver: CompilerDriver::Gcc,
                    version_suffix: Some(suffix.to_string()),
                };
            }
        }
    }
    CompilerIdentity {
        target_prefix: None,
        driver: CompilerDriver::Gcc,
        version_suffix: None,
    }
}

/// Whether the executable basename refers to clang-cl (the MSVC-syntax driver).
///
/// Matches `clang-cl`, `clang-cl-17`, `Clang-CL.EXE`, and target-prefixed
/// wrappers like `x86_64-pc-windows-msvc-clang-cl` or
/// `x86_64-pc-windows-msvc-clang-cl-19.exe`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_clang_cl_name(name: &str) -> bool {
    parse_clang_cl_identity(strip_executable_extension(name)).is_some()
}

/// Check if a path looks like a C/C++ source file.
#[cfg(feature = "native")]
pub fn is_source_file(path: &str) -> bool {
    if let Some(ext) = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
    {
        SOURCE_EXTENSIONS.contains(&ext)
    } else {
        false
    }
}

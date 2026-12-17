//! Tagged compiler argv dispatch (forge-ci/soldr#5132, #5013, #4965).
//!
//! Separates Rust compiler invocations (`Rustc`), native C/C++/ASM compiler
//! invocations (`Cxx`), and nested Rust driver callbacks (`NestedDriver` such
//! as `clippy-driver <rustc> <args...>` or `dylint-driver <rustc> <args...>`)
//! at classification time so rustc-only flag parsers (`--crate-name`,
//! `--crate-type`, `--out-dir`, etc.) cannot silently run on C/C++/ASM argv.

use zccache::compiler::{detect_family, CompilerFamily};

/// Tagged compiler invocation parsed from a compile request's raw argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompilerCommand<'a> {
    /// Direct `rustc` / `rustdoc` (or unknown Rust wrapper) invocation.
    Rustc {
        compiler: &'a str,
        args: &'a [String],
    },
    /// Native C/C++/ASM compiler invocation (`gcc`, `clang`, `cc`, `cl.exe`, `clang-cl`, ...).
    Cxx {
        compiler: &'a str,
        family: CompilerFamily,
        args: &'a [String],
    },
    /// Nested Rust driver wrapping `rustc` (`clippy-driver` or `dylint-driver`).
    /// When Cargo invokes `<driver> <rustc> <args...>`, `inner_compiler` holds
    /// `<rustc>` and `args` holds only the rustc flags after it.
    NestedDriver {
        driver: &'a str,
        inner_compiler: Option<&'a str>,
        args: &'a [String],
    },
}

impl<'a> CompilerCommand<'a> {
    /// Classify a raw compiler argv (`argv[0]` is the compiler executable).
    pub fn classify(argv: &'a [String]) -> Option<Self> {
        let compiler = argv.first().map(String::as_str).filter(|s| !s.is_empty())?;
        let rest = &argv[1..];
        let stem = executable_stem(compiler);

        if is_nested_rust_driver_stem(stem) {
            if let Some((first, tail)) = rest.split_first() {
                if is_rustc_executable(first) {
                    return Some(Self::NestedDriver {
                        driver: compiler,
                        inner_compiler: Some(first.as_str()),
                        args: tail,
                    });
                }
            }
            return Some(Self::NestedDriver {
                driver: compiler,
                inner_compiler: None,
                args: rest,
            });
        }

        if stem == "rustdoc"
            || stem.starts_with("rustdoc-")
            || stem == "rustc"
            || stem.starts_with("rustc-")
        {
            return Some(Self::Rustc {
                compiler,
                args: rest,
            });
        }

        let family = detect_family(compiler);
        if matches!(
            family,
            CompilerFamily::Gcc | CompilerFamily::Clang | CompilerFamily::Msvc
        ) {
            return Some(Self::Cxx {
                compiler,
                family,
                args: rest,
            });
        }

        Some(Self::Rustc {
            compiler,
            args: rest,
        })
    }

    /// Top-level compiler/driver executable (`argv[0]`).
    pub fn compiler(&self) -> &'a str {
        match self {
            Self::Rustc { compiler, .. } | Self::Cxx { compiler, .. } => compiler,
            Self::NestedDriver { driver, .. } => driver,
        }
    }

    /// Rustc argument slice, or `None` for C/C++/ASM invocations so rustc-only
    /// flag parsers cannot silently run on native compiler argv.
    pub fn rustc_args(&self) -> Option<&'a [String]> {
        match self {
            Self::Rustc { args, .. } | Self::NestedDriver { args, .. } => Some(args),
            Self::Cxx { .. } => None,
        }
    }

    /// True when the invocation is `rustc`, `clippy-driver`, or `dylint-driver`
    /// (eligible for Linux jemalloc THP `MALLOC_CONF` injection).
    pub fn is_rustc_driver(&self) -> bool {
        match self {
            Self::NestedDriver { .. } => true,
            Self::Rustc { compiler, .. } => {
                let stem = executable_stem(compiler);
                stem == "rustc" || stem.starts_with("rustc-")
            }
            Self::Cxx { .. } => false,
        }
    }

    /// Extract `--crate-name` from a Rust invocation. Always `None` for `Cxx`.
    pub fn crate_name(&self) -> Option<&'a str> {
        let mut iter = self.rustc_args()?.iter();
        while let Some(arg) = iter.next() {
            if arg == "--crate-name" {
                return iter.next().map(String::as_str);
            }
            if let Some(value) = arg.strip_prefix("--crate-name=") {
                return Some(value);
            }
        }
        None
    }

    /// Extract `--out-dir` from a Rust invocation. Always `None` for `Cxx`.
    pub fn out_dir(&self) -> Option<&'a str> {
        let mut iter = self.rustc_args()?.iter();
        while let Some(arg) = iter.next() {
            if arg == "--out-dir" {
                return iter.next().map(String::as_str);
            }
            if let Some(value) = arg.strip_prefix("--out-dir=") {
                return Some(value);
            }
        }
        None
    }
}

fn basename_of(program: &str) -> &str {
    program.rsplit(['/', '\\']).next().unwrap_or(program)
}

fn executable_stem(program: &str) -> &str {
    let basename = basename_of(program);
    basename
        .strip_suffix(".exe")
        .or_else(|| basename.strip_suffix(".EXE"))
        .unwrap_or(basename)
}

fn is_nested_rust_driver_stem(stem: &str) -> bool {
    stem == "clippy-driver"
        || stem.starts_with("clippy-driver-")
        || stem == "dylint-driver"
        || stem.starts_with("dylint-driver-")
}

fn is_rustc_executable(program: &str) -> bool {
    let name = basename_of(program);
    name.eq_ignore_ascii_case("rustc")
        || name.rsplit_once('.').is_some_and(|(stem, ext)| {
            stem.eq_ignore_ascii_case("rustc")
                && ["exe", "cmd", "bat"]
                    .iter()
                    .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn classifies_rustc_cxx_and_nested_driver_distinctly() {
        let rustc = argv(&["/usr/bin/rustc", "--crate-name", "demo", "src/lib.rs"]);
        let cmd = CompilerCommand::classify(&rustc).expect("rustc");
        assert!(matches!(cmd, CompilerCommand::Rustc { .. }));
        assert_eq!(cmd.crate_name(), Some("demo"));
        assert!(cmd.is_rustc_driver());

        let cxx = argv(&[
            "/usr/bin/clang",
            "--crate-name",
            "not-a-crate",
            "-c",
            "src/a.c",
        ]);
        let cmd = CompilerCommand::classify(&cxx).expect("cxx");
        assert!(matches!(
            cmd,
            CompilerCommand::Cxx {
                family: CompilerFamily::Clang,
                ..
            }
        ));
        assert_eq!(cmd.rustc_args(), None);
        assert_eq!(cmd.crate_name(), None);
        assert_eq!(cmd.out_dir(), None);
        assert!(!cmd.is_rustc_driver());

        let nested = argv(&[
            "/toolchain/bin/clippy-driver",
            "/toolchain/bin/rustc",
            "--crate-name",
            "demo",
            "--out-dir",
            "/target/debug/deps",
            "src/lib.rs",
        ]);
        let cmd = CompilerCommand::classify(&nested).expect("nested");
        assert_eq!(
            cmd,
            CompilerCommand::NestedDriver {
                driver: "/toolchain/bin/clippy-driver",
                inner_compiler: Some("/toolchain/bin/rustc"),
                args: &nested[2..],
            }
        );
        assert_eq!(cmd.crate_name(), Some("demo"));
        assert_eq!(cmd.out_dir(), Some("/target/debug/deps"));
        assert!(cmd.is_rustc_driver());
    }

    #[test]
    fn rustdoc_is_rustc_not_cxx_and_not_thp_driver() {
        let doc = argv(&[
            "/toolchain/bin/rustdoc",
            "--crate-name",
            "demo",
            "src/lib.rs",
        ]);
        let cmd = CompilerCommand::classify(&doc).expect("rustdoc");
        assert!(matches!(cmd, CompilerCommand::Rustc { .. }));
        assert_eq!(cmd.crate_name(), Some("demo"));
        assert!(!cmd.is_rustc_driver());
    }

    #[test]
    fn windows_backslash_nested_driver_strips_inner_rustc_on_any_host() {
        let win_nested = argv(&[
            r"C:\toolchain\bin\clippy-driver.exe",
            r"C:\toolchain\bin\rustc.exe",
            "--crate-name",
            "win_demo",
            "src\\lib.rs",
        ]);
        let cmd = CompilerCommand::classify(&win_nested).expect("win nested");
        assert_eq!(
            cmd,
            CompilerCommand::NestedDriver {
                driver: r"C:\toolchain\bin\clippy-driver.exe",
                inner_compiler: Some(r"C:\toolchain\bin\rustc.exe"),
                args: &win_nested[2..],
            }
        );
        assert_eq!(cmd.crate_name(), Some("win_demo"));
    }
}

//! Parallel rustc frontend injection (soldr#4778).
//!
//! A nightly rustc accepts `-Z unstable-options --jobs-frontend=N`, which
//! runs the type-checking frontend on `N` threads. On a large first-party
//! crate this is the difference between an 18.9 s and a 6.65 s check.
//!
//! The flag is added here, at spawn time, after the cache key was computed
//! (and `keys.rs` strips any thread-count flag besides), so it never changes
//! a cache key, a Cargo fingerprint or a `RUSTFLAGS` value. The client asks
//! for it through `ZCCACHE_FRONTEND_JOBS=<N>`; the daemon only honours that
//! request for a real compile on a compiler that reports a nightly or dev
//! `release:` and that was not already given a thread count.
//!
//! Probes (`-`, `--print`, `-vV`, `--help`), build scripts and Dylint UI /
//! golden diagnostic runs never receive it: diagnostic ordering is
//! intentionally non-deterministic for `N > 1`, and a probe is not a compile.

use std::path::Path;

/// Client environment variable carrying the requested frontend thread count.
pub(crate) const FRONTEND_JOBS_ENV: &str = "ZCCACHE_FRONTEND_JOBS";

/// The highest frontend width honoured. Wider brings contention, not speed.
pub(crate) const MAX_FRONTEND_JOBS: usize = 8;

/// Parse the requested width. Anything that is not an integer >= 2 means
/// "do not inject" (`0`, `1`, `off`, empty, garbage), so a pin to `1` is the
/// same as leaving the flag out.
pub(crate) fn requested_frontend_jobs(value: Option<&str>) -> Option<usize> {
    let jobs = value?.trim().parse::<usize>().ok()?;
    (jobs >= 2).then_some(jobs.min(MAX_FRONTEND_JOBS))
}

/// Whether a `-vV` report names a toolchain that accepts `-Z` flags.
pub(crate) fn release_accepts_unstable_flags(version: &str) -> bool {
    version.lines().any(|line| {
        line.trim()
            .strip_prefix("release:")
            .map(str::trim)
            .is_some_and(|release| release.contains("-nightly") || release.contains("-dev"))
    })
}

/// Whether this argv is a real crate compile that may run a parallel frontend.
pub(crate) fn is_parallel_frontend_candidate(args: &[String]) -> bool {
    let mut crate_name = None;
    for (index, arg) in args.iter().enumerate() {
        if arg == "-"
            || arg == "--help"
            || arg == "-vV"
            || arg == "-V"
            || arg == "--version"
            || arg == "--print"
            || arg.starts_with("--print=")
        {
            return false;
        }
        if crate::compiler::rustc_concurrency::rustc_concurrency_flag_width(args, index) > 0 {
            return false;
        }
        if arg == "--crate-name" {
            crate_name = args.get(index + 1).map(String::as_str);
        } else if let Some(name) = arg.strip_prefix("--crate-name=") {
            crate_name = Some(name);
        }
    }
    crate_name.is_some_and(|name| !name.starts_with("build_script_"))
}

/// The arguments to append to a rustc compile, or nothing.
pub(crate) fn frontend_jobs_args(
    args: &[String],
    requested: Option<usize>,
    accepts_unstable: bool,
) -> Vec<String> {
    match requested {
        Some(jobs) if accepts_unstable && is_parallel_frontend_candidate(args) => vec![
            "-Zunstable-options".to_string(),
            format!("--jobs-frontend={jobs}"),
        ],
        _ => Vec::new(),
    }
}

type ProbeKey = (std::path::PathBuf, Option<String>, Option<String>);

fn probe_cache() -> &'static dashmap::DashMap<ProbeKey, bool> {
    static CACHE: std::sync::OnceLock<dashmap::DashMap<ProbeKey, bool>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(dashmap::DashMap::new)
}

/// Whether `compiler` (under the client's rustup selection) accepts `-Z`
/// flags. A Dylint driver is always built against a nightly `rustc_driver`.
/// The `-vV` probe runs once per compiler and toolchain selection; a failed
/// or timed-out probe answers `false` and is not cached.
pub(crate) fn compiler_accepts_unstable_flags(
    compiler: &Path,
    client_env: Option<&[(String, String)]>,
    is_dylint_driver: bool,
) -> bool {
    if is_dylint_driver {
        return true;
    }
    let lookup = |name: &str| super::keys::client_env_value(client_env, name).map(str::to_string);
    let key = (
        compiler.to_path_buf(),
        lookup("RUSTUP_TOOLCHAIN"),
        lookup("RUSTUP_HOME"),
    );
    if let Some(known) = probe_cache().get(&key) {
        return *known;
    }
    let spec = super::compiler_spawn::apply_rustup_probe_env(
        super::compiler_spawn::compiler_identity_probe_spawn(compiler, "-vV"),
        client_env.unwrap_or_default(),
    );
    let Ok(output) = zccache_core::small_tool::output_for_recorded(
        &compiler.display().to_string(),
        spec,
        std::time::Duration::from_secs(10),
    ) else {
        return false;
    };
    if output.exit.raw_code() != 0 {
        return false;
    }
    let accepts = release_accepts_unstable_flags(&String::from_utf8_lossy(&output.stdout));
    probe_cache().insert(key, accepts);
    accepts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).collect()
    }

    fn crate_compile() -> Vec<String> {
        argv(&[
            "--crate-name",
            "soldr_cli",
            "--edition=2021",
            "src/lib.rs",
            "--emit=dep-info,metadata",
        ])
    }

    #[test]
    fn a_nightly_crate_compile_gets_the_requested_width() {
        assert_eq!(
            frontend_jobs_args(&crate_compile(), Some(8), true),
            argv(&["-Zunstable-options", "--jobs-frontend=8"])
        );
    }

    #[test]
    fn a_stable_compiler_never_gets_the_flag() {
        assert!(frontend_jobs_args(&crate_compile(), Some(8), false).is_empty());
    }

    #[test]
    fn no_request_means_no_flag() {
        assert!(frontend_jobs_args(&crate_compile(), None, true).is_empty());
    }

    #[test]
    fn probes_and_build_scripts_are_left_alone() {
        for args in [
            argv(&["-", "--crate-name", "___", "--print=file-names"]),
            argv(&["--crate-name", "x", "--print", "cfg"]),
            argv(&["-vV"]),
            argv(&["--help"]),
            argv(&["--crate-name", "build_script_build", "build.rs"]),
            argv(&["src/lib.rs"]),
        ] {
            assert!(
                frontend_jobs_args(&args, Some(8), true).is_empty(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn an_explicit_thread_count_is_never_overridden() {
        for flag in [
            &["-Zthreads=4"][..],
            &["--jobs-frontend", "2"],
            &["-Z", "threads=2"],
        ] {
            let mut args = crate_compile();
            args.extend(flag.iter().map(|arg| (*arg).to_string()));
            assert!(
                frontend_jobs_args(&args, Some(8), true).is_empty(),
                "{flag:?}"
            );
        }
    }

    #[test]
    fn the_request_is_clamped_and_one_means_off() {
        assert_eq!(requested_frontend_jobs(Some("8")), Some(8));
        assert_eq!(requested_frontend_jobs(Some("64")), Some(MAX_FRONTEND_JOBS));
        assert_eq!(requested_frontend_jobs(Some(" 4 ")), Some(4));
        for off in ["1", "0", "off", "", "x"] {
            assert_eq!(requested_frontend_jobs(Some(off)), None, "{off:?}");
        }
        assert_eq!(requested_frontend_jobs(None), None);
    }

    #[test]
    fn only_nightly_and_dev_releases_accept_unstable_flags() {
        let report = |release: &str| format!("rustc x\nbinary: rustc\nrelease: {release}\n");
        assert!(release_accepts_unstable_flags(&report("1.99.0-nightly")));
        assert!(release_accepts_unstable_flags(&report("1.99.0-dev")));
        assert!(!release_accepts_unstable_flags(&report("1.98.1")));
        assert!(!release_accepts_unstable_flags(&report("1.99.0-beta.3")));
        assert!(!release_accepts_unstable_flags("garbage"));
    }
}

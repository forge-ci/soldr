//! Rustc flags that only choose how many threads the compiler uses.
//!
//! soldr#4774: `-Zthreads=N`, `-Z threads=N`, `--jobs-frontend[=]N`,
//! `--jobs-backend[=]N` and `--jobs-linker[=]N` change scheduling, not the
//! bytes rustc emits (`.rmeta`/`.rlib` are identical across N). Keying them
//! split every cache layer whenever the thread count varied, and the two-arg
//! `--jobs-*` forms were misread as a positional input (`NonCacheable`).
//! `-C codegen-units` is *not* listed: it changes codegen output.

/// Two-argument `--jobs-*` flags whose value is a separate argv element.
pub const RUSTC_JOBS_FLAGS: &[&str] = &["--jobs-frontend", "--jobs-backend", "--jobs-linker"];

fn is_threads_z_option(opt: &str) -> bool {
    opt.strip_prefix("threads=").is_some()
}

/// Number of argv elements starting at `args[i]` that form a pure
/// concurrency flag: 0 when `args[i]` is not one, else 1 or 2.
#[must_use]
pub fn rustc_concurrency_flag_width<S: AsRef<str>>(args: &[S], i: usize) -> usize {
    let Some(arg) = args.get(i).map(AsRef::as_ref) else {
        return 0;
    };
    if RUSTC_JOBS_FLAGS.contains(&arg) {
        return if args.get(i + 1).is_some() { 2 } else { 0 };
    }
    if RUSTC_JOBS_FLAGS.iter().any(|flag| {
        arg.strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
    }) {
        return 1;
    }
    if arg.strip_prefix("-Z").is_some_and(is_threads_z_option) {
        return 1;
    }
    if arg == "-Z"
        && args
            .get(i + 1)
            .is_some_and(|v| is_threads_z_option(v.as_ref()))
    {
        return 2;
    }
    0
}

/// `args` with every pure concurrency flag removed, for cache keying.
#[must_use]
pub fn strip_rustc_concurrency_flags(args: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let width = rustc_concurrency_flag_width(args, i);
        if width == 0 {
            kept.push(args[i].clone());
            i += 1;
        } else {
            i += width;
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn every_thread_flag_spelling_is_stripped() {
        let base = v(&["--crate-name", "a", "src/lib.rs"]);
        for extra in [
            &["-Zthreads=8"][..],
            &["-Z", "threads=8"],
            &["--jobs-frontend=8"],
            &["--jobs-frontend", "8"],
            &["--jobs-backend", "4"],
            &["--jobs-linker=2"],
        ] {
            let mut args = base.clone();
            args.splice(2..2, extra.iter().map(|s| (*s).to_string()));
            assert_eq!(strip_rustc_concurrency_flags(&args), base, "{extra:?}");
        }
    }

    #[test]
    fn output_affecting_flags_are_kept() {
        let args = v(&[
            "-Z",
            "unstable-options",
            "-Zshare-generics=y",
            "-C",
            "codegen-units=1",
            "src/lib.rs",
        ]);
        assert_eq!(strip_rustc_concurrency_flags(&args), args);
    }

    #[test]
    fn dangling_two_arg_flag_is_not_swallowed() {
        let args = v(&["--jobs-frontend"]);
        assert_eq!(strip_rustc_concurrency_flags(&args), args);
    }
}

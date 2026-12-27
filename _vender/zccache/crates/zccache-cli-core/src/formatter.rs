//! Daemon-free rustfmt format-cache API for embedding hosts.
//!
//! This module deliberately has no dependency on the standalone CLI lifecycle.
//! Hosts own child-process policy through [`run_rustfmt_cached_with_runner`].

use crate::core::NormalizedPath;
use std::path::Path;
use std::process::ExitCode;

/// Run rustfmt with format caching and the default child-process policy.
///
/// Explicitly non-recursive invocations can skip files whose content hash is
/// already known formatted. Recursive invocations always run rustfmt because
/// the explicit crate-root arguments do not describe child modules discovered
/// by rustfmt itself.
pub fn run_rustfmt_cached(
    rustfmt_path: &Path,
    args: &[String],
    cwd: &Path,
    cache_root: Option<&Path>,
) -> ExitCode {
    match run_rustfmt_cached_with_runner(rustfmt_path, args, cwd, cache_root, run_inherited_command)
    {
        Ok(code) => exit_code_from_i32(code),
        Err(error) => {
            eprintln!("zccache: failed to run rustfmt: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Execute a foreground tool without changing its inherited process group or
/// extra descriptors (including Cargo's jobserver). The explicit canonical
/// foreground boundary preserves caller configuration without adding
/// containment, detachment, or descriptor sanitization.
pub(crate) fn run_inherited_command(cmd: &mut std::process::Command) -> std::io::Result<i32> {
    Ok(kernal_api::platform::process::foreground_status(cmd)?
        .code()
        .unwrap_or(1))
}

/// Run rustfmt with format caching while delegating child execution to `runner`.
///
/// The runner receives the exact command to execute and returns the exact child
/// exit status. This preserves host timeout, environment, and platform spawn
/// policy without entering zccache's CLI or daemon lifecycle.
pub fn run_rustfmt_cached_with_runner<F>(
    rustfmt_path: &Path,
    args: &[String],
    cwd: &Path,
    cache_root: Option<&Path>,
    runner: F,
) -> std::io::Result<i32>
where
    F: FnOnce(&mut std::process::Command) -> std::io::Result<i32>,
{
    use crate::compiler::parse_rustfmt::{find_rustfmt_config, parse_rustfmt_invocation};

    let parsed = match parse_rustfmt_invocation(args) {
        Some(parsed) => parsed,
        None => return run_direct(rustfmt_path, args, cwd, runner),
    };

    if !explicitly_skips_children(&parsed.flags) {
        return run_direct(rustfmt_path, args, cwd, runner);
    }

    let context_hash = {
        let mut hasher = crate::hash::StreamHasher::new();
        hasher.update(b"zccache-fmt-v2-nonrecursive");
        if let Ok(bin_hash) = crate::hash::hash_file(rustfmt_path) {
            hasher.update(bin_hash.as_bytes());
        } else {
            hasher.update(b"unknown-binary");
        }
        let config_path = parsed
            .config_path
            .clone()
            .or_else(|| find_rustfmt_config(cwd));
        if let Some(config_path) = config_path {
            if let Ok(config_hash) = crate::hash::hash_file(&config_path) {
                hasher.update(config_hash.as_bytes());
            }
        }
        for flag in &parsed.flags {
            hasher.update(flag.as_bytes());
            hasher.update(b"\0");
        }
        hasher.finalize().to_hex()
    };

    let cache_dir = cache_root
        .map(NormalizedPath::new)
        .unwrap_or_else(crate::core::config::default_cache_dir)
        .join("fmt")
        .join(&context_hash);
    let _ = std::fs::create_dir_all(&cache_dir);

    let results = probe_cache_entries(&parsed.source_files, cwd, &cache_dir);
    let miss_files: Vec<NormalizedPath> = results
        .iter()
        .filter(|(_, is_hit, _)| !*is_hit)
        .map(|(absolute, _, _)| absolute.clone())
        .collect();
    if miss_files.is_empty() {
        return Ok(0);
    }

    let mut command = std::process::Command::new(rustfmt_path);
    command.args(&parsed.flags);
    for file in &miss_files {
        command.arg(file);
    }
    release_cwd_for_command(&mut command, cwd);
    let exit_code = runner(&mut command)?;

    if exit_code == 0 {
        record_cache_markers(&cache_dir, parsed.check_mode, results);
    }
    Ok(exit_code)
}

/// Parallel variant of [`run_rustfmt_cached_with_runner`] for in-process hosts
/// checking large sets of non-recursive (`skip_children=true`) files (`soldr#5573`).
///
/// Shares the exact same `zccache-fmt-v2-nonrecursive` BLAKE3 cache directory,
/// never mutates process-wide `cwd`, and splits cache misses across up to
/// `max_workers` concurrent `rustfmt` processes so warm runs finish in `< 0.2s`
/// and cold workspace checks scale across CPU cores.
pub fn run_rustfmt_cached_parallel_with_runner<F>(
    rustfmt_path: &Path,
    args: &[String],
    cwd: &Path,
    cache_root: Option<&Path>,
    max_workers: usize,
    runner: F,
) -> std::io::Result<i32>
where
    F: Fn(&mut std::process::Command) -> std::io::Result<i32> + Sync,
{
    use crate::compiler::parse_rustfmt::{find_rustfmt_config, parse_rustfmt_invocation};

    let parsed = match parse_rustfmt_invocation(args) {
        Some(parsed) => parsed,
        None => {
            let mut command = std::process::Command::new(rustfmt_path);
            command.args(args);
            command.current_dir(cwd);
            return runner(&mut command);
        }
    };

    if !explicitly_skips_children(&parsed.flags) {
        let mut command = std::process::Command::new(rustfmt_path);
        command.args(args);
        command.current_dir(cwd);
        return runner(&mut command);
    }

    let context_hash = compute_context_hash(rustfmt_path, &parsed, cwd, find_rustfmt_config);
    let cache_dir = cache_root
        .map(NormalizedPath::new)
        .unwrap_or_else(crate::core::config::default_cache_dir)
        .join("fmt")
        .join(&context_hash);
    let _ = std::fs::create_dir_all(&cache_dir);

    let results = probe_cache_entries(&parsed.source_files, cwd, &cache_dir);
    let misses: Vec<(NormalizedPath, Option<crate::hash::ContentHash>)> = results
        .into_iter()
        .filter(|(_, is_hit, _)| !*is_hit)
        .map(|(absolute, _, hash)| (absolute, hash))
        .collect();
    if misses.is_empty() {
        return Ok(0);
    }

    const MIN_FILES_PER_WORKER: usize = 16;
    let worker_count = max_workers
        .max(1)
        .min(misses.len().div_ceil(MIN_FILES_PER_WORKER).max(1));
    let chunk_size = misses.len().div_ceil(worker_count);
    let flags = &parsed.flags;
    let check_mode = parsed.check_mode;
    let runner_ref = &runner;
    let cache_dir_ref = &cache_dir;

    let chunk_outcomes: Vec<std::io::Result<i32>> = std::thread::scope(|scope| {
        let handles: Vec<_> = misses
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || -> std::io::Result<i32> {
                    let mut command = std::process::Command::new(rustfmt_path);
                    command.args(flags);
                    for (file, _) in chunk {
                        command.arg(file);
                    }
                    command.current_dir(cwd);
                    let exit_code = runner_ref(&mut command)?;
                    if exit_code == 0 {
                        for (absolute, cached_hash) in chunk {
                            let new_hash = if check_mode {
                                *cached_hash
                            } else {
                                crate::hash::hash_file(absolute).ok()
                            };
                            if let Some(hash) = new_hash {
                                let marker = cache_dir_ref.join(hash.to_hex());
                                let _ = std::fs::write(marker, b"");
                            }
                        }
                    }
                    Ok(exit_code)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    Err(std::io::Error::other("rustfmt worker thread panicked"))
                })
            })
            .collect()
    });

    let mut first_non_zero: Option<i32> = None;
    for outcome in chunk_outcomes {
        let code = outcome?;
        if code != 0 && first_non_zero.is_none() {
            first_non_zero = Some(code);
        }
    }
    Ok(first_non_zero.unwrap_or(0))
}

fn compute_context_hash(
    rustfmt_path: &Path,
    parsed: &crate::compiler::parse_rustfmt::ParsedRustfmt,
    cwd: &Path,
    find_config: fn(&Path) -> Option<NormalizedPath>,
) -> String {
    let mut hasher = crate::hash::StreamHasher::new();
    hasher.update(b"zccache-fmt-v2-nonrecursive");
    if let Ok(bin_hash) = crate::hash::hash_file(rustfmt_path) {
        hasher.update(bin_hash.as_bytes());
    } else {
        hasher.update(b"unknown-binary");
    }
    let config_path = parsed.config_path.clone().or_else(|| find_config(cwd));
    if let Some(config_path) = config_path {
        if let Ok(config_hash) = crate::hash::hash_file(&config_path) {
            hasher.update(config_hash.as_bytes());
        }
    }
    for flag in &parsed.flags {
        hasher.update(flag.as_bytes());
        hasher.update(b"\0");
    }
    hasher.finalize().to_hex()
}

fn probe_cache_entries(
    source_files: &[NormalizedPath],
    cwd: &Path,
    cache_dir: &NormalizedPath,
) -> Vec<(NormalizedPath, bool, Option<crate::hash::ContentHash>)> {
    use rayon::prelude::*;
    source_files
        .par_iter()
        .map(|source| {
            let absolute = if source.is_absolute() {
                source.clone()
            } else {
                cwd.join(source).into()
            };
            let (is_hit, hash) = match crate::hash::hash_file(&absolute) {
                Ok(content_hash) => {
                    let marker = cache_dir.join(content_hash.to_hex());
                    (marker.exists(), Some(content_hash))
                }
                Err(_) => (false, None),
            };
            (absolute, is_hit, hash)
        })
        .collect()
}

fn record_cache_markers(
    cache_dir: &NormalizedPath,
    check_mode: bool,
    results: Vec<(NormalizedPath, bool, Option<crate::hash::ContentHash>)>,
) {
    for (absolute, was_hit, cached_hash) in results {
        if was_hit {
            continue;
        }
        let new_hash = if check_mode {
            cached_hash
        } else {
            crate::hash::hash_file(&absolute).ok()
        };
        if let Some(hash) = new_hash {
            let marker = cache_dir.join(hash.to_hex());
            let _ = std::fs::write(marker, b"");
        }
    }
}

fn run_direct<F>(
    rustfmt_path: &Path,
    args: &[String],
    cwd: &Path,
    runner: F,
) -> std::io::Result<i32>
where
    F: FnOnce(&mut std::process::Command) -> std::io::Result<i32>,
{
    let mut command = std::process::Command::new(rustfmt_path);
    command.args(args);
    release_cwd_for_command(&mut command, cwd);
    runner(&mut command)
}

/// Release the parent's build-directory handle while preserving the child's
/// requested cwd. On Windows this prevents the host's cwd from blocking tree
/// deletion after rustfmt returns (zccache#555).
fn release_cwd_for_command(command: &mut std::process::Command, child_cwd: &Path) {
    command.current_dir(child_cwd);
    let _ = std::env::set_current_dir(std::env::temp_dir());
}

fn exit_code_from_i32(code: i32) -> ExitCode {
    let truncated = (code & 0xFF) as u8;
    if code != 0 && truncated == 0 {
        ExitCode::from(1)
    } else {
        ExitCode::from(truncated)
    }
}

fn explicitly_skips_children(flags: &[String]) -> bool {
    let mut effective = None;
    let mut index = 0;
    while index < flags.len() {
        let flag = flags[index].as_str();
        if flag == "--config" {
            if let Some(value) = flags.get(index + 1) {
                if let Some(assignment) = config_skip_children_assignment(value) {
                    effective = Some(assignment);
                }
            }
            index += 2;
            continue;
        }
        if let Some(value) = flag.strip_prefix("--config=") {
            if let Some(assignment) = config_skip_children_assignment(value) {
                effective = Some(assignment);
            }
        }
        index += 1;
    }
    effective == Some(true)
}

fn config_skip_children_assignment(config: &str) -> Option<bool> {
    config.split(',').fold(None, |effective, entry| {
        let Some((key, value)) = entry.split_once('=') else {
            return effective;
        };
        if !key.trim().eq_ignore_ascii_case("skip_children") {
            return effective;
        }
        match value.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => effective,
        }
    })
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn foreground_runner_preserves_arguments_cwd_and_failure_status() {
        let dir = tempfile::tempdir().expect("foreground fixture directory");
        let marker = dir.path().join("literal output");
        let mut command = std::process::Command::new("/bin/sh");
        command.current_dir(dir.path()).args([
            "-c",
            "[ \"$#\" = 2 ] || exit 8; printf '%s\\n%s' \"$1\" \"$2\" > 'literal output'; exit 7",
            "fixture",
            "$literal; not a command",
            "",
        ]);
        assert_eq!(
            super::run_inherited_command(&mut command).expect("foreground spawn"),
            7
        );
        assert_eq!(
            std::fs::read(marker).expect("relative child output"),
            b"$literal; not a command\n"
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn foreground_runner_preserves_explicitly_inheritable_descriptor() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        unsafe extern "C" {
            fn fcntl(fd: i32, command: i32, ...) -> i32;
        }
        let dir = tempfile::tempdir().expect("descriptor fixture directory");
        let source = dir.path().join("source");
        let result = dir.path().join("result");
        std::fs::write(&source, b"inherited-resource").expect("fixture data");
        let file = std::fs::File::open(source).expect("fixture source");
        // Linux F_DUPFD=0 returns a new descriptor with CLOEXEC clear. Reserve
        // a high number without replacing any existing descriptor. This
        // test-only descriptor contains no credentials and is closed by RAII.
        let raw = unsafe { fcntl(file.as_raw_fd(), 0, 64) };
        assert!(
            raw >= 64,
            "duplicate fixture descriptor: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: successful F_DUPFD returned a new descriptor owned here.
        let inherited = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "cat \"/proc/self/fd/$1\" > \"$2\"", "fixture"])
            .arg(inherited.as_raw_fd().to_string())
            .arg(&result);
        assert_eq!(
            super::run_inherited_command(&mut command).expect("foreground spawn"),
            0
        );
        assert_eq!(
            std::fs::read(result).expect("child descriptor output"),
            b"inherited-resource"
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn foreground_runner_preserves_process_group_and_session() {
        fn group_and_session(stat: &str) -> (u32, u32) {
            // comm can contain spaces and parentheses; fields after its final
            // ')' start with state, ppid, pgrp, session.
            let (_, fields) = stat.rsplit_once(')').expect("proc stat comm");
            let fields: Vec<_> = fields.split_whitespace().collect();
            (
                fields[2].parse().expect("pgrp"),
                fields[3].parse().expect("session"),
            )
        }
        let expected = group_and_session(
            &std::fs::read_to_string("/proc/self/stat").expect("parent proc stat"),
        );
        let dir = tempfile::tempdir().expect("foreground fixture directory");
        let marker = dir.path().join("child-stat");
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "cat /proc/$$/stat > \"$1\"", "fixture"])
            .arg(&marker);
        assert_eq!(
            super::run_inherited_command(&mut command).expect("foreground spawn"),
            0
        );
        let observed =
            group_and_session(&std::fs::read_to_string(marker).expect("child proc stat"));
        assert_eq!(
            observed, expected,
            "foreground spawn must not create a group or session"
        );
    }
    use super::*;

    static CWD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct CwdRestore(Option<std::path::PathBuf>);

    impl Drop for CwdRestore {
        fn drop(&mut self) {
            if let Some(cwd) = self.0.take() {
                let _ = std::env::set_current_dir(cwd);
            }
        }
    }

    #[test]
    fn public_runner_controls_child_and_preserves_exact_exit_code() {
        let _lock = CWD_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _cwd_restore = CwdRestore(std::env::current_dir().ok());
        let root = tempfile::tempdir().unwrap();
        let rustfmt = root.path().join("rustfmt-test-bin");
        let source = root.path().join("input.rs");
        std::fs::write(&rustfmt, b"fake formatter identity").unwrap();
        std::fs::write(&source, b"fn main( ) {}\n").unwrap();
        let args = vec![source.display().to_string()];
        let mut called = false;

        let code = run_rustfmt_cached_with_runner(
            &rustfmt,
            &args,
            root.path(),
            Some(&root.path().join("cache")),
            |command| {
                called = true;
                assert_eq!(command.get_program(), rustfmt.as_os_str());
                assert_eq!(command.get_current_dir(), Some(root.path()));
                assert!(command.get_args().any(|arg| arg == source.as_os_str()));
                Ok(37)
            },
        )
        .unwrap();

        assert!(called);
        assert_eq!(code, 37);
    }

    #[test]
    fn recursive_invocation_never_uses_root_only_marker() {
        let _lock = CWD_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _cwd_restore = CwdRestore(std::env::current_dir().ok());
        let root = tempfile::tempdir().unwrap();
        let rustfmt = root.path().join("rustfmt-test-bin");
        let source_dir = root.path().join("src");
        let crate_root = source_dir.join("lib.rs");
        let child = source_dir.join("child.rs");
        let cache_root = root.path().join("cache");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(&rustfmt, b"fake formatter identity").unwrap();
        std::fs::write(&crate_root, b"mod child;\n").unwrap();
        std::fs::write(&child, b"pub fn child( ) {}\n").unwrap();
        let args = vec![crate_root.display().to_string()];

        let mut first_called = false;
        run_rustfmt_cached_with_runner(&rustfmt, &args, root.path(), Some(&cache_root), |_| {
            first_called = true;
            std::fs::write(&child, b"pub fn child() {}\n")?;
            Ok(0)
        })
        .unwrap();
        assert!(first_called);

        std::fs::write(&child, b"pub fn child( ) {}\n").unwrap();
        let mut second_called = false;
        run_rustfmt_cached_with_runner(&rustfmt, &args, root.path(), Some(&cache_root), |_| {
            second_called = true;
            std::fs::write(&child, b"pub fn child() {}\n")?;
            Ok(0)
        })
        .unwrap();

        assert!(
            second_called,
            "recursive rustfmt must re-check child modules"
        );
        assert_eq!(std::fs::read(&child).unwrap(), b"pub fn child() {}\n");
    }

    #[test]
    fn explicit_skip_children_can_use_content_marker() {
        let _lock = CWD_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _cwd_restore = CwdRestore(std::env::current_dir().ok());
        let root = tempfile::tempdir().unwrap();
        let rustfmt = root.path().join("rustfmt-test-bin");
        let source = root.path().join("input.rs");
        let cache_root = root.path().join("cache");
        std::fs::write(&rustfmt, b"fake formatter identity").unwrap();
        std::fs::write(&source, b"fn main() {}\n").unwrap();
        let args = vec![
            "--config".to_owned(),
            "skip_children=true".to_owned(),
            source.display().to_string(),
        ];

        run_rustfmt_cached_with_runner(&rustfmt, &args, root.path(), Some(&cache_root), |_| Ok(0))
            .unwrap();
        let mut second_called = false;
        let code =
            run_rustfmt_cached_with_runner(&rustfmt, &args, root.path(), Some(&cache_root), |_| {
                second_called = true;
                Ok(0)
            })
            .unwrap();

        assert!(!second_called);
        assert_eq!(code, 0);
    }

    #[test]
    fn skip_children_config_parser_uses_last_assignment() {
        assert!(explicitly_skips_children(&[
            "--config".to_owned(),
            "max_width=100, skip_children = TRUE".to_owned(),
        ]));
        assert!(!explicitly_skips_children(&[
            "--config=skip_children=true,skip_children=false".to_owned(),
        ]));
    }

    #[test]
    fn parallel_cached_runner_hits_cache_preserves_errors_and_keeps_cwd() {
        let _lock = CWD_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let original_cwd = std::env::current_dir().unwrap();
        let _cwd_restore = CwdRestore(Some(original_cwd.clone()));
        let root = tempfile::tempdir().unwrap();
        let rustfmt = root.path().join("rustfmt-test-bin");
        let ok_file = root.path().join("ok.rs");
        let bad_file = root.path().join("bad.rs");
        let cache_root = root.path().join("cache");
        std::fs::write(&rustfmt, b"fake formatter identity").unwrap();
        std::fs::write(&ok_file, b"fn ok() {}\n").unwrap();
        std::fs::write(&bad_file, b"fn   bad( ) {}\n").unwrap();

        let ok_args = vec![
            "--config".to_owned(),
            "skip_children=true".to_owned(),
            "--check".to_owned(),
            ok_file.display().to_string(),
        ];
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let code = run_rustfmt_cached_parallel_with_runner(
            &rustfmt,
            &ok_args,
            root.path(),
            Some(&cache_root),
            4,
            |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(0)
            },
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            std::env::current_dir().unwrap(),
            original_cwd,
            "parallel runner must never mutate process cwd"
        );

        // Second warm call must hit BLAKE3 cache with zero runner invocations.
        let warm_code = run_rustfmt_cached_parallel_with_runner(
            &rustfmt,
            &ok_args,
            root.path(),
            Some(&cache_root),
            4,
            |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(0)
            },
        )
        .unwrap();
        assert_eq!(warm_code, 0);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Failing check must return non-zero and must NOT cache the failing file.
        let bad_args = vec![
            "--config".to_owned(),
            "skip_children=true".to_owned(),
            "--check".to_owned(),
            bad_file.display().to_string(),
        ];
        let fail_code = run_rustfmt_cached_parallel_with_runner(
            &rustfmt,
            &bad_args,
            root.path(),
            Some(&cache_root),
            4,
            |_| Ok(1),
        )
        .unwrap();
        assert_eq!(fail_code, 1);
        let retry_called = std::sync::atomic::AtomicBool::new(false);
        let retry_code = run_rustfmt_cached_parallel_with_runner(
            &rustfmt,
            &bad_args,
            root.path(),
            Some(&cache_root),
            4,
            |_| {
                retry_called.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(1)
            },
        )
        .unwrap();
        assert_eq!(retry_code, 1);
        assert!(retry_called.load(std::sync::atomic::Ordering::SeqCst));
    }
}

//! Owner-death binding without `fork()` (soldr#4312).
//!
//! The substrate implements "kill this child when its spawner dies" with a
//! `Command::pre_exec` hook that arms `PR_SET_PDEATHSIG`. Any `pre_exec`
//! hook makes std give up `posix_spawn` (`CLONE_VM | CLONE_VFORK`) for
//! `fork()` + `exec()`, and `fork()` copies the parent's whole page table
//! while holding its `mmap_lock`. In a long-lived, large process (the soldr
//! daemon reached 2 GiB) one spawn then costs hundreds of milliseconds and
//! stalls every other thread that faults meanwhile, and the cost grows as the
//! process ages.
//!
//! A process can opt in to a trampoline instead: the child is spawned
//! through `posix_spawn` as `<exe> <leading args> MARKER <owner pid>
//! <resolved program> <argv0> <args...>`, and the trampoline arms
//! `PR_SET_PDEATHSIG`, closes the fork-to-prctl race by checking its parent,
//! and `execv`s the real program. PDEATHSIG survives `execve` (no set-id
//! transition is involved) and the PID is unchanged, so wait, kill and
//! output semantics are those of the direct spawn.
//!
//! The executable named by [`install`] must call [`run_if_requested`] at the
//! very start of `main`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// argv marker that selects the trampoline in an executable that hosts it.
pub const MARKER: &str = "__kernal-api-owner-death-exec";

struct Trampoline {
    exe: PathBuf,
    leading_args: Vec<OsString>,
}

static TRAMPOLINE: RwLock<Option<Trampoline>> = RwLock::new(None);

/// Route every later spawner-owned child through `exe` (Linux only; a no-op
/// elsewhere, where owner death is not implemented with `pre_exec`).
///
/// `leading_args` are passed before [`MARKER`]. `exe` must dispatch to
/// [`run_if_requested`] before doing anything else.
pub fn install(exe: impl Into<PathBuf>, leading_args: Vec<OsString>) {
    let mut slot = TRAMPOLINE.write().unwrap_or_else(|e| e.into_inner());
    *slot = Some(Trampoline {
        exe: exe.into(),
        leading_args,
    });
}

/// Stop routing spawns through the trampoline.
pub fn uninstall() {
    *TRAMPOLINE.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Whether a trampoline is installed.
pub fn is_installed() -> bool {
    TRAMPOLINE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

/// The command line that runs `program` through the installed trampoline,
/// or `None` when no trampoline applies on this host.
///
/// Resolution happens here, in the parent, so a missing program still fails
/// the spawn with `NotFound` instead of becoming a child exit code.
pub(crate) fn wrap(
    program: &OsStr,
    args: &[OsString],
    current_dir: Option<&Path>,
    env: &[(OsString, OsString)],
    clear_env: bool,
) -> io::Result<Option<(OsString, Vec<OsString>)>> {
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    let slot = TRAMPOLINE.read().unwrap_or_else(|e| e.into_inner());
    let Some(trampoline) = slot.as_ref() else {
        return Ok(None);
    };
    let resolved = resolve_program(program, current_dir, env, clear_env)?;
    let mut wrapped = trampoline.leading_args.clone();
    wrapped.push(MARKER.into());
    wrapped.push(std::process::id().to_string().into());
    wrapped.push(resolved.into_os_string());
    wrapped.push(program.to_owned());
    wrapped.extend(args.iter().cloned());
    Ok(Some((trampoline.exe.clone().into_os_string(), wrapped)))
}

fn resolve_program(
    program: &OsStr,
    current_dir: Option<&Path>,
    env: &[(OsString, OsString)],
    clear_env: bool,
) -> io::Result<PathBuf> {
    let path = Path::new(program);
    if program.as_encoded_bytes().contains(&b'/') {
        let candidate = match current_dir {
            Some(dir) if path.is_relative() => dir.join(path),
            _ => path.to_path_buf(),
        };
        return if is_executable(&candidate) {
            Ok(candidate)
        } else {
            Err(not_found(program))
        };
    }
    let child_path = env
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| value.clone())
        .or_else(|| (!clear_env).then(|| std::env::var_os("PATH")).flatten());
    let search = child_path.unwrap_or_default();
    for dir in std::env::split_paths(&search) {
        let dir = match current_dir {
            Some(cwd) if dir.is_relative() => cwd.join(dir),
            _ => dir,
        };
        let candidate = dir.join(path);
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(not_found(program))
}

fn not_found(program: &OsStr) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("program not found: {}", Path::new(program).display()),
    )
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Run the trampoline when `args` (the full `argv`, including argv[0])
/// selects it after `leading_args` positions; otherwise return.
///
/// Never returns when selected: it either execs the program or exits 127.
pub fn run_if_requested(args: &[OsString], leading: usize) {
    if args.get(1 + leading).map(OsString::as_os_str) != Some(OsStr::new(MARKER)) {
        return;
    }
    let rest = &args[2 + leading..];
    let code = run(rest);
    std::process::exit(code);
}

#[cfg(target_os = "linux")]
fn run(rest: &[OsString]) -> i32 {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    let [owner, program, argv @ ..] = rest else {
        eprintln!("kernal-api owner-death trampoline: malformed command line");
        return 127;
    };
    let Some(owner) = owner.to_str().and_then(|s| s.parse::<libc::pid_t>().ok()) else {
        eprintln!("kernal-api owner-death trampoline: bad owner pid");
        return 127;
    };
    // SAFETY: plain syscalls on this process.
    unsafe {
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGTERM as libc::c_ulong,
            0,
            0,
            0,
        ) == -1
        {
            eprintln!(
                "kernal-api owner-death trampoline: PR_SET_PDEATHSIG: {}",
                io::Error::last_os_error()
            );
            return 127;
        }
        if libc::getppid() != owner {
            // The owner died before the signal was armed.
            return 128 + libc::SIGTERM;
        }
    }
    let to_c = |s: &OsStr| CString::new(s.as_bytes()).ok();
    let Some(path) = to_c(program) else {
        return 127;
    };
    let Some(cargs) = argv.iter().map(|a| to_c(a)).collect::<Option<Vec<_>>>() else {
        return 127;
    };
    let mut ptrs: Vec<*const libc::c_char> = cargs.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // SAFETY: NUL-terminated strings and a NULL-terminated argv that outlive
    // the call; execv only returns on failure.
    unsafe { libc::execv(path.as_ptr(), ptrs.as_ptr()) };
    eprintln!(
        "kernal-api owner-death trampoline: exec {}: {}",
        Path::new(program).display(),
        io::Error::last_os_error()
    );
    127
}

#[cfg(not(target_os = "linux"))]
fn run(_rest: &[OsString]) -> i32 {
    eprintln!("kernal-api owner-death trampoline: unsupported on this host");
    127
}

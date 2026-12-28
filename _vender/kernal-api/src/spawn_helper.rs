//! Small long-lived spawn helper for bounded runs (soldr#4309).
//!
//! A `pre_exec` hook makes std `fork()` the whole calling process. In a large,
//! many-threaded daemon every fork serializes on glibc's fork lock and copies
//! the page tables under `mmap_lock`, so child launches run one at a time.
//!
//! On Linux a process may opt in with [`enable_current_exe`]. That starts one
//! helper by `posix_spawn` of the process's own executable, with
//! [`HELPER_ENV`] set. The executable's `main` must call [`run_if_requested`]
//! before it starts any thread. The helper is single-threaded and small. It:
//!
//! - arms `PR_SET_PDEATHSIG(SIGKILL)` with a `getppid` race guard, so it dies
//!   with its owner;
//! - receives each request on a `SOCK_SEQPACKET` socketpair (its stdin). A
//!   request carries argv, envp, cwd and options, plus the reply socket and
//!   stdio fds through `SCM_RIGHTS`;
//! - forks (cheap because it is small), applies the same guards as the
//!   in-process hook (setpgid, nice, PDEATHSIG + race guard) and execs;
//! - sends back the pid, a pidfd and the exec errno, then reaps the child and
//!   reports its raw wait status on the reply socket.
//!
//! The helper is the real parent, so it is also the only party that can
//! signal the process group race-free. The caller kills the leader through
//! its pidfd and asks the helper to `killpg` by writing one byte on the reply
//! socket. Closing the reply socket early asks for the same kill.
//!
//! When the helper is not enabled or not usable, [`run_bounded`] returns
//! `None` and the caller uses the in-process spawn unchanged.

use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use running_process::{ProcessError, RunOutput};

/// Environment marker that turns the current executable into the helper.
pub const HELPER_ENV: &str = "KERNAL_API_SPAWN_HELPER";
/// Set to `1` to keep every bounded run in-process.
pub const DISABLE_ENV: &str = "KERNAL_API_SPAWN_HELPER_DISABLE";

const MAGIC: u32 = 0x4b53_4831; // "KSH1"
const FLAG_PGROUP: u8 = 1;
const FLAG_KILL_OWNER: u8 = 2;
const FLAG_NICE: u8 = 4;
const FLAG_CWD: u8 = 8;
const FLAG_KILL_ON_CLOSE: u8 = 16;
const MAX_REQUEST: usize = 4 * 1024 * 1024;
const KILL_BYTE: u8 = b'K';
const TERM_BYTE: u8 = b'T';
const REAP_GRACE: Duration = Duration::from_secs(5);
/// Reap backstop while children run, in case SIGCHLD went to another thread.
const REAP_POLL_MS: libc::c_int = 50;

struct Helper {
    master: OwnedFd,
    pid: u32,
}

static HELPER: OnceLock<Helper> = OnceLock::new();
static HELPER_ALIVE: AtomicBool = AtomicBool::new(false);
static HELPER_PID: AtomicU32 = AtomicU32::new(0);

/// Run the helper loop and exit if this process was started as the helper.
///
/// Call it first in `main`, before any thread exists. It returns at once in
/// every other process.
pub fn run_if_requested() {
    let Some(owner) = std::env::var_os(HELPER_ENV) else {
        return;
    };
    let owner = owner
        .to_str()
        .and_then(|value| value.parse::<libc::pid_t>().ok())
        .unwrap_or(0);
    let code = helper_main(owner);
    // SAFETY: plain process exit without running atexit handlers twice.
    unsafe { libc::_exit(code) };
}

/// Start the helper from this process's own executable. This is idempotent,
/// and a failure leaves bounded runs on the in-process path.
pub fn enable_current_exe() -> io::Result<()> {
    enable_with_command(Command::new("/proc/self/exe"))
}

/// Start the helper with an explicit launch command. Tests use it to re-enter
/// their own harness. The command must reach [`run_if_requested`].
pub fn enable_with_command(command: Command) -> io::Result<()> {
    if std::env::var_os(DISABLE_ENV).is_some_and(|value| value == "1") {
        return Ok(());
    }
    static ENABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENABLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if HELPER.get().is_some() {
        return Ok(());
    }
    let helper = start_helper(command)?;
    HELPER_PID.store(helper.pid, Ordering::Release);
    HELPER_ALIVE.store(true, Ordering::Release);
    let _ = HELPER.set(helper);
    Ok(())
}

/// The helper's pid while it is alive.
pub fn helper_pid() -> Option<u32> {
    HELPER_ALIVE
        .load(Ordering::Acquire)
        .then(|| HELPER_PID.load(Ordering::Acquire))
        .filter(|pid| *pid != 0)
}

fn cvt(result: libc::c_int) -> io::Result<libc::c_int> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn seqpacket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: valid out-array of two fds.
    cvt(unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    })?;
    // SAFETY: socketpair returned two fresh fds we now own.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn pipe_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: valid out-array of two fds.
    cvt(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) })?;
    // SAFETY: pipe2 returned two fresh fds we now own.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn start_helper(mut command: Command) -> io::Result<Helper> {
    let (master, helper_end) = seqpacket_pair()?;
    let size: libc::c_int = MAX_REQUEST as libc::c_int;
    // SAFETY: valid fd and option value. Best effort, the kernel caps it.
    unsafe {
        libc::setsockopt(
            master.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            std::ptr::addr_of!(size).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    command
        .env_clear()
        .env(HELPER_ENV, std::process::id().to_string())
        .stdin(std::process::Stdio::from(helper_end))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (sender, receiver) = std::sync::mpsc::channel();
    // PDEATHSIG fires when the *thread* that spawned the helper exits, so a
    // dedicated thread spawns it and then lives as long as the helper,
    // reaping it when it exits. No pre_exec hook: std uses posix_spawn.
    std::thread::Builder::new()
        .name("kernal-spawn-helper".into())
        .spawn(move || match command.spawn() {
            Ok(mut child) => {
                let _ = sender.send(Ok(child.id()));
                let _ = child.wait();
                HELPER_ALIVE.store(false, Ordering::Release);
            }
            Err(error) => {
                let _ = sender.send(Err(error));
            }
        })?;
    let pid = receiver
        .recv()
        .map_err(|_| io::Error::other("spawn helper thread exited"))??;
    Ok(Helper { master, pid })
}

// ----- wire format -------------------------------------------------------

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_ne_bytes());
    out.extend_from_slice(bytes);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if self.0.len() < len {
            return None;
        }
        let (head, tail) = self.0.split_at(len);
        self.0 = tail;
        Some(head)
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_ne_bytes(b.try_into().unwrap_or([0; 4])))
    }
    fn i32(&mut self) -> Option<i32> {
        self.take(4)
            .map(|b| i32::from_ne_bytes(b.try_into().unwrap_or([0; 4])))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }
    fn cstring(&mut self) -> Option<CString> {
        CString::new(self.bytes()?).ok()
    }
    fn cstrings(&mut self) -> Option<Vec<CString>> {
        let count = self.u32()? as usize;
        (0..count).map(|_| self.cstring()).collect()
    }
}

struct Request {
    flags: u8,
    nice: i32,
    program: CString,
    cwd: Option<CString>,
    argv: Vec<CString>,
    envp: Vec<CString>,
}

impl Request {
    fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader(bytes);
        if reader.u32()? != MAGIC {
            return None;
        }
        let flags = reader.take(1)?[0];
        let nice = reader.i32()?;
        let program = reader.cstring()?;
        let cwd = if flags & FLAG_CWD != 0 {
            Some(reader.cstring()?)
        } else {
            None
        };
        let argv = reader.cstrings()?;
        let envp = reader.cstrings()?;
        Some(Self {
            flags,
            nice,
            program,
            cwd,
            argv,
            envp,
        })
    }
}

fn has_nul(bytes: &[u8]) -> bool {
    bytes.contains(&0)
}

/// Encode the command as the helper will exec it, or `None` when it cannot be
/// expressed losslessly (the in-process path then reports the same error).
pub(crate) struct Launch {
    pub(crate) process_group: bool,
    pub(crate) kill_when_owner_dies: bool,
    pub(crate) kill_on_close: bool,
    pub(crate) nice: Option<i32>,
}

fn encode(command: &Command, clear_env: bool, launch: &Launch) -> Option<Vec<u8>> {
    let program = command.get_program().as_bytes();
    if has_nul(program) {
        return None;
    }
    let nice = launch.nice;
    let mut flags = 0;
    if launch.process_group {
        flags |= FLAG_PGROUP;
    }
    if launch.kill_when_owner_dies {
        flags |= FLAG_KILL_OWNER;
    }
    if launch.kill_on_close {
        flags |= FLAG_KILL_ON_CLOSE;
    }
    if nice.is_some() {
        flags |= FLAG_NICE;
    }
    let cwd = command.get_current_dir();
    if cwd.is_some() {
        flags |= FLAG_CWD;
    }
    let mut out = Vec::with_capacity(4096);
    out.extend_from_slice(&MAGIC.to_ne_bytes());
    out.push(flags);
    out.extend_from_slice(&nice.unwrap_or(0).to_ne_bytes());
    put_bytes(&mut out, program);
    if let Some(cwd) = cwd {
        let cwd = cwd.as_os_str().as_bytes();
        if has_nul(cwd) {
            return None;
        }
        put_bytes(&mut out, cwd);
    }
    let args: Vec<&OsStr> = std::iter::once(command.get_program())
        .chain(command.get_args())
        .collect();
    out.extend_from_slice(&(args.len() as u32).to_ne_bytes());
    for arg in args {
        if has_nul(arg.as_bytes()) {
            return None;
        }
        put_bytes(&mut out, arg.as_bytes());
    }
    let mut env: Vec<(OsString, OsString)> = if clear_env {
        Vec::new()
    } else {
        std::env::vars_os().collect()
    };
    for (key, value) in command.get_envs() {
        env.retain(|(existing, _)| existing.as_os_str() != key);
        if let Some(value) = value {
            env.push((key.to_os_string(), value.to_os_string()));
        }
    }
    out.extend_from_slice(&(env.len() as u32).to_ne_bytes());
    for (key, value) in env {
        let mut entry = key.into_vec();
        if entry.is_empty() || entry.contains(&b'=') {
            return None;
        }
        entry.push(b'=');
        entry.extend_from_slice(value.as_bytes());
        if has_nul(&entry) {
            return None;
        }
        put_bytes(&mut out, &entry);
    }
    (out.len() <= MAX_REQUEST).then_some(out)
}

// ----- SCM_RIGHTS --------------------------------------------------------

fn send_with_fds(socket: RawFd, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let fd_bytes = std::mem::size_of_val(fds) as u32;
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    let mut control = vec![0u8; space.max(1)];
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    // SAFETY: zeroed msghdr is a valid initial value.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: control is large enough for one header carrying `fds`.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&msg);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(fd_bytes) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(header),
                fd_bytes as usize,
            );
        }
    }
    loop {
        // SAFETY: msg points at live buffers for the duration of the call.
        let sent = unsafe { libc::sendmsg(socket, &msg, libc::MSG_NOSIGNAL) };
        if sent >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Receive one packet. Returns `(len, fds, truncated)`. `len == 0` with no
/// fds means the peer closed.
fn recv_with_fds(
    socket: RawFd,
    buffer: &mut [u8],
    max_fds: usize,
) -> io::Result<(usize, Vec<OwnedFd>, bool)> {
    // SAFETY: pure size computation.
    let space =
        unsafe { libc::CMSG_SPACE((max_fds * std::mem::size_of::<RawFd>()) as u32) } as usize;
    let mut control = vec![0u8; space];
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: zeroed msghdr is a valid initial value.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    let received = loop {
        // SAFETY: msg points at live buffers for the duration of the call.
        let received = unsafe { libc::recvmsg(socket, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if received >= 0 {
            break received as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    let mut fds = Vec::new();
    // SAFETY: walking the control buffer the kernel just filled.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&msg);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header);
                let len = (*header).cmsg_len as usize - (data as usize - header as usize);
                for index in 0..len / std::mem::size_of::<RawFd>() {
                    let fd = std::ptr::read_unaligned(data.cast::<RawFd>().add(index));
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            header = libc::CMSG_NXTHDR(&msg, header);
        }
    }
    let truncated = msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0;
    Ok((received, fds, truncated))
}

// ----- helper process ----------------------------------------------------

struct Running {
    pid: libc::pid_t,
    group: bool,
    kill_on_close: bool,
    killed: bool,
    reply: Option<OwnedFd>,
}

fn kill_child(child: &mut Running) {
    child.killed = true;
    // SAFETY: the helper has not reaped `pid`, so neither the pid nor its
    // process group id can have been reused.
    unsafe {
        if child.group {
            libc::killpg(child.pid, libc::SIGKILL);
        }
        libc::kill(child.pid, libc::SIGKILL);
    }
}

fn drain_reply(child: &mut Running, peer_gone_hint: bool) {
    loop {
        let Some(fd) = child.reply.as_ref().map(AsRawFd::as_raw_fd) else {
            return;
        };
        let mut byte = [0u8; 1];
        // SAFETY: reading one byte into a local buffer.
        let read = unsafe { libc::recv(fd, byte.as_mut_ptr().cast(), 1, libc::MSG_DONTWAIT) };
        if read == 1 {
            if byte[0] == KILL_BYTE {
                kill_child(child);
            } else if byte[0] == TERM_BYTE && child.group {
                // SAFETY: unreaped leader, so the group id is ours.
                unsafe { libc::killpg(child.pid, libc::SIGTERM) };
            }
        } else if read == 0 {
            // The caller went away. A bounded run asked for its tree to go
            // with it; a detached session reaps naturally.
            if child.kill_on_close {
                kill_child(child);
            }
            child.reply = None;
            return;
        } else {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == io::ErrorKind::WouldBlock {
                if peer_gone_hint {
                    if child.kill_on_close {
                        kill_child(child);
                    }
                    child.reply = None;
                }
                return;
            }
            if child.kill_on_close {
                kill_child(child);
            }
            child.reply = None;
            return;
        }
    }
}

fn helper_main(owner: libc::pid_t) -> i32 {
    // SAFETY: plain prctl/getppid calls in a single-threaded process.
    unsafe {
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGKILL as libc::c_ulong,
            0,
            0,
            0,
        ) == -1
        {
            return 1;
        }
        if owner == 0 || libc::getppid() != owner {
            return 1;
        }
    }
    // Move the request socket off fd 0 and put /dev/null there.
    // SAFETY: fd 0 is the socket our owner passed as stdin.
    let master = unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3) };
    if master == -1 {
        return 1;
    }
    // SAFETY: we own the duplicate.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    // SAFETY: plain libc calls on fds we own.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if null >= 0 {
            libc::dup2(null, 0);
            libc::close(null);
        }
    }
    // Block SIGCHLD and read it through a signalfd.
    // SAFETY: sigset manipulation on a local set.
    let (signal_fd, old_mask) = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::sigprocmask(libc::SIG_BLOCK, &set, &mut old);
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd == -1 {
            return 1;
        }
        (OwnedFd::from_raw_fd(fd), old)
    };
    let mut buffer = vec![0u8; MAX_REQUEST];
    let mut running: Vec<Running> = Vec::new();
    loop {
        let mut pollfds = vec![
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: signal_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let watched: Vec<usize> = running
            .iter()
            .enumerate()
            .filter(|(_, child)| child.reply.is_some())
            .map(|(index, _)| index)
            .collect();
        for index in &watched {
            pollfds.push(libc::pollfd {
                fd: running[*index]
                    .reply
                    .as_ref()
                    .map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // SIGCHLD is blocked only on this thread. If the helper shares its
        // process with other threads (a test harness re-entering itself), a
        // process-directed SIGCHLD can land on a thread that discards it and
        // the signalfd never wakes. While children run, a short timeout makes
        // the WNOHANG reap below a backstop, so no exit goes unreported.
        let timeout = if running.is_empty() { -1 } else { REAP_POLL_MS };
        // SAFETY: pollfds is a live array of the given length.
        let ready =
            unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout) };
        if ready == -1 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return 1;
        }
        // Kill requests and dropped callers.
        for (slot, index) in watched.iter().enumerate() {
            let revents = pollfds[2 + slot].revents;
            if revents == 0 {
                continue;
            }
            let peer_gone_hint = revents & (libc::POLLHUP | libc::POLLERR) != 0;
            drain_reply(&mut running[*index], peer_gone_hint);
        }
        // Reap.
        if pollfds[1].revents != 0 {
            let mut info = [0u8; 128];
            // SAFETY: draining the nonblocking signalfd into a local buffer.
            while unsafe { libc::read(signal_fd.as_raw_fd(), info.as_mut_ptr().cast(), info.len()) }
                > 0
            {}
        }
        loop {
            // Peek exited children without reaping (`WNOWAIT`) so the leader's
            // PID/PGID cannot be reused while we drain any last-instant kill
            // request and run a final `killpg` sweep against grandchildren
            // whose `fork()` raced with the first `killpg` (soldr#5711).
            // SAFETY: zeroed POD out-parameter for waitid.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: nonblocking waitid peeking our own children.
            let rc = unsafe {
                libc::waitid(
                    libc::P_ALL,
                    0,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if rc == -1 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            // SAFETY: `si_pid` is initialized by waitid when it returns 0;
            // 0 means no waitable child has exited.
            let pid = unsafe { info.si_pid() };
            if pid <= 0 {
                break;
            }
            if let Some(position) = running.iter().position(|child| child.pid == pid) {
                drain_reply(&mut running[position], false);
                if running[position].killed && running[position].group {
                    // Leader is already a zombie (cannot fork again) and still
                    // unreaped (PGID cannot be reused).
                    // SAFETY: unreaped leader, so the group id is ours.
                    unsafe { libc::killpg(pid, libc::SIGKILL) };
                }
                let mut status = 0;
                // SAFETY: reaping the specific exited child we just peeked.
                let reaped = loop {
                    let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
                    if r == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break r;
                };
                if reaped == pid {
                    let child = running.swap_remove(position);
                    if let Some(reply) = child.reply {
                        let _ = send_with_fds(reply.as_raw_fd(), &status.to_ne_bytes(), &[]);
                    }
                }
            } else {
                let mut status = 0;
                // SAFETY: reaping an untracked child so it never stays a zombie.
                let _ = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            }
        }
        // New requests.
        let master_events = pollfds[0].revents;
        if master_events & libc::POLLIN != 0 {
            match recv_with_fds(master.as_raw_fd(), &mut buffer, 4) {
                Ok((0, fds, _)) if fds.is_empty() => return 0,
                Ok((len, fds, truncated)) => {
                    if let Some(child) = serve(&buffer[..len], fds, truncated, &old_mask) {
                        running.push(child);
                    }
                }
                Err(_) => return 1,
            }
        } else if master_events & (libc::POLLHUP | libc::POLLERR) != 0 {
            // Owner gone. Children that asked for it die by PDEATHSIG.
            return 0;
        }
    }
}

fn serve(
    payload: &[u8],
    fds: Vec<OwnedFd>,
    truncated: bool,
    old_mask: &libc::sigset_t,
) -> Option<Running> {
    let mut fds = fds.into_iter();
    let reply = fds.next()?;
    let fail = |errno: i32| {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(&(-1i32).to_ne_bytes());
        out.extend_from_slice(&errno.to_ne_bytes());
        let _ = send_with_fds(reply.as_raw_fd(), &out, &[]);
    };
    let stdio: Vec<OwnedFd> = fds.collect();
    if truncated || stdio.len() != 3 {
        fail(libc::E2BIG);
        return None;
    }
    let Some(request) = Request::decode(payload) else {
        fail(libc::EINVAL);
        return None;
    };
    let (error_read, error_write) = match pipe_pair() {
        Ok(pair) => pair,
        Err(error) => {
            fail(error.raw_os_error().unwrap_or(libc::EIO));
            return None;
        }
    };
    let mut argv: Vec<*const libc::c_char> = request.argv.iter().map(|arg| arg.as_ptr()).collect();
    argv.push(std::ptr::null());
    let mut envp: Vec<*const libc::c_char> =
        request.envp.iter().map(|entry| entry.as_ptr()).collect();
    envp.push(std::ptr::null());
    // SAFETY: plain getpid.
    let helper_pid = unsafe { libc::getpid() };
    // SAFETY: the helper is single-threaded, so the child may run ordinary
    // code until exec; every path ends in exec or `_exit`.
    let pid = unsafe { libc::fork() };
    if pid == -1 {
        fail(
            io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO),
        );
        return None;
    }
    if pid == 0 {
        // SAFETY: post-fork child of a single-threaded process.
        unsafe {
            exec_child(
                &request,
                &stdio,
                &argv,
                &envp,
                error_write.as_raw_fd(),
                helper_pid,
                old_mask,
            )
        };
    }
    drop(error_write);
    drop(stdio);
    let mut errno = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        // SAFETY: reading into a local buffer.
        let read = unsafe {
            libc::read(
                error_read.as_raw_fd(),
                errno[got..].as_mut_ptr().cast(),
                4 - got,
            )
        };
        if read == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if read <= 0 {
            break;
        }
        got += read as usize;
    }
    if got == 4 {
        let mut status = 0;
        // SAFETY: reaping the child that failed to exec. SIGCHLD stays
        // pending and is drained by the signalfd later.
        unsafe { libc::waitpid(pid, &mut status, 0) };
        fail(i32::from_ne_bytes(errno));
        return None;
    }
    // SAFETY: raw syscall; the child is unreaped so the pid is ours.
    let pidfd =
        unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_long, 0 as libc::c_long) }
            as RawFd;
    let mut out = Vec::with_capacity(8);
    out.extend_from_slice(&pid.to_ne_bytes());
    out.extend_from_slice(&0i32.to_ne_bytes());
    let sent = if pidfd >= 0 {
        // SAFETY: we own the fresh pidfd.
        let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
        send_with_fds(reply.as_raw_fd(), &out, &[pidfd.as_raw_fd()])
    } else {
        send_with_fds(reply.as_raw_fd(), &out, &[])
    };
    let mut child = Running {
        pid,
        group: request.flags & FLAG_PGROUP != 0,
        kill_on_close: request.flags & FLAG_KILL_ON_CLOSE != 0,
        killed: false,
        reply: Some(reply),
    };
    if sent.is_err() {
        kill_child(&mut child);
        return Some(Running {
            reply: None,
            ..child
        });
    }
    Some(child)
}

/// The post-fork child: the same guards as the in-process `pre_exec` hook.
unsafe fn exec_child(
    request: &Request,
    stdio: &[OwnedFd],
    argv: &[*const libc::c_char],
    envp: &[*const libc::c_char],
    error_fd: RawFd,
    helper_pid: libc::pid_t,
    old_mask: &libc::sigset_t,
) -> ! {
    let fail = |errno: i32| -> ! {
        let bytes = errno.to_ne_bytes();
        libc::write(error_fd, bytes.as_ptr().cast(), 4);
        libc::_exit(127)
    };
    let last = || {
        io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    };
    libc::sigprocmask(libc::SIG_SETMASK, old_mask, std::ptr::null_mut());
    for (target, fd) in stdio.iter().enumerate() {
        if libc::dup2(fd.as_raw_fd(), target as RawFd) == -1 {
            fail(last());
        }
    }
    if request.flags & FLAG_PGROUP != 0 && libc::setpgid(0, 0) == -1 {
        fail(last());
    }
    if request.flags & FLAG_NICE != 0
        && libc::setpriority(libc::PRIO_PROCESS, 0, request.nice) == -1
    {
        fail(last());
    }
    if request.flags & FLAG_KILL_OWNER != 0 {
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGTERM as libc::c_ulong,
            0,
            0,
            0,
        ) == -1
        {
            fail(last());
        }
        if libc::getppid() != helper_pid {
            libc::_exit(128 + libc::SIGTERM);
        }
    }
    if let Some(cwd) = &request.cwd {
        if libc::chdir(cwd.as_ptr()) == -1 {
            fail(last());
        }
    }
    extern "C" {
        static mut environ: *const *const libc::c_char;
    }
    // execvp searches the PATH of the child's own environment, as std does.
    environ = envp.as_ptr();
    libc::execvp(request.program.as_ptr(), argv.as_ptr());
    fail(last())
}

// ----- caller side -------------------------------------------------------

fn poll_one(fd: RawFd, deadline: Instant) -> io::Result<bool> {
    let wait = deadline.saturating_duration_since(Instant::now());
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = wait.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: one live pollfd.
    let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
    if ready == -1 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(ready > 0)
}

struct Launched {
    reply: OwnedFd,
    pidfd: Option<OwnedFd>,
    status: Option<i32>,
}

impl Launched {
    fn kill(&self) {
        // Ask the helper to SIGKILL the entire process group before the leader
        // can be reaped. Killing only the leader via `pidfd` first races with
        // helper reaping on SIGCHLD/REAP_POLL_MS, skipping `killpg` and
        // stranding grandchildren (soldr#5711). Fall back to direct
        // `pidfd_kill` only when the helper socket cannot accept the request.
        if !try_signal_request(&self.reply, KILL_BYTE) {
            if let Some(pidfd) = &self.pidfd {
                pidfd_kill(pidfd, libc::SIGKILL);
            }
        }
    }

    fn read_status(&mut self) -> Result<(), ProcessError> {
        self.status = Some(exit_status(&self.reply).map_err(ProcessError::Io)?);
        Ok(())
    }

    /// Kill the tree and wait briefly for the helper to reap it.
    fn kill_and_reap(&mut self) {
        self.kill();
        let deadline = Instant::now() + REAP_GRACE;
        while self.status.is_none() && Instant::now() < deadline {
            match poll_one(self.reply.as_raw_fd(), deadline) {
                Ok(true) => {
                    if self.read_status().is_err() {
                        if let Some(pidfd) = &self.pidfd {
                            pidfd_kill(pidfd, libc::SIGKILL);
                        }
                        return;
                    }
                }
                Ok(false) => {}
                Err(_) => break,
            }
        }
        if self.status.is_none() {
            if let Some(pidfd) = &self.pidfd {
                pidfd_kill(pidfd, libc::SIGKILL);
            }
        }
    }
}

fn exit_code(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        -libc::WTERMSIG(status)
    } else {
        1
    }
}

/// Run a bounded command through the helper.
///
/// Returns `None` when the helper cannot take the request, before anything
/// was spawned. The caller then runs it in-process.
pub(crate) fn run_bounded(
    command: &Command,
    clear_env: bool,
    timeout: Duration,
    output_limit: usize,
    kill_owner: bool,
    nice: Option<i32>,
) -> Option<Result<RunOutput, ProcessError>> {
    let launch = Launch {
        process_group: true,
        kill_when_owner_dies: kill_owner,
        kill_on_close: true,
        nice,
    };
    let deadline = Instant::now() + timeout;
    let (stdout_read, stdout_write) = pipe_pair().ok()?;
    let (stderr_read, stderr_write) = pipe_pair().ok()?;
    let null = open_null().ok()?;
    let reply = submit(
        command,
        clear_env,
        &launch,
        [&null, &stdout_write, &stderr_write],
    )?;
    drop((null, stdout_write, stderr_write));
    Some(drive(
        reply,
        stdout_read,
        stderr_read,
        deadline,
        output_limit,
    ))
}

pub(crate) fn open_null() -> io::Result<OwnedFd> {
    // SAFETY: open returns a fresh fd we own.
    let null = cvt(unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) })?;
    // SAFETY: fresh fd from open.
    Ok(unsafe { OwnedFd::from_raw_fd(null) })
}

pub(crate) fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    pipe_pair()
}

/// Hand one launch to the helper. Returns the reply socket, or `None` when
/// the helper cannot take it and nothing was spawned.
pub(crate) fn submit(
    command: &Command,
    clear_env: bool,
    launch: &Launch,
    stdio: [&OwnedFd; 3],
) -> Option<OwnedFd> {
    if !HELPER_ALIVE.load(Ordering::Acquire) {
        return None;
    }
    let helper = HELPER.get()?;
    let payload = encode(command, clear_env, launch)?;
    let (reply, reply_helper) = seqpacket_pair().ok()?;
    let fds = [
        reply_helper.as_raw_fd(),
        stdio[0].as_raw_fd(),
        stdio[1].as_raw_fd(),
        stdio[2].as_raw_fd(),
    ];
    if let Err(error) = send_with_fds(helper.master.as_raw_fd(), &payload, &fds) {
        if error.raw_os_error() != Some(libc::EMSGSIZE) {
            HELPER_ALIVE.store(false, Ordering::Release);
        }
        return None;
    }
    Some(reply)
}

/// Decode the helper's launch answer: `Ok((pid, pidfd))` or the exec error.
pub(crate) fn launch_answer(
    reply: &OwnedFd,
) -> io::Result<Result<(i32, Option<OwnedFd>), io::Error>> {
    let mut header = [0u8; 8];
    let (len, mut fds, _) = recv_with_fds(reply.as_raw_fd(), &mut header, 1)?;
    if len < 8 {
        HELPER_ALIVE.store(false, Ordering::Release);
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "spawn helper exited",
        ));
    }
    let pid = i32::from_ne_bytes([header[0], header[1], header[2], header[3]]);
    let errno = i32::from_ne_bytes([header[4], header[5], header[6], header[7]]);
    if pid <= 0 {
        return Ok(Err(io::Error::from_raw_os_error(errno)));
    }
    Ok(Ok((pid, fds.pop())))
}

/// Read the raw wait status the helper reports after reaping.
pub(crate) fn exit_status(reply: &OwnedFd) -> io::Result<i32> {
    let mut bytes = [0u8; 8];
    let (len, _, _) = recv_with_fds(reply.as_raw_fd(), &mut bytes, 0)?;
    if len < 4 {
        HELPER_ALIVE.store(false, Ordering::Release);
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "spawn helper exited",
        ));
    }
    Ok(i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn try_signal_request(reply: &OwnedFd, byte: u8) -> bool {
    // SAFETY: one byte from a local buffer; nonblocking best effort.
    unsafe {
        libc::send(
            reply.as_raw_fd(),
            [byte].as_ptr().cast(),
            1,
            libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
        ) == 1
    }
}

/// Ask the helper to signal the child's group (`KILL_BYTE` / `TERM_BYTE`).
pub(crate) fn signal_request(reply: &OwnedFd, byte: u8) {
    let _ = try_signal_request(reply, byte);
}

pub(crate) fn pidfd_kill(pidfd: &OwnedFd, signal: libc::c_int) {
    // SAFETY: raw syscall on a pidfd we own.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd() as libc::c_long,
            signal as libc::c_long,
            std::ptr::null::<libc::siginfo_t>(),
            0 as libc::c_long,
        )
    };
}

pub(crate) const KILL: u8 = KILL_BYTE;
pub(crate) const TERM: u8 = TERM_BYTE;

fn drive(
    reply: OwnedFd,
    stdout: OwnedFd,
    stderr: OwnedFd,
    deadline: Instant,
    output_limit: usize,
) -> Result<RunOutput, ProcessError> {
    // Launch answer: pid, errno and a pidfd.
    let launch_deadline = deadline.max(Instant::now() + REAP_GRACE);
    if !poll_one(reply.as_raw_fd(), launch_deadline).map_err(ProcessError::Io)? {
        return Err(ProcessError::Timeout);
    }
    let (_pid, pidfd) = launch_answer(&reply)
        .map_err(ProcessError::Io)?
        .map_err(ProcessError::Spawn)?;
    let mut launched = Launched {
        reply,
        pidfd,
        status: None,
    };
    let mut streams = [Some(stdout), Some(stderr)];
    let mut captured = [Vec::new(), Vec::new()];
    let mut total = 0usize;
    let mut chunk = vec![0u8; 64 * 1024];
    while launched.status.is_none() || streams.iter().any(Option::is_some) {
        let now = Instant::now();
        if now >= deadline {
            launched.kill_and_reap();
            return Err(ProcessError::Timeout);
        }
        let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(3);
        let mut owners: Vec<Option<usize>> = Vec::with_capacity(3);
        for (index, stream) in streams.iter().enumerate() {
            if let Some(stream) = stream {
                pollfds.push(libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                owners.push(Some(index));
            }
        }
        if launched.status.is_none() {
            pollfds.push(libc::pollfd {
                fd: launched.reply.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            owners.push(None);
        }
        let millis = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, i32::MAX as u128) as libc::c_int;
        // SAFETY: live pollfd array.
        let ready =
            unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, millis) };
        if ready == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            launched.kill_and_reap();
            return Err(ProcessError::Io(error));
        }
        for (pollfd, owner) in pollfds.iter().zip(owners) {
            if pollfd.revents == 0 {
                continue;
            }
            match owner {
                None => {
                    if let Err(error) = launched.read_status() {
                        launched.kill();
                        return Err(error);
                    }
                }
                Some(index) => {
                    // SAFETY: reading into a local buffer.
                    let read =
                        unsafe { libc::read(pollfd.fd, chunk.as_mut_ptr().cast(), chunk.len()) };
                    if read > 0 {
                        let read = read as usize;
                        total += read;
                        if total > output_limit {
                            launched.kill_and_reap();
                            return Err(ProcessError::OutputLimitExceeded {
                                limit: output_limit,
                            });
                        }
                        captured[index].extend_from_slice(&chunk[..read]);
                    } else if read == 0
                        || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                    {
                        streams[index] = None;
                    }
                }
            }
        }
    }
    let [stdout, stderr] = captured;
    Ok(RunOutput {
        stdout,
        stderr,
        exit_code: exit_code(launched.status.unwrap_or(0)),
    })
}

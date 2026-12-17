//! Signal detection for the daemon lifecycle (soldr#3059, soldr#4196).

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::OnceLock;

/// Signal delivered to the daemon, with sender PID (`siginfo_t.si_pid`) when
/// provided by the kernel (soldr#4196).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceivedSignal {
    /// Numeric POSIX signal identifier (e.g. `15` for `SIGTERM`).
    pub signal: i32,
    /// Canonical signal name (`"SIGTERM"`, `"SIGINT"`, `"SIGHUP"`).
    pub name: &'static str,
    /// Sender process ID from `siginfo_t.si_pid`, when positive and known.
    pub sender_pid: Option<u32>,
}

static DAEMON_SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static DAEMON_SIGNAL_PIPE: OnceLock<Result<(i32, i32), i32>> = OnceLock::new();

fn daemon_signal_name(signal: i32) -> &'static str {
    match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGTERM => "SIGTERM",
        _ => "SIGNAL",
    }
}

fn decode_signal_packet(buf: [u8; 8]) -> ReceivedSignal {
    let signal = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let raw_pid = i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let sender_pid = u32::try_from(raw_pid).ok().filter(|&pid| pid > 0);
    ReceivedSignal {
        signal,
        name: daemon_signal_name(signal),
        sender_pid,
    }
}

extern "C" fn handle_daemon_signal(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    _ucontext: *mut libc::c_void,
) {
    let write_fd = DAEMON_SIGNAL_WRITE_FD.load(Ordering::Acquire);
    if write_fd < 0 {
        return;
    }
    // SAFETY: `info` is kernel-populated for `SA_SIGINFO` handlers; reading
    // `si_pid` and writing an 8-byte packet to a non-blocking pipe are
    // async-signal-safe.
    let sender: i32 = if info.is_null() {
        0
    } else {
        unsafe { (*info).si_pid() }
    };
    let mut packet = [0u8; 8];
    packet[..4].copy_from_slice(&sig.to_le_bytes());
    packet[4..].copy_from_slice(&sender.to_le_bytes());
    // SAFETY: `write_fd` is a valid non-blocking pipe write descriptor; write <= PIPE_BUF is atomic.
    let _ = unsafe { libc::write(write_fd, packet.as_ptr().cast(), packet.len()) };
}

fn ensure_signal_pipe() -> Option<(i32, i32)> {
    let result = DAEMON_SIGNAL_PIPE.get_or_init(|| {
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element array; `pipe2` sets CLOEXEC atomically.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(-1);
        }
        // SAFETY: set O_NONBLOCK on the write end so the signal handler never blocks.
        let flags = unsafe { libc::fcntl(fds[1], libc::F_GETFL) };
        if flags >= 0 {
            let _ = unsafe { libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
        DAEMON_SIGNAL_WRITE_FD.store(fds[1], Ordering::Release);
        Ok((fds[0], fds[1]))
    });
    result.ok()
}

fn install_sa_siginfo(sig: libc::c_int) -> bool {
    // SAFETY: zero-initialized `sigaction` with our async-signal-safe `SA_SIGINFO` handler.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        action.sa_sigaction = handle_daemon_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(sig, &action, std::ptr::null_mut()) == 0
    }
}

/// Wait for `SIGTERM`, `SIGINT`, or `SIGHUP`, returning the received signal
/// and sender PID (`siginfo_t.si_pid`). Handlers are installed **eagerly** at
/// call time before the returned future is polled (soldr#3059, soldr#4196).
pub fn wait_for_daemon_signal() -> impl std::future::Future<Output = Option<ReceivedSignal>> + Send
{
    let pipe = ensure_signal_pipe();
    let installed = pipe.is_some()
        && install_sa_siginfo(libc::SIGTERM)
        && install_sa_siginfo(libc::SIGINT)
        && install_sa_siginfo(libc::SIGHUP);
    let read_fd = if installed {
        pipe.map(|(read_fd, _)| read_fd)
    } else {
        None
    };
    async move {
        let read_fd = read_fd?;
        let (tx, rx) = kernal_api::rt::tokio::sync::oneshot::channel::<ReceivedSignal>();
        let _ = std::thread::Builder::new()
            .name("soldr-daemon-signal".into())
            .spawn(move || {
                let mut packet = [0u8; 8];
                let mut offset = 0usize;
                while offset < packet.len() {
                    // SAFETY: `read_fd` is the singleton pipe read end, valid for process lifetime.
                    let n = unsafe {
                        libc::read(
                            read_fd,
                            packet[offset..].as_mut_ptr().cast(),
                            packet.len() - offset,
                        )
                    };
                    if n > 0 {
                        offset += n as usize;
                    } else if n == 0
                        || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                    {
                        return;
                    }
                }
                let _ = tx.send(decode_signal_packet(packet));
            });
        rx.await.ok()
    }
}

/// Wait for SIGTERM, returning `true` once a terminate signal arrived.
/// `false` when the handler cannot be registered (the caller then runs
/// without the TERM hook — same behavior as a host without signals).
///
/// The handler is installed **when this function is called**, not when the
/// returned future is first polled. The daemon constructs this future
/// before it becomes observably ready but polls it only from a task spawned
/// later; an `async fn` here deferred `signal()` to that first poll, so a
/// SIGTERM in between hit the default disposition and killed the daemon by
/// signal 15 instead of taking the fast-exit path (main run 42359197307).
/// Must be called inside a Tokio runtime.
pub fn wait_for_terminate_signal() -> impl std::future::Future<Output = bool> + Send {
    let term = kernal_api::rt::tokio::signal::unix::signal(
        kernal_api::rt::tokio::signal::unix::SignalKind::terminate(),
    );
    async move {
        let Ok(mut term) = term else {
            return false;
        };
        term.recv().await.is_some()
    }
}

pub use super::child_termination::{
    forward_child_termination, kill_owned_process_group, ChildTerminationGuard,
};

#[cfg(test)]
mod tests {
    use super::{decode_signal_packet, wait_for_terminate_signal, ReceivedSignal};

    #[test]
    fn decode_signal_packet_extracts_signal_and_sender_pid() {
        let mut buf = [0u8; 8];
        buf[..4].copy_from_slice(&libc::SIGTERM.to_le_bytes());
        buf[4..].copy_from_slice(&4242i32.to_le_bytes());
        assert_eq!(
            decode_signal_packet(buf),
            ReceivedSignal {
                signal: libc::SIGTERM,
                name: "SIGTERM",
                sender_pid: Some(4242),
            }
        );
        buf[..4].copy_from_slice(&libc::SIGHUP.to_le_bytes());
        buf[4..].copy_from_slice(&0i32.to_le_bytes());
        assert_eq!(
            decode_signal_packet(buf),
            ReceivedSignal {
                signal: libc::SIGHUP,
                name: "SIGHUP",
                sender_pid: None,
            }
        );
    }

    fn sigterm_disposition_is_default() -> bool {
        // SAFETY: querying (not changing) the disposition with a null new action.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            assert_eq!(
                libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut old),
                0
            );
            old.sa_sigaction == libc::SIG_DFL
        }
    }

    /// soldr#3059 / main run 42359197307: the SIGTERM handler must be
    /// installed when the future is *constructed*, not on its first poll.
    /// The daemon builds this future before it becomes observably ready and
    /// polls it only from a task spawned after READY; a lazily-registering
    /// future left a window where SIGTERM took the default disposition
    /// (killed by signal 15) instead of the fast-exit path.
    #[test]
    fn handler_is_installed_before_the_future_is_polled() {
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .expect("runtime");
        let _guard = runtime.enter();
        assert!(sigterm_disposition_is_default(), "fresh test process");
        let pending = wait_for_terminate_signal();
        assert!(
            !sigterm_disposition_is_default(),
            "constructing the terminate future must install the SIGTERM handler"
        );
        drop(pending);
    }
}

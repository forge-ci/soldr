//! Streaming process sessions launched by the spawn helper (soldr#4309).
//!
//! The helper forks and reaps the child. This side keeps the pipes, the
//! pidfd and the per-launch reply socket, which carries the exit status.

use std::io;
use std::os::fd::OwnedFd;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;

use crate::spawn_helper::{self, Launch};
use crate::{
    ProcessOutputChunk, ProcessOutputCompletion, ProcessOutputEvent, ProcessOutputFault,
    ProcessPostExitDrain, ProcessSessionExit, ProcessSessionOptions, StreamMode,
};

type ExitState = Option<Result<i32, (io::ErrorKind, String)>>;

pub(crate) struct HelperSession {
    pid: u32,
    group: bool,
    kill_on_drop: bool,
    max_chunk_bytes: usize,
    reply: Arc<AsyncFd<OwnedFd>>,
    pidfd: Option<OwnedFd>,
    exit: tokio::sync::watch::Receiver<ExitState>,
    stdin: tokio::sync::Mutex<Option<pipe::Sender>>,
    output: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<ProcessOutputEvent>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    tasks: Vec<crate::async_engine::Task<()>>,
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: fcntl flag update on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags == -1 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == -1
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn dup_cloexec(fd: i32) -> io::Result<OwnedFd> {
    // SAFETY: duplicating one of this process's standard descriptors.
    let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if new == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh fd we own.
    Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(new) })
}

/// The child's end, and this side's end when piped.
fn child_stdio(
    mode: StreamMode,
    target: i32,
    child_reads: bool,
) -> io::Result<(OwnedFd, Option<OwnedFd>)> {
    match mode {
        StreamMode::Inherit => Ok((dup_cloexec(target)?, None)),
        StreamMode::Null => Ok((spawn_helper::open_null()?, None)),
        StreamMode::Piped => {
            let (read, write) = spawn_helper::pipe()?;
            Ok(if child_reads {
                (read, Some(write))
            } else {
                (write, Some(read))
            })
        }
    }
}

fn exit_from_raw(status: i32) -> ProcessSessionExit {
    use std::os::unix::process::ExitStatusExt as _;
    let status = std::process::ExitStatus::from_raw(status);
    ProcessSessionExit::from_native(status.code(), status.signal(), status.into_raw() as u32)
}

pub(crate) struct Streams {
    pub(crate) stdin: StreamMode,
    pub(crate) stdout: StreamMode,
    pub(crate) stderr: StreamMode,
}

/// Start a session through the helper. `None` means the helper could not
/// take it and nothing was spawned.
pub(crate) async fn start(
    command: &Command,
    clear_env: bool,
    launch: &Launch,
    streams: &Streams,
    options: ProcessSessionOptions,
) -> Option<io::Result<HelperSession>> {
    let (stdin_child, stdin_ours) = child_stdio(streams.stdin, 0, true).ok()?;
    let (stdout_child, stdout_ours) = child_stdio(streams.stdout, 1, false).ok()?;
    let (stderr_child, stderr_ours) = child_stdio(streams.stderr, 2, false).ok()?;
    let reply = spawn_helper::submit(
        command,
        clear_env,
        launch,
        [&stdin_child, &stdout_child, &stderr_child],
    )?;
    drop((stdin_child, stdout_child, stderr_child));
    Some(
        finish_start(
            reply,
            launch,
            [stdin_ours, stdout_ours, stderr_ours],
            options,
        )
        .await,
    )
}

async fn finish_start(
    reply: OwnedFd,
    launch: &Launch,
    [stdin, stdout, stderr]: [Option<OwnedFd>; 3],
    options: ProcessSessionOptions,
) -> io::Result<HelperSession> {
    set_nonblocking(&reply)?;
    for fd in [&stdin, &stdout, &stderr].into_iter().flatten() {
        set_nonblocking(fd)?;
    }
    // SAFETY: `reply` is an `OwnedFd` moved into `AsyncFd` and is not closed
    // while registered with the Tokio reactor.
    let reply = Arc::new(unsafe {
        AsyncFd::register_with_interest(reply, tokio::io::Interest::READABLE)
    }?);
    let (pid, pidfd) = loop {
        let mut guard = reply.readable().await?;
        match guard.try_io(|fd| spawn_helper::launch_answer(fd.get_ref())) {
            Ok(answer) => break answer??,
            Err(_would_block) => continue,
        }
    };
    let (exit_tx, exit_rx) = tokio::sync::watch::channel::<ExitState>(None);
    let mut tasks = Vec::new();
    let watcher = Arc::clone(&reply);
    tasks.push(crate::async_engine::launch(async move {
        let state = loop {
            let mut guard = match watcher.readable().await {
                Ok(guard) => guard,
                Err(error) => break Err((error.kind(), error.to_string())),
            };
            match guard.try_io(|fd| spawn_helper::exit_status(fd.get_ref())) {
                Ok(Ok(status)) => break Ok(status),
                Ok(Err(error)) => break Err((error.kind(), error.to_string())),
                Err(_would_block) => continue,
            }
        };
        let _ = exit_tx.send(Some(state));
    }));
    let (event_tx, event_rx) = tokio::sync::mpsc::channel(options.max_queued_chunks.max(1));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let grace = match options.post_exit_drain {
        #[allow(deprecated)]
        ProcessPostExitDrain::WaitForEof => None,
        ProcessPostExitDrain::AbandonAfter(grace) => Some(grace),
    };
    for (fd, is_stdout) in [(stdout, true), (stderr, false)] {
        let Some(fd) = fd else { continue };
        let receiver = pipe::Receiver::from_owned_fd(fd)?;
        let pump = Pump {
            receiver,
            is_stdout,
            chunk: options.max_chunk_bytes.max(1),
            events: event_tx.clone(),
            exit: exit_rx.clone(),
            shutdown: shutdown_rx.clone(),
            grace,
        };
        tasks.push(crate::async_engine::launch(pump.run()));
    }
    drop(event_tx);
    let stdin = match stdin {
        Some(fd) => Some(pipe::Sender::from_owned_fd(fd)?),
        None => None,
    };
    Ok(HelperSession {
        pid: pid as u32,
        group: launch.process_group,
        kill_on_drop: options.kill_on_drop,
        max_chunk_bytes: options.max_chunk_bytes.max(1),
        reply,
        pidfd,
        exit: exit_rx,
        stdin: tokio::sync::Mutex::new(stdin),
        output: tokio::sync::Mutex::new(event_rx),
        shutdown: shutdown_tx,
        tasks,
    })
}

struct Pump {
    receiver: pipe::Receiver,
    is_stdout: bool,
    chunk: usize,
    events: tokio::sync::mpsc::Sender<ProcessOutputEvent>,
    exit: tokio::sync::watch::Receiver<ExitState>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    grace: Option<Duration>,
}

fn completion(is_stdout: bool, eof: bool, error: Option<&io::Error>) -> ProcessOutputEvent {
    let completion = match (is_stdout, eof, error) {
        (true, _, Some(error)) => ProcessOutputCompletion::StdoutError(fault(error)),
        (false, _, Some(error)) => ProcessOutputCompletion::StderrError(fault(error)),
        (true, true, None) => ProcessOutputCompletion::StdoutEof,
        (false, true, None) => ProcessOutputCompletion::StderrEof,
        (true, false, None) => ProcessOutputCompletion::StdoutAbandoned,
        (false, false, None) => ProcessOutputCompletion::StderrAbandoned,
    };
    ProcessOutputEvent::Completion(completion)
}

impl Pump {
    async fn run(self) {
        let Self {
            mut receiver,
            is_stdout,
            chunk,
            events,
            mut exit,
            mut shutdown,
            grace,
        } = self;
        let mut buffer = vec![0u8; chunk];
        let mut abandon_at: Option<tokio::time::Instant> = None;
        loop {
            if abandon_at.is_none() && exit.borrow().is_some() {
                abandon_at = grace.map(|grace| tokio::time::Instant::now() + grace);
            }
            let abandon = async {
                match abandon_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            let exit_seen = abandon_at.is_some() || grace.is_none();
            let mut shutdown_wait = shutdown.clone();
            let event = tokio::select! {
                read = receiver.read(&mut buffer) => match read {
                    Ok(0) => {
                        let _ = events.send(completion(is_stdout, true, None)).await;
                        return;
                    }
                    Ok(len) => {
                        let bytes = buffer[..len].to_vec();
                        ProcessOutputEvent::Chunk(if is_stdout {
                            ProcessOutputChunk::Stdout(bytes)
                        } else {
                            ProcessOutputChunk::Stderr(bytes)
                        })
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = events.send(completion(is_stdout, false, Some(&error))).await;
                        return;
                    }
                },
                () = abandon => {
                    let _ = events.send(completion(is_stdout, false, None)).await;
                    return;
                }
                _ = exit.changed(), if !exit_seen => continue,
                () = stopped(&mut shutdown_wait) => return,
            };
            tokio::select! {
                sent = events.send(event) => if sent.is_err() { return },
                () = stopped(&mut shutdown) => return,
            }
        }
    }
}

async fn stopped(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stop| *stop).await.map(|_| ());
}

fn fault(error: &io::Error) -> ProcessOutputFault {
    ProcessOutputFault::new(error.kind(), error.to_string(), error.raw_os_error())
}

impl HelperSession {
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    fn exited(&self) -> bool {
        self.exit.borrow().is_some()
    }

    pub(crate) async fn next_output(&self) -> Option<ProcessOutputEvent> {
        self.output.lock().await.recv().await
    }

    pub(crate) async fn shutdown_output(&self) -> io::Result<()> {
        let _ = self.shutdown.send(true);
        let mut output = self.output.lock().await;
        // Every pump holds a sender: `None` means they have all stopped.
        while output.recv().await.is_some() {}
        Ok(())
    }

    pub(crate) async fn wait(&self) -> io::Result<ProcessSessionExit> {
        let mut exit = self.exit.clone();
        let state = exit
            .wait_for(Option::is_some)
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "spawn helper exit watch ended")
            })?
            .clone();
        match state {
            Some(Ok(status)) => Ok(exit_from_raw(status)),
            Some(Err((kind, message))) => Err(io::Error::new(kind, message)),
            None => Err(io::Error::other("exit state missing")),
        }
    }

    pub(crate) async fn poll(&self) -> io::Result<Option<ProcessSessionExit>> {
        match self.exit.borrow().clone() {
            None => Ok(None),
            Some(Ok(status)) => Ok(Some(exit_from_raw(status))),
            Some(Err((kind, message))) => Err(io::Error::new(kind, message)),
        }
    }

    fn kill_now(&self) {
        match &self.pidfd {
            Some(pidfd) => spawn_helper::pidfd_kill(pidfd, libc::SIGKILL),
            None => spawn_helper::signal_request(self.reply.get_ref(), spawn_helper::KILL),
        }
    }

    pub(crate) async fn kill(&self) -> io::Result<()> {
        if !self.exited() {
            self.kill_now();
        }
        self.wait().await.map(drop)
    }

    pub(crate) async fn terminate_group_soft(&self) -> io::Result<bool> {
        if !self.group || self.exited() {
            return Ok(false);
        }
        spawn_helper::signal_request(self.reply.get_ref(), spawn_helper::TERM);
        Ok(true)
    }

    pub(crate) async fn write_stdin(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > self.max_chunk_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "stdin chunk exceeds max_chunk_bytes",
            ));
        }
        let mut stdin = self.stdin.lock().await;
        let Some(sender) = stdin.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stdin is not piped or already closed",
            ));
        };
        sender.write_all(bytes).await?;
        sender.flush().await
    }

    pub(crate) async fn close_stdin(&self) -> io::Result<()> {
        match self.stdin.lock().await.take() {
            Some(_) => Ok(()),
            None => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stdin is not piped or already closed",
            )),
        }
    }

    pub(crate) async fn cpu_time(&self) -> io::Result<Option<Duration>> {
        if self.exited() {
            return Ok(None);
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", self.pid)) else {
            return Ok(None);
        };
        let fields: Vec<&str> = stat
            .rsplit(')')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .collect();
        let ticks = |index: usize| {
            fields
                .get(index)
                .and_then(|value| value.parse::<u64>().ok())
        };
        // SAFETY: plain sysconf query.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        match (ticks(11), ticks(12)) {
            (Some(user), Some(system)) if hz > 0 => Ok(Some(Duration::from_secs_f64(
                (user + system) as f64 / hz as f64,
            ))),
            _ => Ok(None),
        }
    }
}

impl Drop for HelperSession {
    fn drop(&mut self) {
        if self.kill_on_drop && !self.exited() {
            self.kill_now();
        }
        if !self.kill_on_drop {
            // Detached delivery: let the pumps drain naturally.
            for task in self.tasks.drain(..) {
                task.detach();
            }
        }
    }
}

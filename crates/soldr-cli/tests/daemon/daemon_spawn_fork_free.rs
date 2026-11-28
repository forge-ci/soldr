//! soldr#4312: compiler children bound to the daemon by owner death must not
//! be spawned with `fork()`.
//!
//! `fork()` write-protects every private page of the parent, so its cost grows
//! with the daemon's resident size and a long-lived daemon spawned slower and
//! slower. The probe here is deterministic rather than timed: after a forked
//! spawn, the parent's next write to each page of a touched ballast takes a
//! copy-on-write minor fault; after a `posix_spawn` (`CLONE_VM`) spawn it does
//! not. The control half shows the probe sees the defect on the old path.
#![cfg(target_os = "linux")]

use std::time::Duration;

use kernal_api::{ProcessPostExitDrain, ProcessSessionOptions, SpawnSpec, StreamMode};

const BALLAST_BYTES: usize = 128 << 20;
const SPAWNS: usize = 8;

fn page_size() -> usize {
    // SAFETY: sysconf has no preconditions.
    usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096)
}

fn minor_faults() -> u64 {
    // SAFETY: getrusage writes only into the provided struct.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    u64::try_from(usage.ru_minflt).unwrap_or(0)
}

fn dir_len(dir: &str) -> usize {
    std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
}

fn live_children() -> usize {
    let me = std::process::id().to_string();
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("stat")).is_ok_and(|stat| {
                stat.rsplit_once(") ")
                    .and_then(|(_, rest)| rest.split_whitespace().nth(1).map(|p| p == me))
                    .unwrap_or(false)
            })
        })
        .count()
}

/// Anonymous memory in 4 KiB pages, like the daemon's allocator arenas.
/// Transparent huge pages would turn one fault into one per 2 MiB and hide
/// the per-page cost the daemon actually pays.
struct Ballast {
    ptr: *mut u8,
    len: usize,
}

impl Ballast {
    fn new(len: usize) -> Self {
        // SAFETY: a fresh private anonymous mapping; checked for failure.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap ballast");
        // SAFETY: advises the mapping just created.
        unsafe { libc::madvise(ptr, len, libc::MADV_NOHUGEPAGE) };
        Self {
            ptr: ptr.cast(),
            len,
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: the mapping is live, writable and `len` bytes long.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Ballast {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly the mapping created in `new`.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

async fn spawn_true() -> kernal_api::ProcessSessionExit {
    let session = SpawnSpec::new("true")
        .stdin(StreamMode::Null)
        .stdout(StreamMode::Piped)
        .stderr(StreamMode::Piped)
        .kill_when_owner_dies(true)
        .spawn_session(ProcessSessionOptions {
            max_queued_chunks: 64,
            max_chunk_bytes: 8192,
            post_exit_drain: ProcessPostExitDrain::AbandonAfter(Duration::from_secs(2)),
            kill_on_drop: true,
        })
        .await
        .expect("spawn `true`");
    while session.next_output().await.is_some() {}
    session.wait().await.expect("wait `true`")
}

/// Copy-on-write faults the parent takes rewriting `ballast` after `SPAWNS`
/// spawns, averaged per spawn.
async fn cow_faults_per_spawn(ballast: &mut [u8]) -> u64 {
    let page = page_size();
    let mut total = 0;
    for round in 0..SPAWNS {
        let value = u8::try_from(round % 200).unwrap_or(0) + 1;
        for i in (0..ballast.len()).step_by(page) {
            ballast[i] = value;
        }
        let exit = spawn_true().await;
        assert_eq!(exit.exit_code(), Some(0), "`true` must succeed");
        let before = minor_faults();
        for i in (0..ballast.len()).step_by(page) {
            ballast[i] = value + 1;
        }
        total += minor_faults() - before;
    }
    total / SPAWNS as u64
}

#[test]
fn owner_bound_spawns_do_not_fork_the_daemon() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let pages = (BALLAST_BYTES / page_size()) as u64;
        let mut ballast = Ballast::new(BALLAST_BYTES);
        let ballast = ballast.as_mut_slice();

        // Control: the substrate's pre_exec path forks, so every ballast
        // page is write-protected and faults again.
        kernal_api::owner_death_trampoline::uninstall();
        let forked = cow_faults_per_spawn(ballast).await;
        assert!(
            forked >= pages / 2,
            "control: a forked spawn should cost ~{pages} COW faults, saw {forked}"
        );

        // The daemon's configuration: through soldr's own trampoline.
        let fds = dir_len("/proc/self/fd");
        kernal_api::owner_death_trampoline::install(env!("CARGO_BIN_EXE_soldr"), Vec::new());
        let spawned = cow_faults_per_spawn(ballast).await;
        kernal_api::owner_death_trampoline::uninstall();
        assert!(
            spawned < pages / 16,
            "owner-bound spawn still forks the parent: {spawned} COW faults per spawn \
             over a {pages}-page ballast (fork-free spawn should take ~0)"
        );

        // Nothing per spawn is retained.
        assert_eq!(live_children(), 0, "every child is reaped");
        assert!(
            dir_len("/proc/self/fd") <= fds,
            "descriptors returned to baseline"
        );
    });
}

#[test]
fn trampoline_keeps_spawn_not_found_errors() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    kernal_api::owner_death_trampoline::install(env!("CARGO_BIN_EXE_soldr"), Vec::new());
    let result = runtime.block_on(
        SpawnSpec::new("soldr-4312-no-such-program")
            .stdout(StreamMode::Piped)
            .kill_when_owner_dies(true)
            .spawn_session(ProcessSessionOptions {
                max_queued_chunks: 8,
                max_chunk_bytes: 1024,
                post_exit_drain: ProcessPostExitDrain::AbandonAfter(Duration::from_secs(1)),
                kill_on_drop: true,
            }),
    );
    kernal_api::owner_death_trampoline::uninstall();
    let error = result.err().expect("a missing program must fail the spawn");
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn trampoline_execs_the_program_with_its_argv() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    kernal_api::owner_death_trampoline::install(env!("CARGO_BIN_EXE_soldr"), Vec::new());
    let output = runtime.block_on(async {
        let session = SpawnSpec::new("sh")
            .args(["-c", "printf '%s|%s' \"$0\" \"$1\"", "argv-zero", "a b"])
            .stdin(StreamMode::Null)
            .stdout(StreamMode::Piped)
            .stderr(StreamMode::Piped)
            .kill_when_owner_dies(true)
            .spawn_session(ProcessSessionOptions {
                max_queued_chunks: 8,
                max_chunk_bytes: 1024,
                post_exit_drain: ProcessPostExitDrain::AbandonAfter(Duration::from_secs(2)),
                kill_on_drop: true,
            })
            .await
            .expect("spawn sh");
        let mut stdout = Vec::new();
        while let Some(event) = session.next_output().await {
            if let kernal_api::ProcessOutputEvent::Chunk(kernal_api::ProcessOutputChunk::Stdout(
                bytes,
            )) = event
            {
                stdout.extend_from_slice(&bytes);
            }
        }
        let exit = session.wait().await.expect("wait sh");
        (exit.exit_code(), stdout)
    });
    kernal_api::owner_death_trampoline::uninstall();
    assert_eq!(output.0, Some(0));
    assert_eq!(String::from_utf8_lossy(&output.1), "argv-zero|a b");
}

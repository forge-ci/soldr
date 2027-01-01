//! A daemon that is alive, holds the root and answers control, but accepts no
//! compiles. Every compile on the root used to fail until someone signalled it
//! by hand: the broker kept routing to it, a replacement broker could only
//! spawn successors that lost the root lock, and `soldr daemon stop` said
//! "not running".
//!
//! The state is produced by removing the two data sockets of a healthy daemon.
//! The incident produced it with `EMFILE` in both accept loops.

use crate::common;
use soldr_cli::core::CommandEnvExt as _;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Fixture {
    cache: PathBuf,
    home: PathBuf,
    _guard: common::BrokerHomeGuard,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let cache = common::unique_temp_dir(&format!("{label}-cache"));
        let home = common::unique_temp_dir(&format!("{label}-home"));
        let guard = common::BrokerHomeGuard::new(&cache, &home);
        Self {
            cache,
            home,
            _guard: guard,
        }
    }

    fn command(&self) -> Command {
        let mut command = common::isolated_soldr_command();
        command
            .env_key(soldr_cli::core::EnvKey::Home, &self.home)
            .env_key(soldr_cli::core::EnvKey::Userprofile, &self.home)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &self.cache)
            .current_dir(&self.home)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command()
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("run soldr {args:?}: {error}"))
    }

    fn succeed(&self, args: &[&str]) -> String {
        let output = self.run(args);
        let text = text(&output);
        assert!(output.status.success(), "soldr {args:?} failed:\n{text}");
        text
    }

    fn daemon_pid(&self) -> u32 {
        let output = self.succeed(&["daemon", "status", "--json"]);
        let json: serde_json::Value = output
            .lines()
            .find_map(|line| serde_json::from_str(line).ok())
            .unwrap_or_else(|| panic!("no JSON in daemon status:\n{output}"));
        json["pid"]
            .as_u64()
            .unwrap_or_else(|| panic!("no pid in daemon status:\n{output}")) as u32
    }

    /// Start a daemon, then take away both ways of giving it a compile.
    fn wedged_daemon(&self) -> u32 {
        self.succeed(&["daemon", "start"]);
        let pid = self.daemon_pid();
        let sockets = data_sockets(pid);
        assert_eq!(sockets.len(), 2, "data sockets of {pid}: {sockets:?}");
        for socket in sockets {
            std::fs::remove_file(socket).expect("remove data socket");
        }
        pid
    }

}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The SESSION and handoff socket files `pid` is listening on, wherever the
/// host put them.
fn data_sockets(pid: u32) -> BTreeSet<PathBuf> {
    let inodes: BTreeSet<String> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("read the daemon's descriptors")
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter_map(|target| {
            let target = target.to_string_lossy();
            let inode = target.strip_prefix("socket:[")?.strip_suffix(']')?;
            Some(inode.to_owned())
        })
        .collect();
    std::fs::read_to_string("/proc/net/unix")
        .expect("read /proc/net/unix")
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().skip(6);
            let inode = fields.next()?;
            let path = fields.next()?;
            let data = path.ends_with(".session.sock") || path.ends_with(".handoff.sock");
            (data && inodes.contains(inode)).then(|| PathBuf::from(path))
        })
        .collect()
}

/// The tests find the daemon's sockets through `/proc`.
fn unsupported_host() -> bool {
    !Path::new("/proc/net/unix").exists()
}

#[test]
fn daemon_stop_reaches_a_wedged_root_owner() {
    if unsupported_host() {
        return;
    }
    let fixture = Fixture::new("wedged-stop");
    let wedged = fixture.wedged_daemon();
    fixture.succeed(&["broker", "stop"]);

    let output = fixture.succeed(&["daemon", "stop"]);
    assert!(
        !output.contains("not running"),
        "`daemon stop` must stop the root's holder (pid {wedged}):\n{output}"
    );
    assert!(
        !soldr_platform::process::inspect::is_alive(wedged),
        "daemon {wedged} is still alive:\n{output}"
    );
}

/// A stop that cannot finish says so, promptly, and leaves the compile alone.
#[test]
fn daemon_stop_is_bounded_while_a_compile_is_in_flight() {
    if unsupported_host() {
        return;
    }
    let fixture = Fixture::new("stop-busy");
    let fake = fixture.home.join("fake");
    std::fs::create_dir_all(&fake).expect("fake toolchain directory");
    let started = fixture.home.join("compile-started");
    let rustc = fake.join("rustc");
    let real = Path::new(
        &soldr_cli::core::EnvKey::Cargo
            .get_os()
            .expect("cargo sets CARGO for its tests"),
    )
    .with_file_name("rustc");
    std::fs::write(
        &rustc,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n  *soldr_slow_crate*) : > '{}'; exec sleep 60 ;;\nesac\n\
             exec '{}' \"$@\"\n",
            started.display(),
            real.display()
        ),
    )
    .expect("write fake rustc");
    soldr_platform::fs::permissions::make_executable(&rustc).expect("make it executable");
    std::fs::write(fixture.home.join("a.rs"), "pub fn a() {}\n").expect("write source");

    fixture.succeed(&["daemon", "start"]);
    let pid = fixture.daemon_pid();
    let mut compile = fixture.command();
    compile.arg(&rustc).args([
        "--crate-name",
        "soldr_slow_crate",
        "--crate-type",
        "lib",
        "a.rs",
    ]);
    let mut compile = common::tracked_child::spawn_tracked(&mut compile).expect("spawn compile");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !started.exists() {
        assert!(Instant::now() < deadline, "the slow compile never started");
        std::thread::sleep(Duration::from_millis(50));
    }

    let mut stop = fixture.command();
    stop.args(["daemon", "stop"]);
    let stop = common::tracked_child::spawn_tracked(&mut stop)
        .expect("spawn daemon stop")
        .wait_bounded(Duration::from_secs(75));
    assert!(!stop.timed_out, "`daemon stop` has no deadline");
    let report = format!("{}{}", stop.stdout_lossy(), stop.stderr_lossy());
    assert!(
        !stop.status.is_some_and(|status| status.success())
            && report.contains("soldr daemon stop --force"),
        "a busy daemon must be reported, not called stopped:\n{report}"
    );
    assert!(soldr_platform::process::inspect::is_alive(pid));

    fixture.succeed(&["daemon", "stop", "--force"]);
    assert!(!soldr_platform::process::inspect::is_alive(pid));
    compile.kill_now();
}

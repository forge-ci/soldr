use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use clap::{Args, Subcommand};
use running_process::{DaemonChild, EnvironmentPolicy};
use serde::{Deserialize, Serialize};

use crate::core::{SoldrError, SoldrPaths};
use crate::fetch::tailscale;
use crate::platform::host::{facts, user};
use crate::platform::ipc::connect::connect_unix;
use crate::platform::process::{inspect, spawn, terminate};
use crate::platform::wait;

const LOCALAPI: &str = "tailscaled.sock";
const SESSION: &str = "active.json";
const READY_DEADLINE: Duration = Duration::from_secs(30);
const JOIN_DEADLINE: Duration = Duration::from_secs(60);
const CAP_NET_ADMIN: u64 = 1 << 12;

#[derive(Debug, Subcommand)]
pub enum TailnetCommand {
    /// Start the private daemon and authenticate it to a tailnet.
    Up(UpArgs),
    /// Display the private daemon's status and LocalAPI socket.
    Status,
    /// Disconnect and stop the private daemon.
    Down,
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("auth").required(true).args(["authkey_file", "authkey_keyring"])))]
pub struct UpArgs {
    #[arg(long)]
    login_server: String,
    #[arg(long)]
    authkey_file: Option<PathBuf>,
    #[arg(long)]
    authkey_keyring: Option<String>,
    #[arg(long)]
    ephemeral_canary: bool,
    /// Loopback TCP port for the userspace SOCKS5 listener.
    #[arg(long, default_value_t = 1055, value_parser = clap::value_parser!(u16).range(1..))]
    socks5_port: u16,
}

#[derive(Serialize, Deserialize)]
struct Session {
    pid: u32,
    start_token: u64,
    socks5: Option<SocketAddrV4>,
    joined: bool,
}

impl Session {
    fn is_live(&self) -> bool {
        inspect::process_start_token(self.pid) == Some(self.start_token)
    }

    fn write(&self, dir: &Path) -> io::Result<()> {
        let mut state = kernal_api::fs::TemporaryFile::new_in(dir)?;
        serde_json::to_writer(&mut state, self)?;
        state.persist(dir.join(SESSION))?;
        Ok(())
    }
}

fn active(dir: &Path) -> io::Result<Option<Session>> {
    match fs::read(dir.join(SESSION)) {
        Ok(bytes) => {
            let session: Session = serde_json::from_slice(&bytes)?;
            Ok(session.is_live().then_some(session))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn socks5(uid: u32, capabilities: u64, port: u16) -> Option<SocketAddrV4> {
    (uid != 0 && capabilities & CAP_NET_ADMIN == 0)
        .then_some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
}

fn daemon_args(dir: &Path, socks5: Option<SocketAddrV4>, ephemeral: bool) -> Vec<OsString> {
    let mut args = vec![
        "--socket".into(),
        dir.join(LOCALAPI).into_os_string(),
        "--statedir".into(),
        dir.into(),
        "--port=0".into(),
        "--no-logs-no-support".into(),
    ];
    if ephemeral {
        args.push("--state=mem:".into());
    }
    if let Some(addr) = socks5 {
        args.push("--tun=userspace-networking".into());
        args.push(format!("--socks5-server={addr}").into());
    }
    args
}

fn login_args(dir: &Path, args: &UpArgs, key_file: &Path) -> Vec<OsString> {
    let mut auth_file = OsString::from("file:");
    auth_file.push(key_file);
    let mut argv = vec![
        "--socket".into(),
        dir.join(LOCALAPI).into_os_string(),
        "up".into(),
        "--login-server".into(),
        (&args.login_server).into(),
        "--auth-key".into(),
        auth_file,
        "--timeout=55s".into(),
        "--accept-dns=false".into(),
    ];
    if args.ephemeral_canary {
        argv.push("--advertise-tags=tag:soldr-canary".into());
    }
    argv
}

fn keyring_file(dir: &Path, name: &str) -> io::Result<kernal_api::fs::TemporaryFile> {
    let output = wait::output_for(
        Command::new("secret-tool").args(["lookup", "soldr-tailnet", name]),
        Duration::from_secs(10),
    )?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err(io::Error::other("tailnet auth key lookup failed"));
    }
    let mut file = kernal_api::fs::TemporaryFile::new_in(dir)?;
    file.write_all(&output.stdout)?;
    Ok(file)
}

async fn wait_ready(child: &mut DaemonChild, socket: &Path) -> io::Result<()> {
    kernal_api::rt::tokio::time::timeout(READY_DEADLINE, async {
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(io::Error::other(format!("tailscaled exited with {status}")));
            }
            if connect_unix(socket, wait::PROBE, wait::PROBE).is_ok() {
                return Ok(());
            }
            kernal_api::rt::tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "tailscaled LocalAPI did not become ready",
        )
    })?
}

async fn up(paths: &SoldrPaths, dir: &Path, args: UpArgs) -> Result<(), SoldrError> {
    let host = args
        .login_server
        .strip_prefix("https://")
        .unwrap_or_default();
    if host.is_empty() || host.contains(['/', '@', '?', '#']) {
        return Err(SoldrError::Other(
            "tailnet login server must be an HTTPS origin".into(),
        ));
    }
    if active(dir)?.is_some() {
        return Err(SoldrError::Other(
            "tailnet daemon is already active; run soldr tailnet down first".into(),
        ));
    }
    let socket = dir.join(LOCALAPI);
    if connect_unix(&socket, wait::PROBE, wait::PROBE).is_ok() {
        return Err(SoldrError::Other(format!(
            "tailnet socket {} is already in use",
            socket.display()
        )));
    }
    let keyring = args
        .authkey_keyring
        .as_deref()
        .map(|name| keyring_file(dir, name))
        .transpose()?;
    let key_file = args
        .authkey_file
        .as_deref()
        .or_else(|| keyring.as_ref().map(kernal_api::fs::TemporaryFile::path))
        .ok_or_else(|| io::Error::other("a tailnet auth key source is required"))?;
    let key_file = key_file.canonicalize()?;
    let bins = tailscale::ensure(paths).await?;
    let caps = fs::read_to_string("/proc/self/status")?
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
        .unwrap_or(0);
    let socks5 = socks5(user::uid(), caps, args.socks5_port);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("tailscaled.log"))?;
    let mut daemon = Command::new(&bins.daemon);
    daemon.args(daemon_args(dir, socks5, args.ephemeral_canary));
    let mut child = running_process::spawn_daemon_with_stdio_and_env_policy(
        &mut daemon,
        spawn::daemon_stdio(Some(&log)),
        EnvironmentPolicy::Inherit,
    )?;
    let joined = async {
        let pid = child.id();
        let start_token = inspect::process_start_token(pid)
            .ok_or_else(|| io::Error::other("tailscaled exited during startup"))?;
        let mut session = Session {
            pid,
            start_token,
            socks5,
            joined: false,
        };
        // Record ownership before login so an interrupted invocation can
        // still stop its daemon without assuming the PID points to our child.
        session.write(dir)?;
        wait_ready(&mut child, &socket).await?;
        let output = wait::output_for(
            Command::new(&bins.client).args(login_args(dir, &args, &key_file)),
            JOIN_DEADLINE,
        )?;
        if !output.status.success() {
            return Err(io::Error::other(
                "tailscale login failed; verify the login server and auth key",
            ));
        }
        session.joined = true;
        session.write(dir)
    }
    .await;
    if let Err(error) = joined {
        let _ = child.kill();
        return Err(SoldrError::Other(format!(
            "{error}; daemon log: {}",
            dir.join("tailscaled.log").display()
        )));
    }
    print_endpoint(&socket, socks5);
    Ok(())
}

fn print_endpoint(socket: &Path, socks5: Option<SocketAddrV4>) {
    println!("SOLDR_TAILNET_LOCALAPI={}", socket.display());
    if let Some(socks5) = socks5 {
        println!("SOLDR_TAILNET_SOCKS5={socks5}");
    }
}

pub(crate) fn proxy_endpoint() -> io::Result<Option<(PathBuf, Option<SocketAddrV4>)>> {
    if facts::os() != facts::HostOs::Linux {
        return Ok(None);
    }
    let paths = SoldrPaths::new().map_err(io::Error::other)?;
    let dir = paths.root.join("tailnet");
    match running_process::broker::secure_dir::private_dir_permissions_are_private(&dir) {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    active(&dir)?
        .filter(|session| session.joined)
        .map(|session| Ok((dir.canonicalize()?.join(LOCALAPI), session.socks5)))
        .transpose()
}

pub(crate) async fn run(command: TailnetCommand) -> Result<(), SoldrError> {
    if facts::os() != facts::HostOs::Linux {
        return Err(SoldrError::Other("tailnet bootstrap requires Linux".into()));
    }
    let paths = SoldrPaths::new()?;
    let dir = paths.root.join("tailnet");
    running_process::broker::secure_dir::ensure_private_dir(&dir)?;
    let dir = dir.canonicalize()?;
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("launch.lock"))?;
    lock.try_lock().map_err(|error| {
        io::Error::other(format!("tailnet command already in progress: {error}"))
    })?;
    if let TailnetCommand::Up(args) = command {
        return up(&paths, &dir, args).await;
    }
    let Some(session) = active(&dir)? else {
        println!("tailnet daemon is inactive");
        return Ok(());
    };
    if !session.joined {
        if matches!(command, TailnetCommand::Down) && session.is_live() {
            terminate::signal_pid(session.pid, false)?;
        } else {
            println!("tailnet daemon has not joined; run soldr tailnet down before retrying");
        }
        return Ok(());
    }
    let bins = tailscale::ensure(&paths).await?;
    let socket = dir.join(LOCALAPI);
    let mut client = Command::new(&bins.client);
    client.arg("--socket").arg(&socket);
    if matches!(command, TailnetCommand::Status) {
        let output = wait::output_for(client.args(["status", "--json"]), wait::PROBE)?;
        if !output.status.success() {
            return Err(SoldrError::Other("tailscale status failed".into()));
        }
        print_endpoint(&socket, session.socks5);
        io::stdout().write_all(&output.stdout)?;
    } else {
        let output = wait::output_for(client.arg("down"), wait::PROBE)?;
        if session.is_live() {
            terminate::signal_pid(session.pid, false)?;
        }
        if !output.status.success() {
            return Err(SoldrError::Other("tailscale down failed".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailnet_up_is_a_builtin_and_requires_a_key_source() {
        use clap::Parser;

        let args = [
            "soldr",
            "tailnet",
            "up",
            "--login-server",
            "https://hs.forge-ci.com",
        ];
        assert!(crate::cli_args::Cli::try_parse_from(args).is_err());
        let cli = crate::cli_args::Cli::try_parse_from(args.into_iter().chain([
            "--authkey-file",
            "/private/key",
            "--ephemeral-canary",
        ]))
        .unwrap();
        assert!(matches!(
            cli.command,
            crate::cli_args::Commands::Tailnet {
                command: TailnetCommand::Up(UpArgs {
                    ephemeral_canary: true,
                    ..
                })
            }
        ));
    }

    #[test]
    fn non_root_configures_userspace_socks5() {
        let addr = socks5(1000, 0, 1055).unwrap();
        assert_eq!(addr, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1055));
        let args = daemon_args(Path::new("/private"), Some(addr), false);
        assert!(args.iter().any(|arg| arg == "--tun=userspace-networking"));
        assert!(args
            .iter()
            .any(|arg| arg == "--socks5-server=127.0.0.1:1055"));
        assert!(socks5(0, 0, 1055).is_none());
        assert!(socks5(1000, CAP_NET_ADMIN, 1055).is_none());
    }

    #[test]
    fn argv_contains_only_the_auth_key_file_path() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let key = scratch.path().join("authkey");
        let secret = "tskey-auth-test-fixture";
        fs::write(&key, secret).unwrap();
        let args = UpArgs {
            login_server: "https://hs.forge-ci.com".into(),
            authkey_file: Some(key.clone()),
            authkey_keyring: None,
            ephemeral_canary: true,
            socks5_port: 1055,
        };
        let argv = login_args(scratch.path(), &args, &key);
        assert!(argv
            .iter()
            .any(|arg| arg == format!("file:{}", key.display()).as_str()));
        assert!(argv
            .iter()
            .all(|arg| !arg.to_string_lossy().contains(secret)));
    }
}

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand};
use running_process::{DaemonChild, EnvironmentPolicy};
use serde::{Deserialize, Serialize};

use crate::core::tools::tailscale::{
    TailscaleAuthKey, TailscaleClient, TailscaleDaemonSpec, TailscaleLoginServer,
    TailscaleLoginSpec,
};
use crate::core::{SoldrError, SoldrPaths};
use crate::fetch::tailscale;
use crate::platform::host::{facts, user};
use crate::platform::ipc::connect::connect_unix;
use crate::platform::ops::host::{HostOpsClient, SecretLookupQuery};
use crate::platform::ops::CommandRunner;
use crate::platform::process::{inspect, spawn, terminate};
use crate::platform::wait;

const LOCALAPI: &str = "tailscaled.sock";
const SESSION: &str = "active.json";
const READY_DEADLINE: Duration = Duration::from_secs(30);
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

async fn keyring_file(dir: &Path, name: &str) -> io::Result<kernal_api::fs::TemporaryFile> {
    let client = HostOpsClient::new();
    keyring_file_with(dir, name, &client).await
}

async fn keyring_file_with<R: CommandRunner + 'static>(
    dir: &Path,
    name: &str,
    client: &HostOpsClient<R>,
) -> io::Result<kernal_api::fs::TemporaryFile> {
    let query = SecretLookupQuery::new(vec![("soldr-tailnet".to_owned(), name.to_owned())])
        .map_err(|_| io::Error::other("tailnet auth key lookup failed"))?;
    let secret = client
        .lookup_linux_secret(&query)
        .await
        .map_err(|_| io::Error::other("tailnet auth key lookup failed"))?
        .ok_or_else(|| io::Error::other("tailnet auth key lookup failed"))?;
    let mut file = kernal_api::fs::TemporaryFile::new_in(dir)?;
    file.write_all(secret.expose().as_bytes())?;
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
    let login_server = TailscaleLoginServer::parse(&args.login_server)
        .map_err(|_| SoldrError::Other("tailnet login server must be an HTTPS origin".into()))?;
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
    let keyring = match args.authkey_keyring.as_deref() {
        Some(name) => Some(keyring_file(dir, name).await?),
        None => None,
    };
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
    let client = TailscaleClient::new(bins.daemon, bins.client);
    let daemon_spec = TailscaleDaemonSpec::new(&socket, dir, args.ephemeral_canary, socks5)
        .map_err(io::Error::other)?;
    let mut daemon = client.daemon_start_command(&daemon_spec);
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
        let auth_key = TailscaleAuthKey::file(&key_file).map_err(io::Error::other)?;
        let login_spec =
            TailscaleLoginSpec::new(&socket, login_server, auth_key, args.ephemeral_canary)
                .map_err(io::Error::other)?;
        client.login(&login_spec).await.map_err(|_| {
            io::Error::other("tailscale login failed; verify the login server and auth key")
        })?;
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
    let client = TailscaleClient::new(bins.daemon, bins.client);
    if matches!(command, TailnetCommand::Status) {
        let output = client
            .status(&socket)
            .await
            .map_err(|_| SoldrError::Other("tailscale status failed".into()))?;
        print_endpoint(&socket, session.socks5);
        io::stdout().write_all(&output.raw_json)?;
    } else {
        let down_result = client.down(&socket).await;
        if session.is_live() {
            terminate::signal_pid(session.pid, false)?;
        }
        down_result.map_err(|_| SoldrError::Other("tailscale down failed".into()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::platform::ops::{CommandError, CommandOutput, InvocationPlan};

    struct StubSecretRunner {
        plans: Mutex<Vec<InvocationPlan>>,
        response: Result<CommandOutput, CommandError>,
    }

    impl CommandRunner for StubSecretRunner {
        fn execute(&self, plan: &InvocationPlan) -> Result<CommandOutput, CommandError> {
            self.plans.lock().unwrap().push(plan.clone());
            self.response.clone()
        }
    }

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
        let client = TailscaleClient::new(
            PathBuf::from("/opt/tailscaled"),
            PathBuf::from("/opt/tailscale"),
        );
        let spec = TailscaleDaemonSpec::new(
            Path::new("/private").join(LOCALAPI),
            Path::new("/private"),
            false,
            Some(addr),
        )
        .unwrap();
        let cmd = client.daemon_start_command(&spec);
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.iter().any(|arg| *arg == "--tun=userspace-networking"));
        assert!(args
            .iter()
            .any(|arg| *arg == "--socks5-server=127.0.0.1:1055"));
        assert!(socks5(0, 0, 1055).is_none());
        assert!(socks5(1000, CAP_NET_ADMIN, 1055).is_none());
    }

    #[test]
    fn argv_contains_only_the_auth_key_file_path() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let key = scratch.path().join("authkey");
        let secret = "tskey-auth-test-fixture";
        fs::write(&key, secret).unwrap();
        let client = TailscaleClient::new(
            PathBuf::from("/opt/tailscaled"),
            PathBuf::from("/opt/tailscale"),
        );
        let server = TailscaleLoginServer::parse("https://hs.forge-ci.com").unwrap();
        let spec = TailscaleLoginSpec::new(
            scratch.path().join(LOCALAPI),
            server,
            TailscaleAuthKey::file(&key).unwrap(),
            true,
        )
        .unwrap();
        let argv = client.redacted_login_argv(&spec);
        assert!(argv
            .iter()
            .any(|arg| arg == &format!("file:{}", key.display())));
        assert!(argv.iter().all(|arg| !arg.contains(secret)));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn keyring_lookup_routes_through_host_ops_client() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let runner = Arc::new(StubSecretRunner {
            plans: Mutex::new(Vec::new()),
            response: Ok(CommandOutput {
                exit_code: Some(0),
                stdout: b"tskey-auth-from-keyring\n".to_vec(),
                stderr: Vec::new(),
            }),
        });
        let client = HostOpsClient::with_runner(Arc::clone(&runner));
        let file = keyring_file_with(scratch.path(), "prod", &client)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(file.path()).unwrap(),
            "tskey-auth-from-keyring"
        );
        let plans = runner.plans.lock().unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].program(), "secret-tool");
        assert_eq!(plans[0].args(), &["lookup", "--", "soldr-tailnet", "prod"]);
    }
}

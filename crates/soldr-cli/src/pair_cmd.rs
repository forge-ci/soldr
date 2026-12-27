//! Register this Soldr installation with Forge CI.

use std::io::{self, Write};
use std::time::Duration;

use kernal_api::rt::tokio::time::{timeout_at, Instant};
use soldr_fetch::fetch::ForgePairingClient;

use crate::core::{SoldrError, SoldrPaths};
use crate::platform::host::facts::HostOs;
use crate::platform::ops::host::{DesktopOpenLauncher, DesktopOpenSpec, HostOpsClient};
use crate::platform::ops::{CommandError, CommandRunner};

const PAIR_PAGE: &str = "https://forge-ci.com/soldr/pair";

pub(crate) async fn run() -> Result<(), SoldrError> {
    let root = SoldrPaths::new()?.root;
    std::fs::create_dir_all(&root)?;
    let mut credential = kernal_api::fs::TemporaryFile::new_in(&root)?;
    let client = ForgePairingClient::new()?;
    let started = Instant::now();
    let challenge = client.start().await?;
    if challenge.expires_in == 0
        || challenge.expires_in > 1800
        || !(1..=challenge.expires_in).contains(&challenge.interval)
        || challenge.user_code.len() != 11
        || !challenge
            .user_code
            .bytes()
            .enumerate()
            .all(|(index, byte)| {
                if index == 5 {
                    byte == b'-'
                } else {
                    byte.is_ascii_alphanumeric()
                }
            })
    {
        return Err(io::Error::other("Forge CI returned an invalid pairing challenge").into());
    }

    let url = format!("{PAIR_PAGE}#code={}", challenge.user_code);
    println!("Pairing URL: {url}");
    println!("If your browser does not open, open the URL above.");
    println!("Continue with GitHub and keep this terminal open.");
    io::stdout().flush()?;
    open_browser(&url).await;
    let deadline = started + Duration::from_secs(challenge.expires_in);
    let registration = timeout_at(deadline, client.wait_for_approval(&challenge))
        .await
        .map_err(|_| expired())??;
    writeln!(credential, "{}", registration)?;
    credential.as_file().sync_all()?;
    credential
        .persist(root.join("forge-ci-registration"))
        .map_err(|error| error.error)?;
    // A new pairing may bring a usable worker: forget any cached
    // "no worker" result (soldr#4311).
    crate::remote_build::auto::unavailable::clear_in(&root);
    println!("Registered");
    Ok(())
}

fn desktop_open_spec(os: HostOs, url: &str) -> Result<DesktopOpenSpec, CommandError> {
    let launcher = match os {
        HostOs::MacOs => DesktopOpenLauncher::MacOsOpen,
        HostOs::Windows => DesktopOpenLauncher::WindowsRundll32Url,
        HostOs::Linux => DesktopOpenLauncher::LinuxXdgOpen,
    };
    DesktopOpenSpec::new(launcher, url, crate::platform::wait::PROBE)
}

async fn open_browser_with<R: CommandRunner + 'static>(
    os: HostOs,
    url: &str,
    client: &HostOpsClient<R>,
) {
    // HostOpsClient inherits the caller's desktop session (Wayland/D-Bus).
    match desktop_open_spec(os, url) {
        Ok(spec) => {
            if let Err(error) = client.open_desktop_target(&spec).await {
                eprintln!("Could not open a browser: {error}");
            }
        }
        Err(error) => {
            eprintln!("Could not open a browser: {error}");
        }
    }
}

async fn open_browser(url: &str) {
    let client = HostOpsClient::new();
    open_browser_with(crate::platform::host::facts::os(), url, &client).await;
}

fn expired() -> io::Error {
    io::Error::other("Pairing expired. Run soldr pair to get a new code.")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::platform::ops::{CommandOutput, EnvPolicy, InvocationPlan};

    struct StubRunner {
        plans: Mutex<Vec<InvocationPlan>>,
    }

    impl StubRunner {
        fn new() -> Self {
            Self {
                plans: Mutex::new(Vec::new()),
            }
        }

        fn plans(&self) -> Vec<InvocationPlan> {
            self.plans.lock().unwrap().clone()
        }
    }

    impl CommandRunner for StubRunner {
        fn execute(&self, plan: &InvocationPlan) -> Result<CommandOutput, CommandError> {
            self.plans.lock().unwrap().push(plan.clone());
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn open_browser_routes_each_host_os_through_host_ops_client() {
        let runner = Arc::new(StubRunner::new());
        let client = HostOpsClient::with_runner(Arc::clone(&runner));
        let url = "https://forge-ci.com/soldr/pair#code=ABCDE-12345";

        open_browser_with(HostOs::MacOs, url, &client).await;
        open_browser_with(HostOs::Windows, url, &client).await;
        open_browser_with(HostOs::Linux, url, &client).await;

        let plans = runner.plans();
        assert_eq!(plans.len(), 3);
        assert_eq!(plans[0].program(), "open");
        assert_eq!(plans[0].args(), &[url]);
        assert_eq!(plans[0].env_policy(), &EnvPolicy::Inherit);

        assert_eq!(plans[1].program(), "rundll32.exe");
        assert_eq!(plans[1].args(), &["url.dll,FileProtocolHandler", url]);

        assert_eq!(plans[2].program(), "xdg-open");
        assert_eq!(plans[2].args(), &[url]);
    }
}

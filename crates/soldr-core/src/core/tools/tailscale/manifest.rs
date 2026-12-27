//! Tailscale (`tailscaled` / `tailscale`) invocation grammar (`soldr#5658`).
//!
//! All executable names and CLI flags live strictly inside this manifest.
//! `render` is pure and side-effect-free (no filesystem canonicalization,
//! no network I/O, no process spawning).

use std::ffi::OsString;
use std::fmt;
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::TailscaleError;
use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, ManagedCommand};

const DEFAULT_LOGIN_TIMEOUT_SECS: u64 = 55;
const MAX_LOGIN_TIMEOUT_SECS: u64 = 300;
const CANARY_ADVERTISE_TAG: &str = "tag:soldr-canary";

/// Validated HTTPS origin for `--login-server` (e.g. `https://hs.forge-ci.com`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TailscaleLoginServer(String);

impl TailscaleLoginServer {
    /// Validate that `raw` is a bare HTTPS origin (`https://<host[:port]>`).
    pub fn parse(raw: &str) -> Result<Self, TailscaleError> {
        let Some(host) = raw.strip_prefix("https://") else {
            return Err(TailscaleError::InvalidInput {
                detail: "tailnet login server must be an HTTPS origin".to_owned(),
            });
        };
        if host.is_empty()
            || host.contains(['/', '@', '?', '#', '\0'])
            || host.chars().any(char::is_whitespace)
        {
            return Err(TailscaleError::InvalidInput {
                detail: "tailnet login server must be an HTTPS origin".to_owned(),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Borrow the validated HTTPS origin.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Auth key source passed to `tailscale up --auth-key`.
///
/// Prefer [`TailscaleAuthKey::file`] in production so the secret bytes never
/// appear in process argv; [`TailscaleAuthKey::inline`] is strictly redacted in
/// `Debug`, `Display`, and diagnostic output.
#[derive(Clone, PartialEq, Eq)]
pub enum TailscaleAuthKey {
    /// Path to a private key file rendered as `file:<path>`.
    File(PathBuf),
    /// Inline Tailscale auth key (never emitted in `Debug` / `Display` / logs).
    Inline(String),
}

impl TailscaleAuthKey {
    /// Construct a validated file-backed auth key (`file:<path>`).
    pub fn file(path: impl Into<PathBuf>) -> Result<Self, TailscaleError> {
        let path = path.into();
        validate_path_arg("tailscale auth key file", &path)?;
        Ok(Self::File(path))
    }

    /// Construct a validated inline auth key whose value is always redacted in
    /// diagnostics.
    pub fn inline(secret: impl Into<String>) -> Result<Self, TailscaleError> {
        let secret = secret.into();
        if secret.is_empty()
            || secret.contains('\0')
            || secret.chars().any(char::is_whitespace)
            || secret.starts_with('-')
        {
            return Err(TailscaleError::InvalidInput {
                detail: "tailscale inline auth key must be non-empty without whitespace or NUL"
                    .to_owned(),
            });
        }
        Ok(Self::Inline(secret))
    }

    /// Scrub this key (if inline) and any `tskey-auth-...` tokens from `text`.
    #[must_use]
    pub fn redact_text(&self, text: &str) -> String {
        let mut out = redact_tailscale_auth_keys(text);
        if let Self::Inline(secret) = self {
            if !secret.is_empty() {
                out = out.replace(secret.as_str(), "[REDACTED]");
            }
        }
        out
    }

    fn render_cli_arg(&self) -> OsString {
        match self {
            Self::File(path) => {
                let mut value = OsString::from("file:");
                value.push(path);
                value
            }
            Self::Inline(secret) => OsString::from(secret),
        }
    }
}

impl fmt::Debug for TailscaleAuthKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => f.debug_tuple("File").field(path).finish(),
            Self::Inline(_) => f.write_str("Inline([REDACTED])"),
        }
    }
}

impl fmt::Display for TailscaleAuthKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => write!(f, "file:{}", path.display()),
            Self::Inline(_) => f.write_str("[REDACTED]"),
        }
    }
}

/// Scrub any `tskey-auth-...` tokens from arbitrary diagnostic text.
#[must_use]
pub fn redact_tailscale_auth_keys(input: &str) -> String {
    const PREFIX: &str = "tskey-auth-";
    if !input.contains(PREFIX) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(PREFIX) {
        out.push_str(&rest[..idx]);
        out.push_str("[REDACTED]");
        let after_prefix = &rest[idx + PREFIX.len()..];
        let token_len = after_prefix
            .find(|c: char| {
                c.is_whitespace() || c == '\x22' || matches!(c, '\'' | ',' | ';' | ')' | ']' | '}')
            })
            .unwrap_or(after_prefix.len());
        rest = &after_prefix[token_len..];
    }
    out.push_str(rest);
    out
}

/// Validated daemon startup specification for `tailscaled`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleDaemonSpec {
    socket_path: PathBuf,
    state_dir: PathBuf,
    ephemeral: bool,
    userspace_socks5: Option<SocketAddrV4>,
}

impl TailscaleDaemonSpec {
    /// Validate and construct a `tailscaled` daemon startup specification.
    pub fn new(
        socket_path: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        ephemeral: bool,
        userspace_socks5: Option<SocketAddrV4>,
    ) -> Result<Self, TailscaleError> {
        let socket_path = socket_path.into();
        let state_dir = state_dir.into();
        validate_path_arg("tailscaled socket path", &socket_path)?;
        validate_path_arg("tailscaled state directory", &state_dir)?;
        Ok(Self {
            socket_path,
            state_dir,
            ephemeral,
            userspace_socks5,
        })
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    #[must_use]
    pub const fn ephemeral(&self) -> bool {
        self.ephemeral
    }

    #[must_use]
    pub const fn userspace_socks5(&self) -> Option<SocketAddrV4> {
        self.userspace_socks5
    }
}

/// Validated authentication specification for `tailscale up`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleLoginSpec {
    socket_path: PathBuf,
    login_server: TailscaleLoginServer,
    auth_key: TailscaleAuthKey,
    ephemeral_canary: bool,
    timeout_secs: u64,
    accept_dns: bool,
}

impl TailscaleLoginSpec {
    /// Validate and construct a `tailscale up` login specification.
    pub fn new(
        socket_path: impl Into<PathBuf>,
        login_server: TailscaleLoginServer,
        auth_key: TailscaleAuthKey,
        ephemeral_canary: bool,
    ) -> Result<Self, TailscaleError> {
        let socket_path = socket_path.into();
        validate_path_arg("tailscale socket path", &socket_path)?;
        Ok(Self {
            socket_path,
            login_server,
            auth_key,
            ephemeral_canary,
            timeout_secs: DEFAULT_LOGIN_TIMEOUT_SECS,
            accept_dns: false,
        })
    }

    /// Override the `--timeout=<N>s` argument (`1..=300`).
    pub fn with_timeout_secs(mut self, timeout_secs: u64) -> Result<Self, TailscaleError> {
        if !(1..=MAX_LOGIN_TIMEOUT_SECS).contains(&timeout_secs) {
            return Err(TailscaleError::InvalidInput {
                detail: format!(
                    "tailscale login timeout {timeout_secs}s is outside 1..={MAX_LOGIN_TIMEOUT_SECS}"
                ),
            });
        }
        self.timeout_secs = timeout_secs;
        Ok(self)
    }

    /// Configure whether `--accept-dns` is enabled (defaults to `false`).
    #[must_use]
    pub const fn with_accept_dns(mut self, accept_dns: bool) -> Self {
        self.accept_dns = accept_dns;
        self
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    #[must_use]
    pub fn login_server(&self) -> &TailscaleLoginServer {
        &self.login_server
    }

    #[must_use]
    pub fn auth_key(&self) -> &TailscaleAuthKey {
        &self.auth_key
    }

    #[must_use]
    pub const fn ephemeral_canary(&self) -> bool {
        self.ephemeral_canary
    }

    #[must_use]
    pub const fn timeout_secs(&self) -> u64 {
        self.timeout_secs
    }

    #[must_use]
    pub const fn accept_dns(&self) -> bool {
        self.accept_dns
    }

    /// Scrub any auth key material from error or stderr strings.
    #[must_use]
    pub fn redact_text(&self, text: &str) -> String {
        self.auth_key.redact_text(text)
    }
}

/// Bounded deadline profile for `tailscale` control-plane commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TailscaleDeadline {
    Probe,
    Join,
}

impl TailscaleDeadline {
    pub(super) fn as_duration(self) -> Duration {
        match self {
            Self::Probe => crate::platform::wait::PROBE,
            Self::Join => Duration::from_secs(60),
        }
    }
}

pub(super) enum TailscaleRequest<'a> {
    DaemonStart(&'a TailscaleDaemonSpec),
    Login(&'a TailscaleLoginSpec),
    Status { socket_path: &'a Path },
    Down { socket_path: &'a Path },
}

pub(super) struct TailscaleManifest {
    daemon_bin: PathBuf,
    client_bin: PathBuf,
    deadline: TailscaleDeadline,
}

impl TailscaleManifest {
    pub(super) fn new(daemon_bin: PathBuf, client_bin: PathBuf) -> Self {
        Self {
            daemon_bin,
            client_bin,
            deadline: TailscaleDeadline::Probe,
        }
    }

    pub(super) fn with_deadline(&self, deadline: TailscaleDeadline) -> Self {
        Self {
            daemon_bin: self.daemon_bin.clone(),
            client_bin: self.client_bin.clone(),
            deadline,
        }
    }

    /// Render a diagnostic-safe argument vector with inline auth keys redacted.
    #[must_use]
    pub(super) fn redacted_argv(&self, request: TailscaleRequest<'_>) -> Vec<String> {
        let inline_secret = match &request {
            TailscaleRequest::Login(spec) => match spec.auth_key() {
                TailscaleAuthKey::Inline(secret) => Some(secret.as_str()),
                TailscaleAuthKey::File(_) => None,
            },
            TailscaleRequest::DaemonStart(_)
            | TailscaleRequest::Status { .. }
            | TailscaleRequest::Down { .. } => None,
        };
        let command = self.render(request);
        let mut redact_next = false;
        command
            .get_args()
            .map(|arg| {
                let text = arg.to_string_lossy();
                if redact_next {
                    redact_next = false;
                    if inline_secret.is_some() {
                        return "[REDACTED]".to_owned();
                    }
                    return redact_tailscale_auth_keys(&text);
                }
                if text == "--auth-key" {
                    redact_next = true;
                }
                let mut sanitized = redact_tailscale_auth_keys(&text);
                if let Some(secret) = inline_secret {
                    if !secret.is_empty() {
                        sanitized = sanitized.replace(secret, "[REDACTED]");
                    }
                }
                sanitized
            })
            .collect()
    }
}

impl ToolManifest for TailscaleManifest {
    type Request<'a> = TailscaleRequest<'a>;

    fn deadline(&self) -> Duration {
        self.deadline.as_duration()
    }

    fn context(&self) -> &'static str {
        "tailscale command"
    }

    fn render(&self, request: TailscaleRequest<'_>) -> Command {
        match request {
            TailscaleRequest::DaemonStart(spec) => {
                let mut cmd =
                    ManagedCommand::new(&self.daemon_bin, ChildEnvPolicy::Probe).into_command();
                cmd.arg("--socket")
                    .arg(spec.socket_path())
                    .arg("--statedir")
                    .arg(spec.state_dir())
                    .arg("--port=0")
                    .arg("--no-logs-no-support");
                if spec.ephemeral() {
                    cmd.arg("--state=mem:");
                }
                if let Some(addr) = spec.userspace_socks5() {
                    cmd.arg("--tun=userspace-networking")
                        .arg(format!("--socks5-server={addr}"));
                }
                cmd
            }
            TailscaleRequest::Login(spec) => {
                let mut cmd =
                    ManagedCommand::new(&self.client_bin, ChildEnvPolicy::Probe).into_command();
                cmd.arg("--socket")
                    .arg(spec.socket_path())
                    .arg("up")
                    .arg("--login-server")
                    .arg(spec.login_server().as_str())
                    .arg("--auth-key")
                    .arg(spec.auth_key().render_cli_arg())
                    .arg(format!("--timeout={}s", spec.timeout_secs()))
                    .arg(format!("--accept-dns={}", spec.accept_dns()));
                if spec.ephemeral_canary() {
                    cmd.arg(format!("--advertise-tags={CANARY_ADVERTISE_TAG}"));
                }
                cmd
            }
            TailscaleRequest::Status { socket_path } => {
                let mut cmd =
                    ManagedCommand::new(&self.client_bin, ChildEnvPolicy::Probe).into_command();
                cmd.arg("--socket")
                    .arg(socket_path)
                    .args(["status", "--json"]);
                cmd
            }
            TailscaleRequest::Down { socket_path } => {
                let mut cmd =
                    ManagedCommand::new(&self.client_bin, ChildEnvPolicy::Probe).into_command();
                cmd.arg("--socket").arg(socket_path).arg("down");
                cmd
            }
        }
    }
}

pub(super) fn validate_path_arg(label: &'static str, path: &Path) -> Result<(), TailscaleError> {
    let raw = path.as_os_str();
    if raw.is_empty() {
        return Err(TailscaleError::InvalidInput {
            detail: format!("{label} must not be empty"),
        });
    }
    let lossy = raw.to_string_lossy();
    if lossy.contains('\0') || lossy.starts_with('-') {
        return Err(TailscaleError::InvalidInput {
            detail: format!("{label} `{lossy}` must not start with `-` or contain NUL"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn test_manifest() -> TailscaleManifest {
        TailscaleManifest::new(
            PathBuf::from("/opt/soldr/bin/tailscaled"),
            PathBuf::from("/opt/soldr/bin/tailscale"),
        )
    }

    #[test]
    fn daemon_start_renders_golden_argv_for_userspace_and_ephemeral() {
        let manifest = test_manifest();
        let socks = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1055);
        let spec = TailscaleDaemonSpec::new(
            "/private/tailnet/tailscaled.sock",
            "/private/tailnet",
            true,
            Some(socks),
        )
        .unwrap();
        let cmd = manifest.render(TailscaleRequest::DaemonStart(&spec));
        assert_eq!(cmd.get_program(), "/opt/soldr/bin/tailscaled");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "--socket",
                "/private/tailnet/tailscaled.sock",
                "--statedir",
                "/private/tailnet",
                "--port=0",
                "--no-logs-no-support",
                "--state=mem:",
                "--tun=userspace-networking",
                "--socks5-server=127.0.0.1:1055",
            ]
        );
    }

    #[test]
    fn daemon_start_renders_minimal_argv_for_privileged_persistent_mode() {
        let manifest = test_manifest();
        let spec = TailscaleDaemonSpec::new(
            "/var/run/tailscaled.sock",
            "/var/lib/tailscale",
            false,
            None,
        )
        .unwrap();
        let cmd = manifest.render(TailscaleRequest::DaemonStart(&spec));
        assert_eq!(cmd.get_program(), "/opt/soldr/bin/tailscaled");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "--socket",
                "/var/run/tailscaled.sock",
                "--statedir",
                "/var/lib/tailscale",
                "--port=0",
                "--no-logs-no-support",
            ]
        );
    }

    #[test]
    fn login_renders_golden_argv_for_file_auth_key_and_canary_tag() {
        let manifest = test_manifest().with_deadline(TailscaleDeadline::Join);
        assert_eq!(manifest.deadline(), Duration::from_secs(60));
        let server = TailscaleLoginServer::parse("https://hs.forge-ci.com").unwrap();
        let key = TailscaleAuthKey::file("/private/tailnet/authkey").unwrap();
        let spec =
            TailscaleLoginSpec::new("/private/tailnet/tailscaled.sock", server, key, true).unwrap();
        let cmd = manifest.render(TailscaleRequest::Login(&spec));
        assert_eq!(cmd.get_program(), "/opt/soldr/bin/tailscale");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "--socket",
                "/private/tailnet/tailscaled.sock",
                "up",
                "--login-server",
                "https://hs.forge-ci.com",
                "--auth-key",
                "file:/private/tailnet/authkey",
                "--timeout=55s",
                "--accept-dns=false",
                "--advertise-tags=tag:soldr-canary",
            ]
        );
    }

    #[test]
    fn login_redacts_inline_auth_key_in_debug_display_and_redacted_argv() {
        let manifest = test_manifest();
        let secret = "tskey-auth-kSecretToken12345-abcdef";
        let key = TailscaleAuthKey::inline(secret).unwrap();
        assert_eq!(format!("{key}"), "[REDACTED]");
        assert_eq!(format!("{key:?}"), "Inline([REDACTED])");

        let server = TailscaleLoginServer::parse("https://hs.forge-ci.com").unwrap();
        let spec = TailscaleLoginSpec::new("/private/tailnet/tailscaled.sock", server, key, false)
            .unwrap();

        let redacted = manifest.redacted_argv(TailscaleRequest::Login(&spec));
        assert!(
            redacted.iter().all(|tok| !tok.contains(secret)),
            "secret leaked into redacted argv: {redacted:?}"
        );
        let auth_pos = redacted.iter().position(|t| t == "--auth-key").unwrap();
        assert_eq!(redacted[auth_pos + 1], "[REDACTED]");

        let scrubbed = spec.redact_text(&format!("auth failed for key {secret}: invalid"));
        assert!(!scrubbed.contains(secret));
        assert!(scrubbed.contains("[REDACTED]"));
    }

    #[test]
    fn status_and_down_render_golden_argv() {
        let manifest = test_manifest();
        let socket = Path::new("/private/tailnet/tailscaled.sock");

        let status_cmd = manifest.render(TailscaleRequest::Status {
            socket_path: socket,
        });
        assert_eq!(status_cmd.get_program(), "/opt/soldr/bin/tailscale");
        assert_eq!(
            status_cmd.get_args().collect::<Vec<_>>(),
            vec![
                "--socket",
                "/private/tailnet/tailscaled.sock",
                "status",
                "--json",
            ]
        );

        let down_cmd = manifest.render(TailscaleRequest::Down {
            socket_path: socket,
        });
        assert_eq!(down_cmd.get_program(), "/opt/soldr/bin/tailscale");
        assert_eq!(
            down_cmd.get_args().collect::<Vec<_>>(),
            vec!["--socket", "/private/tailnet/tailscaled.sock", "down"]
        );
    }

    #[test]
    fn validation_rejects_bad_login_server_paths_and_auth_keys() {
        assert!(TailscaleLoginServer::parse("http://hs.forge-ci.com").is_err());
        assert!(TailscaleLoginServer::parse("https://").is_err());
        assert!(TailscaleLoginServer::parse("https://hs.forge-ci.com/path").is_err());
        assert!(TailscaleLoginServer::parse("https://user@hs.forge-ci.com").is_err());
        assert!(TailscaleLoginServer::parse("https://hs.forge-ci.com?x=1").is_err());
        assert!(TailscaleLoginServer::parse("https://hs.forge-ci.com#frag").is_err());
        assert!(TailscaleLoginServer::parse("https://hs.forge-ci.com:8443").is_ok());

        assert!(TailscaleAuthKey::file("").is_err());
        assert!(TailscaleAuthKey::file("-flag").is_err());
        assert!(TailscaleAuthKey::inline("").is_err());
        assert!(TailscaleAuthKey::inline("tskey with space").is_err());
        assert!(TailscaleAuthKey::inline("--flag").is_err());

        assert!(TailscaleDaemonSpec::new("", "/tmp", false, None).is_err());
        assert!(TailscaleDaemonSpec::new("-sock", "/tmp", false, None).is_err());
    }
}

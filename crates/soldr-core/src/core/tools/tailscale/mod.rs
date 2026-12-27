//! Typed async Tailscale (`tailscaled` / `tailscale`) client (`soldr#5658`,
//! `soldr#5511`, `soldr#5548`).
//!
//! All executable names and CLI flags are confined to [`manifest`]. Every
//! control-plane operation (`login`, `status`, `down`) is `pub async fn` backed
//! strictly by [`crate::core::tools::execute_async`] with bounded deadlines,
//! auth-key redaction, and structured JSON status decoding.

mod manifest;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{de, Deserialize, Deserializer};

use crate::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken, OutputLimits};
use crate::core::tools::ToolManifest as _;
use crate::core::SoldrError;

pub use manifest::{
    redact_tailscale_auth_keys, TailscaleAuthKey, TailscaleDaemonSpec, TailscaleLoginServer,
    TailscaleLoginSpec,
};
use manifest::{validate_path_arg, TailscaleDeadline, TailscaleManifest, TailscaleRequest};

const MAX_STDERR_EXCERPT_CHARS: usize = 512;

/// Structured failure from [`TailscaleClient`].
#[derive(Debug, thiserror::Error)]
pub enum TailscaleError {
    #[error("invalid tailscale input: {detail}")]
    InvalidInput { detail: String },
    #[error(transparent)]
    Run(#[from] SoldrError),
    #[error("tailscale {operation} failed (exit code {exit_code:?}): {stderr}")]
    CommandFailed {
        operation: &'static str,
        exit_code: Option<i32>,
        stderr: String,
    },
    #[error("malformed tailscale status JSON: {detail}")]
    InvalidStatusJson { detail: String },
}

/// Typed `BackendState` reported by `tailscale status --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailscaleBackendState {
    NoState,
    NeedsLogin,
    NeedsMachineAuth,
    Stopped,
    Starting,
    Running,
    Other(String),
}

impl TailscaleBackendState {
    fn from_wire(raw: String) -> Self {
        match raw.as_str() {
            "NoState" => Self::NoState,
            "NeedsLogin" => Self::NeedsLogin,
            "NeedsMachineAuth" => Self::NeedsMachineAuth,
            "Stopped" => Self::Stopped,
            "Starting" => Self::Starting,
            "Running" => Self::Running,
            _ => Self::Other(raw),
        }
    }

    /// True when the daemon reports `BackendState == "Running"`.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }
}

impl<'de> Deserialize<'de> for TailscaleBackendState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if raw.trim().is_empty() {
            return Err(de::Error::custom("missing or empty BackendState"));
        }
        Ok(Self::from_wire(raw))
    }
}

/// Decoded `Self` node object from `tailscale status --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleSelfNode {
    pub id: Option<String>,
    pub host_name: String,
    pub dns_name: String,
    pub online: bool,
    pub tailscale_ips: Vec<String>,
}

/// Decoded status payload from `tailscale status --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleStatus {
    pub version: String,
    pub backend_state: TailscaleBackendState,
    pub auth_url: Option<String>,
    pub tailscale_ips: Vec<String>,
    pub self_node: Option<TailscaleSelfNode>,
    pub health: Vec<String>,
}

/// Combined raw JSON bytes and decoded [`TailscaleStatus`] returned by
/// [`TailscaleClient::status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleStatusOutput {
    pub status: TailscaleStatus,
    pub raw_json: Vec<u8>,
}

/// Decode `tailscale status --json` stdout bytes into a typed [`TailscaleStatus`].
pub fn decode_status_json(raw: &[u8]) -> Result<TailscaleStatus, TailscaleError> {
    #[derive(Deserialize)]
    struct WireSelf {
        #[serde(rename = "ID", default)]
        id: Option<String>,
        #[serde(rename = "HostName", default)]
        host_name: String,
        #[serde(rename = "DNSName", default)]
        dns_name: String,
        #[serde(rename = "Online", default)]
        online: bool,
        #[serde(rename = "TailscaleIPs", default)]
        tailscale_ips: Option<Vec<String>>,
    }

    #[derive(Deserialize)]
    struct WireStatus {
        #[serde(rename = "Version", default)]
        version: String,
        #[serde(rename = "BackendState")]
        backend_state: TailscaleBackendState,
        #[serde(rename = "AuthURL", default)]
        auth_url: Option<String>,
        #[serde(rename = "TailscaleIPs", default)]
        tailscale_ips: Option<Vec<String>>,
        #[serde(rename = "Self", default)]
        self_node: Option<WireSelf>,
        #[serde(rename = "Health", default)]
        health: Option<Vec<String>>,
    }

    let wire: WireStatus =
        serde_json::from_slice(raw).map_err(|err| TailscaleError::InvalidStatusJson {
            detail: err.to_string(),
        })?;
    let auth_url = wire.auth_url.filter(|url| !url.trim().is_empty());
    let self_node = wire.self_node.map(|node| TailscaleSelfNode {
        id: node.id.filter(|id| !id.trim().is_empty()),
        host_name: node.host_name,
        dns_name: node.dns_name,
        online: node.online,
        tailscale_ips: node.tailscale_ips.unwrap_or_default(),
    });
    Ok(TailscaleStatus {
        version: wire.version,
        backend_state: wire.backend_state,
        auth_url,
        tailscale_ips: wire.tailscale_ips.unwrap_or_default(),
        self_node,
        health: wire.health.unwrap_or_default(),
    })
}

/// Typed async Tailscale client wrapping managed `tailscaled` and `tailscale`
/// binaries.
#[derive(Clone)]
pub struct TailscaleClient {
    daemon_bin: PathBuf,
    client_bin: PathBuf,
    cancellation: Option<CancellationToken>,
    output_limits: OutputLimits,
}

impl TailscaleClient {
    /// Construct a client targeting the given `tailscaled` and `tailscale` executables.
    #[must_use]
    pub fn new(daemon_bin: PathBuf, client_bin: PathBuf) -> Self {
        Self {
            daemon_bin,
            client_bin,
            cancellation: None,
            output_limits: OutputLimits::default(),
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    #[must_use]
    pub fn with_output_limits(mut self, limits: OutputLimits) -> Self {
        self.output_limits = limits;
        self
    }

    fn manifest(&self, deadline: TailscaleDeadline) -> TailscaleManifest {
        TailscaleManifest::new(self.daemon_bin.clone(), self.client_bin.clone())
            .with_deadline(deadline)
    }

    fn policy(&self, manifest: &TailscaleManifest) -> AsyncCommandPolicy {
        let mut policy =
            AsyncCommandPolicy::new(manifest.deadline()).with_output_limits(self.output_limits);
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    /// Purely render a `tailscaled` daemon startup command for daemonized
    /// spawning (no process execution).
    #[must_use]
    pub fn daemon_start_command(&self, spec: &TailscaleDaemonSpec) -> Command {
        self.manifest(TailscaleDeadline::Probe)
            .render(TailscaleRequest::DaemonStart(spec))
    }

    /// Purely render a redacted diagnostic argument vector for a login spec.
    #[must_use]
    pub fn redacted_login_argv(&self, spec: &TailscaleLoginSpec) -> Vec<String> {
        self.manifest(TailscaleDeadline::Join)
            .redacted_argv(TailscaleRequest::Login(spec))
    }

    /// Authenticate and bring up the private Tailscale daemon (`tailscale up`).
    pub async fn login(&self, spec: &TailscaleLoginSpec) -> Result<(), TailscaleError> {
        let manifest = self.manifest(TailscaleDeadline::Join);
        let policy = self.policy(&manifest);
        let output =
            crate::core::tools::execute_async(&manifest, TailscaleRequest::Login(spec), &policy)
                .await?;
        if !output.status.success() {
            return Err(TailscaleError::CommandFailed {
                operation: "login",
                exit_code: output.status.code(),
                stderr: bounded_redacted_stderr(&output.stderr, |raw| spec.redact_text(raw)),
            });
        }
        Ok(())
    }

    /// Query and decode `tailscale --socket <socket> status --json`.
    pub async fn status(
        &self,
        socket_path: &Path,
    ) -> Result<TailscaleStatusOutput, TailscaleError> {
        validate_path_arg("tailscale socket path", socket_path)?;
        let manifest = self.manifest(TailscaleDeadline::Probe);
        let policy = self.policy(&manifest);
        let output = crate::core::tools::execute_async(
            &manifest,
            TailscaleRequest::Status { socket_path },
            &policy,
        )
        .await?;
        if !output.status.success() {
            return Err(TailscaleError::CommandFailed {
                operation: "status",
                exit_code: output.status.code(),
                stderr: bounded_redacted_stderr(&output.stderr, redact_tailscale_auth_keys),
            });
        }
        let status = decode_status_json(&output.stdout)?;
        Ok(TailscaleStatusOutput {
            status,
            raw_json: output.stdout,
        })
    }

    /// Disconnect the private Tailscale daemon (`tailscale --socket <socket> down`).
    pub async fn down(&self, socket_path: &Path) -> Result<(), TailscaleError> {
        validate_path_arg("tailscale socket path", socket_path)?;
        let manifest = self.manifest(TailscaleDeadline::Probe);
        let policy = self.policy(&manifest);
        let output = crate::core::tools::execute_async(
            &manifest,
            TailscaleRequest::Down { socket_path },
            &policy,
        )
        .await?;
        if !output.status.success() {
            return Err(TailscaleError::CommandFailed {
                operation: "down",
                exit_code: output.status.code(),
                stderr: bounded_redacted_stderr(&output.stderr, redact_tailscale_auth_keys),
            });
        }
        Ok(())
    }
}

fn bounded_redacted_stderr<F>(stderr: &[u8], redact: F) -> String
where
    F: FnOnce(&str) -> String,
{
    let raw = String::from_utf8_lossy(stderr);
    let redacted = redact(raw.trim());
    let mut excerpt = String::new();
    for ch in redacted.chars().take(MAX_STDERR_EXCERPT_CHARS) {
        excerpt.push(ch);
    }
    if redacted.chars().count() > MAX_STDERR_EXCERPT_CHARS {
        excerpt.push_str("...");
    }
    excerpt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_on_single_thread<F: std::future::Future>(future: F) -> F::Output {
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("single-thread tokio runtime");
        rt.block_on(future)
    }

    #[test]
    fn decode_status_json_parses_running_payload_with_self_and_ips() {
        let payload = br#"{
            "Version": "1.104.7",
            "BackendState": "Running",
            "AuthURL": "",
            "TailscaleIPs": ["100.64.0.10", "fd7a:115c:a1e0::10"],
            "Self": {
                "ID": "n99123",
                "HostName": "dell-runner-01",
                "DNSName": "dell-runner-01.forge-ci.ts.net.",
                "Online": true,
                "TailscaleIPs": ["100.64.0.10"]
            },
            "Health": []
        }"#;
        let status = decode_status_json(payload).unwrap();
        assert_eq!(status.version, "1.104.7");
        assert_eq!(status.backend_state, TailscaleBackendState::Running);
        assert!(status.backend_state.is_running());
        assert_eq!(status.auth_url, None);
        assert_eq!(
            status.tailscale_ips,
            vec!["100.64.0.10", "fd7a:115c:a1e0::10"]
        );
        let node = status.self_node.expect("self node");
        assert_eq!(node.id.as_deref(), Some("n99123"));
        assert_eq!(node.host_name, "dell-runner-01");
        assert_eq!(node.dns_name, "dell-runner-01.forge-ci.ts.net.");
        assert!(node.online);
        assert_eq!(node.tailscale_ips, vec!["100.64.0.10"]);
    }

    #[test]
    fn decode_status_json_handles_needs_login_and_unknown_backend_state() {
        let needs_login = br#"{
            "Version": "1.104.7",
            "BackendState": "NeedsLogin",
            "AuthURL": "https://hs.forge-ci.com/register/abc",
            "TailscaleIPs": null,
            "Health": ["not logged in"]
        }"#;
        let status = decode_status_json(needs_login).unwrap();
        assert_eq!(status.backend_state, TailscaleBackendState::NeedsLogin);
        assert!(!status.backend_state.is_running());
        assert_eq!(
            status.auth_url.as_deref(),
            Some("https://hs.forge-ci.com/register/abc")
        );
        assert!(status.tailscale_ips.is_empty());
        assert_eq!(status.health, vec!["not logged in"]);

        let custom = br#"{"BackendState": "FutureState"}"#;
        let parsed = decode_status_json(custom).unwrap();
        assert_eq!(
            parsed.backend_state,
            TailscaleBackendState::Other("FutureState".to_owned())
        );
    }

    #[test]
    fn decode_status_json_rejects_malformed_json_and_missing_backend_state() {
        assert!(matches!(
            decode_status_json(b"not-json"),
            Err(TailscaleError::InvalidStatusJson { .. })
        ));
        assert!(matches!(
            decode_status_json(br#"{"Version": "1.0"}"#),
            Err(TailscaleError::InvalidStatusJson { .. })
        ));
        assert!(matches!(
            decode_status_json(br#"{"BackendState": "   "}"#),
            Err(TailscaleError::InvalidStatusJson { .. })
        ));
    }

    #[test]
    fn redact_tailscale_auth_keys_scrubs_embedded_tskey_tokens() {
        let msg = "failed login with key=\"tskey-auth-kAbC123-XYZ987\" and tskey-auth-other999";
        let scrubbed = redact_tailscale_auth_keys(msg);
        assert_eq!(
            scrubbed,
            "failed login with key=\"[REDACTED]\" and [REDACTED]"
        );
    }

    #[test]
    fn client_cancellation_before_start_fails_without_spawning() {
        block_on_single_thread(async {
            let token = CancellationToken::new();
            token.cancel();
            let client = TailscaleClient::new(
                PathBuf::from("/nonexistent/tailscaled"),
                PathBuf::from("/nonexistent/tailscale"),
            )
            .with_cancellation(token);
            let server = TailscaleLoginServer::parse("https://hs.forge-ci.com").unwrap();
            let key = TailscaleAuthKey::file("/tmp/key").unwrap();
            let spec = TailscaleLoginSpec::new("/tmp/ts.sock", server, key, false).unwrap();

            let login_err = client.login(&spec).await.unwrap_err();
            assert!(
                matches!(login_err, TailscaleError::Run(_))
                    && login_err.to_string().contains("cancelled"),
                "unexpected login error: {login_err:?}"
            );
            let status_err = client.status(Path::new("/tmp/ts.sock")).await.unwrap_err();
            assert!(
                matches!(status_err, TailscaleError::Run(_))
                    && status_err.to_string().contains("cancelled"),
                "unexpected status error: {status_err:?}"
            );
            let down_err = client.down(Path::new("/tmp/ts.sock")).await.unwrap_err();
            assert!(
                matches!(down_err, TailscaleError::Run(_))
                    && down_err.to_string().contains("cancelled"),
                "unexpected down error: {down_err:?}"
            );
        });
    }
}

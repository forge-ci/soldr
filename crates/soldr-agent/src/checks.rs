//! Fresh bounded host probes. Subprocess output is captured through the
//! bounded async transport so even a pipe-filling child cannot deadlock or
//! grow the agent's resident memory, with nonblocking process-group cleanup.
use crate::{
    config::Config,
    proto::{Check, Dist, Load},
    Result,
};
use soldr_fetch::core::tools::async_transport::{
    AsyncCommandPolicy, CancellationToken, OutputLimits, PipeDrainState, TerminationReason,
};
use soldr_fetch::core::tools::passthrough::{PassthroughCommand, PassthroughKind};
use soldr_platform::fs::volume;
use soldr_platform::ops::systemd::{SystemdTool, SystemdUnitName};
use std::{io::Read, time::Duration};

pub const PROBE_LIMIT: Duration = Duration::from_millis(500);
const OUTPUT_LIMIT: u64 = 16 * 1024;
pub struct Probe {
    pub ok: bool,
    pub stdout: String,
    pub detail: String,
}

/// Execute an operator-configured agent health probe command through the
/// reviewed [`PassthroughKind::AgentHealthProbe`] boundary with bounded async
/// output capture and process-group cleanup.
pub async fn probe_agent_health_cmd(program: &str, args: &[String]) -> Result<Probe> {
    probe_agent_health_cmd_with_cancellation(program, args, None).await
}

/// Variant of [`probe_agent_health_cmd`] accepting an explicit cooperative
/// [`CancellationToken`].
pub async fn probe_agent_health_cmd_with_cancellation(
    program: &str,
    args: &[String],
    cancellation: Option<CancellationToken>,
) -> Result<Probe> {
    let passthrough = PassthroughCommand::from_program(PassthroughKind::AgentHealthProbe, program)?;
    let mut policy = AsyncCommandPolicy::new(PROBE_LIMIT).with_output_limits(OutputLimits {
        max_stdout_bytes: OUTPUT_LIMIT as usize,
        max_stderr_bytes: OUTPUT_LIMIT as usize,
        read_chunk_bytes: 4096,
    });
    if let Some(token) = cancellation {
        policy = policy.with_cancellation(token);
    }
    let outcome = passthrough.execute_probe_strings(args, &policy).await;
    let out = String::from_utf8_lossy(&outcome.stdout).into_owned();
    let err = String::from_utf8_lossy(&outcome.stderr).into_owned();
    let output_truncated = outcome.partial.stdout == PipeDrainState::Truncated;
    let stderr_truncated = outcome.partial.stderr == PipeDrainState::Truncated;
    let (ok, result) = match outcome.reason {
        TerminationReason::Completed(status) => (status.success(), format!("exit {status}")),
        TerminationReason::TimedOut => (
            false,
            format!(
                "timed out after {} ms; process group terminated ({:?})",
                PROBE_LIMIT.as_millis(),
                outcome.partial.cleanup
            ),
        ),
        TerminationReason::Cancelled => (
            false,
            format!(
                "cancelled; process group terminated ({:?})",
                outcome.partial.cleanup
            ),
        ),
        TerminationReason::OutputLimitExceeded { stream } => (
            false,
            format!(
                "{stream} exceeded {OUTPUT_LIMIT} byte limit; process group terminated ({:?})",
                outcome.partial.cleanup
            ),
        ),
        TerminationReason::SpawnFailed(kind) => {
            return Err(std::io::Error::new(
                kind,
                format!("failed to spawn health probe `{program}`"),
            )
            .into());
        }
        TerminationReason::IoFailed(kind) => (false, format!("wait failed: {kind:?}")),
    };
    Ok(Probe {
        ok: ok && !output_truncated,
        stdout: out,
        detail: format!(
            "{result}; stdout truncated: {output_truncated}; stderr: {}{}",
            truncate(&err),
            if stderr_truncated { " [truncated]" } else { "" }
        ),
    })
}
fn truncate(text: &str) -> String {
    let mut short: String = text.chars().take(256).collect();
    if text.chars().count() > 256 {
        short.push_str(" [truncated]");
    }
    short
}
/// Shape of the host-load ledger the gh-runner dispatcher writes, e.g.
/// `{"gh_jobs_running": 6, "gh_cpus_reserved": 24, "cap": 24, "updated_at": 1795913932.8}`.
/// The writer owns the format and adds fields over time (`cap`, `updated_at`,
/// `versions`, ...), so unknown fields are deliberately accepted and `cpus` is
/// optional (soldr#4337). Unlike the wire types in `proto`, this must not use
/// `deny_unknown_fields`.
#[derive(Debug, serde::Deserialize)]
struct HostLedger {
    cpus: Option<u32>,
    #[serde(default)]
    gh_jobs_running: u32,
    #[serde(default)]
    gh_cpus_reserved: u32,
}
/// Resolve the reported load from the ledger file contents (`None` = missing
/// or unparsable). Fails open: an unreadable ledger reserves 0 CPUs and returns
/// a warning, because reserving the whole host on a parse failure (the old
/// behaviour) silently takes an otherwise idle host out of rotation over a
/// format mismatch we do not control. The warning keeps the failure visible
/// without failing the health check.
fn load_from_ledger(ledger: Option<HostLedger>, nproc: u32) -> (Load, Option<String>) {
    match ledger {
        Some(l) => {
            let cpus = l.cpus.filter(|c| *c > 0).unwrap_or(nproc);
            (
                Load {
                    cpus,
                    gh_jobs_running: l.gh_jobs_running,
                    gh_cpus_reserved: l.gh_cpus_reserved,
                },
                None,
            )
        }
        None => (
            Load {
                cpus: nproc,
                ..Load::default()
            },
            Some(
                "warning: configured load file missing or invalid; assuming 0 CPUs reserved".into(),
            ),
        ),
    }
}
pub async fn capacity(config: &Config) -> (Load, Option<Dist>, Vec<Check>) {
    let cpus =
        std::thread::available_parallelism().map_or(1, |v| v.get().min(u32::MAX as usize) as u32);
    let mut load = Load {
        cpus,
        ..Load::default()
    };
    let mut checks = Vec::new();
    if let Some(path) = &config.host_load_file {
        let (value, warning) = load_from_ledger(read_json::<HostLedger>(path), cpus);
        load = value;
        if let Some(detail) = warning {
            eprintln!("soldr agent: {detail} ({})", path.display());
            checks.push(Check {
                name: "host_load".into(),
                ok: true,
                detail,
            });
        }
    }
    let mut dist = None;
    if let Some(cmd) = &config.dist_status_cmd {
        match probe_agent_health_cmd(&cmd[0], &cmd[1..]).await {
            Ok(p) => {
                dist = serde_json::from_str::<Dist>(&p.stdout)
                    .ok()
                    .filter(|d| p.ok && valid_dist(d));
                checks.push(Check {
                    name: "dist".into(),
                    ok: dist.is_some(),
                    detail: format!("{}; valid dist status: {}", p.detail, dist.is_some()),
                });
            }
            Err(e) => checks.push(Check {
                name: "dist".into(),
                ok: false,
                detail: e.to_string(),
            }),
        }
    }
    if !checks.iter().all(|c| c.ok) {
        if let Some(d) = &mut dist {
            d.slots_free = 0;
        }
    }
    (load, dist, checks)
}
fn valid_dist(d: &Dist) -> bool {
    !d.node_id.is_empty()
        && d.node_id.len() <= 256
        && d.slots_free <= d.slots_total
        && d.relay_url
            .as_ref()
            .is_none_or(|s| s.len() <= 2048 && s.starts_with("https://"))
}
fn read_json<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Option<T> {
    let file = std::fs::File::open(path).ok()?;
    let mut data = Vec::new();
    file.take(OUTPUT_LIMIT + 1).read_to_end(&mut data).ok()?;
    if data.len() > OUTPUT_LIMIT as usize {
        return None;
    }
    serde_json::from_slice(&data).ok()
}
pub async fn collect(config: &Config) -> Vec<Check> {
    let systemd = SystemdTool::new();
    let services = config.units.iter().map(|unit| {
        let systemd = systemd.clone();
        async move {
            let unit_name = match SystemdUnitName::parse(unit) {
                Ok(name) => name,
                Err(err) => {
                    return Check {
                        name: format!("systemd:{unit}"),
                        ok: false,
                        detail: err.to_string(),
                    };
                }
            };
            match systemd.is_active(&unit_name, PROBE_LIMIT).await {
                Ok(status) => Check {
                    name: format!("systemd:{unit}"),
                    ok: status.active,
                    detail: format!(
                        "exit {:?}; stderr: {}; stdout: {}",
                        status.exit_code,
                        truncate(&status.stderr),
                        truncate(&status.stdout)
                    ),
                },
                Err(e) => Check {
                    name: format!("systemd:{unit}"),
                    ok: false,
                    detail: e.to_string(),
                },
            }
        }
    });
    let (mut checks, (_, _, capacity_checks)) = kernal_api::rt::tokio::join!(
        kernal_api::rt::futures_util::future::join_all(services),
        capacity(config)
    );
    checks.extend(capacity_checks);
    for path in [std::path::Path::new("/"), config.soldr_root.as_path()] {
        let space = volume::free_bytes(path).and_then(|free| {
            kernal_api::platform::resources::total_space(path).map(|total| (free, total))
        });
        let (ok, detail) = match space {
            Ok((free, total)) => (
                total > 0 && u128::from(free) * 100 > u128::from(total) * 5,
                format!("{free} bytes free of {total}; requires more than 5%"),
            ),
            Err(e) => (false, format!("disk probe failed: {e}")),
        };
        checks.push(Check {
            name: format!("disk:{}", path.display()),
            ok,
            detail,
        });
    }
    bound_checks(&mut checks);
    checks
}

/// At most 36 checks, each at most 400 encoded bytes: even adversarial
/// escaped output stays below signal's 16 KiB frame limit, including envelope.
fn bound_checks(checks: &mut [Check]) {
    for check in checks {
        if let Some((offset, _)) = check.name.char_indices().nth(128) {
            check.name.truncate(offset);
        }
        let mut shortened = false;
        if let Some((offset, _)) = check.detail.char_indices().nth(256) {
            check.detail.truncate(offset);
            shortened = true;
        }
        while serde_json::to_string(&check.name).is_ok_and(|s| s.len() > 128) {
            check.name.pop();
        }
        while serde_json::to_vec(&*check).is_ok_and(|s| s.len() > 380) {
            if check.detail.pop().is_none() {
                break;
            }
            shortened = true;
        }
        if shortened {
            check.detail.push_str(" [truncated]");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_dispatcher_ledger_is_accepted() {
        let raw = r#"{"gh_jobs_running": 6, "gh_cpus_reserved": 24, "cap": 24, "updated_at": 1795913932.8}"#;
        let ledger = serde_json::from_str::<HostLedger>(raw).ok();
        let (load, warning) = load_from_ledger(ledger, 48);
        assert_eq!(warning, None);
        assert_eq!(load.cpus, 48);
        assert_eq!(load.gh_jobs_running, 6);
        assert_eq!(load.gh_cpus_reserved, 24);
    }
    #[test]
    fn explicit_cpus_and_future_fields_are_accepted() {
        let raw =
            r#"{"cpus": 32, "gh_jobs_running": 1, "gh_cpus_reserved": 4, "versions": {"x": 1}}"#;
        let (load, warning) = load_from_ledger(serde_json::from_str(raw).ok(), 48);
        assert_eq!((load.cpus, load.gh_cpus_reserved, warning), (32, 4, None));
    }
    #[test]
    fn invalid_ledger_fails_open_with_warning() {
        let ledger = serde_json::from_str::<HostLedger>("not json").ok();
        let (load, warning) = load_from_ledger(ledger, 48);
        assert_eq!(load.gh_cpus_reserved, 0);
        assert_eq!(load.cpus, 48);
        assert!(warning.unwrap().starts_with("warning:"));
    }
    #[test]
    fn largest_health_response_fits_even_with_json_escape_amplification() {
        let mut checks = vec![
            Check {
                name: "\u{1}".repeat(512),
                ok: false,
                detail: "\u{1}".repeat(16384)
            };
            36
        ];
        bound_checks(&mut checks);
        assert_eq!(checks.len(), 36);
        assert!(checks
            .iter()
            .all(|c| !c.ok && c.detail.ends_with(" [truncated]")));
        let pong = crate::proto::FromHost::Pong {
            id: u64::MAX,
            checks,
        };
        assert!(serde_json::to_vec(&pong).unwrap().len() < crate::proto::MAX_MESSAGE);
    }
}

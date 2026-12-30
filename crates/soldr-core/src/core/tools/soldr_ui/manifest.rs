//! Desktop UI `soldr` CLI invocation manifest (`soldr#5722`).
//!
//! All `soldr` subcommand strings and flags invoked by `soldr-ui` live
//! strictly inside this manifest behind the closed [`SoldrUiRequest`] enum.
//! `render` is pure and side-effect-free.

use std::num::NonZeroU32;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::core::tools::ToolManifest;
use crate::core::{
    ChildEnvPolicy, CommandEnvExt as _, EnvKey, ManagedCommand, NormalizedPath, SoldrError,
};

/// Closed set of `soldr` CLI invocations allowed from `soldr-ui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SoldrUiRequest {
    StatusJson,
    DaemonStatusJson,
    DaemonStart,
    DaemonStop,
    DoctorJson,
    LogsPathsJson,
    LogsListJson { limit: NonZeroU32 },
    CacheReportJson,
    CacheStatsJson,
    DistStatusJson,
    DistHelp,
    DistEnable,
    DistDisable,
    DistPair,
    Clean,
}

impl SoldrUiRequest {
    /// Human-readable command label for error/timeout diagnostics.
    #[must_use]
    pub fn display_label(self) -> String {
        match self {
            Self::StatusJson => "status --json".to_owned(),
            Self::DaemonStatusJson => "daemon status --json".to_owned(),
            Self::DaemonStart => "daemon start".to_owned(),
            Self::DaemonStop => "daemon stop".to_owned(),
            Self::DoctorJson => "doctor --json".to_owned(),
            Self::LogsPathsJson => "logs paths --json".to_owned(),
            Self::LogsListJson { limit } => format!("logs list --limit {limit} --json"),
            Self::CacheReportJson => "cache report --json".to_owned(),
            Self::CacheStatsJson => "cache stats --json".to_owned(),
            Self::DistStatusJson => "dist status --json".to_owned(),
            Self::DistHelp => "help dist".to_owned(),
            Self::DistEnable => "dist enable".to_owned(),
            Self::DistDisable => "dist disable".to_owned(),
            Self::DistPair => "dist pair".to_owned(),
            Self::Clean => "clean".to_owned(),
        }
    }
}

pub(super) struct SoldrUiManifest {
    executable: NormalizedPath,
    deadline: Duration,
}

impl SoldrUiManifest {
    pub(super) fn new(executable: NormalizedPath, deadline: Duration) -> Self {
        Self {
            executable,
            deadline,
        }
    }
}

impl ToolManifest for SoldrUiManifest {
    type Request<'a> = SoldrUiRequest;

    fn deadline(&self) -> Duration {
        self.deadline
    }

    fn context(&self) -> &'static str {
        "soldr-ui CLI command"
    }

    fn render(&self, request: SoldrUiRequest) -> Command {
        let mut cmd =
            ManagedCommand::new(self.executable.as_path(), ChildEnvPolicy::Probe).into_command();
        cmd.env_key(EnvKey::SoldrInternalUiCommand, "1");
        match request {
            SoldrUiRequest::StatusJson => {
                cmd.args(["status", "--json"]);
            }
            SoldrUiRequest::DaemonStatusJson => {
                cmd.args(["daemon", "status", "--json"]);
            }
            SoldrUiRequest::DaemonStart => {
                cmd.args(["daemon", "start"]);
            }
            SoldrUiRequest::DaemonStop => {
                cmd.args(["daemon", "stop"]);
            }
            SoldrUiRequest::DoctorJson => {
                cmd.args(["doctor", "--json"]);
            }
            SoldrUiRequest::LogsPathsJson => {
                cmd.args(["logs", "paths", "--json"]);
            }
            SoldrUiRequest::LogsListJson { limit } => {
                cmd.args(["logs", "list", "--limit", &limit.to_string(), "--json"]);
            }
            SoldrUiRequest::CacheReportJson => {
                cmd.args(["cache", "report", "--json"]);
            }
            SoldrUiRequest::CacheStatsJson => {
                cmd.args(["cache", "stats", "--json"]);
            }
            SoldrUiRequest::DistStatusJson => {
                cmd.args(["dist", "status", "--json"]);
            }
            SoldrUiRequest::DistHelp => {
                cmd.args(["help", "dist"]);
            }
            SoldrUiRequest::DistEnable => {
                cmd.args(["dist", "enable"]);
            }
            SoldrUiRequest::DistDisable => {
                cmd.args(["dist", "disable"]);
            }
            SoldrUiRequest::DistPair => {
                cmd.args(["dist", "pair"]);
            }
            SoldrUiRequest::Clean => {
                cmd.arg("clean");
            }
        }
        cmd
    }
}

pub(super) fn validate_executable(path: &Path) -> Result<(), SoldrError> {
    let raw = path.as_os_str();
    if raw.is_empty() {
        return Err(SoldrError::CommandFailed {
            message: "soldr-ui executable path must not be empty".to_owned(),
        });
    }
    if raw.to_string_lossy().contains('\0') {
        return Err(SoldrError::CommandFailed {
            message: "soldr-ui executable path must not contain NUL bytes".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};

    use super::*;

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn env_map(cmd: &Command) -> HashMap<OsString, Option<OsString>> {
        cmd.get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
            .collect()
    }

    #[test]
    fn golden_render_every_soldr_ui_request_and_probe_env_policy() {
        let exe = NormalizedPath::new("/Applications/Soldr App/bin/soldr");
        let manifest = SoldrUiManifest::new(exe.clone(), Duration::from_secs(35));
        let limit = NonZeroU32::new(5).expect("non-zero");
        let cases: &[(SoldrUiRequest, &[&str], &str)] = &[
            (
                SoldrUiRequest::StatusJson,
                &["status", "--json"],
                "status --json",
            ),
            (
                SoldrUiRequest::DaemonStatusJson,
                &["daemon", "status", "--json"],
                "daemon status --json",
            ),
            (
                SoldrUiRequest::DaemonStart,
                &["daemon", "start"],
                "daemon start",
            ),
            (
                SoldrUiRequest::DaemonStop,
                &["daemon", "stop"],
                "daemon stop",
            ),
            (
                SoldrUiRequest::DoctorJson,
                &["doctor", "--json"],
                "doctor --json",
            ),
            (
                SoldrUiRequest::LogsPathsJson,
                &["logs", "paths", "--json"],
                "logs paths --json",
            ),
            (
                SoldrUiRequest::LogsListJson { limit },
                &["logs", "list", "--limit", "5", "--json"],
                "logs list --limit 5 --json",
            ),
            (
                SoldrUiRequest::CacheReportJson,
                &["cache", "report", "--json"],
                "cache report --json",
            ),
            (
                SoldrUiRequest::CacheStatsJson,
                &["cache", "stats", "--json"],
                "cache stats --json",
            ),
            (
                SoldrUiRequest::DistStatusJson,
                &["dist", "status", "--json"],
                "dist status --json",
            ),
            (SoldrUiRequest::DistHelp, &["help", "dist"], "help dist"),
            (
                SoldrUiRequest::DistEnable,
                &["dist", "enable"],
                "dist enable",
            ),
            (
                SoldrUiRequest::DistDisable,
                &["dist", "disable"],
                "dist disable",
            ),
            (SoldrUiRequest::DistPair, &["dist", "pair"], "dist pair"),
            (SoldrUiRequest::Clean, &["clean"], "clean"),
        ];

        for (req, expected_args, expected_label) in cases {
            let cmd = manifest.render(*req);
            assert_eq!(cmd.get_program(), exe.as_path().as_os_str());
            assert_eq!(args_of(&cmd), *expected_args);
            assert_eq!(req.display_label(), *expected_label);
            let envs = env_map(&cmd);
            assert_eq!(
                envs.get(OsStr::new("SOLDR_INTERNAL_UI_COMMAND")),
                Some(&Some(OsString::from("1")))
            );
            assert_eq!(envs.get(OsStr::new("SOLDR_PORCELAIN")), Some(&None));
            assert_eq!(envs.get(OsStr::new("MAKEFLAGS")), Some(&None));
        }
    }

    #[test]
    fn rejects_empty_and_nul_executable_paths() {
        assert!(validate_executable(Path::new("")).is_err());
        assert!(validate_executable(Path::new("/usr/bin/soldr\0evil")).is_err());
    }
}

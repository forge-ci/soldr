//! Invocation manifest for `curl` external downloader fallback (soldr#5519,
//! soldr#5524).

#[cfg(test)]
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, ManagedCommand};

use crate::fetch::tools::aria2::IpFamilyPolicy;
use crate::fetch::tools::{HttpUrl, SafeToolPath, ToolManifest};

/// Validated `curl` redirect limit (`0..=50`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxRedirects(u16);

impl MaxRedirects {
    pub const MAX: u16 = 50;

    pub fn new(limit: u16) -> Result<Self, String> {
        if limit > Self::MAX {
            return Err(format!("curl max redirects {limit} exceeds {}", Self::MAX));
        }
        Ok(Self(limit))
    }

    #[must_use]
    pub fn as_u16(self) -> u16 {
        self.0
    }
}

impl Default for MaxRedirects {
    fn default() -> Self {
        Self(10)
    }
}

/// Validated `curl` retry count (`0..=10`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurlRetries(u8);

impl CurlRetries {
    pub const MAX: u8 = 10;

    pub fn new(count: u8) -> Result<Self, String> {
        if count > Self::MAX {
            return Err(format!("curl retry count {count} exceeds {}", Self::MAX));
        }
        Ok(Self(count))
    }

    #[must_use]
    pub fn as_u8(self) -> u8 {
        self.0
    }
}

impl Default for CurlRetries {
    fn default() -> Self {
        Self(3)
    }
}

/// Immutable validated options for [`CurlManifest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurlOptions {
    pub connect_timeout_secs: u64,
    pub max_time_secs: u64,
    pub max_redirects: MaxRedirects,
    pub retries: CurlRetries,
    pub ip_policy: IpFamilyPolicy,
}

impl Default for CurlOptions {
    fn default() -> Self {
        Self {
            connect_timeout_secs: 15,
            max_time_secs: 300,
            max_redirects: MaxRedirects::default(),
            retries: CurlRetries::default(),
            ip_policy: IpFamilyPolicy::DualStack,
        }
    }
}

impl CurlOptions {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.connect_timeout_secs == 0 || self.connect_timeout_secs > 600 {
            return Err("curl connect_timeout_secs must be in 1..=600");
        }
        if self.max_time_secs == 0 || self.max_time_secs > 3600 {
            return Err("curl max_time_secs must be in 1..=3600");
        }
        if self.connect_timeout_secs > self.max_time_secs {
            return Err("curl connect_timeout_secs must not exceed max_time_secs");
        }
        Ok(())
    }
}

pub(super) enum CurlRequest<'a> {
    Version,
    Download {
        url: &'a HttpUrl,
        output: &'a SafeToolPath,
    },
    Head {
        url: &'a HttpUrl,
    },
}

pub(super) struct CurlManifest {
    options: CurlOptions,
    #[cfg(test)]
    program_override: Option<PathBuf>,
}

impl CurlManifest {
    pub(super) fn new(options: CurlOptions) -> Result<Self, &'static str> {
        options.validate()?;
        Ok(Self {
            options,
            #[cfg(test)]
            program_override: None,
        })
    }

    #[cfg(test)]
    pub(super) fn with_program(mut self, program: PathBuf) -> Self {
        self.program_override = Some(program);
        self
    }
}

impl ToolManifest for CurlManifest {
    type Request<'a> = CurlRequest<'a>;

    fn deadline(&self) -> Duration {
        Duration::from_secs(self.options.max_time_secs.saturating_add(15))
    }

    fn context(&self) -> &'static str {
        "curl downloader"
    }

    fn render(&self, request: CurlRequest<'_>) -> Command {
        #[cfg(test)]
        let mut cmd = match &self.program_override {
            Some(program) => ManagedCommand::new(program, ChildEnvPolicy::Probe).into_command(),
            None => ManagedCommand::new("curl", ChildEnvPolicy::Probe).into_command(),
        };
        #[cfg(not(test))]
        let mut cmd = ManagedCommand::new("curl", ChildEnvPolicy::Probe).into_command();
        match request {
            CurlRequest::Version => {
                cmd.arg("--version");
            }
            CurlRequest::Download { url, output } => {
                cmd.args(["--fail", "--silent", "--show-error", "--location"]);
                cmd.arg("--max-redirs")
                    .arg(self.options.max_redirects.as_u16().to_string())
                    .arg("--connect-timeout")
                    .arg(self.options.connect_timeout_secs.to_string())
                    .arg("--max-time")
                    .arg(self.options.max_time_secs.to_string());
                if self.options.retries.as_u8() > 0 {
                    cmd.arg("--retry")
                        .arg(self.options.retries.as_u8().to_string());
                }
                if self.options.ip_policy == IpFamilyPolicy::Ipv4Only {
                    cmd.arg("--ipv4");
                }
                cmd.arg("--output")
                    .arg(output.as_os_str())
                    .arg("--")
                    .arg(url.as_str());
            }
            CurlRequest::Head { url } => {
                cmd.args(["--fail", "--silent", "--show-error", "--head", "--location"])
                    .arg("--max-redirs")
                    .arg(self.options.max_redirects.as_u16().to_string())
                    .arg("--connect-timeout")
                    .arg(self.options.connect_timeout_secs.to_string())
                    .arg("--max-time")
                    .arg(self.options.max_time_secs.to_string());
                if self.options.ip_policy == IpFamilyPolicy::Ipv4Only {
                    cmd.arg("--ipv4");
                }
                cmd.arg("--").arg(url.as_str());
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curl_options_rejects_invalid_timeouts_and_limits() {
        assert!(MaxRedirects::new(51).is_err());
        assert!(CurlRetries::new(11).is_err());
        assert!(CurlManifest::new(CurlOptions {
            connect_timeout_secs: 0,
            ..CurlOptions::default()
        })
        .is_err());
        assert!(CurlManifest::new(CurlOptions {
            connect_timeout_secs: 60,
            max_time_secs: 30,
            ..CurlOptions::default()
        })
        .is_err());
    }

    #[test]
    fn curl_manifest_renders_download_with_spaced_output_and_option_terminator() {
        let manifest = CurlManifest::new(CurlOptions {
            connect_timeout_secs: 10,
            max_time_secs: 120,
            max_redirects: MaxRedirects::new(5).unwrap(),
            retries: CurlRetries::new(2).unwrap(),
            ip_policy: IpFamilyPolicy::Ipv4Only,
        })
        .unwrap();
        let url = HttpUrl::parse("https://example.com/releases/tool.tar.zst").unwrap();
        let out = SafeToolPath::parse_non_flag("/tmp/dl cache/tool file.tar.zst").unwrap();
        let cmd = manifest.render(CurlRequest::Download {
            url: &url,
            output: &out,
        });
        assert_eq!(cmd.get_program(), "curl");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--max-redirs",
                "5",
                "--connect-timeout",
                "10",
                "--max-time",
                "120",
                "--retry",
                "2",
                "--ipv4",
                "--output",
                "/tmp/dl cache/tool file.tar.zst",
                "--",
                "https://example.com/releases/tool.tar.zst",
            ]
        );
    }

    #[test]
    fn curl_manifest_renders_head_with_ipv4_policy_and_version_probe() {
        let url = HttpUrl::parse("https://example.com/releases/tool.tar.zst").unwrap();

        let ipv4_manifest = CurlManifest::new(CurlOptions {
            connect_timeout_secs: 10,
            max_time_secs: 60,
            max_redirects: MaxRedirects::new(5).unwrap(),
            retries: CurlRetries::new(0).unwrap(),
            ip_policy: IpFamilyPolicy::Ipv4Only,
        })
        .unwrap();
        let head_ipv4 = ipv4_manifest.render(CurlRequest::Head { url: &url });
        assert_eq!(head_ipv4.get_program(), "curl");
        assert_eq!(
            head_ipv4.get_args().collect::<Vec<_>>(),
            vec![
                "--fail",
                "--silent",
                "--show-error",
                "--head",
                "--location",
                "--max-redirs",
                "5",
                "--connect-timeout",
                "10",
                "--max-time",
                "60",
                "--ipv4",
                "--",
                "https://example.com/releases/tool.tar.zst",
            ]
        );

        let dual_manifest = CurlManifest::new(CurlOptions::default()).unwrap();
        let head_dual = dual_manifest.render(CurlRequest::Head { url: &url });
        assert!(
            !head_dual.get_args().any(|arg| arg == "--ipv4"),
            "DualStack HEAD must not emit --ipv4"
        );
        let version = dual_manifest.render(CurlRequest::Version);
        assert_eq!(version.get_program(), "curl");
        assert_eq!(version.get_args().collect::<Vec<_>>(), vec!["--version"]);
    }
}

//! Invocation manifest for `aria2c` segmented downloader (soldr#5519,
//! soldr#5524).

use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, ManagedCommand};

use crate::fetch::tools::{HttpUrl, SafeToolPath, ToolManifest};

/// Validated `aria2c` per-server connection / split count (`1..=16`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aria2Connections(u32);

impl Aria2Connections {
    pub const MIN: u32 = 1;
    pub const MAX: u32 = 16;

    pub fn new(count: u32) -> Result<Self, String> {
        if !(Self::MIN..=Self::MAX).contains(&count) {
            return Err(format!(
                "aria2c connection count {count} is outside {}..={}",
                Self::MIN,
                Self::MAX
            ));
        }
        Ok(Self(count))
    }

    #[must_use]
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

impl Default for Aria2Connections {
    fn default() -> Self {
        Self(4)
    }
}

/// Validated `aria2c` minimum split size in MiB (`1..=1024`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitSizeMiB(u32);

impl SplitSizeMiB {
    pub const MIN: u32 = 1;
    pub const MAX: u32 = 1024;

    pub fn new(mib: u32) -> Result<Self, String> {
        if !(Self::MIN..=Self::MAX).contains(&mib) {
            return Err(format!(
                "aria2c split size {mib} MiB is outside {}..={}",
                Self::MIN,
                Self::MAX
            ));
        }
        Ok(Self(mib))
    }

    #[must_use]
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

impl Default for SplitSizeMiB {
    fn default() -> Self {
        Self(1)
    }
}

/// IP address family policy for external downloaders.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IpFamilyPolicy {
    #[default]
    Ipv4Only,
    DualStack,
}

/// Destination overwrite policy for `aria2c`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverwritePolicy {
    #[default]
    AllowOverwrite,
    RefuseOverwrite,
}

/// Immutable options for [`Aria2Manifest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aria2Options {
    pub connections: Aria2Connections,
    pub split_size_mib: SplitSizeMiB,
    pub ip_policy: IpFamilyPolicy,
    pub overwrite: OverwritePolicy,
    pub deadline: Duration,
}

impl Default for Aria2Options {
    fn default() -> Self {
        Self {
            connections: Aria2Connections::default(),
            split_size_mib: SplitSizeMiB::default(),
            ip_policy: IpFamilyPolicy::Ipv4Only,
            overwrite: OverwritePolicy::AllowOverwrite,
            deadline: Duration::from_secs(600),
        }
    }
}

pub(super) enum Aria2Request<'a> {
    Version,
    Download {
        url: &'a HttpUrl,
        output_dir: &'a SafeToolPath,
        filename: &'a SafeToolPath,
    },
}

pub(super) struct Aria2Manifest {
    options: Aria2Options,
}

impl Aria2Manifest {
    pub(super) fn new(options: Aria2Options) -> Self {
        Self { options }
    }
}

impl ToolManifest for Aria2Manifest {
    type Request<'a> = Aria2Request<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline
    }

    fn context(&self) -> &'static str {
        "aria2c downloader"
    }

    fn render(&self, request: Aria2Request<'_>) -> Command {
        let mut cmd = ManagedCommand::new("aria2c", ChildEnvPolicy::Probe).into_command();
        match request {
            Aria2Request::Version => {
                cmd.arg("--version");
            }
            Aria2Request::Download {
                url,
                output_dir,
                filename,
            } => {
                let n = self.options.connections.as_u32();
                let split_mib = self.options.split_size_mib.as_u32();
                cmd.arg(format!("-x{n}"))
                    .arg(format!("-s{n}"))
                    .arg("-k")
                    .arg(format!("{split_mib}M"))
                    .arg(format!("--min-split-size={split_mib}M"));
                match self.options.overwrite {
                    OverwritePolicy::AllowOverwrite => {
                        cmd.arg("--allow-overwrite=true")
                            .arg("--auto-file-renaming=false");
                    }
                    OverwritePolicy::RefuseOverwrite => {
                        cmd.arg("--allow-overwrite=false")
                            .arg("--auto-file-renaming=false");
                    }
                }
                match self.options.ip_policy {
                    IpFamilyPolicy::Ipv4Only => {
                        cmd.arg("--disable-ipv6=true");
                    }
                    IpFamilyPolicy::DualStack => {}
                }
                cmd.arg("--summary-interval=0")
                    .arg("--console-log-level=warn")
                    .arg("-d")
                    .arg(output_dir.as_os_str())
                    .arg("-o")
                    .arg(filename.as_os_str())
                    .arg("--")
                    .arg(url.as_str());
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aria2_validates_connection_and_split_bounds() {
        assert!(Aria2Connections::new(0).is_err());
        assert!(Aria2Connections::new(17).is_err());
        assert!(SplitSizeMiB::new(0).is_err());
        assert!(SplitSizeMiB::new(1025).is_err());
        assert_eq!(Aria2Connections::new(8).unwrap().as_u32(), 8);
        assert_eq!(SplitSizeMiB::new(4).unwrap().as_u32(), 4);
    }

    #[test]
    fn aria2_manifest_renders_exact_argv_with_spaced_paths_and_option_terminator() {
        let manifest = Aria2Manifest::new(Aria2Options {
            connections: Aria2Connections::new(8).unwrap(),
            split_size_mib: SplitSizeMiB::new(1).unwrap(),
            ip_policy: IpFamilyPolicy::Ipv4Only,
            overwrite: OverwritePolicy::AllowOverwrite,
            deadline: Duration::from_secs(300),
        });
        let url = HttpUrl::parse("https://example.com/assets/sdk.tar.zst").unwrap();
        let dir = SafeToolPath::parse_non_flag("/tmp/dl dir with spaces").unwrap();
        let file = SafeToolPath::parse_non_flag("out file.bin").unwrap();

        let cmd = manifest.render(Aria2Request::Download {
            url: &url,
            output_dir: &dir,
            filename: &file,
        });
        assert_eq!(cmd.get_program(), "aria2c");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "-x8",
                "-s8",
                "-k",
                "1M",
                "--min-split-size=1M",
                "--allow-overwrite=true",
                "--auto-file-renaming=false",
                "--disable-ipv6=true",
                "--summary-interval=0",
                "--console-log-level=warn",
                "-d",
                "/tmp/dl dir with spaces",
                "-o",
                "out file.bin",
                "--",
                "https://example.com/assets/sdk.tar.zst",
            ]
        );
    }
}

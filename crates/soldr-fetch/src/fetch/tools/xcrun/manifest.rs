//! Invocation manifest for macOS `xcrun` SDK queries (soldr#5519, soldr#5524).

use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, ManagedCommand};

use crate::fetch::tools::ToolManifest;

/// Apple SDK platform selector for `xcrun`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppleSdkPlatform {
    /// Host default SDK (`xcrun --show-sdk-path`).
    #[default]
    Default,
    /// `macosx` SDK (`xcrun --sdk macosx --show-sdk-path`).
    MacOs,
    /// `iphoneos` SDK (`xcrun --sdk iphoneos --show-sdk-path`).
    IPhoneOs,
    /// `iphonesimulator` SDK (`xcrun --sdk iphonesimulator --show-sdk-path`).
    IPhoneSimulator,
}

impl AppleSdkPlatform {
    fn sdk_flag_value(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::MacOs => Some("macosx"),
            Self::IPhoneOs => Some("iphoneos"),
            Self::IPhoneSimulator => Some("iphonesimulator"),
        }
    }
}

/// Immutable options for [`XcrunManifest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XcrunOptions {
    pub deadline: Duration,
}

impl Default for XcrunOptions {
    fn default() -> Self {
        Self {
            deadline: crate::platform::wait::PROBE,
        }
    }
}

pub(super) enum XcrunRequest {
    ShowSdkPath(AppleSdkPlatform),
}

pub(super) struct XcrunManifest {
    options: XcrunOptions,
}

impl XcrunManifest {
    pub(super) fn new(options: XcrunOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for XcrunManifest {
    type Request<'a> = XcrunRequest;

    fn deadline(&self) -> Duration {
        self.options.deadline
    }

    fn context(&self) -> &'static str {
        "xcrun SDK probe"
    }

    fn render(&self, request: XcrunRequest) -> Command {
        let mut cmd = ManagedCommand::new("xcrun", ChildEnvPolicy::Probe).into_command();
        match request {
            XcrunRequest::ShowSdkPath(platform) => {
                if let Some(sdk_name) = platform.sdk_flag_value() {
                    cmd.args(["--sdk", sdk_name]);
                }
                cmd.arg("--show-sdk-path");
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xcrun_manifest_renders_default_and_platform_specific_sdk_queries() {
        let manifest = XcrunManifest::new(XcrunOptions::default());

        let default_cmd = manifest.render(XcrunRequest::ShowSdkPath(AppleSdkPlatform::Default));
        assert_eq!(default_cmd.get_program(), "xcrun");
        assert_eq!(
            default_cmd.get_args().collect::<Vec<_>>(),
            vec!["--show-sdk-path"]
        );

        let macos_cmd = manifest.render(XcrunRequest::ShowSdkPath(AppleSdkPlatform::MacOs));
        assert_eq!(
            macos_cmd.get_args().collect::<Vec<_>>(),
            vec!["--sdk", "macosx", "--show-sdk-path"]
        );

        let ios_cmd = manifest.render(XcrunRequest::ShowSdkPath(AppleSdkPlatform::IPhoneOs));
        assert_eq!(
            ios_cmd.get_args().collect::<Vec<_>>(),
            vec!["--sdk", "iphoneos", "--show-sdk-path"]
        );

        let sim_cmd = manifest.render(XcrunRequest::ShowSdkPath(AppleSdkPlatform::IPhoneSimulator));
        assert_eq!(
            sim_cmd.get_args().collect::<Vec<_>>(),
            vec!["--sdk", "iphonesimulator", "--show-sdk-path"]
        );
    }
}

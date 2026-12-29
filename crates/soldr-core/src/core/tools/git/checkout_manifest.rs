//! Git shallow-checkout invocation grammar (explicit network + write boundary,
//! kept separate from read-only repository probes per soldr#5512/#5524).

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::Revision;
use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, ManagedCommand};

pub(super) enum CheckoutRequest<'a> {
    Init,
    FetchShallow {
        remote_url: &'a str,
        rev: Revision<'a>,
    },
    CheckoutFetchHead,
}

pub(super) struct CheckoutManifest<'a> {
    checkout_dir: &'a Path,
}

impl<'a> CheckoutManifest<'a> {
    pub(super) fn new(checkout_dir: &'a Path) -> Self {
        Self { checkout_dir }
    }
}

impl ToolManifest for CheckoutManifest<'_> {
    type Request<'a> = CheckoutRequest<'a>;

    fn deadline(&self) -> Duration {
        crate::platform::wait::LONG_CHILD
    }

    fn context(&self) -> &'static str {
        "Git shallow checkout"
    }

    fn render(&self, request: CheckoutRequest<'_>) -> Command {
        let mut cmd = ManagedCommand::new("git", ChildEnvPolicy::Probe).into_command();
        match request {
            CheckoutRequest::Init => {
                cmd.args(["init", "-q", "--"]).arg(self.checkout_dir);
            }
            CheckoutRequest::FetchShallow { remote_url, rev } => {
                cmd.arg("-C").arg(self.checkout_dir).args([
                    "fetch",
                    "--depth",
                    "1",
                    remote_url,
                    rev.as_str(),
                ]);
            }
            CheckoutRequest::CheckoutFetchHead => {
                cmd.arg("-C").arg(self.checkout_dir).args([
                    "checkout",
                    "-q",
                    "--detach",
                    "FETCH_HEAD",
                ]);
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn renders_exact_shallow_checkout_sequence() {
        let dir = Path::new("/tmp/stage with spaces/checkout");
        let manifest = CheckoutManifest::new(dir);

        let init = manifest.render(CheckoutRequest::Init);
        assert_eq!(init.get_program(), "git");
        assert_eq!(
            init.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("init"),
                OsStr::new("-q"),
                OsStr::new("--"),
                dir.as_os_str()
            ]
        );

        let rev = Revision::parse("9f2c1ab3").unwrap();
        let fetch = manifest.render(CheckoutRequest::FetchShallow {
            remote_url: "https://git.example.com/o/r.git",
            rev,
        });
        assert_eq!(fetch.get_program(), "git");
        assert_eq!(
            fetch.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("-C"),
                dir.as_os_str(),
                OsStr::new("fetch"),
                OsStr::new("--depth"),
                OsStr::new("1"),
                OsStr::new("https://git.example.com/o/r.git"),
                OsStr::new("9f2c1ab3"),
            ]
        );

        let detach = manifest.render(CheckoutRequest::CheckoutFetchHead);
        assert_eq!(detach.get_program(), "git");
        assert_eq!(
            detach.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("-C"),
                dir.as_os_str(),
                OsStr::new("checkout"),
                OsStr::new("-q"),
                OsStr::new("--detach"),
                OsStr::new("FETCH_HEAD"),
            ]
        );
    }

    #[test]
    fn checkout_init_terminates_options_before_leading_dash_directory() {
        let dir = Path::new("-leading-dash-checkout");
        let manifest = CheckoutManifest::new(dir);
        let init = manifest.render(CheckoutRequest::Init);
        assert_eq!(
            init.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("init"),
                OsStr::new("-q"),
                OsStr::new("--"),
                OsStr::new("-leading-dash-checkout"),
            ]
        );
    }
}

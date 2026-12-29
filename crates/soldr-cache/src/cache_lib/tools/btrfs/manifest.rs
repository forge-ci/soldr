//! Invocation manifest for `btrfs` subvolume create/snapshot/property/delete/show
//! operations (soldr#5519, soldr#5524, soldr#5828).

use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, ManagedCommand};

use crate::cache_lib::tools::{SafePath, ToolManifest};

/// Mutability mode of a Btrfs subvolume snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BtrfsSnapshotMode {
    #[default]
    ReadOnly,
    ReadWrite,
}

/// Bounded execution profile for `btrfs` subvolume commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BtrfsDeadline {
    /// Standard short metadata probe timeout (`wait::PROBE`, 30 s).
    #[default]
    Standard,
    /// Longer mutation timeout (`wait::NETWORK_PROBE`, 5 min) suitable for
    /// qgroup-enabled `subvolume delete` or transaction-heavy snapshots.
    Mutation,
    Custom(Duration),
}

impl BtrfsDeadline {
    pub(super) fn as_duration(self) -> Duration {
        match self {
            Self::Standard => crate::platform::wait::PROBE,
            Self::Mutation => crate::platform::wait::NETWORK_PROBE,
            Self::Custom(d) => d,
        }
    }
}

/// Immutable options for [`BtrfsManifest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BtrfsOptions {
    pub deadline: BtrfsDeadline,
}

pub(super) enum BtrfsRequest<'a> {
    Version,
    CreateSubvolume {
        path: &'a SafePath,
    },
    CreateSnapshot {
        source: &'a SafePath,
        destination: &'a SafePath,
        mode: BtrfsSnapshotMode,
    },
    SetReadOnly {
        path: &'a SafePath,
        readonly: bool,
    },
    DeleteSubvolume {
        path: &'a SafePath,
    },
    ShowSubvolume {
        path: &'a SafePath,
    },
}

pub(super) struct BtrfsManifest {
    options: BtrfsOptions,
}

impl BtrfsManifest {
    pub(super) fn new(options: BtrfsOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for BtrfsManifest {
    type Request<'a> = BtrfsRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline.as_duration()
    }

    fn context(&self) -> &'static str {
        "btrfs subvolume command"
    }

    fn render(&self, request: BtrfsRequest<'_>) -> Command {
        let mut cmd = ManagedCommand::new("btrfs", ChildEnvPolicy::Probe).into_command();
        match request {
            BtrfsRequest::Version => {
                cmd.arg("--version");
            }
            BtrfsRequest::CreateSubvolume { path } => {
                cmd.args(["subvolume", "create"]).arg(path.as_os_str());
            }
            BtrfsRequest::CreateSnapshot {
                source,
                destination,
                mode,
            } => {
                cmd.args(["subvolume", "snapshot"]);
                match mode {
                    BtrfsSnapshotMode::ReadOnly => {
                        cmd.arg("-r");
                    }
                    BtrfsSnapshotMode::ReadWrite => {}
                }
                cmd.arg(source.as_os_str()).arg(destination.as_os_str());
            }
            BtrfsRequest::SetReadOnly { path, readonly } => {
                cmd.args(["property", "set", "-ts"])
                    .arg(path.as_os_str())
                    .args(["ro", if readonly { "true" } else { "false" }]);
            }
            BtrfsRequest::DeleteSubvolume { path } => {
                cmd.args(["subvolume", "delete"]).arg(path.as_os_str());
            }
            BtrfsRequest::ShowSubvolume { path } => {
                cmd.args(["subvolume", "show"]).arg(path.as_os_str());
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btrfs_manifest_renders_readonly_and_readwrite_snapshots_with_spaced_paths() {
        let manifest = BtrfsManifest::new(BtrfsOptions::default());
        let src = SafePath::parse_non_flag("/mnt/btrfs/base snap").unwrap();
        let dst = SafePath::parse_non_flag("/mnt/btrfs/slot 1/target").unwrap();

        let ro = manifest.render(BtrfsRequest::CreateSnapshot {
            source: &src,
            destination: &dst,
            mode: BtrfsSnapshotMode::ReadOnly,
        });
        assert_eq!(ro.get_program(), "btrfs");
        assert_eq!(
            ro.get_args().collect::<Vec<_>>(),
            vec![
                "subvolume",
                "snapshot",
                "-r",
                "/mnt/btrfs/base snap",
                "/mnt/btrfs/slot 1/target",
            ]
        );

        let rw = manifest.render(BtrfsRequest::CreateSnapshot {
            source: &src,
            destination: &dst,
            mode: BtrfsSnapshotMode::ReadWrite,
        });
        assert_eq!(
            rw.get_args().collect::<Vec<_>>(),
            vec![
                "subvolume",
                "snapshot",
                "/mnt/btrfs/base snap",
                "/mnt/btrfs/slot 1/target",
            ]
        );
    }

    #[test]
    fn btrfs_manifest_renders_create_property_delete_and_show_subvolume_commands() {
        let manifest = BtrfsManifest::new(BtrfsOptions::default());
        let target = SafePath::parse_non_flag("/mnt/btrfs/old subvol").unwrap();

        let create = manifest.render(BtrfsRequest::CreateSubvolume { path: &target });
        assert_eq!(
            create.get_args().collect::<Vec<_>>(),
            vec!["subvolume", "create", "/mnt/btrfs/old subvol"]
        );

        let ro_true = manifest.render(BtrfsRequest::SetReadOnly {
            path: &target,
            readonly: true,
        });
        assert_eq!(
            ro_true.get_args().collect::<Vec<_>>(),
            vec![
                "property",
                "set",
                "-ts",
                "/mnt/btrfs/old subvol",
                "ro",
                "true"
            ]
        );

        let ro_false = manifest.render(BtrfsRequest::SetReadOnly {
            path: &target,
            readonly: false,
        });
        assert_eq!(
            ro_false.get_args().collect::<Vec<_>>(),
            vec![
                "property",
                "set",
                "-ts",
                "/mnt/btrfs/old subvol",
                "ro",
                "false"
            ]
        );

        let del = manifest.render(BtrfsRequest::DeleteSubvolume { path: &target });
        assert_eq!(
            del.get_args().collect::<Vec<_>>(),
            vec!["subvolume", "delete", "/mnt/btrfs/old subvol"]
        );

        let show = manifest.render(BtrfsRequest::ShowSubvolume { path: &target });
        assert_eq!(
            show.get_args().collect::<Vec<_>>(),
            vec!["subvolume", "show", "/mnt/btrfs/old subvol"]
        );
    }

    #[test]
    fn btrfs_mutation_deadline_exceeds_standard_probe_deadline() {
        assert!(
            BtrfsDeadline::Mutation.as_duration() > BtrfsDeadline::Standard.as_duration(),
            "mutation deadline must accommodate qgroup-enabled subvolume delete"
        );
    }
}
